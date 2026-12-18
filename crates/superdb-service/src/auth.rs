//! Authentication with JWTs signed by keys in a JWKS file (Go's
//! `service/auth` and `service/auth.go`).
//!
//! Go validates tokens with golang-jwt v4: the signature with the key the
//! token's `kid` names, then the standard claims as `MapClaims.Valid` and
//! the `Verify*` methods check them.  Here the signature is checked with
//! the jsonwebtoken crate and the claims by hand, in Go's order and with
//! Go's errors.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey};
use serde_json::Value as Json;
use superdb_client::api;

use crate::srverr::{Error, Kind};

/// The claim of a token's tenant ID.
pub const TENANT_ID_CLAIM: &str = "https://db.brimdata.io/tenant_id";
/// The claim of a token's user ID.
pub const USER_ID_CLAIM: &str = "https://db.brimdata.io/user_id";
/// The tenant of a request without authentication.
pub const ANONYMOUS_TENANT_ID: &str = "tenant_000000000000000000000000001";
/// The user of a request without authentication.
pub const ANONYMOUS_USER_ID: &str = "user_000000000000000000000000001";

/// Who made a request (Go's `auth.Identity`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub tenant_id: String,
    pub user_id: String,
}

impl Default for Identity {
    /// The anonymous identity (Go's `IdentityFromContext` without one).
    fn default() -> Identity {
        Identity {
            tenant_id: ANONYMOUS_TENANT_ID.into(),
            user_id: ANONYMOUS_USER_ID.into(),
        }
    }
}

/// The `-auth.*` flags (Go's `service.AuthConfig`).
#[derive(Clone, Debug, Default)]
pub struct AuthConfig {
    pub enabled: bool,
    pub jwks_path: String,
    /// Sent in `/auth/method` responses so that clients get tokens from
    /// the right Auth0 tenant.
    pub audience: String,
    pub client_id: String,
    pub domain: String,
}

/// Checks requests' tokens (Go's `Auth0Authenticator`).
pub struct Authenticator {
    method: api::AuthMethodResponse,
    validator: TokenValidator,
}

impl Authenticator {
    /// Go's `NewAuthenticator`.
    pub fn new(conf: &AuthConfig) -> Result<Authenticator, String> {
        if conf.audience.is_empty()
            || conf.client_id.is_empty()
            || conf.domain.is_empty()
            || conf.jwks_path.is_empty()
        {
            return Err("auth.audience, auth.clientid, auth.domain, and auth.jwkspath must be set when auth enabled".into());
        }
        Ok(Authenticator {
            method: api::AuthMethodResponse {
                kind: api::AUTH_METHOD_AUTH0.into(),
                auth0: Some(api::AuthMethodAuth0Details {
                    audience: conf.audience.clone(),
                    client_id: conf.client_id.clone(),
                    domain: conf.domain.clone(),
                }),
            },
            validator: TokenValidator::new(&conf.audience, &conf.domain, &conf.jwks_path)?,
        })
    }

    /// Go's `MethodResponse`.
    pub fn method_response(&self) -> &api::AuthMethodResponse {
        &self.method
    }

    /// Go's `ValidateRequest`: the identity in the token of the request's
    /// `Authorization` header.
    pub fn validate_request(&self, authorization: Option<&str>) -> Result<Identity, Error> {
        let token = authorization.unwrap_or("");
        if token.is_empty() {
            return Err(Error::new(
                Kind::NoCredentials,
                "no token present in request",
            ));
        }
        // golang-jwt's stripBearerPrefixFromTokenString.
        let token = if token.len() > 6 && token[..7].eq_ignore_ascii_case("bearer ") {
            &token[7..]
        } else {
            token
        };
        self.validator.validate(token)
    }
}

/// Go's `auth.TokenValidator`.
pub struct TokenValidator {
    audience: String,
    issuer: String,
    keys: HashMap<String, DecodingKey>,
}

impl TokenValidator {
    /// Go's `NewTokenValidator`: tokens for `audience` issued by `domain`
    /// and signed by a key in the JWKS file at `jwks_path`.
    pub fn new(audience: &str, domain: &str, jwks_path: &str) -> Result<TokenValidator, String> {
        let keys =
            load_public_keys(jwks_path).map_err(|e| format!("failed to load JWKS file: {e}"))?;
        Ok(TokenValidator {
            audience: audience.into(),
            // Auth0's issuer is the domain URL with a trailing "/".
            issuer: format!("{domain}/"),
            keys,
        })
    }

    /// Go's `Validate`.
    pub fn validate(&self, token: &str) -> Result<Identity, Error> {
        let creds = |msg: &str| Error::new(Kind::NoCredentials, msg);
        if token.is_empty() {
            return Err(Error::bare(Kind::NoCredentials));
        }
        let (header, claims) = self.parse(token).ok_or_else(|| creds("invalid token"))?;
        if header.get("alg").and_then(Json::as_str) != Some("RS256") {
            return Err(creds("invalid signing method"));
        }
        let now = unix_now();
        if !verify_aud(&claims, &self.audience) {
            return Err(creds("invalid audience"));
        }
        if !verify_time(&claims, "exp", true, |t| now < t) {
            return Err(creds("invalid expiration"));
        }
        let iss = claims.get("iss").and_then(Json::as_str).unwrap_or("");
        if iss.is_empty() || iss != self.issuer {
            return Err(creds("invalid issuer"));
        }
        let mut ident = Identity::default();
        if let Some(v) = claims.get(TENANT_ID_CLAIM) {
            let s = v.as_str().unwrap_or("");
            if s.is_empty() || s == ANONYMOUS_TENANT_ID {
                return Err(creds("invalid tenant ID"));
            }
            ident.tenant_id = s.into();
        }
        if let Some(v) = claims.get(USER_ID_CLAIM) {
            let s = v.as_str().unwrap_or("");
            if s.is_empty() || s == ANONYMOUS_USER_ID {
                // Go's message, though it's the user's.
                return Err(creds("invalid tenant ID"));
            }
            ident.user_id = s.into();
        }
        Ok(ident)
    }

    /// golang-jwt's `Parse` with the key of the token's `kid`: the header
    /// and claims of a token with a good signature whose `exp`, `iat` and
    /// `nbf`, if present, hold now (`MapClaims.Valid`).
    fn parse(
        &self,
        token: &str,
    ) -> Option<(serde_json::Map<String, Json>, serde_json::Map<String, Json>)> {
        let parts: Vec<&str> = token.split('.').collect();
        let [h, c, sig] = parts[..] else {
            return None;
        };
        let header: serde_json::Map<String, Json> =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(h).ok()?).ok()?;
        let claims: serde_json::Map<String, Json> =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(c).ok()?).ok()?;
        let kid = header.get("kid").and_then(Json::as_str).unwrap_or("");
        let key = self.keys.get(kid)?;
        // golang-jwt verifies with the token's own RSA method; any other
        // method fails with an RSA key.
        let alg = match header.get("alg").and_then(Json::as_str)? {
            "RS256" => Algorithm::RS256,
            "RS384" => Algorithm::RS384,
            "RS512" => Algorithm::RS512,
            "PS256" => Algorithm::PS256,
            "PS384" => Algorithm::PS384,
            "PS512" => Algorithm::PS512,
            _ => return None,
        };
        let message = &token[..h.len() + 1 + c.len()];
        if !jsonwebtoken::crypto::verify(sig, message.as_bytes(), key, alg).ok()? {
            return None;
        }
        let now = unix_now();
        let valid = verify_time(&claims, "exp", false, |t| now < t)
            && verify_time(&claims, "iat", false, |t| now >= t)
            && verify_time(&claims, "nbf", false, |t| now >= t);
        valid.then_some((header, claims))
    }
}

fn unix_now() -> f64 {
    // Go compares whole seconds.
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as f64
}

/// golang-jwt's `VerifyExpiresAt` and friends: a missing claim passes
/// unless `required`; a number other than zero must pass `ok`; zero is
/// as missing; anything else fails.
fn verify_time(
    claims: &serde_json::Map<String, Json>,
    name: &str,
    required: bool,
    ok: impl Fn(f64) -> bool,
) -> bool {
    match claims.get(name) {
        None => !required,
        Some(Json::Number(n)) => match n.as_f64() {
            Some(0.0) => !required,
            // Go truncates fractional seconds.
            Some(t) => ok(t.trunc()),
            None => false,
        },
        Some(_) => false,
    }
}

/// golang-jwt's `VerifyAudience(cmp, true)`.
fn verify_aud(claims: &serde_json::Map<String, Json>, cmp: &str) -> bool {
    let aud: Vec<&str> = match claims.get("aud") {
        Some(Json::String(s)) => vec![s],
        Some(Json::Array(a)) => {
            let mut v = Vec::new();
            for x in a {
                match x.as_str() {
                    Some(s) => v.push(s),
                    None => return false,
                }
            }
            v
        }
        _ => Vec::new(),
    };
    if aud.iter().all(|a| a.is_empty()) {
        return false;
    }
    aud.contains(&cmp)
}

/// Go's `loadPublicKeys`: the RSA keys of the JWKS file's entries with an
/// X.509 certificate chain, by key ID.
fn load_public_keys(path: &str) -> Result<HashMap<String, DecodingKey>, String> {
    let b = std::fs::read(path).map_err(|e| format!("open {path}: {}", go_reason(&e)))?;
    let jwks: Json = serde_json::from_slice(&b).map_err(|e| e.to_string())?;
    let mut keys = HashMap::new();
    for jwk in jwks
        .get("keys")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
    {
        let Some(cert) = jwk
            .get("x5c")
            .and_then(Json::as_array)
            .and_then(|a| a.first())
            .and_then(Json::as_str)
        else {
            continue;
        };
        let pem = format!("-----BEGIN CERTIFICATE-----\n{cert}\n-----END CERTIFICATE-----");
        let key = DecodingKey::from_rsa_pem(pem.as_bytes()).map_err(|e| e.to_string())?;
        let kid = jwk.get("kid").and_then(Json::as_str).unwrap_or("");
        keys.insert(kid.to_string(), key);
    }
    Ok(keys)
}

/// The system's reason for an I/O error, in Go's wording.
fn go_reason(e: &std::io::Error) -> String {
    let s = e.to_string();
    let s = s.split(" (os error").next().unwrap_or(&s);
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_lowercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// Go's `GenerateAccessToken`: a token for `audience` from `domain` with
/// the tenant and user claims, signed by the PEM private key in
/// `private_key_file` with key ID `key_id`, expiring `expiration_ns`
/// nanoseconds from now (Go's `time.Duration`, which may be negative).
///
/// Go's issuer is `domain` parsed as a URL and formatted again, plus a
/// slash.  For a URL like `https://host` that is `domain` itself; this
/// uses `domain` as given, without Go's parse and its normalization.
#[allow(clippy::too_many_arguments)]
pub fn generate_access_token(
    key_id: &str,
    private_key_file: &str,
    expiration_ns: i64,
    audience: &str,
    domain: &str,
    tenant_id: &str,
    user_id: &str,
) -> Result<String, String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos() as i64;
    // Go's time.Now().Add(expiration).Unix(): whole seconds, rounded down.
    let exp = (now + expiration_ns).div_euclid(1_000_000_000);
    let mut claims = serde_json::Map::new();
    claims.insert("aud".into(), audience.into());
    claims.insert("exp".into(), exp.into());
    claims.insert("iss".into(), format!("{domain}/").into());
    claims.insert(TENANT_ID_CLAIM.into(), tenant_id.into());
    claims.insert(USER_ID_CLAIM.into(), user_id.into());
    make_token(key_id, private_key_file, &Json::Object(claims))
}

/// Go's `makeToken`: `claims` signed with RS256, byte for byte as Go's
/// golang-jwt v4 makes it.  Its header and claims are JSON objects as Go's
/// `json.Marshal` writes maps: keys sorted (serde_json's `Map` is sorted)
/// and `<`, `>`, `&`, U+2028 and U+2029 escaped.  The header always has
/// `kid`, even when empty.  RS256 (RSASSA-PKCS1-v1_5 with SHA-256) is
/// deterministic, so the same claims and key make the same token.
pub fn make_token(key_id: &str, private_key_file: &str, claims: &Json) -> Result<String, String> {
    let pem = std::fs::read(private_key_file)
        .map_err(|e| format!("open {private_key_file}: {}", go_reason(&e)))?;
    let key = EncodingKey::from_rsa_pem(&pem).map_err(|_| {
        // Go's jwt.ParseRSAPrivateKeyFromPEM errors, without the x509
        // package's detail for a PEM block it can't parse.
        if pem.windows(11).any(|w| w == b"-----BEGIN ") {
            "key is not a valid RSA private key".to_string()
        } else {
            "invalid key: Key must be a PEM encoded PKCS1 or PKCS8 key".to_string()
        }
    })?;
    let header = serde_json::json!({"alg": "RS256", "kid": key_id, "typ": "JWT"});
    let segment = |v: &Json| {
        let mut b = crate::srverr::go_json(v);
        b.pop(); // go_json's newline, which json.Marshal doesn't write
        URL_SAFE_NO_PAD.encode(b)
    };
    let signing = format!("{}.{}", segment(&header), segment(claims));
    let sig = jsonwebtoken::crypto::sign(signing.as_bytes(), &key, Algorithm::RS256)
        .map_err(|e| e.to_string())?;
    Ok(format!("{signing}.{sig}"))
}

#[cfg(test)]
mod tests;

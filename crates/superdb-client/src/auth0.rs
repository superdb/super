//! Auth0 device-code login, token refresh and the credentials store (Go's
//! `api/client/auth0`).
//!
//! A service with authentication tells its clients the Auth0 domain,
//! client ID and audience to use (`GET /auth/method`).  `super db attach`
//! logs in with OAuth's device authorization flow: it gets a device code
//! ([`Client::get_device_code`]), shows the user where to confirm it, and
//! polls for the tokens ([`Client::poll_device_code_tokens`]).  The tokens
//! are kept per service in a JSON file (`~/.super/credentials.json`; see
//! [`Store`]), and the client refreshes an expired access token with the
//! refresh token ([`Client::refresh_token`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use superdb_runtime::context::Context;

use crate::api::AuthMethodAuth0Details;
use crate::error::Error;

/// A service's tokens (Go's `auth0.Tokens`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    #[serde(default)]
    pub access: String,
    /// When the access token expires, in RFC 3339 (Go's `time.Time` in
    /// JSON).  Nothing reads it; it's kept as written.
    #[serde(default = "zero_time")]
    pub expiration: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub refresh: String,
}

/// Go's zero `time.Time` in JSON.
fn zero_time() -> String {
    "0001-01-01T00:00:00Z".into()
}

impl Default for Tokens {
    fn default() -> Tokens {
        Tokens {
            access: String::new(),
            expiration: zero_time(),
            id: String::new(),
            refresh: String::new(),
        }
    }
}

/// An error Auth0 returns (Go's `auth0.APIError`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    /// The OAuth error code, e.g., "authorization_pending".
    #[serde(rename = "error", default)]
    pub kind: String,
    #[serde(default)]
    pub error_description: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "auth0 error: {}: {}", self.kind, self.error_description)
    }
}

/// The response to a device code request (Go's `DeviceCodeResponse`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceCodeResponse {
    #[serde(default)]
    pub device_code: String,
    #[serde(default)]
    pub expires_in: i64,
    /// Seconds to wait between polls for the tokens.
    #[serde(default)]
    pub interval: i64,
    #[serde(default)]
    pub user_code: String,
    #[serde(default)]
    pub verification_uri: String,
    #[serde(default)]
    pub verification_uri_complete: String,
}

#[derive(Serialize)]
struct TokenRequest<'a> {
    client_id: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    device_code: &'a str,
    grant_type: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    refresh_token: &'a str,
}

#[derive(Deserialize, Default)]
struct TokenResponse {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    expires_in: i64,
    #[serde(default)]
    id_token: String,
    #[serde(default)]
    refresh_token: String,
}

/// A client of an Auth0 domain (Go's `auth0.Client`).
pub struct Client {
    config: AuthMethodAuth0Details,
    /// The domain's URL, as Go's `url.URL` prints it.
    url: String,
    agent: ureq::Agent,
    /// The least delay between polls for tokens (Go's is a second when the
    /// server gives no interval); tests shorten it.
    min_poll_delay: Duration,
}

impl Client {
    /// Go's `NewClient`: fails if the domain isn't a URL.
    pub fn new(config: AuthMethodAuth0Details) -> Result<Client, Error> {
        let url = superdb_sio::uri::Url::parse(&config.domain).map_err(Error::Other)?;
        Ok(Client {
            url: url.to_string(),
            config,
            agent: crate::client::new_agent(),
            min_poll_delay: Duration::from_secs(1),
        })
    }

    #[cfg(test)]
    pub(crate) fn set_min_poll_delay(&mut self, d: Duration) {
        self.min_poll_delay = d;
    }

    /// Asks for a device code for `scope` (Go's `GetDeviceCode`).
    pub fn get_device_code(&self, scope: &str) -> Result<DeviceCodeResponse, Error> {
        #[derive(Serialize)]
        struct DeviceCodeRequest<'a> {
            audience: &'a str,
            client_id: &'a str,
            scope: &'a str,
        }
        self.post(
            "/oauth/device/code",
            &DeviceCodeRequest {
                audience: &self.config.audience,
                client_id: &self.config.client_id,
                scope,
            },
        )
    }

    /// Polls for the tokens of a device code until the user confirms it,
    /// Auth0 fails the request, or `ctx` is canceled (Go's
    /// `PollDeviceCodeTokens`).  It waits the interval Auth0 gave (at
    /// least a second) before each poll.
    pub fn poll_device_code_tokens(
        &self,
        ctx: &Context,
        dcr: &DeviceCodeResponse,
    ) -> Result<Tokens, Error> {
        let delay = u64::try_from(dcr.interval)
            .ok()
            .filter(|&s| s > 0)
            .map(Duration::from_secs)
            .unwrap_or(self.min_poll_delay);
        loop {
            match ctx.done().recv_timeout(delay) {
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                _ => return Err(Error::Other("context canceled".into())),
            }
            match self.get_device_code_tokens(dcr) {
                Err(Error::Auth0(e)) if e.kind == "authorization_pending" => continue,
                res => return res,
            }
        }
    }

    fn get_device_code_tokens(&self, dcr: &DeviceCodeResponse) -> Result<Tokens, Error> {
        let res: TokenResponse = self.post(
            "/oauth/token",
            &TokenRequest {
                client_id: &self.config.client_id,
                device_code: &dcr.device_code,
                grant_type: "urn:ietf:params:oauth:grant-type:device_code",
                refresh_token: "",
            },
        )?;
        Ok(Tokens {
            access: res.access_token,
            expiration: expiration(res.expires_in),
            id: res.id_token,
            refresh: res.refresh_token,
        })
    }

    /// Gets new tokens with a refresh token (Go's `RefreshToken`).  The
    /// refresh token stays the same unless Auth0 rotates it.
    pub fn refresh_token(&self, refresh_token: &str) -> Result<Tokens, Error> {
        let res: TokenResponse = self.post(
            "/oauth/token",
            &TokenRequest {
                client_id: &self.config.client_id,
                device_code: "",
                grant_type: "refresh_token",
                refresh_token,
            },
        )?;
        // Auth0 sets refresh_token only if the application rotates
        // refresh tokens.
        let refresh = if res.refresh_token.is_empty() {
            refresh_token.to_string()
        } else {
            res.refresh_token
        };
        Ok(Tokens {
            access: res.access_token,
            expiration: expiration(res.expires_in),
            id: res.id_token,
            refresh,
        })
    }

    /// Posts `body` as JSON to `path` of the domain and decodes the JSON
    /// response, or Auth0's error.
    fn post<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &impl Serialize,
    ) -> Result<T, Error> {
        let b = serde_json::to_vec(body).map_err(|e| Error::Other(e.to_string()))?;
        let res = self
            .agent
            .post(with_path(&self.url, path))
            .header("Content-Type", "application/json")
            .send(&b[..])
            .map_err(crate::client::http_error)?;
        let status = res.status().as_u16();
        let body = res
            .into_body()
            .read_to_vec()
            .map_err(crate::client::http_error)?;
        if !(200..=299).contains(&status) {
            let aerr: ApiError =
                serde_json::from_slice(&body).map_err(|e| Error::Other(json_error(&e)))?;
            return Err(Error::Auth0(aerr));
        }
        serde_json::from_slice(&body).map_err(|e| Error::Other(json_error(&e)))
    }
}

fn json_error(e: &serde_json::Error) -> String {
    e.to_string()
}

/// The URL `url` with its path replaced by `path`, keeping its query and
/// fragment, as Go's `u.Path = path; u.String()` makes it.
fn with_path(url: &str, path: &str) -> String {
    let (rest, frag) = match url.find('#') {
        Some(i) => url.split_at(i),
        None => (url, ""),
    };
    let (rest, query) = match rest.find('?') {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    let base = match rest.find("://") {
        Some(i) => match rest[i + 3..].find('/') {
            Some(j) => &rest[..i + 3 + j],
            None => rest,
        },
        None => rest,
    };
    format!("{base}{path}{query}{frag}")
}

/// The time `secs` seconds from now in RFC 3339 with nanoseconds, UTC.
fn expiration(secs: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64);
    let ts = now.saturating_add(secs.saturating_mul(1_000_000_000));
    superdb::sup::format_value(&superdb::Value::Timestamp(ts))
}

/// The version of the credentials file Go writes.  A file of another
/// version is ignored (and replaced on the next save).
const VERSION: i64 = 1;

/// The credentials file's contents (Go's `auth0.Credentials`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credentials {
    pub version: i64,
    /// Tokens by service URL.  Missing or null is none, as in Go.
    #[serde(default, deserialize_with = "null_as_empty")]
    pub services: BTreeMap<String, Tokens>,
}

fn null_as_empty<'de, D>(d: D) -> Result<BTreeMap<String, Tokens>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::deserialize(d)?.unwrap_or_default())
}

impl Default for Credentials {
    fn default() -> Credentials {
        Credentials {
            version: VERSION,
            services: BTreeMap::new(),
        }
    }
}

impl Credentials {
    /// The tokens of the service at `uri`, if any.
    pub fn tokens(&self, uri: &str) -> Result<Option<Tokens>, Error> {
        Ok(self.services.get(&normalize_uri(uri)?).cloned())
    }

    pub fn add_tokens(&mut self, uri: &str, tokens: Tokens) -> Result<(), Error> {
        self.services.insert(normalize_uri(uri)?, tokens);
        Ok(())
    }

    pub fn remove_tokens(&mut self, uri: &str) -> Result<(), Error> {
        self.services.remove(&normalize_uri(uri)?);
        Ok(())
    }
}

/// The key of a service's tokens: its URI as Go's `storage.URI` prints
/// it.  (Go panics on a URI that doesn't parse; this fails.)
fn normalize_uri(uri: &str) -> Result<String, Error> {
    superdb_sio::uri::Uri::parse(uri)
        .map(|u| u.to_string())
        .map_err(Error::Other)
}

/// The credentials file (Go's `auth0.Store`).
#[derive(Clone, Debug)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    /// Go's `NewStore`.
    pub fn new(path: impl AsRef<Path>) -> Store {
        Store {
            path: path.as_ref().to_path_buf(),
        }
    }

    /// The tokens stored for the service at `uri`, if any.
    pub fn tokens(&self, uri: &str) -> Result<Option<Tokens>, Error> {
        self.load()?.tokens(uri)
    }

    /// Stores `tokens` for the service at `uri`.
    pub fn set_tokens(&self, uri: &str, tokens: Tokens) -> Result<(), Error> {
        let mut creds = self.load()?;
        creds.add_tokens(uri, tokens)?;
        self.save(&creds)
    }

    /// Forgets the tokens of the service at `uri`.
    pub fn remove_tokens(&self, uri: &str) -> Result<(), Error> {
        let mut creds = self.load()?;
        creds.remove_tokens(uri)?;
        self.save(&creds)
    }

    fn load(&self) -> Result<Credentials, Error> {
        let b = match std::fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Credentials::default());
            }
            Err(e) => {
                return Err(Error::Other(superdb_sio::goerr::path_error(
                    "open", &self.path, &e,
                )));
            }
        };
        #[derive(Deserialize)]
        struct Version {
            #[serde(default)]
            version: i64,
        }
        let v: Version = serde_json::from_slice(&b).map_err(|e| Error::Other(json_error(&e)))?;
        if v.version != VERSION {
            // On a version change, start over with new credentials.
            return Ok(Credentials::default());
        }
        let mut creds: Credentials =
            serde_json::from_slice(&b).map_err(|e| Error::Other(json_error(&e)))?;
        creds.version = VERSION;
        Ok(creds)
    }

    fn save(&self, creds: &Credentials) -> Result<(), Error> {
        if let Some(dir) = self.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            superdb_sio::goerr::mkdir_all(dir, 0o700).map_err(|(_, msg)| Error::Other(msg))?;
        }
        let text = marshal_json_indent(creds)?;
        superdb_db::storage::replace_file(&self.path, 0o600, |w| {
            w.write_all(text.as_bytes())
                .map_err(|e| superdb_db::Error::other(e.to_string()))
        })
        .map_err(|e| Error::Other(e.to_string()))
    }
}

/// `v` as Go's `json.Encoder` with a four-space indent writes it: keys of
/// maps sorted, `<`, `>`, `&`, U+2028 and U+2029 escaped, and a final
/// newline.
pub(crate) fn marshal_json_indent(v: &impl Serialize) -> Result<String, Error> {
    let mut buf = Vec::new();
    let fmt = serde_json::ser::PrettyFormatter::with_indent(b"    ");
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, fmt);
    v.serialize(&mut ser)
        .map_err(|e| Error::Other(e.to_string()))?;
    let s = String::from_utf8(buf).expect("serde_json writes UTF-8");
    let mut out = go_json_escape(&s);
    out.push('\n');
    Ok(out)
}

/// Go's HTML-safe escaping of JSON strings.  These characters appear in
/// JSON text only inside strings, so they're replaced throughout.
pub(crate) fn go_json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::testserver::{Reply, TestServer};

    fn details(domain: &str) -> AuthMethodAuth0Details {
        AuthMethodAuth0Details {
            audience: "aud".into(),
            client_id: "cid".into(),
            domain: domain.into(),
        }
    }

    #[test]
    fn with_path_replaces_the_path() {
        assert_eq!(
            with_path("https://x.auth0.com", "/a"),
            "https://x.auth0.com/a"
        );
        assert_eq!(
            with_path("https://x.auth0.com/", "/a"),
            "https://x.auth0.com/a"
        );
        assert_eq!(with_path("https://x/p/q?k=v#f", "/a"), "https://x/a?k=v#f");
        assert_eq!(
            with_path("http://127.0.0.1:99", "/a"),
            "http://127.0.0.1:99/a"
        );
    }

    #[test]
    fn device_code_flow() {
        let polls = Arc::new(Mutex::new(Vec::new()));
        let p = polls.clone();
        let srv = TestServer::start(move |req| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(req.header("content-type"), Some("application/json"));
            match req.path.as_str() {
                "/oauth/device/code" => {
                    assert_eq!(
                        body,
                        serde_json::json!({"audience":"aud","client_id":"cid","scope":"openid"})
                    );
                    Reply::json(
                        200,
                        r#"{"device_code":"dc","expires_in":900,"interval":0,"user_code":"UC","verification_uri":"https://v","verification_uri_complete":"https://v?c=UC"}"#,
                    )
                }
                "/oauth/token" => {
                    assert_eq!(
                        body,
                        serde_json::json!({"client_id":"cid","device_code":"dc","grant_type":"urn:ietf:params:oauth:grant-type:device_code"})
                    );
                    let mut p = p.lock().unwrap();
                    p.push(());
                    if p.len() < 3 {
                        Reply::json(
                            403,
                            r#"{"error":"authorization_pending","error_description":"wait"}"#,
                        )
                    } else {
                        Reply::json(
                            200,
                            r#"{"access_token":"A","expires_in":60,"id_token":"I","refresh_token":"R","token_type":"Bearer"}"#,
                        )
                    }
                }
                p => panic!("unexpected path {p}"),
            }
        });
        let mut c = Client::new(details(&srv.url())).unwrap();
        c.set_min_poll_delay(Duration::from_millis(1));
        let dcr = c.get_device_code("openid").unwrap();
        assert_eq!(dcr.user_code, "UC");
        assert_eq!(dcr.verification_uri_complete, "https://v?c=UC");
        let ctx = Context::new(superdb::Context::new());
        let tokens = c.poll_device_code_tokens(&ctx, &dcr).unwrap();
        assert_eq!(polls.lock().unwrap().len(), 3);
        assert_eq!(
            (
                tokens.access.as_str(),
                tokens.id.as_str(),
                tokens.refresh.as_str()
            ),
            ("A", "I", "R")
        );
        assert!(tokens.expiration.ends_with('Z'), "{}", tokens.expiration);
    }

    #[test]
    fn device_code_flow_fails_and_cancels() {
        let srv = TestServer::start(|_| {
            Reply::json(403, r#"{"error":"access_denied","error_description":"no"}"#)
        });
        let mut c = Client::new(details(&srv.url())).unwrap();
        c.set_min_poll_delay(Duration::from_millis(1));
        let ctx = Context::new(superdb::Context::new());
        let err = c
            .poll_device_code_tokens(&ctx, &DeviceCodeResponse::default())
            .unwrap_err();
        assert_eq!(err.to_string(), "auth0 error: access_denied: no");

        // A canceled context stops the polling before it polls.
        ctx.cancel();
        let err = c
            .poll_device_code_tokens(&ctx, &DeviceCodeResponse::default())
            .unwrap_err();
        assert_eq!(err.to_string(), "context canceled");
    }

    #[test]
    fn refresh_keeps_or_rotates_the_refresh_token() {
        let rotate = Arc::new(Mutex::new(false));
        let r = rotate.clone();
        let srv = TestServer::start(move |req| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(
                body,
                serde_json::json!({"client_id":"cid","grant_type":"refresh_token","refresh_token":"R0"})
            );
            if *r.lock().unwrap() {
                Reply::json(200, r#"{"access_token":"A2","refresh_token":"R1"}"#)
            } else {
                Reply::json(200, r#"{"access_token":"A1"}"#)
            }
        });
        let c = Client::new(details(&srv.url())).unwrap();
        let t = c.refresh_token("R0").unwrap();
        assert_eq!((t.access.as_str(), t.refresh.as_str()), ("A1", "R0"));
        *rotate.lock().unwrap() = true;
        let t = c.refresh_token("R0").unwrap();
        assert_eq!((t.access.as_str(), t.refresh.as_str()), ("A2", "R1"));
    }

    #[test]
    fn bad_domain() {
        assert!(Client::new(details("http://[::1")).is_err());
    }

    #[test]
    fn store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/credentials.json");
        let store = Store::new(&path);
        assert_eq!(store.tokens("http://localhost:9867").unwrap(), None);
        let t = Tokens {
            access: "a<b>&".into(),
            refresh: "r".into(),
            ..Tokens::default()
        };
        store
            .set_tokens("http://localhost:9867", t.clone())
            .unwrap();
        store
            .set_tokens("https://b.example.com", Tokens::default())
            .unwrap();
        assert_eq!(store.tokens("http://localhost:9867").unwrap(), Some(t));
        // Go's encoding: sorted keys, four-space indent, HTML escaping.
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{
    "version": 1,
    "services": {
        "http://localhost:9867": {
            "access": "a\u003cb\u003e\u0026",
            "expiration": "0001-01-01T00:00:00Z",
            "id": "",
            "refresh": "r"
        },
        "https://b.example.com": {
            "access": "",
            "expiration": "0001-01-01T00:00:00Z",
            "id": "",
            "refresh": ""
        }
    }
}
"#
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let mode = std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        store.remove_tokens("http://localhost:9867").unwrap();
        assert_eq!(store.tokens("http://localhost:9867").unwrap(), None);
        assert!(store.tokens("https://b.example.com").unwrap().is_some());

        // Another version is ignored.
        std::fs::write(&path, r#"{"version":2,"services":{"x":{}}}"#).unwrap();
        assert_eq!(store.load().unwrap(), Credentials::default());
        // Missing or null services are no tokens, as in Go.
        for text in [r#"{"version":1}"#, r#"{"version":1,"services":null}"#] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(store.load().unwrap(), Credentials::default(), "{text}");
            assert_eq!(store.tokens("http://x").unwrap(), None);
        }
        // A malformed file is an error.
        std::fs::write(&path, "{").unwrap();
        assert!(store.tokens("http://x").is_err());
    }
}

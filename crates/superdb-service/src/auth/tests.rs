//! Go's service/auth/validator_test.go.

use serde_json::json;

use super::*;

const AUDIENCE: &str = "testaudience";
const KEY_ID: &str = "testkey";
const DOMAIN: &str = "https://testdomain";

fn testdata(name: &str) -> String {
    format!("{}/testdata/{name}", env!("CARGO_MANIFEST_DIR"))
}

fn validator() -> TokenValidator {
    TokenValidator::new(AUDIENCE, DOMAIN, &testdata("auth-public-jwks.json")).unwrap()
}

fn token(claims: Json) -> String {
    make_token(KEY_ID, &testdata("auth-private-key"), &claims).unwrap()
}

fn in_hours(h: i64) -> i64 {
    unix_now() as i64 + h * 3600
}

#[test]
fn validate() {
    let tok = generate_access_token(
        KEY_ID,
        &testdata("auth-private-key"),
        Duration::from_secs(3600),
        AUDIENCE,
        DOMAIN,
        "test_tenant_id",
        "test_user_id",
    )
    .unwrap();
    let want = Identity {
        tenant_id: "test_tenant_id".into(),
        user_id: "test_user_id".into(),
    };
    assert_eq!(validator().validate(&tok).unwrap(), want);
    let a = Authenticator {
        method: Default::default(),
        validator: validator(),
    };
    assert_eq!(
        a.validate_request(Some(&format!("Bearer {tok}"))).unwrap(),
        want
    );
    let e = a.validate_request(None).unwrap_err();
    assert_eq!(e.response().0, 401);
    assert_eq!(e.message(), "no token present in request");
}

#[test]
fn no_tenant_or_user_claims() {
    let tok = token(json!({"aud": AUDIENCE, "exp": in_hours(1), "iss": "https://testdomain/"}));
    assert_eq!(validator().validate(&tok).unwrap(), Identity::default());
}

#[test]
fn bad_claims() {
    let t = TENANT_ID_CLAIM;
    let u = USER_ID_CLAIM;
    let cases = [
        (
            "missing audience",
            json!({"exp": in_hours(1), "iss": "https://testdomain/", t: "t", u: "u"}),
            "invalid audience",
        ),
        (
            "invalid audience",
            json!({"aud": "foo", "exp": in_hours(1), "iss": "https://testdomain/", t: "t", u: "u"}),
            "invalid audience",
        ),
        (
            "missing expiration",
            json!({"aud": AUDIENCE, "iss": "https://testdomain/", t: "t", u: "u"}),
            "invalid expiration",
        ),
        (
            "expired expiration",
            json!({"aud": AUDIENCE, "exp": in_hours(-1), "iss": "https://testdomain/", t: "t", u: "u"}),
            "invalid token",
        ),
        (
            "missing issuer",
            json!({"aud": AUDIENCE, "exp": in_hours(1), t: "t", u: "u"}),
            "invalid issuer",
        ),
        (
            "invalid issuer",
            json!({"aud": AUDIENCE, "exp": in_hours(1), "iss": "foo", t: "t", u: "u"}),
            "invalid issuer",
        ),
        (
            "empty user id",
            json!({"aud": AUDIENCE, "exp": in_hours(1), "iss": "https://testdomain/", t: "t", u: ""}),
            "invalid tenant ID",
        ),
        (
            "anonymous user id",
            json!({"aud": AUDIENCE, "exp": in_hours(1), "iss": "https://testdomain/", t: "t", u: ANONYMOUS_USER_ID}),
            "invalid tenant ID",
        ),
        (
            "empty tenant id",
            json!({"aud": AUDIENCE, "exp": in_hours(1), "iss": "https://testdomain/", t: "", u: "u"}),
            "invalid tenant ID",
        ),
        (
            "anonymous tenant id",
            json!({"aud": AUDIENCE, "exp": in_hours(1), "iss": "https://testdomain/", t: ANONYMOUS_TENANT_ID, u: "u"}),
            "invalid tenant ID",
        ),
    ];
    for (name, claims, msg) in cases {
        let e = validator().validate(&token(claims)).unwrap_err();
        assert_eq!(e.message(), msg, "{name}");
        assert_eq!(e.kind, Kind::NoCredentials, "{name}");
    }
}

#[test]
fn key_id() {
    let claims = json!({"aud": AUDIENCE, "exp": in_hours(1), "iss": "https://testdomain/"});
    let v = validator();
    let bad = make_token("foo", &testdata("auth-private-key"), &claims).unwrap();
    assert_eq!(v.validate(&bad).unwrap_err().message(), "invalid token");
    let none = make_token("", &testdata("auth-private-key"), &claims).unwrap();
    assert_eq!(v.validate(&none).unwrap_err().message(), "invalid token");
    // A tampered signature.
    let good = make_token(KEY_ID, &testdata("auth-private-key"), &claims).unwrap();
    assert!(v.validate(&good).is_ok());
    // Changes a character in the middle of the signature (the last one
    // holds base64 padding bits).
    let i = good.rfind('.').unwrap() + 10;
    let c = if &good[i..i + 1] == "A" { "B" } else { "A" };
    let tampered = format!("{}{c}{}", &good[..i], &good[i + 1..]);
    assert_eq!(
        v.validate(&tampered).unwrap_err().message(),
        "invalid token"
    );
    assert_eq!(v.validate("a.b").unwrap_err().message(), "invalid token");
}

#[test]
fn audience_slice() {
    let ok = token(
        json!({"aud": [AUDIENCE, "foobar"], "exp": in_hours(1), "iss": "https://testdomain/", TENANT_ID_CLAIM: "t", USER_ID_CLAIM: "u"}),
    );
    assert!(validator().validate(&ok).is_ok());
    let bad = token(
        json!({"aud": ["foo", "bar"], "exp": in_hours(1), "iss": "https://testdomain/", TENANT_ID_CLAIM: "t", USER_ID_CLAIM: "u"}),
    );
    assert_eq!(
        validator().validate(&bad).unwrap_err().message(),
        "invalid audience"
    );
}

#[test]
fn missing_jwks() {
    let e = TokenValidator::new(AUDIENCE, DOMAIN, "/nonexistent/jwks.json")
        .err()
        .unwrap();
    assert_eq!(
        e,
        "failed to load JWKS file: open /nonexistent/jwks.json: no such file or directory"
    );
}

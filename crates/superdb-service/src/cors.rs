//! CORS (Go's `corsMiddleware`, which is github.com/rs/cors v1.8.0 with
//! the service's options).

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};

/// The methods the service allows across origins.
const ALLOWED_METHODS: [&str; 6] = ["HEAD", "GET", "POST", "PUT", "PATCH", "DELETE"];

/// The request headers the service allows across origins, canonical,
/// with "Origin", which rs/cors always adds.
const ALLOWED_HEADERS: [&str; 6] = [
    "Authorization",
    "Accept",
    "Content-Type",
    "X-Requested-With",
    "Mcp-Protocol-Version",
    "Origin",
];

/// The service's CORS policy: the origins allowed (all of them if none
/// are given), the methods and headers above, and credentials allowed.
#[derive(Clone, Debug)]
pub struct Cors {
    all: bool,
    origins: Vec<String>,
    /// Origins with one `*`, as a prefix and a suffix.
    wildcards: Vec<(String, String)>,
}

impl Cors {
    /// rs/cors's `New`.
    pub fn new(allowed: &[String]) -> Cors {
        let mut c = Cors {
            all: allowed.is_empty(),
            origins: Vec::new(),
            wildcards: Vec::new(),
        };
        for o in allowed {
            let o = o.to_lowercase();
            if o == "*" {
                c.all = true;
                c.origins.clear();
                c.wildcards.clear();
                break;
            }
            match o.find('*') {
                Some(i) => c
                    .wildcards
                    .push((o[..i].to_string(), o[i + 1..].to_string())),
                None => c.origins.push(o),
            }
        }
        c
    }

    /// Whether requests from web pages of `origin` are allowed.
    pub fn origin_allowed(&self, origin: &str) -> bool {
        if self.all {
            return true;
        }
        let origin = origin.to_lowercase();
        self.origins.contains(&origin)
            || self.wildcards.iter().any(|(pre, suf)| {
                origin.len() >= pre.len() + suf.len()
                    && origin.starts_with(pre.as_str())
                    && origin.ends_with(suf.as_str())
            })
    }

    fn method_allowed(method: &str) -> bool {
        let m = method.to_uppercase();
        m == "OPTIONS" || ALLOWED_METHODS.contains(&m.as_str())
    }

    /// Whether `req` is a preflight request, which [`Cors::preflight`]
    /// answers without the handler.
    pub fn is_preflight(method: &Method, req: &HeaderMap) -> bool {
        method == Method::OPTIONS && !header(req, "access-control-request-method").is_empty()
    }

    /// rs/cors's `handlePreflight`, then a 204.
    pub fn preflight(&self, req: &HeaderMap, res: &mut HeaderMap) -> StatusCode {
        for v in [
            "Origin",
            "Access-Control-Request-Method",
            "Access-Control-Request-Headers",
        ] {
            res.append("vary", HeaderValue::from_static(v));
        }
        let origin = header(req, "origin");
        if origin.is_empty() || !self.origin_allowed(origin) {
            return StatusCode::NO_CONTENT;
        }
        let method = header(req, "access-control-request-method");
        if !Cors::method_allowed(method) {
            return StatusCode::NO_CONTENT;
        }
        let headers = parse_header_list(header(req, "access-control-request-headers"));
        if !headers
            .iter()
            .all(|h| ALLOWED_HEADERS.contains(&canonical_header_key(h).as_str()))
        {
            return StatusCode::NO_CONTENT;
        }
        self.set_origin(res, origin);
        set(res, "access-control-allow-methods", &method.to_uppercase());
        if !headers.is_empty() {
            set(res, "access-control-allow-headers", &headers.join(", "));
        }
        set(res, "access-control-allow-credentials", "true");
        StatusCode::NO_CONTENT
    }

    /// rs/cors's `handleActualRequest`: the headers of a response to a
    /// request that isn't a preflight.
    pub fn actual(&self, method: &Method, req: &HeaderMap, res: &mut HeaderMap) {
        res.append("vary", HeaderValue::from_static("Origin"));
        let origin = header(req, "origin");
        if origin.is_empty()
            || !self.origin_allowed(origin)
            || !Cors::method_allowed(method.as_str())
        {
            return;
        }
        self.set_origin(res, origin);
        set(res, "access-control-allow-credentials", "true");
    }

    fn set_origin(&self, res: &mut HeaderMap, origin: &str) {
        set(
            res,
            "access-control-allow-origin",
            if self.all { "*" } else { origin },
        );
    }
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> &'a str {
    h.get(name).and_then(|v| v.to_str().ok()).unwrap_or("")
}

fn set(h: &mut HeaderMap, name: &'static str, v: &str) {
    if let Ok(v) = HeaderValue::from_str(v) {
        h.insert(name, v);
    }
}

/// rs/cors's `parseHeaderList`: the names in a comma separated list,
/// canonicalized (dropping characters other than letters, digits, `-`,
/// `_` and `.`).
fn parse_header_list(list: &str) -> Vec<String> {
    let b = list.as_bytes();
    let mut headers = Vec::new();
    let mut h = Vec::new();
    let mut upper = true;
    for (i, &c) in b.iter().enumerate() {
        match c {
            b'a'..=b'z' => h.push(if upper { c - 32 } else { c }),
            b'A'..=b'Z' => h.push(if upper { c } else { c + 32 }),
            b'-' | b'_' | b'.' | b'0'..=b'9' => h.push(c),
            _ => {}
        }
        if c == b' ' || c == b',' || i == b.len() - 1 {
            if !h.is_empty() {
                headers.push(String::from_utf8_lossy(&h).into_owned());
                h.clear();
                upper = true;
            }
        } else {
            upper = c == b'-' || c == b'_';
        }
    }
    headers
}

/// Go's `http.CanonicalHeaderKey`.
pub fn canonical_header_key(s: &str) -> String {
    // Go leaves a key with a space or other invalid byte as is.
    if s.bytes()
        .any(|c| !(c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c)))
    {
        return s.to_string();
    }
    let mut upper = true;
    s.bytes()
        .map(|c| {
            let c = if upper {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            };
            upper = c == b'-';
            c as char
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(kv: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in kv {
            h.insert(*k, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn preflight_like_rs_cors() {
        let c = Cors::new(&["http://a".into(), "http://*.b".into()]);
        let req = headers(&[
            ("origin", "http://a"),
            ("access-control-request-method", "post"),
            (
                "access-control-request-headers",
                "content-type, authorization",
            ),
        ]);
        let mut res = HeaderMap::new();
        assert_eq!(c.preflight(&req, &mut res), StatusCode::NO_CONTENT);
        assert_eq!(res["access-control-allow-origin"], "http://a");
        assert_eq!(res["access-control-allow-methods"], "POST");
        assert_eq!(
            res["access-control-allow-headers"],
            "Content-Type, Authorization"
        );
        assert_eq!(res["access-control-allow-credentials"], "true");
        assert_eq!(res.get_all("vary").iter().count(), 3);

        let mut res = HeaderMap::new();
        let req = headers(&[
            ("origin", "http://not-a"),
            ("access-control-request-method", "POST"),
        ]);
        c.preflight(&req, &mut res);
        assert!(res.get("access-control-allow-origin").is_none());

        // A header not on the list.
        let mut res = HeaderMap::new();
        let req = headers(&[
            ("origin", "http://a"),
            ("access-control-request-method", "POST"),
            ("access-control-request-headers", "x-other"),
        ]);
        c.preflight(&req, &mut res);
        assert!(res.get("access-control-allow-origin").is_none());

        assert!(c.origin_allowed("http://wildcard.b"));
        assert!(!c.origin_allowed("http://wildcard.not-b"));
    }

    #[test]
    fn default_allows_all() {
        let c = Cors::new(&[]);
        let mut res = HeaderMap::new();
        c.actual(&Method::POST, &headers(&[("origin", "http://x")]), &mut res);
        assert_eq!(res["access-control-allow-origin"], "*");
        assert_eq!(res["vary"], "Origin");
    }

    #[test]
    fn header_lists() {
        assert_eq!(
            parse_header_list("content-type,X-FOO_bar, mcp-protocol-version"),
            vec!["Content-Type", "X-Foo_Bar", "Mcp-Protocol-Version"]
        );
        assert_eq!(
            canonical_header_key("mcp-PROTOCOL-version"),
            "Mcp-Protocol-Version"
        );
    }
}

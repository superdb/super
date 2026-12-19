//! A connection to a SuperDB service (Go's `api/client`).
//!
//! [`Connection`] sends the service's requests over HTTP with `ureq` and
//! implements [`Database`] on them, so `super db` runs the same code
//! against a service as against a local lake.  Request bodies are BSUP:
//! each request type is marshaled as Go's client marshals it, with
//! package-style type names.  On a 401 "invalid token" response, the
//! connection refreshes its access token with the refresh token in its
//! [`Store`] and sends the request again, replaying its body.

use std::io::{self, Read};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use superdb::marshal::TypeStyle;
use superdb::{Marshal, Marshaler, Value};
use superdb_compiler::optimizer::sortkey::SortKeys;
use superdb_compiler::srcfiles::{self, ErrorList, Input};
use superdb_dag::Uuid;
use superdb_db::database::{CommitMessage, Database, QueryResults, Ts};
use superdb_runtime::context::Context;
use superdb_runtime::vio::Puller;
use superdb_vector::{Any, unlabel};
use ureq::http;

use crate::api::{self, FromValue};
use crate::auth0::{self, Store};
use crate::error::{Error, ErrorResponse, ResponseError};
use crate::queryio::Scanner;

/// The port a service listens on by default.
pub const DEFAULT_PORT: u16 = 9867;

/// The most bytes of a request body kept to replay it after refreshing
/// the auth token (Go's 16 MiB).
const REPLAY_LIMIT: usize = 16 * 1024 * 1024;

/// The client's result type.
pub type Result<T> = std::result::Result<T, Error>;

/// A new HTTP agent that leaves error statuses to the caller.
pub(crate) fn new_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent()
}

/// The error of a request that got no response.
pub(crate) fn http_error(e: ureq::Error) -> Error {
    match e {
        ureq::Error::Io(e) => Error::Other(io_error_text(&e)),
        e => Error::Other(e.to_string()),
    }
}

/// Whether `e` is an error connect(2) gives and a read or write on a
/// connection doesn't, so the request failed dialing.
fn is_connect_error(e: &io::Error) -> bool {
    e.raw_os_error().is_some()
        && matches!(
            e.kind(),
            io::ErrorKind::ConnectionRefused
                | io::ErrorKind::HostUnreachable
                | io::ErrorKind::NetworkUnreachable
        )
}

/// The host and port of `host_url` (the port by default the scheme's,
/// and `None` if it's missing), with an IPv6 host unbracketed.
fn host_port(host_url: &str) -> Option<(&str, Option<&str>, u16)> {
    let (scheme, rest) = host_url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let default_port = match scheme.to_ascii_lowercase().as_str() {
        "https" => 443,
        _ => 80,
    };
    // A bracketed IPv6 host, or a host with an optional port.
    let (host, port) = if let Some(r) = authority.strip_prefix('[') {
        let (h, after) = r.split_once(']')?;
        (h, after.strip_prefix(':'))
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    Some((host, port.filter(|p| !p.is_empty()), default_port))
}

/// The error Go's dialer gives for `host_url` before it connects, if
/// any: a port out of range, or a host that's neither an IP address nor
/// a domain name as Go's resolver judges one ([`is_domain_name`]), e.g.,
/// `0`, `127.1`, `127.0.0.1.`, `1..2` or `-1`, which the system resolver
/// might read as an IPv4 address.  A host that inet_aton(3) reads as
/// hexadecimal (`0x7f.1`), which Go looks up in DNS, is refused too,
/// rather than connecting to the address the system resolver gives
/// (port/DIVERGENCES.md).  An empty host is the local system, as in Go.
fn dial_error(host_url: &str) -> Option<String> {
    let (host, port, _) = host_port(host_url)?;
    if let Some(port) = port
        && port.parse::<u16>().is_err()
    {
        return Some(format!("dial tcp: address {port}: invalid port"));
    }
    if !host.is_empty()
        && host.parse::<std::net::IpAddr>().is_err()
        && (!is_domain_name(host) || is_inet_aton(host))
    {
        return Some(format!("dial tcp: lookup {host}: no such host"));
    }
    None
}

/// Go's `isDomainName` (net/dnsclient.go): whether `s` is a domain name
/// Go's resolver will look up.  A name of only digits and dots isn't.
fn is_domain_name(s: &str) -> bool {
    if s == "." {
        return true;
    }
    let b = s.as_bytes();
    let l = b.len();
    if l == 0 || l > 254 || l == 254 && b[l - 1] != b'.' {
        return false;
    }
    let mut last = b'.';
    let mut non_numeric = false;
    let mut partlen = 0;
    for &c in b {
        match c {
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                non_numeric = true;
                partlen += 1;
            }
            b'0'..=b'9' => partlen += 1,
            b'-' => {
                if last == b'.' {
                    return false;
                }
                partlen += 1;
                non_numeric = true;
            }
            b'.' => {
                if last == b'.' || last == b'-' || partlen > 63 || partlen == 0 {
                    return false;
                }
                partlen = 0;
            }
            _ => return false,
        }
        last = c;
    }
    last != b'-' && partlen <= 63 && non_numeric
}

/// Whether `host` is a numeric IPv4 address as inet_aton(3) reads it,
/// with 1 to 4 parts of decimal, octal (`0` first), or hexadecimal (`0x`
/// first) numbers.
fn is_inet_aton(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() <= 4
        && parts.iter().all(|p| {
            let digits = p.strip_prefix("0x").or_else(|| p.strip_prefix("0X"));
            match digits {
                Some(h) => h.bytes().all(|b| b.is_ascii_hexdigit()),
                None => !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()),
            }
        })
}

/// The address Go's dialer names in an error for `host_url`: its host
/// and port (by default the scheme's), with a host name resolved to its
/// first address, as Go reports the first address's error, and an
/// IPv4-mapped IPv6 address unmapped, as Go dials it.
fn dial_addr(host_url: &str) -> Option<String> {
    let (host, port, default_port) = host_port(host_url)?;
    let port: u16 = match port {
        Some(p) => p.parse().ok()?,
        None => default_port,
    };
    let ip = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip,
        Err(_) => {
            use std::net::ToSocketAddrs;
            (host, port).to_socket_addrs().ok()?.next()?.ip()
        }
    };
    Some(std::net::SocketAddr::new(ip.to_canonical(), port).to_string())
}

/// `url` as Go's `URL.Redacted` writes it in an error: with any
/// password replaced by `***` (and then the user name percent-decoded,
/// as Go writes it), and without an empty port (`http://localhost:`).
fn redacted(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let (userinfo, host) = match authority.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, authority),
    };
    let host = host.strip_suffix(':').unwrap_or(host);
    let userinfo = match userinfo {
        Some(u) => match u.split_once(':') {
            Some((user, _)) => format!("{}:***@", percent_decode(user)),
            None => format!("{u}@"),
        },
        None => String::new(),
    };
    format!("{scheme}://{userinfo}{host}{tail}")
}

/// `s` with its `%XX` escapes decoded (others left as they are).
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && s.is_char_boundary(i + 3)
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn io_error_text(e: &io::Error) -> String {
    if e.raw_os_error().is_some() {
        superdb_sio::goerr::errno_text(e)
    } else {
        e.to_string()
    }
}

/// A connection to a service (Go's `client.Connection`).  It's shared
/// between threads: its methods take `&self`.
pub struct Connection {
    agent: ureq::Agent,
    host_url: String,
    /// The headers of each request (Go's `defaultHeader`), which a token
    /// refresh changes.
    default_headers: Mutex<Vec<(String, String)>>,
    auth: Mutex<Option<Store>>,
}

/// A response with a success status (Go's `client.Response`).
pub struct Response {
    pub status: u16,
    headers: http::HeaderMap,
    body: ureq::Body,
    /// How long the request took until the response's headers arrived.
    pub duration: Duration,
}

impl Response {
    /// The value of the header `name`, if it's there and is text.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    /// The body, read as it's read.
    pub fn into_reader(self) -> impl Read + Send + 'static {
        self.body.into_reader()
    }
}

/// A request's body.
pub enum Body<'a> {
    /// No body.
    Empty,
    /// The bytes of the body.
    Bytes(Vec<u8>),
    /// A body read as it's sent.  The first 16 MiB are kept to replay it.
    Reader(&'a mut (dyn Read + Send)),
}

/// A request (Go's `client.Request`).
pub struct Request<'a> {
    pub method: http::Method,
    /// The path and query, e.g., `/query?ctrl=T`.
    pub path: String,
    /// Headers added to (or replacing) the connection's.
    pub headers: Vec<(String, Vec<u8>)>,
    pub body: Body<'a>,
}

impl<'a> Request<'a> {
    /// A request of `method` to `path` with no body.
    pub fn new(method: http::Method, path: impl Into<String>) -> Request<'a> {
        Request {
            method,
            path: path.into(),
            headers: Vec::new(),
            body: Body::Empty,
        }
    }

    /// The request with `v` marshaled as its body, a BSUP value with
    /// package-style type names, as Go's client marshals a body.
    pub fn with_value<T: Marshal>(mut self, v: &T) -> Result<Request<'a>> {
        let sctx = superdb::Context::new();
        let mut m = Marshaler::new(&sctx);
        m.decorate(TypeStyle::Package);
        let val = m.marshal(v).map_err(|e| Error::Other(e.to_string()))?;
        let mut w = superdb::bsup::Writer::new(Vec::new());
        w.write_value(&val)
            .map_err(|e| Error::Other(e.to_string()))?;
        self.body = Body::Bytes(w.finish().map_err(|e| Error::Other(e.to_string()))?);
        Ok(self)
    }

    /// The request with the header `name` set to `value`.
    pub fn with_header(mut self, name: &str, value: impl Into<Vec<u8>>) -> Request<'a> {
        self.headers.push((name.to_string(), value.into()));
        self
    }

    /// The request with a commit message in its header (Go's
    /// `encodeCommitMessage`).
    fn with_commit_message(self, message: &CommitMessage) -> Result<Request<'a>> {
        #[derive(serde::Serialize)]
        struct M<'m> {
            #[serde(rename = "Author")]
            author: &'m str,
            #[serde(rename = "Body")]
            body: &'m str,
            #[serde(rename = "Meta")]
            meta: &'m str,
        }
        let json = serde_json::to_string(&M {
            author: &message.author,
            body: &message.body,
            meta: &message.meta,
        })
        .map_err(|e| Error::Other(e.to_string()))?;
        Ok(self.with_header(api::COMMIT_HEADER, crate::auth0::go_json_escape(&json)))
    }
}

/// Records the start of a streamed body to replay it (Go's
/// `recordReader`).
struct Recorder<'r, 'a> {
    r: &'r mut (dyn Read + Send + 'a),
    buf: Vec<u8>,
    noreplay: bool,
}

impl Read for Recorder<'_, '_> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let n = self.r.read(b)?;
        let remaining = REPLAY_LIMIT - self.buf.len();
        if remaining > 0 {
            self.buf.extend_from_slice(&b[..n.min(remaining)]);
        } else {
            self.noreplay = true;
        }
        Ok(n)
    }
}

impl Connection {
    /// Go's `NewConnectionTo`: a connection to the service at `host_url`,
    /// which accepts and sends BSUP.
    pub fn new(host_url: &str) -> Connection {
        Connection {
            agent: new_agent(),
            host_url: host_url.trim_end_matches('/').to_string(),
            default_headers: Mutex::new(vec![
                ("Accept".into(), api::MEDIA_TYPE_BSUP.into()),
                ("Content-Type".into(), api::MEDIA_TYPE_BSUP.into()),
            ]),
            auth: Mutex::new(None),
        }
    }

    /// The service's URL (Go's `ClientHostURL`), which keys its
    /// credentials.
    pub fn host_url(&self) -> &str {
        &self.host_url
    }

    fn set_header(&self, name: &str, value: &str) {
        let mut h = self.default_headers.lock().unwrap();
        match h.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
            Some((_, v)) => *v = value.to_string(),
            None => h.push((name.to_string(), value.to_string())),
        }
    }

    /// Sends `token` as the bearer token of each request.
    pub fn set_auth_token(&self, token: &str) {
        self.set_header("Authorization", &format!("Bearer {token}"));
    }

    /// Uses the tokens `store` has for the service, if it has any, and
    /// keeps refreshed tokens there (Go's `SetAuthStore`).
    pub fn set_auth_store(&self, store: Store) -> Result<()> {
        let Some(tokens) = store.tokens(&self.host_url)? else {
            return Ok(());
        };
        *self.auth.lock().unwrap() = Some(store);
        self.set_auth_token(&tokens.access);
        Ok(())
    }

    /// Sets the `User-Agent` header.
    pub fn set_user_agent(&self, agent: &str) {
        self.set_header("User-Agent", agent);
    }

    /// Sends `req`, refreshing the auth token and sending it again if the
    /// service says the token is invalid (Go's `Do`).  A response with an
    /// error status is an [`Error::Response`].
    pub fn send(&self, req: Request<'_>) -> Result<Response> {
        self.send_inner(req, true)
    }

    /// [`Connection::send`], refreshing the token on "invalid token" only
    /// if `refresh`.  The refresh itself asks for the auth method without
    /// it, as a 401 there would otherwise refresh again without end (Go's
    /// `Do` recurses until the stack overflows).
    fn send_inner(&self, mut req: Request<'_>, refresh: bool) -> Result<Response> {
        let mut replay: Option<Vec<u8>> = None;
        for i in 0.. {
            let start = Instant::now();
            let res = match &mut req.body {
                Body::Reader(r) if replay.is_none() => {
                    let mut rec = Recorder {
                        r: &mut **r,
                        buf: Vec::new(),
                        noreplay: false,
                    };
                    let res = self.run(&req.method, &req.path, &req.headers, &mut rec);
                    replay = Some(if rec.noreplay { Vec::new() } else { rec.buf });
                    if rec.noreplay {
                        // Mark the body as not replayable.
                        replay = None;
                        req.headers.push((NOREPLAY.into(), Vec::new()));
                    }
                    res
                }
                Body::Reader(r) => {
                    let buf = replay.take().unwrap_or_default();
                    let mut chain = io::Cursor::new(buf).chain(&mut **r);
                    self.run(&req.method, &req.path, &req.headers, &mut chain)
                }
                Body::Bytes(b) => {
                    let mut c = io::Cursor::new(&b[..]);
                    self.run(&req.method, &req.path, &req.headers, &mut c)
                }
                Body::Empty => self.run_empty(&req.method, &req.path, &req.headers),
            }?;
            let duration = start.elapsed();
            let status = res.status().as_u16();
            if (200..=299).contains(&status) {
                let (parts, body) = res.into_parts();
                return Ok(Response {
                    status,
                    headers: parts.headers,
                    body,
                    duration,
                });
            }
            let err = parse_error(res);
            let invalid_token = matches!(
                &err,
                Error::Response(ErrorResponse { status: 401, err })
                    if err.to_string() == "invalid token"
            );
            if refresh && i == 0 && invalid_token {
                if req.headers.iter().any(|(n, _)| n == NOREPLAY) {
                    return Err(Error::Other(
                        "request cannot be replayed: read buffer exceeded size limit".into(),
                    ));
                }
                let access = self.refresh_auth_token()?;
                req.headers
                    .push(("Authorization".into(), format!("Bearer {access}").into()));
                continue;
            }
            return Err(err);
        }
        unreachable!()
    }

    fn build(
        &self,
        method: &http::Method,
        path: &str,
        headers: &[(String, Vec<u8>)],
    ) -> Result<http::request::Builder> {
        let mut b = http::Request::builder()
            .method(method.clone())
            .uri(format!("{}{}", self.host_url, path));
        let mut all: Vec<(String, Vec<u8>)> = self
            .default_headers
            .lock()
            .unwrap()
            .iter()
            .map(|(n, v)| (n.clone(), v.clone().into_bytes()))
            .collect();
        for (n, v) in headers.iter().filter(|(n, _)| n != NOREPLAY) {
            match all.iter_mut().find(|(an, _)| an.eq_ignore_ascii_case(n)) {
                Some((_, av)) => *av = v.clone(),
                None => all.push((n.clone(), v.clone())),
            }
        }
        for (n, v) in all {
            let v = http::HeaderValue::from_bytes(&v)
                .map_err(|e| Error::Other(format!("header {n}: {e}")))?;
            b = b.header(n, v);
        }
        Ok(b)
    }

    fn run(
        &self,
        method: &http::Method,
        path: &str,
        headers: &[(String, Vec<u8>)],
        body: &mut dyn Read,
    ) -> Result<http::Response<ureq::Body>> {
        if let Some(text) = dial_error(&self.host_url) {
            return Err(self.url_error(method, path, &text));
        }
        let req = self
            .build(method, path, headers)?
            .body(ureq::SendBody::from_reader(body))
            .map_err(|e| Error::Other(e.to_string()))?;
        self.agent
            .run(req)
            .map_err(|e| self.request_error(method, path, e))
    }

    fn run_empty(
        &self,
        method: &http::Method,
        path: &str,
        headers: &[(String, Vec<u8>)],
    ) -> Result<http::Response<ureq::Body>> {
        if let Some(text) = dial_error(&self.host_url) {
            return Err(self.url_error(method, path, &text));
        }
        let req = self
            .build(method, path, headers)?
            .body(ureq::SendBody::none())
            .map_err(|e| Error::Other(e.to_string()))?;
        self.agent
            .run(req)
            .map_err(|e| self.request_error(method, path, e))
    }

    /// Go's `url.Error` for a request that got no response, e.g., `Get
    /// "http://127.0.0.1:1/status": dial tcp 127.0.0.1:1: connect:
    /// connection refused`.
    fn request_error(&self, method: &http::Method, path: &str, e: ureq::Error) -> Error {
        let text = match &e {
            ureq::Error::Io(io) if is_connect_error(io) => match dial_addr(&self.host_url) {
                // Go's net.OpError for a failed connect(2).
                Some(addr) => format!("dial tcp {addr}: connect: {}", io_error_text(io)),
                None => http_error(e).to_string(),
            },
            _ => http_error(e).to_string(),
        };
        self.url_error(method, path, &text)
    }

    /// Go's `url.Error` text for `method` on `path` with cause `text`,
    /// with the URL's password redacted.
    fn url_error(&self, method: &http::Method, path: &str, text: &str) -> Error {
        let m = method.as_str();
        let op = m[..1].to_string() + &m[1..].to_ascii_lowercase();
        let url = redacted(&format!("{}{}", self.host_url, path));
        Error::Other(format!("{op} {url:?}: {text}"))
    }

    /// Sends `req` and decodes the first value of the BSUP response (Go's
    /// `doAndUnmarshal`).  An empty response is `T`'s default.
    fn send_and_decode<T: FromValue + Default>(&self, req: Request<'_>) -> Result<T> {
        self.decode(self.send(req)?)
    }

    /// The first value of a BSUP response as a `T`.
    fn decode<T: FromValue + Default>(&self, res: Response) -> Result<T> {
        let mut r = superdb::bsup::Reader::new(res.into_reader());
        match r.next_value().map_err(|e| Error::Other(e.to_string()))? {
            Some(v) => T::from_value(&v).map_err(Error::Other),
            None => Ok(T::default()),
        }
    }

    /// Sends `req` and returns the first value of the BSUP response, if
    /// any.
    fn send_value(&self, req: Request<'_>) -> Result<Option<Value>> {
        let res = self.send(req)?;
        let mut r = superdb::bsup::Reader::new(res.into_reader());
        r.next_value().map_err(|e| Error::Other(e.to_string()))
    }

    /// Checks that the service answers and returns how long it took (Go's
    /// `Ping`).
    pub fn ping(&self) -> Result<Duration> {
        let res = self.send(Request::new(http::Method::GET, "/status"))?;
        let d = res.duration;
        drop(res);
        Ok(d)
    }

    /// The service's version (Go's `Version`).  The service answers in
    /// JSON whatever the request accepts, which Go's client, expecting
    /// BSUP, fails to read (port/DIVERGENCES.md); a BSUP answer is read
    /// too.
    pub fn version(&self) -> Result<String> {
        let res = self.send(Request::new(http::Method::GET, "/version"))?;
        let json = res
            .header("Content-Type")
            .is_some_and(|t| api::media_type_to_format(t, "").is_ok_and(|f| f == "json"));
        if json {
            #[derive(serde::Deserialize)]
            struct V {
                #[serde(default)]
                version: String,
            }
            let mut b = Vec::new();
            res.into_reader()
                .read_to_end(&mut b)
                .map_err(|e| Error::Other(io_error_text(&e)))?;
            let v: V = serde_json::from_slice(&b).map_err(|e| Error::Other(e.to_string()))?;
            return Ok(v.version);
        }
        let mut r = superdb::bsup::Reader::new(res.into_reader());
        match r.next_value().map_err(|e| Error::Other(e.to_string()))? {
            Some(v) => Ok(api::VersionResponse::from_value(&v)
                .map_err(Error::Other)?
                .version),
            None => Ok(String::new()),
        }
    }

    /// The statistics of a table (Go's `TableStats`), as the service
    /// returns them.
    pub fn table_stats(&self, id: Uuid) -> Result<Option<Value>> {
        let path = format!("/table/{id}/stats");
        self.send_value(Request::new(http::Method::GET, path))
            .map_err(|e| {
                if e.is_status(404) {
                    Error::TableNotFound
                } else {
                    e
                }
            })
    }

    /// How to authenticate with the service (Go's `AuthMethod`).
    pub fn auth_method(&self) -> Result<api::AuthMethodResponse> {
        self.send_and_decode(Request::new(http::Method::GET, "/auth/method"))
    }

    /// Who the service takes the client to be (Go's `AuthIdentity`).
    pub fn auth_identity(&self) -> Result<api::AuthIdentityResponse> {
        self.send_and_decode(Request::new(http::Method::GET, "/auth/identity"))
    }

    /// Subscribes to the service's events (Go's `SubscribeEvents`).
    pub fn subscribe_events(&self) -> Result<EventsClient> {
        let req =
            Request::new(http::Method::GET, "/events").with_header("Accept", api::MEDIA_TYPE_SUP);
        let res = self.send(req)?;
        Ok(EventsClient {
            r: io::BufReader::new(Box::new(res.into_reader())),
        })
    }

    /// Gets new tokens with the stored refresh token and stores them (Go's
    /// `refreshAuthToken`).
    fn refresh_auth_token(&self) -> Result<String> {
        let req = Request::new(http::Method::GET, "/auth/method");
        let method: api::AuthMethodResponse = self.decode(self.send_inner(req, false)?)?;
        let Some(details) = method.auth0 else {
            return Err(Error::Other(format!(
                "auth not available on database: {}",
                self.host_url
            )));
        };
        let auth = self.auth.lock().unwrap().clone();
        // Go dereferences a nil store here (a panic) when the connection
        // has a token but no store.
        let Some(store) = auth else {
            return Err(Error::Other(format!(
                "auth credentials not set for database: {}",
                self.host_url
            )));
        };
        let Some(tokens) = store.tokens(&self.host_url)? else {
            return Err(Error::Other(format!(
                "auth credentials not set for database: {}",
                self.host_url
            )));
        };
        let client = auth0::Client::new(details)?;
        let refreshed = client.refresh_token(&tokens.refresh)?;
        store.set_tokens(&self.host_url, refreshed.clone())?;
        self.set_auth_token(&refreshed.access);
        Ok(refreshed.access)
    }

    /// Runs a query whose results are the tables that match `filter`,
    /// returning their IDs.
    fn lookup_tables(&self, ctx: &Arc<Context>, filter: &str) -> Result<Vec<Uuid>> {
        let query = format!("from :tables | {filter}");
        let mut q = self.query_args(ctx, &srcfiles::plain(&query), None)?;
        let mut ids = Vec::new();
        loop {
            let Some(vec) = q
                .pull(false)
                .map_err(|e| Error::Other(e.message().into()))?
            else {
                break;
            };
            let (Some(vec), _) = unlabel(&vec) else {
                continue;
            };
            let vals = superdb_vector::to_values(vec).map_err(|e| Error::Other(e.to_string()))?;
            for v in vals {
                ids.push(api::get_uuid(&v, "id").map_err(Error::Other)?);
            }
        }
        Ok(ids)
    }

    /// Go's `QueryWithArgs`.
    fn query_args(
        &self,
        ctx: &Arc<Context>,
        inputs: &[Input],
        args: Option<&[String]>,
    ) -> Result<Scanner<Box<dyn Read + Send>>> {
        let list = srcfiles::concat(inputs).map_err(|e| Error::Other(e.to_string()))?;
        let body = QueryRequestM(api::QueryRequest {
            query: list.text().to_string(),
            args: args.map(<[String]>::to_vec),
        });
        let req = Request::new(http::Method::POST, "/query?ctrl=T").with_value(&body)?;
        let res = match self.send(req) {
            Err(Error::Response(ErrorResponse {
                err: ResponseError::Api(ae),
                ..
            })) if !ae.compilation_errors.is_empty() => {
                let mut errs = ErrorList::default();
                for e in &ae.compilation_errors {
                    errs.append(&list, &e.msg, e.pos, e.end);
                }
                return Err(Error::Compile(errs));
            }
            res => res?,
        };
        let r: Box<dyn Read + Send> = Box::new(res.into_reader());
        Ok(Scanner::new(ctx, r))
    }

    /// Posts a request with a commit message that returns a commit.
    fn commit(&self, req: Request<'_>, message: &CommitMessage) -> Result<Uuid> {
        let req = req.with_commit_message(message)?;
        let res: api::CommitResponse = self.send_and_decode(req)?;
        Ok(res.commit)
    }

    fn delete_objects(
        &self,
        table: Uuid,
        branch: &str,
        ids: &[Uuid],
        filter: &str,
        message: &CommitMessage,
    ) -> Result<Uuid> {
        let path = url_path(&["table", &table.to_string(), "branch", branch, "delete"]);
        let req = Request::new(http::Method::POST, path).with_value(&api::DeleteRequest {
            object_ids: ids.iter().map(Uuid::to_string).collect(),
            where_: filter.to_string(),
        })?;
        self.commit(req, message)
    }
}

/// The client's marshaling of [`api::QueryRequest`]: Go's client marshals
/// it as a value like any body.
struct QueryRequestM(api::QueryRequest);

impl Marshal for QueryRequestM {
    fn lookup_type(m: &Marshaler) -> superdb::Result<superdb::Type> {
        m.lookup_type_record(vec![
            ("query", superdb::Type::STRING),
            ("args", m.lookup_type::<Vec<String>>()?),
        ])
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        let args = match &self.0.args {
            Some(a) => m.encode_value(a)?,
            // Go's nil slice: a null of the slice's type.
            None => Value::Null,
        };
        m.encode_record(vec![
            ("query", Value::String(self.0.query.clone())),
            ("args", args),
        ])
    }
    fn go_type() -> Option<superdb::marshal::GoType> {
        Some(superdb::marshal::GoType {
            name: "QueryRequest",
            path: "github.com/superdb/super/api",
        })
    }
}

/// A header that marks a request whose body can't be replayed; never
/// sent.
const NOREPLAY: &str = "\0noreplay";

/// The error of a response with an error status (Go's `parseError`): the
/// service's JSON error if the response is JSON, else its body as text.
fn parse_error(res: http::Response<ureq::Body>) -> Error {
    let status = res.status().as_u16();
    let json = res
        .headers()
        .get("Content-Type")
        .is_some_and(|v| v.as_bytes() == api::MEDIA_TYPE_JSON.as_bytes());
    let body = match res.into_body().read_to_vec() {
        Ok(b) => b,
        Err(e) => return http_error(e),
    };
    let err = if json {
        match serde_json::from_slice::<api::Error>(&body) {
            Ok(e) => ResponseError::Api(e),
            Err(e) => return Error::Other(e.to_string()),
        }
    } else {
        ResponseError::Text(String::from_utf8_lossy(&body).into_owned())
    };
    Error::Response(ErrorResponse { status, err })
}

/// Go's `urlPath`: a path of the elements, each escaped as a path segment,
/// then cleaned.
pub fn url_path(elems: &[&str]) -> String {
    let mut b = String::new();
    for e in elems {
        b.push('/');
        b.push_str(&path_escape(e));
    }
    superdb_sio::uri::clean(&b)
}

/// Go's `url.PathEscape`.
fn path_escape(s: &str) -> String {
    escape(
        s,
        |c| c.is_ascii_alphanumeric() || b"-_.~$&+,:;=@".contains(&c),
        false,
    )
}

/// Go's `url.QueryEscape`.
fn query_escape(s: &str) -> String {
    escape(
        s,
        |c| c.is_ascii_alphanumeric() || b"-_.~".contains(&c),
        true,
    )
}

fn escape(s: &str, keep: impl Fn(u8) -> bool, plus: bool) -> String {
    let mut out = String::new();
    for &c in s.as_bytes() {
        if keep(c) {
            out.push(c as char);
        } else if plus && c == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{c:02X}"));
        }
    }
    out
}

/// Go's `dbid.ParseID`: a UUID, or its 16 bytes in hex with a `0x` prefix
/// as BSUP shows them.
pub fn parse_id(s: &str) -> std::result::Result<Uuid, String> {
    Uuid::parse_id(s).ok_or_else(|| format!("invalid ID: {s}"))
}

/// `s` as a SuperSQL single-quoted string.
fn sql_quote(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Go's `%q` of a string.
fn go_quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x0b' => out.push_str("\\v"),
            c if (c as u32) < 0x20 || c == '\x7f' => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Pulls vectors and writes them as BSUP as it's read, the body of a load
/// (Go's pipe from a goroutine running `vio.Copy` into a BSUP column
/// writer).  It skips control vectors and channel ends and unlabels the
/// rest, as `vio.Copy` does.
struct LoadBody<'p> {
    rctx: Arc<Context>,
    puller: &'p mut dyn Puller,
    writer: Option<superdb::bsup::Writer<Vec<u8>>>,
    buf: Vec<u8>,
    pos: usize,
    /// The error that ended the input, to report instead of the failed
    /// request's.
    err: Arc<Mutex<Option<superdb_runtime::error::Error>>>,
}

impl LoadBody<'_> {
    fn fill(&mut self) -> std::result::Result<(), superdb_runtime::error::Error> {
        let Some(w) = &mut self.writer else {
            return Ok(());
        };
        self.rctx.err()?;
        match self.puller.pull(false)? {
            Some(vec) => {
                if !matches!(vec, Any::Control(_))
                    && let (Some(vec), _) = unlabel(&vec)
                {
                    let vals = superdb_vector::to_values(vec)
                        .map_err(|e| superdb_runtime::error::Error::new(e.to_string()))?;
                    for v in &vals {
                        w.write_value(v)
                            .map_err(|e| superdb_runtime::error::Error::new(e.to_string()))?;
                    }
                    w.end_frame()
                        .map_err(|e| superdb_runtime::error::Error::new(e.to_string()))?;
                }
                self.buf = std::mem::take(w.get_mut());
            }
            None => {
                let w = self.writer.take().expect("writer");
                self.buf = w
                    .finish()
                    .map_err(|e| superdb_runtime::error::Error::new(e.to_string()))?;
            }
        }
        self.pos = 0;
        Ok(())
    }
}

impl Read for LoadBody<'_> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.buf.len() {
            if self.writer.is_none() {
                return Ok(0);
            }
            if let Err(e) = self.fill() {
                self.writer = None;
                let msg = e.message().to_string();
                *self.err.lock().unwrap() = Some(e);
                return Err(io::Error::other(msg));
            }
        }
        let n = b.len().min(self.buf.len() - self.pos);
        b[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Database for Connection {
    fn query_with_args(
        &self,
        ctx: &Arc<Context>,
        query: &[Input],
        args: Option<&[String]>,
    ) -> superdb_db::Result<Box<dyn QueryResults>> {
        Ok(Box::new(self.query_args(ctx, query, args)?))
    }

    fn table_id(&self, ctx: &Arc<Context>, name: &str) -> superdb_db::Result<Uuid> {
        // As in Go, an error looking up by ID falls through to the name.
        if let Ok(id) = parse_id(name)
            && self
                .lookup_tables(ctx, &format!("id == {id}"))
                .is_ok_and(|ids| ids.len() == 1)
        {
            return Ok(id);
        }
        let ids = self.lookup_tables(ctx, &format!("name == {}", sql_quote(name)))?;
        match ids.len() {
            0 => Err(superdb_db::Error::new(
                superdb_db::ErrorKind::NotExist,
                format!("{}: table not found", go_quote(name)),
            )),
            1 => Ok(ids[0]),
            _ => Err(superdb_db::Error::other(format!(
                "internal error: multiple tables found with same name: {name}"
            ))),
        }
    }

    fn commit_object(
        &self,
        _ctx: &Arc<Context>,
        table: Uuid,
        branch: &str,
    ) -> superdb_db::Result<Uuid> {
        let path = url_path(&["table", &table.to_string(), "branch", branch]);
        let res: api::CommitResponse = self
            .send_and_decode(Request::new(http::Method::GET, path))
            .map_err(|e| {
                if e.is_status(404) {
                    Error::BranchNotFound
                } else {
                    e
                }
            })?;
        Ok(res.commit)
    }

    fn create_table(
        &self,
        _ctx: &Arc<Context>,
        name: &str,
        sort_keys: &SortKeys,
        object_cap: u64,
        frame_cap: u64,
        typ: Option<&superdb::Type>,
        sql: bool,
    ) -> superdb_db::Result<Uuid> {
        let req = api::TablePostRequest {
            name: name.to_string(),
            sort_keys: sort_keys.clone(),
            object_cap,
            frame_cap,
            typ: typ
                .map(|t| superdb::sup::Formatter::new().format(&Value::Type(t.clone())))
                .unwrap_or_default(),
            sql,
        };
        let req = Request::new(http::Method::POST, "/table").with_value(&req)?;
        let meta = self.send_value(req).map_err(|e| {
            if e.is_status(409) {
                Error::TableExists
            } else {
                e
            }
        })?;
        let table = meta.as_ref().and_then(|m| api::field(m, "table"));
        Ok(match table {
            Some(t) => api::get_uuid(t, "id").map_err(Error::Other)?,
            None => Uuid::default(),
        })
    }

    fn remove_table(&self, _ctx: &Arc<Context>, table: Uuid) -> superdb_db::Result<()> {
        let path = url_path(&["table", &table.to_string()]);
        self.send(Request::new(http::Method::DELETE, path))
            .map_err(|e| {
                if e.is_status(404) {
                    Error::TableNotFound
                } else {
                    e
                }
            })?;
        Ok(())
    }

    fn rename_table(&self, _ctx: &Arc<Context>, table: Uuid, name: &str) -> superdb_db::Result<()> {
        if name.is_empty() {
            return Err(superdb_db::Error::other("no table name provided"));
        }
        let path = url_path(&["table", &table.to_string()]);
        let req = Request::new(http::Method::PUT, path).with_value(&api::TablePutRequest {
            name: name.to_string(),
        })?;
        self.send(req)?;
        Ok(())
    }

    fn create_branch(
        &self,
        _ctx: &Arc<Context>,
        table: Uuid,
        name: &str,
        parent: Uuid,
    ) -> superdb_db::Result<()> {
        let path = url_path(&["table", &table.to_string()]);
        let req = Request::new(http::Method::POST, path).with_value(&api::BranchPostRequest {
            name: name.to_string(),
            commit: parent.to_string(),
        })?;
        self.send_value(req).map_err(|e| {
            if e.is_status(409) {
                Error::BranchExists
            } else {
                e
            }
        })?;
        Ok(())
    }

    /// Deletes the branch with `DELETE /table/{table}/branch/{branch}`,
    /// where Go's client fails with "TBD remote.RemoveBranch"
    /// (port/DIVERGENCES.md).
    fn remove_branch(
        &self,
        _ctx: &Arc<Context>,
        table: Uuid,
        branch: &str,
    ) -> superdb_db::Result<()> {
        let path = url_path(&["table", &table.to_string(), "branch", branch]);
        self.send(Request::new(http::Method::DELETE, path))?;
        Ok(())
    }

    fn merge_branch(
        &self,
        _ctx: &Arc<Context>,
        table: Uuid,
        child: &str,
        parent: &str,
        message: &CommitMessage,
    ) -> superdb_db::Result<Uuid> {
        let path = url_path(&[
            "table",
            &table.to_string(),
            "branch",
            parent,
            "merge",
            child,
        ]);
        Ok(self.commit(Request::new(http::Method::POST, path), message)?)
    }

    fn compact(
        &self,
        _ctx: &Arc<Context>,
        table: Uuid,
        branch: &str,
        objects: &[Uuid],
        message: &CommitMessage,
    ) -> superdb_db::Result<Uuid> {
        let path = url_path(&["table", &table.to_string(), "branch", branch, "compact"]);
        let req = Request::new(http::Method::POST, path).with_value(&api::CompactRequest {
            object_ids: objects.to_vec(),
        })?;
        Ok(self.commit(req, message)?)
    }

    fn load(
        &self,
        ctx: &Arc<Context>,
        table: Uuid,
        branch: &str,
        input: &mut dyn Puller,
        message: &CommitMessage,
    ) -> superdb_db::Result<Uuid> {
        let err = Arc::new(Mutex::new(None));
        let opts = superdb::bsup::WriterOptions {
            frame_values: usize::MAX,
            frame_bytes: usize::MAX,
            column_frames: true,
            ..Default::default()
        };
        let mut body = LoadBody {
            rctx: ctx.clone(),
            puller: input,
            writer: Some(superdb::bsup::Writer::with_options(Vec::new(), opts)),
            buf: Vec::new(),
            pos: 0,
            err: err.clone(),
        };
        let path = url_path(&["table", &table.to_string(), "branch", branch]);
        let req = Request {
            method: http::Method::POST,
            path,
            headers: vec![("Content-Type".into(), api::MEDIA_TYPE_BSUP.into())],
            body: Body::Reader(&mut body),
        };
        let res = self.commit(req, message);
        // An error reading the input ends the request; report it rather
        // than the request's failure.
        if let Some(e) = err.lock().unwrap().take() {
            return Err(e.into());
        }
        Ok(res?)
    }

    fn delete(
        &self,
        _ctx: &Arc<Context>,
        table: Uuid,
        branch: &str,
        objects: &[Uuid],
        message: &CommitMessage,
    ) -> superdb_db::Result<Uuid> {
        Ok(self.delete_objects(table, branch, objects, "", message)?)
    }

    fn delete_where(
        &self,
        _ctx: &Arc<Context>,
        table: Uuid,
        branch: &str,
        src: &str,
        message: &CommitMessage,
    ) -> superdb_db::Result<Uuid> {
        Ok(self.delete_objects(table, branch, &[], src, message)?)
    }

    fn revert(
        &self,
        _ctx: &Arc<Context>,
        table: Uuid,
        branch: &str,
        commit: Uuid,
        message: &CommitMessage,
    ) -> superdb_db::Result<Uuid> {
        let path = url_path(&[
            "table",
            &table.to_string(),
            "branch",
            branch,
            "revert",
            &commit.to_string(),
        ]);
        Ok(self.commit(Request::new(http::Method::POST, path), message)?)
    }

    fn vacate(
        &self,
        _ctx: &Arc<Context>,
        table: &str,
        time: Ts,
        dryrun: bool,
    ) -> superdb_db::Result<Vec<Uuid>> {
        // Go's url.Values.Encode, which sorts by key.
        let ts = superdb::sup::format_value(&Value::Timestamp(time));
        let mut query = String::new();
        if dryrun {
            query.push_str("dryrun=true&");
        }
        query.push_str(&format!("ts={}", query_escape(&ts)));
        let path = url_path(&["table", table, "vacate"]) + "?" + &query;
        let res: api::VacateResponse =
            self.send_and_decode(Request::new(http::Method::POST, path))?;
        Ok(res.commit_ids)
    }

    fn vacuum(
        &self,
        _ctx: &Arc<Context>,
        table: &str,
        revision: &str,
        dryrun: bool,
    ) -> superdb_db::Result<Vec<Uuid>> {
        let mut path = url_path(&["table", table, "revision", revision, "vacuum"]);
        if dryrun {
            path.push_str("?dryrun=true");
        }
        let res: api::VacuumResponse =
            self.send_and_decode(Request::new(http::Method::POST, path))?;
        Ok(res.object_ids)
    }
}

/// An event from the service (Go's `EventsClient.Recv` result).
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Table(api::EventTable),
    Branch(api::EventBranch),
    BranchCommit(api::EventBranchCommit),
    /// An event whose value isn't one of the event types.
    Other(Value),
}

/// A stream of the service's events (Go's `EventsClient`).
pub struct EventsClient {
    r: io::BufReader<Box<dyn Read + Send>>,
}

impl EventsClient {
    /// Waits for the next event and returns its kind (e.g., "table-new")
    /// and value, or `None` when the stream ends.
    ///
    /// Each event is a line `event: kind`, then `data: ` and the value in
    /// SUP, which may take more than one line (a type declaration comes
    /// first), then a blank line.  (Go scans it with `fmt.Fscanf` and
    /// `%s`, which stops at the first space, so Go's client fails on every
    /// event its service sends; see port/DIVERGENCES.md.)
    pub fn recv(&mut self) -> Result<Option<(String, Event)>> {
        let mut kind = None;
        let mut data = String::new();
        let mut in_data = false;
        loop {
            let mut line = String::new();
            if io::BufRead::read_line(&mut self.r, &mut line)
                .map_err(|e| Error::Other(io_error_text(&e)))?
                == 0
            {
                return Ok(None);
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if kind.is_some() && !data.is_empty() {
                    break;
                }
                continue;
            }
            if let Some(k) = line.strip_prefix("event:").filter(|_| !in_data) {
                kind = Some(k.trim().to_string());
            } else if let Some(d) = line.strip_prefix("data:") {
                in_data = true;
                data.push_str(d.strip_prefix(' ').unwrap_or(d));
                data.push('\n');
            } else if in_data {
                data.push_str(line);
                data.push('\n');
            }
        }
        let sctx = superdb::Context::new();
        let v = superdb::sup::Reader::new(&sctx, data.as_bytes())
            .next()
            .transpose()
            .map_err(|e| Error::Other(e.to_string()))?
            .ok_or_else(|| Error::Other(format!("event with no value: {data:?}")))?;
        let name = api::type_name(&v).unwrap_or("");
        let is = |go: &str| api::binds(name, "github.com/superdb/super/api", go);
        let ev = if is("EventTable") {
            Event::Table(api::EventTable::from_value(&v).map_err(Error::Other)?)
        } else if is("EventBranch") {
            Event::Branch(api::EventBranch::from_value(&v).map_err(Error::Other)?)
        } else if is("EventBranchCommit") {
            Event::BranchCommit(api::EventBranchCommit::from_value(&v).map_err(Error::Other)?)
        } else {
            Event::Other(v)
        };
        Ok(Some((kind.unwrap_or_default(), ev)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth0::Tokens;
    use crate::testserver::{Reply, TestServer};

    #[test]
    fn dial_addrs() {
        assert_eq!(
            dial_addr("http://127.0.0.1:1").as_deref(),
            Some("127.0.0.1:1")
        );
        assert_eq!(
            dial_addr("http://127.0.0.1").as_deref(),
            Some("127.0.0.1:80")
        );
        assert_eq!(
            dial_addr("https://10.0.0.1/x").as_deref(),
            Some("10.0.0.1:443")
        );
        assert_eq!(
            dial_addr("http://[::1]:9867").as_deref(),
            Some("[::1]:9867")
        );
        assert_eq!(
            dial_addr("http://u:p@127.0.0.1:2/").as_deref(),
            Some("127.0.0.1:2")
        );
        assert_eq!(dial_addr("http://127.0.0.1:x"), None);
        // Go dials an IPv4-mapped IPv6 address as IPv4.
        assert_eq!(
            dial_addr("http://[::ffff:127.0.0.1]:1").as_deref(),
            Some("127.0.0.1:1")
        );
        assert_eq!(
            dial_addr("http://[::ffff:7f00:1]:1").as_deref(),
            Some("127.0.0.1:1")
        );
    }

    /// Go's errors for a URL it refuses to dial, as `super db -attach`
    /// gives them.
    #[test]
    fn dial_errors() {
        let refused = |url: &str| Connection::new(url).ping().unwrap_err().to_string();
        assert_eq!(
            refused("http://localhost:65536"),
            "Get \"http://localhost:65536/status\": dial tcp: address 65536: invalid port"
        );
        assert_eq!(
            refused("http://127.0.0.1:99999/"),
            "Get \"http://127.0.0.1:99999/status\": dial tcp: address 99999: invalid port"
        );
        for host in [
            "0",
            "127.1",
            "2130706433",
            "0x7f.1",
            "127.0.0.1.",
            "1.2.3.4.",
            "1.2.3.4.5",
            "1..2",
            "1.",
            "-1",
            "a_b.-x",
        ] {
            assert_eq!(
                refused(&format!("http://{host}:1")),
                format!("Get \"http://{host}:1/status\": dial tcp: lookup {host}: no such host")
            );
        }
        for url in [
            "http://127.0.0.1:1",
            "http://localhost",
            "http://[::1]:1",
            "http://0.0.0.0:1",
            "http://:1",
            "http://localhost.:1",
            "http://a_b.c-d:1",
        ] {
            assert_eq!(dial_error(url), None, "{url}");
        }
        assert!(is_domain_name("."));
        assert!(is_domain_name("x.example."));
        assert!(!is_domain_name(&"a".repeat(64)));
        assert!(!is_domain_name("a-"));
        assert!(!is_domain_name("a b"));
        assert!(!is_inet_aton("0x7f.1.example"));
        assert!(!is_inet_aton("1.2.3.4.5"));
        assert!(!is_inet_aton("a"));
    }

    /// Go's `URL.Redacted` in a request's error.
    #[test]
    fn redacts_passwords() {
        assert_eq!(redacted("http://u:pw@h:1/x"), "http://u:***@h:1/x");
        assert_eq!(
            redacted("http://u:p%40x@h:1/x?a=b:c@d"),
            "http://u:***@h:1/x?a=b:c@d"
        );
        assert_eq!(redacted("http://u:a@b@h"), "http://u:***@h");
        assert_eq!(redacted("http://u@h:1/x"), "http://u@h:1/x");
        assert_eq!(redacted("http://h:1/a@b:c"), "http://h:1/a@b:c");
        // Go writes the user name decoded once its password is redacted,
        // and drops an empty port.
        assert_eq!(redacted("http://u%20x:p@h:1/x"), "http://u x:***@h:1/x");
        assert_eq!(redacted("http://u%3Ax:p%20q@h:1"), "http://u:x:***@h:1");
        assert_eq!(redacted("http://u%20x@h:1"), "http://u%20x@h:1");
        assert_eq!(
            redacted("http://localhost:/query"),
            "http://localhost/query"
        );
        assert_eq!(redacted("http://[::1]:/query"), "http://[::1]/query");
        assert_eq!(redacted("http://u:p@localhost:"), "http://u:***@localhost");
        let err = Connection::new("http://u:secret@localhost:65536")
            .ping()
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Get \"http://u:***@localhost:65536/status\": dial tcp: address 65536: invalid port"
        );
    }

    /// Go's `url.Error` for a refused connection names the address dialed
    /// (service/ztests/drop.yaml).
    #[test]
    fn refused_connection_error() {
        // A port nothing listens on: bind one, then close it.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let conn = Connection::new(&format!("http://127.0.0.1:{port}"));
        let err = conn.ping().unwrap_err().to_string();
        assert_eq!(
            err,
            format!(
                "Get \"http://127.0.0.1:{port}/status\": dial tcp 127.0.0.1:{port}: connect: connection refused"
            )
        );
    }

    #[test]
    fn url_paths() {
        assert_eq!(
            url_path(&["table", "a b", "branch", "x/y"]),
            "/table/a%20b/branch/x%2Fy"
        );
        assert_eq!(
            url_path(&["table", "a?b#c", "vacate"]),
            "/table/a%3Fb%23c/vacate"
        );
        assert_eq!(url_path(&["table", "é$&+,:;=@~"]), "/table/%C3%A9$&+,:;=@~");
        // Go cleans the joined path.
        assert_eq!(url_path(&["table", "..", "x"]), "/x");
        assert_eq!(
            query_escape("2026-01-01T00:00:00Z a"),
            "2026-01-01T00%3A00%3A00Z+a"
        );
    }

    #[test]
    fn parse_ids() {
        let id = "01a27fe0-8e58-7a6a-bb3a-c5942b48a228";
        assert_eq!(parse_id(id).unwrap().to_string(), id);
        assert_eq!(
            parse_id("0x01a27fe08e587a6abb3ac5942b48a228")
                .unwrap()
                .to_string(),
            id
        );
        assert_eq!(parse_id("t1").unwrap_err(), "invalid ID: t1");
        assert!(parse_id("0x01a27fe08e587a6abb3ac5942b48a22g").is_err());
        // from_str_radix takes a sign; Go's hex decoder doesn't.
        assert!(parse_id("0x+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1").is_err());
    }

    #[test]
    fn quoting() {
        assert_eq!(sql_quote(r"a'b\c"), r"'a\'b\\c'");
        assert_eq!(go_quote("a\"b\n\x01é"), r#""a\"b\n\x01é""#);
    }

    /// Go's `TestClientRedirectReplay`: a load that gets 401 "invalid
    /// token" refreshes the token with auth0 and sends its body again.
    #[test]
    fn redirect_replay() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let r = requests.clone();
        let url = Arc::new(Mutex::new(String::new()));
        let u = url.clone();
        let srv = TestServer::start(move |req| match req.path.as_str() {
            "/auth/method" => {
                let sctx = superdb::Context::new();
                let mut m = Marshaler::new(&sctx);
                m.decorate(TypeStyle::Simple);
                let v = m
                    .marshal(&api::AuthMethodResponse {
                        kind: api::AUTH_METHOD_AUTH0.into(),
                        auth0: Some(api::AuthMethodAuth0Details {
                            domain: u.lock().unwrap().clone(),
                            ..Default::default()
                        }),
                    })
                    .unwrap();
                let mut w = superdb::bsup::Writer::new(Vec::new());
                w.write_value(&v).unwrap();
                Reply::new(200, w.finish().unwrap())
            }
            "/oauth/token" => Reply::json(200, r#"{"access_token":"12345"}"#),
            p if p.starts_with("/table/") => {
                assert_eq!(req.method, "POST");
                let mut r = r.lock().unwrap();
                r.push((
                    req.header("authorization").unwrap_or("").to_string(),
                    req.body.clone(),
                ));
                if r.len() == 1 {
                    return Reply::new(401, "invalid token");
                }
                Reply::new(200, Vec::new())
            }
            p => panic!("unexpected path {p}"),
        });
        *url.lock().unwrap() = srv.url();
        let conn = Connection::new(&srv.url());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("credentials.json"));
        store
            .set_tokens(
                &srv.url(),
                Tokens {
                    access: "012345".into(),
                    refresh: "98765".into(),
                    ..Tokens::default()
                },
            )
            .unwrap();
        conn.set_auth_store(store.clone()).unwrap();

        let ctx = Context::new(superdb::Context::new());
        let expected = Value::String("hello world".into());
        let vec = superdb_vector::from_values(&ctx.sctx, std::slice::from_ref(&expected)).unwrap();
        let mut input = superdb_runtime::vio::VecPuller::new(vec![vec]);
        conn.load(
            &ctx,
            Uuid::default(),
            "main",
            &mut input,
            &CommitMessage::default(),
        )
        .unwrap();

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].0, "Bearer 012345");
        assert_eq!(requests[1].0, "Bearer 12345");
        // Both bodies are the same BSUP of the one value.
        assert_eq!(requests[0].1, requests[1].1);
        let mut r = superdb::bsup::Reader::new(&requests[1].1[..]);
        assert_eq!(r.next_value().unwrap(), Some(expected));
        assert_eq!(r.next_value().unwrap(), None);
        // The refreshed token is stored, and the refresh token kept.
        let t = store.tokens(&srv.url()).unwrap().unwrap();
        assert_eq!((t.access.as_str(), t.refresh.as_str()), ("12345", "98765"));
    }

    #[test]
    fn error_responses() {
        let srv = TestServer::start(|req| match req.path.as_str() {
            "/version" => Reply::json(
                404,
                r#"{"type":"Error","kind":"item does not exist","error":"nope"}"#,
            ),
            "/status" => Reply::new(500, "plain text"),
            _ => Reply::json(400, "{"),
        });
        let conn = Connection::new(&srv.url());
        let err = conn.version().unwrap_err();
        assert_eq!(err.to_string(), "status code 404: nope");
        assert!(err.is_status(404));
        let db: superdb_db::Error = err.into();
        assert!(db.is_not_exist());
        assert_eq!(
            conn.ping().unwrap_err().to_string(),
            "status code 500: plain text"
        );
        // Malformed JSON is the JSON error, as in Go.
        let err = conn.auth_method().unwrap_err();
        assert!(err.status().is_none(), "{err}");
        // A 401 other than "invalid token" isn't retried.
        let srv = TestServer::start(|_| Reply::new(401, "no credentials"));
        let conn = Connection::new(&srv.url());
        assert_eq!(
            conn.version().unwrap_err().to_string(),
            "status code 401: no credentials"
        );
        // Nothing listening.
        let addr = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let conn = Connection::new(&format!("http://{addr}/"));
        let err = conn.ping().unwrap_err().to_string();
        assert!(
            err.starts_with(&format!("Get \"http://{addr}/status\": ")),
            "{err}"
        );
    }

    #[test]
    fn invalid_token_without_store() {
        let srv = TestServer::start(|req| match req.path.as_str() {
            "/auth/method" => {
                let sctx = superdb::Context::new();
                let v = Marshaler::new(&sctx)
                    .marshal(&api::AuthMethodResponse {
                        kind: "auth0".into(),
                        auth0: Some(api::AuthMethodAuth0Details::default()),
                    })
                    .unwrap();
                let mut w = superdb::bsup::Writer::new(Vec::new());
                w.write_value(&v).unwrap();
                Reply::new(200, w.finish().unwrap())
            }
            _ => Reply::new(401, "invalid token"),
        });
        let conn = Connection::new(&srv.url());
        conn.set_auth_token("x");
        assert_eq!(
            conn.version().unwrap_err().to_string(),
            format!("auth credentials not set for database: {}", srv.url())
        );
    }

    /// A 401 "invalid token" from /auth/method itself fails rather than
    /// refreshing again (Go recurses until the stack overflows).
    #[test]
    fn invalid_token_everywhere() {
        let srv = TestServer::start(|_| Reply::new(401, "invalid token"));
        let conn = Connection::new(&srv.url());
        conn.set_auth_token("x");
        assert_eq!(
            conn.version().unwrap_err().to_string(),
            "status code 401: invalid token"
        );
    }

    /// As in Go, a failed lookup by ID falls through to the lookup by name.
    #[test]
    fn table_id_by_id_error() {
        let srv = TestServer::start(|req| {
            if req.body.windows(5).any(|w| w == b"id ==") {
                Reply::new(500, "boom")
            } else {
                Reply::new(200, Vec::new())
            }
        });
        let conn = Connection::new(&srv.url());
        let ctx = Context::new(superdb::Context::new());
        let err = conn
            .table_id(&ctx, "01a27fe0-8e58-7a6a-bb3a-c5942b48a228")
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "\"01a27fe0-8e58-7a6a-bb3a-c5942b48a228\": table not found"
        );
    }

    #[test]
    fn events() {
        // As Go's service writes them.
        let text = "event: table-new\ndata: type EventTable={table_id:uuid}\n\
                    {table_id:01a27fe0-8e58-7a6a-bb3a-c5942b48a228}::EventTable\n\n\n\
                    event: branch-update\ndata: type EventBranch={table_id:uuid,branch:string}\n\
                    {table_id:01a27fe0-8e58-7a6a-bb3a-c5942b48a228,branch:\"a b\"}::EventBranch\n\n\n";
        let mut ev = EventsClient {
            r: io::BufReader::new(Box::new(io::Cursor::new(text.as_bytes().to_vec()))),
        };
        let id = parse_id("01a27fe0-8e58-7a6a-bb3a-c5942b48a228").unwrap();
        assert_eq!(
            ev.recv().unwrap(),
            Some((
                "table-new".into(),
                Event::Table(api::EventTable { table_id: id })
            ))
        );
        assert_eq!(
            ev.recv().unwrap(),
            Some((
                "branch-update".into(),
                Event::Branch(api::EventBranch {
                    table_id: id,
                    branch: "a b".into()
                })
            ))
        );
        assert_eq!(ev.recv().unwrap(), None);
    }
}

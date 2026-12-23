//! Routing and middleware (Go's `Core.ServeHTTP` with its two gorilla/mux
//! routers, and `service/middleware.go`).
//!
//! Go first tries its auxiliary router (`/`, `/status`, `/version`, and
//! `/metrics` and `/debug/pprof`, which the port drops), whose only
//! middleware is CORS, then its API router.  The API router matches the
//! escaped path (`UseEncodedPath`), redirects a path that isn't clean,
//! answers 405 with no body when a route's path matches but none of its
//! methods do, and 404 when no path matches.  Only a matched route gets
//! the middleware: request IDs, the access log, panic recovery and CORS,
//! in that order, then content negotiation and authentication.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use futures_util::StreamExt;
use superdb_client::api;

use crate::cors::Cors;
use crate::logger::{Field, Logger};
use crate::request::{Request, Writer};
use crate::srverr::{Error, go_json};
use crate::{Core, handlers, query};

/// A handler of the API router.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum H {
    AuthIdentity,
    AuthMethod,
    Compile,
    Events,
    Mcp,
    Query,
    QueryDescribe,
    QueryStatus,
    TablePost,
    TableDelete,
    BranchPost,
    TablePut,
    BranchGet,
    BranchDelete,
    BranchLoad,
    Compact,
    Delete,
    Merge,
    Revert,
    Vacuum,
    TableStats,
    Vacate,
}

struct Route {
    /// The path's segments after the leading "/"; `{name}` is a variable
    /// matching one or more characters other than "/".
    path: &'static [&'static str],
    methods: &'static [&'static str],
    handler: H,
    /// Whether the route requires authentication when it's on (all but
    /// `/auth/method`).
    auth: bool,
}

/// Go's `addAPIServerRoutes`, in its order.
const ROUTES: &[Route] = &[
    route(&["auth", "identity"], &["GET"], H::AuthIdentity),
    Route {
        path: &["auth", "method"],
        methods: &["GET"],
        handler: H::AuthMethod,
        auth: false,
    },
    route(&["compile"], &["POST"], H::Compile),
    route(&["events"], &["GET"], H::Events),
    // Only with MCP on.  GET and DELETE are routed to the MCP server,
    // which rejects them as the MCP Streamable HTTP transport requires.
    route(&["mcp"], &["OPTIONS", "GET", "POST", "DELETE"], H::Mcp),
    route(&["query"], &["OPTIONS", "POST"], H::Query),
    route(
        &["query", "describe"],
        &["OPTIONS", "POST"],
        H::QueryDescribe,
    ),
    route(
        &["query", "status", "{requestID}"],
        &["GET"],
        H::QueryStatus,
    ),
    route(&["table"], &["POST"], H::TablePost),
    route(&["table", "{table}"], &["DELETE"], H::TableDelete),
    route(&["table", "{table}"], &["POST"], H::BranchPost),
    route(&["table", "{table}"], &["PUT"], H::TablePut),
    route(
        &["table", "{table}", "branch", "{branch}"],
        &["GET"],
        H::BranchGet,
    ),
    route(
        &["table", "{table}", "branch", "{branch}"],
        &["DELETE"],
        H::BranchDelete,
    ),
    route(
        &["table", "{table}", "branch", "{branch}"],
        &["POST"],
        H::BranchLoad,
    ),
    route(
        &["table", "{table}", "branch", "{branch}", "compact"],
        &["POST"],
        H::Compact,
    ),
    route(
        &["table", "{table}", "branch", "{branch}", "delete"],
        &["POST"],
        H::Delete,
    ),
    route(
        &["table", "{table}", "branch", "{branch}", "merge", "{child}"],
        &["POST"],
        H::Merge,
    ),
    route(
        &[
            "table", "{table}", "branch", "{branch}", "revert", "{commit}",
        ],
        &["POST"],
        H::Revert,
    ),
    route(
        &["table", "{table}", "revision", "{revision}", "vacuum"],
        &["POST"],
        H::Vacuum,
    ),
    route(&["table", "{table}", "stats"], &["GET"], H::TableStats),
    route(&["table", "{table}", "vacate"], &["POST"], H::Vacate),
];

const fn route(
    path: &'static [&'static str],
    methods: &'static [&'static str],
    handler: H,
) -> Route {
    Route {
        path,
        methods,
        handler,
        auth: true,
    }
}

/// The route's variables if `segs` matches its path.
fn match_path(route: &Route, segs: &[&str]) -> Option<Vec<(&'static str, String)>> {
    if route.path.len() != segs.len() {
        return None;
    }
    let mut vars = Vec::new();
    for (p, s) in route.path.iter().zip(segs) {
        if let Some(name) = p.strip_prefix('{').and_then(|p| p.strip_suffix('}')) {
            if s.is_empty() {
                return None;
            }
            vars.push((name, s.to_string()));
        } else if p != s {
            return None;
        }
    }
    Some(vars)
}

/// The service as an axum router: every request goes to [`dispatch`].
pub fn router(core: Arc<Core>) -> axum::Router {
    axum::Router::new().fallback(dispatch).with_state(core)
}

/// Go's `Core.ServeHTTP`.
pub async fn dispatch(State(c): State<Arc<Core>>, req: axum::extract::Request) -> Response {
    let remote = req.extensions().get::<ConnectInfo<SocketAddr>>().cloned();
    let (parts, body) = req.into_parts();
    let raw_path = parts.uri.path().to_string();
    let decoded = path_unescape(&raw_path);
    if let Some(res) = aux(&c, &parts.method, &parts.headers, decoded.as_deref()) {
        return res;
    }
    // Go's router cleans the escaped path and redirects to the clean one.
    let clean = clean_path(&raw_path);
    if clean != raw_path {
        let mut loc = clean;
        if let Some(q) = parts.uri.query() {
            loc.push('?');
            loc.push_str(q);
        }
        let mut res = Response::new(Body::empty());
        *res.status_mut() = StatusCode::MOVED_PERMANENTLY;
        if let Ok(v) = HeaderValue::from_str(&loc) {
            res.headers_mut().insert("location", v);
        }
        return res;
    }
    let segs: Vec<&str> = raw_path[1..].split('/').collect();
    let mut path_matched = false;
    let mut found = None;
    for r in ROUTES {
        if r.handler == H::Mcp && c.mcp.is_none() {
            continue;
        }
        if let Some(vars) = match_path(r, &segs) {
            path_matched = true;
            if r.methods.contains(&parts.method.as_str()) {
                found = Some((r, vars));
                break;
            }
        }
    }
    let Some((route, vars)) = found else {
        if path_matched {
            let mut res = Response::new(Body::empty());
            *res.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
            return res;
        }
        return not_found();
    };

    // requestIDMiddleware
    let id = match parts.headers.get(api::REQUEST_ID_HEADER) {
        Some(v) if !v.is_empty() => String::from_utf8_lossy(v.as_bytes()).into_owned(),
        _ => uuid::Uuid::now_v7().to_string(),
    };
    let mut headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(&id) {
        headers.append(api::REQUEST_ID_HEADER, v);
    }

    // accessLogMiddleware
    let access = c
        .root_logger
        .named("http.access")
        .with("request_id", id.clone());
    let detailed = access
        .with("host", header(&parts.headers, "host").to_string())
        .with("method", parts.method.to_string())
        .with("proto", format!("{:?}", parts.version))
        .with(
            "remote_addr",
            remote.map(|r| r.0.to_string()).unwrap_or_default(),
        )
        .with(
            "request_content_length",
            header(&parts.headers, "content-length")
                .parse::<i64>()
                .unwrap_or(-1),
        )
        .with("url", parts.uri.to_string());
    detailed.debug("Request started", &[]);
    let start = Instant::now();

    // corsMiddleware
    if Cors::is_preflight(&parts.method, &parts.headers) {
        let mut res = Response::new(Body::empty());
        *res.status_mut() = c.cors.preflight(&parts.headers, res.headers_mut());
        res.headers_mut().extend(headers);
        return completed(detailed, start, res);
    }
    c.cors.actual(&parts.method, &parts.headers, &mut headers);

    let logger = c.logger.with("request_id", id.clone());
    let method = parts.method.clone();
    let mut w = Writer::new(&c, headers, logger.clone());
    let mut r = Request {
        headers: parts.headers,
        query: parts.uri.query().unwrap_or("").to_string(),
        vars,
        body,
        id,
        logger,
        identity: Default::default(),
    };
    // newRequest: content negotiation by the Accept header, except for
    // the MCP endpoint (Go's mcphandle), which does its own (e.g., a GET
    // with "Accept: text/event-stream" must reach it to get a 405), so
    // its auth errors are JSON.
    match negotiate(&r, &c.default_format) {
        _ if route.handler == H::Mcp => w.format = "json".into(),
        Some(f) => w.format = f,
        None => {
            let res = w.error(Error::invalid(
                "could not find supported MIME type in Accept header",
            ));
            return completed(detailed, start, res);
        }
    }
    // The auth middleware.
    if route.auth
        && let Some(a) = &c.auth
    {
        let authz = r.headers.get("authorization").and_then(|v| v.to_str().ok());
        match a.validate_request(authz) {
            Ok(ident) => r.identity = ident,
            Err(e) => {
                a_unauthorized(&c, &r, &e);
                let res = w.error(e);
                return completed(detailed, start, res);
            }
        }
    }
    let res = match route.handler {
        H::Mcp => {
            let server = c.mcp.clone().expect("routed only with MCP on");
            crate::mcp::http::serve_http(c.clone(), server, method, w, r).await
        }
        h => run(h, c.clone(), w, r).await,
    };
    completed(detailed, start, res)
}

fn a_unauthorized(c: &Core, r: &Request, e: &Error) {
    c.root_logger.named("auth").info(
        "Unauthorized request",
        &[
            ("request_id", r.id.clone().into()),
            ("error", e.to_string().into()),
        ],
    );
}

async fn run(h: H, c: Arc<Core>, w: Writer, r: Request) -> Response {
    match h {
        H::AuthIdentity => handlers::auth_identity(c, w, r).await,
        H::AuthMethod => handlers::auth_method(c, w, r).await,
        H::Compile => handlers::compile(c, w, r).await,
        H::Events => crate::events::handle_events(c, w, r).await,
        H::Mcp => unreachable!("dispatched by dispatch"),
        H::Query => query::handle_query(c, w, r).await,
        H::QueryDescribe => handlers::query_describe(c, w, r).await,
        H::QueryStatus => query::handle_query_status(c, w, r).await,
        H::TablePost => handlers::table_post(c, w, r).await,
        H::TableDelete => handlers::table_delete(c, w, r).await,
        H::BranchPost => handlers::branch_post(c, w, r).await,
        H::TablePut => handlers::table_put(c, w, r).await,
        H::BranchGet => handlers::branch_get(c, w, r).await,
        H::BranchDelete => handlers::branch_delete(c, w, r).await,
        H::BranchLoad => handlers::branch_load(c, w, r).await,
        H::Compact => handlers::compact(c, w, r).await,
        H::Delete => handlers::delete(c, w, r).await,
        H::Merge => handlers::branch_merge(c, w, r).await,
        H::Revert => handlers::revert(c, w, r).await,
        H::Vacuum => handlers::vacuum(c, w, r).await,
        H::TableStats => handlers::table_stats(c, w, r).await,
        H::Vacate => handlers::vacate(c, w, r).await,
    }
}

/// Go's `newRequest`: the format of the first entry of the `Accept`
/// header that names one, or `None`.
fn negotiate(r: &Request, dflt: &str) -> Option<String> {
    r.header("accept")
        .split(',')
        .find_map(|mime| api::media_type_to_format(mime, dflt).ok())
}

/// Logs the end of a request (Go's access log's "Request completed"):
/// now if the body's length is known, else when it has been sent.
fn completed(log: Logger, start: Instant, res: Response) -> Response {
    let status = res.status().as_u16() as i64;
    let finish = move |len: i64| {
        log.info(
            "Request completed",
            &[
                ("elapsed", start.elapsed().into()),
                ("response_content_length", len.into()),
                ("status_code", status.into()),
            ],
        );
    };
    let (parts, body) = res.into_parts();
    if let Some(n) = axum::body::HttpBody::size_hint(&body).exact() {
        finish(n as i64);
        return Response::from_parts(parts, body);
    }
    struct OnDrop<F: FnMut(i64)> {
        f: F,
        n: i64,
    }
    impl<F: FnMut(i64)> Drop for OnDrop<F> {
        fn drop(&mut self) {
            (self.f)(self.n);
        }
    }
    let mut guard = OnDrop { f: finish, n: 0 };
    let stream = body.into_data_stream().map(move |chunk| {
        // Captures the whole guard, which logs when the body is dropped.
        let g = &mut guard;
        if let Ok(b) = &chunk {
            g.n += b.len() as i64;
        }
        chunk
    });
    Response::from_parts(parts, Body::from_stream(stream))
}

/// Go's auxiliary router: `/`, `/status` and `/version`, with CORS.
fn aux(c: &Core, method: &Method, req: &HeaderMap, path: Option<&str>) -> Option<Response> {
    let path = path?;
    if !matches!(path, "/" | "/status" | "/version") {
        return None;
    }
    let mut headers = HeaderMap::new();
    if Cors::is_preflight(method, req) {
        let mut res = Response::new(Body::empty());
        *res.status_mut() = c.cors.preflight(req, &mut headers);
        res.headers_mut().extend(headers);
        return Some(res);
    }
    c.cors.actual(method, req, &mut headers);
    let (typ, body) = match path {
        "/" => (sniff(&c.root_content), c.root_content.clone()),
        "/status" => ("text/plain; charset=utf-8", b"ok".to_vec()),
        _ => (
            "application/json",
            go_json(&serde_json::json!({ "version": c.version })),
        ),
    };
    let mut res = Response::new(if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(body)
    });
    headers.insert("content-type", HeaderValue::from_static(typ));
    if path == "/" {
        headers.insert("accept-ranges", HeaderValue::from_static("bytes"));
    }
    res.headers_mut().extend(headers);
    if path == "/status" {
        // Go's handler writes without setting a Content-Type, so net/http
        // sniffs one and writes it after the handler's headers.
        res.extensions_mut().insert(SniffedContentType);
    }
    Some(res)
}

/// Marks a response whose Content-Type Go's net/http sniffs, which it
/// writes after the other headers (see `server::sort_headers`).
#[derive(Clone, Copy)]
pub(crate) struct SniffedContentType;

/// Go's `http.NotFoundHandler`.
fn not_found() -> Response {
    let mut res = Response::new(Body::from("404 page not found\n"));
    *res.status_mut() = StatusCode::NOT_FOUND;
    let h = res.headers_mut();
    h.insert(
        "content-type",
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    res
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> &'a str {
    h.get(name).and_then(|v| v.to_str().ok()).unwrap_or("")
}

/// Go's `url.PathUnescape` of the request's path (Go's `URL.Path`), or
/// `None` if it has a bad escape.
fn path_unescape(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = |c: u8| (c as char).to_digit(16);
            let h = b.get(i + 1).and_then(|&c| hex(c))?;
            let l = b.get(i + 2).and_then(|&c| hex(c))?;
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// gorilla/mux's `cleanPath`: Go's `path.Clean`, keeping a trailing
/// slash.
fn clean_path(p: &str) -> String {
    if p.is_empty() {
        return "/".into();
    }
    let p = if p.starts_with('/') {
        p.to_string()
    } else {
        format!("/{p}")
    };
    let mut np = go_path_clean(&p);
    if p.ends_with('/') && np != "/" {
        np.push('/');
    }
    np
}

/// Go's `path.Clean` of a rooted path.
fn go_path_clean(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    format!("/{}", out.join("/"))
}

/// Go's `http.DetectContentType`, for the types a root content file is
/// likely to be: HTML, XML, PDF, PNG, GIF, JPEG, plain text, or else
/// binary.
fn sniff(b: &[u8]) -> &'static str {
    let b = &b[..b.len().min(512)];
    let start = b
        .iter()
        .position(|c| !matches!(c, b'\t' | b'\n' | b'\x0c' | b'\r' | b' '))
        .unwrap_or(b.len());
    let ws = &b[start..];
    const HTML: &[&str] = &[
        "<!DOCTYPE HTML",
        "<HTML",
        "<HEAD",
        "<SCRIPT",
        "<IFRAME",
        "<H1",
        "<DIV",
        "<FONT",
        "<TABLE",
        "<A",
        "<STYLE",
        "<TITLE",
        "<B",
        "<BODY",
        "<BR",
        "<P",
        "<!--",
    ];
    for sig in HTML {
        let n = sig.len();
        if ws.len() > n
            && ws[..n].eq_ignore_ascii_case(sig.as_bytes())
            && matches!(ws[n], b' ' | b'>')
        {
            return "text/html; charset=utf-8";
        }
    }
    if ws.starts_with(b"<?xml") {
        return "text/xml; charset=utf-8";
    }
    if b.starts_with(b"%PDF-") {
        return "application/pdf";
    }
    if b.starts_with(b"\x89PNG\x0D\x0A\x1A\x0A") {
        return "image/png";
    }
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        return "image/gif";
    }
    if b.starts_with(b"\xFF\xD8\xFF") {
        return "image/jpeg";
    }
    if b.iter().any(|&c| {
        c <= 0x08 || c == 0x0b || (0x0e..=0x1a).contains(&c) || (0x1c..=0x1f).contains(&c)
    }) {
        return "application/octet-stream";
    }
    "text/plain; charset=utf-8"
}

/// Logs a panic in a handler (Go's `panicCatchMiddleware`), with its
/// value and the stack where it happened (see [`catch_panic`]).
pub(crate) fn log_panic(logger: &Logger, id: &str, p: &Panic) {
    logger.dpanic(
        "Panic",
        &[
            // Go's srverr.RecoverError.
            (
                "error",
                Field::from(format!("panic: {}\n{}\n", p.value, p.stack)),
            ),
            ("request_id", Field::from(id)),
            ("stack", Field::from(p.stack.clone())),
        ],
    );
}

/// A panic caught by [`catch_panic`].
pub(crate) struct Panic {
    /// The panic's value, if it's a string.
    pub value: String,
    /// The stack where it happened.
    pub stack: String,
}

thread_local! {
    /// The stack of the last panic on this thread inside [`catch_panic`].
    static PANIC_STACK: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    /// This thread is inside [`catch_panic`].
    static CATCHING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f`, catching a panic, as Go's `recover` does, with its value and
/// stack.  A panic hook, installed once in front of the existing one,
/// records the stack of a panic inside this.
pub(crate) fn catch_panic<T>(f: impl FnOnce() -> T) -> Result<T, Panic> {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if CATCHING.get() {
                let stack = std::backtrace::Backtrace::force_capture().to_string();
                PANIC_STACK.set(Some(stack));
            }
            prev(info)
        }));
    });
    let was = CATCHING.replace(true);
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    CATCHING.set(was);
    res.map_err(|payload| Panic {
        value: payload
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(non-string panic value)".into()),
        stack: PANIC_STACK.take().unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caught_panics_have_values_and_stacks() {
        assert_eq!(catch_panic(|| 1).ok(), Some(1));
        let p = catch_panic(|| panic!("boom {}", 1)).err().unwrap();
        assert_eq!(p.value, "boom 1");
        assert!(
            p.stack.contains("caught_panics_have_values_and_stacks"),
            "{}",
            p.stack
        );
        let p = catch_panic(|| panic!("static")).err().unwrap();
        assert_eq!(p.value, "static");
    }

    #[test]
    fn paths() {
        assert_eq!(clean_path("/table/"), "/table/");
        assert_eq!(clean_path("//table"), "/table");
        assert_eq!(clean_path("/a/../b"), "/b");
        assert_eq!(clean_path("/"), "/");
        let segs: Vec<&str> = "table/x%2Fy/branch/main".split('/').collect();
        let r = ROUTES.iter().find(|r| r.handler == H::BranchGet).unwrap();
        assert_eq!(
            match_path(r, &segs).unwrap(),
            vec![("table", "x%2Fy".into()), ("branch", "main".into())]
        );
    }

    #[test]
    fn sniffing() {
        assert_eq!(
            sniff(crate::INDEX_PAGE.as_bytes()),
            "text/html; charset=utf-8"
        );
        assert_eq!(sniff(b"Hello, world!\n"), "text/plain; charset=utf-8");
        assert_eq!(sniff(b"\x00\x01"), "application/octet-stream");
    }
}

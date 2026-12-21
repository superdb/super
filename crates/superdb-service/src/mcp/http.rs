//! The MCP Streamable HTTP transport (Go's `http.go` and the service's
//! `handleMCP`).

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::response::Response;
use futures_util::StreamExt;

use super::json::{self, J};
use super::{CODE_INVALID_REQUEST, PROTOCOL_VERSIONS, Server, error_response};
use crate::Core;
use crate::request::{Request, Writer};

/// The maximum size of a POST body (e.g., a load's inline data) (Go's
/// `MaxHTTPBody`).
pub const MAX_HTTP_BODY: usize = 256 << 20;

/// Go's net/http `bufferBeforeChunkingSize`: a longer response is sent
/// chunked.
const BUFFER_BEFORE_CHUNKING: usize = 2048;

/// Go's `http.Error`.
fn http_error(w: &Writer, status: StatusCode, msg: &str) -> Response {
    let mut res = w.response(status, Body::from(format!("{msg}\n")));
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

/// Go's `Server.ServeHTTP`, behind the service's `handleMCP`: the MCP
/// Streamable HTTP transport for a single MCP endpoint.  Each POST
/// carries one JSON-RPC message.  A request's response is returned as
/// application/json, and a notification (e.g., a client's
/// notifications/initialized) is accepted with status 202 and no body.
/// The server is stateless: it doesn't assign session IDs or offer a
/// stream of server-initiated messages, so GET and DELETE aren't allowed.
/// A request is canceled if its connection closes.
pub(crate) async fn serve_http(
    c: Arc<Core>,
    server: Arc<Server>,
    method: Method,
    w: Writer,
    r: Request,
) -> Response {
    if r.headers.contains_key("origin")
        && !r.header("origin").is_empty()
        && !server
            .opts
            .allow_origin
            .as_ref()
            .is_some_and(|f| f(&r.headers))
    {
        return http_error(&w, StatusCode::FORBIDDEN, "origin not allowed");
    }
    if method != Method::POST {
        let mut res = http_error(
            &w,
            StatusCode::METHOD_NOT_ALLOWED,
            "method not allowed: this MCP endpoint accepts only POST",
        );
        res.headers_mut()
            .insert("allow", HeaderValue::from_static("POST"));
        return res;
    }
    let v = r.header("mcp-protocol-version");
    if !v.is_empty() && !PROTOCOL_VERSIONS.contains(&v.as_ref()) {
        return http_error(
            &w,
            StatusCode::BAD_REQUEST,
            &format!("unsupported MCP-Protocol-Version: {v}"),
        );
    }
    // With authentication, a load is committed with the authenticated
    // user as its author.  (Without it, the request has a placeholder
    // identity.)
    let author = if c.auth.is_some() {
        r.identity.user_id.clone()
    } else {
        String::new()
    };
    let id = r.id.clone();
    let mut body = Vec::new();
    let mut stream = r.body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(b) => {
                if body.len() + b.len() > MAX_HTTP_BODY {
                    return http_error(&w, StatusCode::PAYLOAD_TOO_LARGE, "request body too large");
                }
                body.extend_from_slice(&b);
            }
            Err(e) => return http_error(&w, StatusCode::BAD_REQUEST, &e.to_string()),
        }
    }
    let msg = json::trim_space(&body).to_vec();
    let resp = if msg.first() == Some(&b'[') {
        // MCP 2025-06-18 removed JSON-RPC batching.
        Some(error_response(
            b"null",
            CODE_INVALID_REQUEST,
            "batches are not supported",
        ))
    } else {
        // The request's context is canceled if the client goes away,
        // which drops this future and so `w`.
        let ctx = w.rctx().clone();
        match c
            .run_blocking(move || server.handle(&ctx, &author, &msg))
            .await
        {
            Ok(resp) => resp,
            Err(p) => {
                crate::router::log_panic(&c.logger, &id, &p);
                return w.empty(StatusCode::OK);
            }
        }
    };
    let Some(resp) = resp else {
        return w.empty(StatusCode::ACCEPTED);
    };
    respond(&w, &resp)
}

/// Writes `resp` as Go's `json.Encoder` does, which net/http sends
/// chunked if it's longer than its buffer.
fn respond(w: &Writer, resp: &J) -> Response {
    let mut b = resp.encode();
    b.push(b'\n');
    let body = if b.len() > BUFFER_BEFORE_CHUNKING {
        let first = Bytes::from(b);
        Body::from_stream(futures_util::stream::once(async move {
            Ok::<_, std::io::Error>(first)
        }))
    } else {
        Body::from(b)
    };
    let mut res = w.response(StatusCode::OK, body);
    res.headers_mut()
        .insert("content-type", HeaderValue::from_static("application/json"));
    res
}

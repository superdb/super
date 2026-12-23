//! A request and its response as the handlers see them (Go's `Request`
//! and `ResponseWriter` in `service/request.go`): path and query
//! parameters, content negotiation, decoding the body, and writing a
//! value or an error in the negotiated format.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use superdb::marshal::{Marshal, Marshaler, TypeStyle};
use superdb::{Context, Value};
use superdb_client::api::{self, FromValue, MediaTypeError};
use superdb_db::database::CommitMessage;
use superdb_sio::anyio;

use crate::auth::Identity;
use crate::logger::Logger;
use crate::srverr::{Error, go_json};
use crate::{Core, RequestContext};

/// A request routed to a handler.
pub(crate) struct Request {
    pub headers: HeaderMap,
    /// The raw query string.
    pub query: String,
    /// The path's variables as matched, still escaped.
    pub vars: Vec<(&'static str, String)>,
    pub body: Body,
    /// The request ID (Go's `X-Request-ID`).
    pub id: String,
    pub logger: Logger,
    pub identity: Identity,
}

/// Why a handler stopped: the response to send.
pub(crate) type Reply = Response;

impl Request {
    /// The value of header `name`, or "".  Like Go, it takes the value's
    /// bytes as they are, so a UTF-8 value (e.g., a commit message's JSON)
    /// reads as sent; bytes that aren't UTF-8 read as U+FFFD.
    pub fn header(&self, name: &str) -> std::borrow::Cow<'_, str> {
        match self.headers.get(name) {
            Some(v) => String::from_utf8_lossy(v.as_bytes()),
            None => "".into(),
        }
    }

    /// Go's `URL.Query().Get(param)`: the first value of `param`.
    pub fn query_param(&self, param: &str) -> String {
        self.raw_query_param(param)
            .and_then(query_unescape)
            .unwrap_or_default()
    }

    /// The first value of `param`, or `None` if the query doesn't have it.
    /// A value with a bad escape is an error.
    pub fn optional_query_param(&self, w: &Writer, param: &str) -> Result<Option<String>, Reply> {
        let Some(s) = self.raw_query_param(param) else {
            return Ok(None);
        };
        match query_unescape(s) {
            Some(v) => Ok(Some(v)),
            None => Err(w.error(Error::invalid(format!(
                "invalid query param {param:?}: invalid URL escape in {s:?}"
            )))),
        }
    }

    /// The first value of `param`, still escaped.
    fn raw_query_param(&self, param: &str) -> Option<&str> {
        self.query
            .split(['&', ';'])
            .filter(|kv| !kv.is_empty())
            .map(|kv| kv.split_once('=').unwrap_or((kv, "")))
            .find(|(k, _)| query_unescape(k).as_deref() == Some(param))
            .map(|(_, v)| v)
    }

    /// Go's `StringFromPath`: the path variable `arg`, unescaped as a
    /// query component (so `+` is a space).  Go's handler stops without
    /// writing a response when that fails, which sends an empty 200.
    pub fn string_from_path(&self, w: &Writer, arg: &str) -> Result<String, Reply> {
        let Some((_, s)) = self.vars.iter().find(|(k, _)| *k == arg) else {
            return Err(w.error(Error::invalid(format!("no arg {arg:?} in path"))));
        };
        query_unescape(s).ok_or_else(|| w.empty(StatusCode::OK))
    }

    /// Go's `TagFromPath`: the path variable `arg` as an ID.
    pub fn id_from_path(&self, w: &Writer, arg: &str) -> Result<superdb_dag::Uuid, Reply> {
        let Some((_, s)) = self.vars.iter().find(|(k, _)| *k == arg) else {
            return Err(w.error(Error::invalid(format!("no arg {arg:?} in path"))));
        };
        superdb_db::dbid::parse_id(s)
            .map_err(|e| w.error(Error::invalid(format!("invalid path param {arg:?}: {e}"))))
    }

    /// Go's `BoolFromQuery`: `strconv.ParseBool` of the parameter, false
    /// if it's missing.
    pub fn bool_from_query(&self, w: &Writer, param: &str) -> Result<bool, Reply> {
        let s = self.query_param(param);
        match s.as_str() {
            "" => Ok(false),
            "1" | "t" | "T" | "TRUE" | "true" | "True" => Ok(true),
            "0" | "f" | "F" | "FALSE" | "false" | "False" => Ok(false),
            _ => Err(w.error(Error::invalid(format!(
                "invalid query param {s:?}: strconv.ParseBool: parsing {s:?}: invalid syntax"
            )))),
        }
    }

    /// Go's `format`: the format of the body by its `Content-Type`, or
    /// `dflt` (also for curl's default form encoding).
    pub fn format(&self, w: &Writer, dflt: &str) -> Result<String, Reply> {
        match api::media_type_to_format(&self.header("content-type"), dflt) {
            Ok(f) => Ok(f),
            Err(MediaTypeError::Unsupported(t)) if t == "application/x-www-form-urlencoded" => {
                Ok(dflt.to_string())
            }
            Err(e) => Err(w.error(Error::invalid(e.to_string()))),
        }
    }

    /// Go's `decodeCommitMessage`: the author, body and metadata of a
    /// commit, from the JSON of the `SuperDB-Commit` header.
    pub fn commit_message(&self, w: &Writer) -> Result<CommitMessage, Reply> {
        let s = self.header(api::COMMIT_HEADER);
        let mut m = CommitMessage::default();
        if s.is_empty() {
            return Ok(m);
        }
        let bad = |e: String| {
            w.error(Error::invalid(format!(
                "load endpoint encountered invalid JSON in SuperDB-Commit header: {e}"
            )))
        };
        let v: serde_json::Value = serde_json::from_str(&s).map_err(|e| bad(e.to_string()))?;
        let serde_json::Value::Object(obj) = v else {
            if v.is_null() {
                return Ok(m);
            }
            return Err(bad(format!(
                "json: cannot unmarshal {} into Go value of type api.CommitMessage",
                json_kind(&v)
            )));
        };
        // Go's encoding/json matches field names without regard to case.
        for (k, v) in obj {
            let dst = match k.to_lowercase().as_str() {
                "author" => &mut m.author,
                "body" => &mut m.body,
                "meta" => &mut m.meta,
                _ => continue,
            };
            match v {
                serde_json::Value::String(s) => *dst = s,
                serde_json::Value::Null => {}
                other => {
                    return Err(bad(format!(
                        "json: cannot unmarshal {} into Go struct field CommitMessage.{k} of type string",
                        json_kind(&other)
                    )));
                }
            }
        }
        Ok(m)
    }

    /// Go's `Unmarshal`: the body's first value, in the format of its
    /// `Content-Type` (default SUP), decoded into a `T`, or `T`'s default
    /// if the body has no value.  Like Go, it reads the body only as far
    /// as the first value, as it arrives, not all of it.
    pub async fn unmarshal<T: FromValue + Default + Send + 'static>(
        &mut self,
        w: &Writer,
    ) -> Result<T, Reply> {
        let format = self.format(w, crate::DEFAULT_FORMAT)?;
        let (body, task) =
            crate::body::BodyReader::new(std::mem::take(&mut self.body), w.shutdown());
        // Reading blocks, so it runs off the runtime's worker threads.
        let res = tokio::task::spawn_blocking(move || -> Result<T, Error> {
            let sctx = Context::new();
            let opts = anyio::ReaderOpts {
                format,
                ..Default::default()
            };
            let mut r = anyio::new_reader(&sctx, anyio::Input::from_reader(body), &opts)
                .map_err(|e| Error::invalid(e.to_string()))?;
            match r.read().map_err(|e| Error::invalid(e.to_string()))? {
                None => Ok(T::default()),
                Some(v) => T::from_value(&v).map_err(Error::invalid),
            }
        })
        .await;
        // The reader is dropped: the body is back with the server once the
        // forwarding task ends.
        task.done().await;
        match res {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(w.error(e)),
            Err(e) => Err(w.error(Error::other(e.to_string()))),
        }
    }
}

fn json_kind(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "bool",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// Go's `url.QueryUnescape`: `%XX` escapes and `+` as a space, or `None`
/// for a bad escape.
pub(crate) fn query_unescape(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let hex = |c: u8| (c as char).to_digit(16);
                let (Some(h), Some(l)) = (
                    b.get(i + 1).and_then(|&c| hex(c)),
                    b.get(i + 2).and_then(|&c| hex(c)),
                ) else {
                    return None;
                };
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    // Go's strings hold any bytes; a lossy conversion is closest.
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// The response side of a request (Go's `ResponseWriter`): the format
/// negotiated and the headers that every response gets (the request ID
/// and CORS headers).
#[derive(Clone)]
pub(crate) struct Writer {
    pub format: String,
    pub headers: HeaderMap,
    pub logger: Logger,
    /// The request's context, shared by the handler and the threads it
    /// starts, and canceled when the last of them drops it.
    pub ctx: Arc<RequestContext>,
}

impl Writer {
    pub fn new(core: &Arc<Core>, headers: HeaderMap, logger: Logger) -> Writer {
        Writer {
            format: String::new(),
            headers,
            logger,
            ctx: Arc::new(core.request_context()),
        }
    }

    /// A receiver of the service's shutdown flag (see
    /// [`crate::body::BodyReader`]).
    pub fn shutdown(&self) -> tokio::sync::watch::Receiver<bool> {
        match self.ctx.core.upgrade() {
            Some(c) => c.shutdown.subscribe(),
            None => tokio::sync::watch::channel(true).1,
        }
    }

    /// The request's runtime context.
    pub fn rctx(&self) -> &Arc<superdb_runtime::context::Context> {
        self.ctx.ctx()
    }

    /// A response with the common headers and `body`.
    pub fn response(&self, status: StatusCode, body: Body) -> Response {
        let mut res = Response::new(body);
        *res.status_mut() = status;
        res.headers_mut().extend(self.headers.clone());
        res
    }

    /// A response with no body (Go's `WriteHeader` alone).
    pub fn empty(&self, status: StatusCode) -> Response {
        self.response(status, Body::empty())
    }

    /// Go's `Respond`: `v`, marshaled with package type names, in the
    /// response format.
    pub fn respond<T: Marshal + ?Sized>(&self, status: StatusCode, v: &T) -> Response {
        let sctx = Context::new();
        let mut m = Marshaler::new(&sctx);
        m.decorate(TypeStyle::Package);
        match m.marshal(v) {
            Ok(val) => self.respond_value(status, &sctx, &val),
            Err(e) => self.error(Error::other(e.to_string())),
        }
    }

    /// Go's `RespondValue`: `val` in the response format.
    pub fn respond_value(&self, status: StatusCode, sctx: &Context, val: &Value) -> Response {
        let typ = match api::format_to_media_type(&self.format) {
            Ok(t) => t,
            Err(e) => return self.error(Error::other(e)),
        };
        let mut buf = Vec::new();
        let res = (|| -> Result<(), superdb_sio::Error> {
            let mut w = anyio::new_writer(sctx, &mut buf, &writer_opts(&self.format))?;
            w.write(val)?;
            w.close()
        })();
        if let Err(e) = res {
            return self.error(e.into());
        }
        let mut res = self.response(status, Body::from(buf));
        res.headers_mut()
            .insert("content-type", HeaderValue::from_static(typ));
        res
    }

    /// Go's `Error`: the JSON of the error, with its status.
    pub fn error(&self, err: Error) -> Response {
        // Go writes nothing for its request context's own cancellation
        // (the client went away, or the server is shutting down), so the
        // response is an empty 200.
        if err.kind == crate::srverr::Kind::Other
            && err.message() == "context canceled"
            && self.rctx().err().is_err()
        {
            self.logger.info("Request context canceled", &[]);
            return self.empty(StatusCode::OK);
        }
        let (status, body) = err.response();
        if status >= 500 {
            self.logger.warn(
                "Error",
                &[
                    ("status", (status as i64).into()),
                    ("error", err.to_string().into()),
                ],
            );
        }
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut res = self.response(status, Body::from(go_json(&body)));
        res.headers_mut()
            .insert("content-type", HeaderValue::from_static("application/json"));
        res
    }
}

/// The options of the service's writers: Go's zero `anyio.WriterOpts` but
/// for the format, so SUP is one value per line.
pub(crate) fn writer_opts(format: &str) -> anyio::WriterOpts {
    let mut opts = anyio::WriterOpts {
        format: format.to_string(),
        ..Default::default()
    };
    opts.sup.pretty = 0;
    opts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescape() {
        assert_eq!(query_unescape("a%2Fb+c").unwrap(), "a/b c");
        assert!(query_unescape("a%2").is_none());
        assert!(query_unescape("%zz").is_none());
    }

    /// A canceled request's "context canceled" is an empty 200, as in Go;
    /// any other error, or that one while the request still runs, is an
    /// error response.
    #[test]
    fn canceled_request_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let c = Core::new(crate::Config {
            root: dir.path().join("lake").display().to_string(),
            ..Default::default()
        })
        .unwrap();
        let w = Writer::new(&c, HeaderMap::new(), Logger::default());
        let canceled = || Error::other("context canceled");
        assert_eq!(
            w.error(canceled()).status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        w.rctx().cancel();
        let res = w.error(canceled());
        assert_eq!(res.status(), StatusCode::OK);
        assert!(res.headers().get("content-type").is_none());
        assert_eq!(
            w.error(Error::other("boom")).status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}

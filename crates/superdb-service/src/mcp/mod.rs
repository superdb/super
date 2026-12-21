//! A Model Context Protocol (MCP) server for a local database (Go's
//! `service/mcp`).
//!
//! The server provides tools for listing and describing tables, for
//! running SuperSQL queries, whose results may be formatted as JSON or as
//! SUP, which, unlike JSON, preserves SuperDB's types, and for loading
//! data into tables.  It supports the MCP stdio transport ([`stdio`],
//! behind `super db mcp`) and the Streamable HTTP transport ([`http`],
//! the service's `/mcp` endpoint with `super db serve -mcp`).
//!
//! Go writes the JSON-RPC by hand on `encoding/json`, and so does this
//! port, on [`json`], which reads and writes JSON byte for byte as Go's
//! `encoding/json` does, error messages included.
//!
//! See <https://modelcontextprotocol.io/specification>.

pub mod http;
mod include;
pub mod json;
mod readonly;
pub mod stdio;
mod tools;

use std::sync::Arc;

use superdb_db::Root;
use superdb_db::api::Local;
use superdb_db::database::CommitMessage;
use superdb_runtime::context::Context;

pub use include::check_include_dir;
use json::{DecodeError, Decoder, FieldType, J};

/// The latest MCP protocol version supported (Go's
/// `LatestProtocolVersion`).
pub const LATEST_PROTOCOL_VERSION: &str = "2025-06-18";

/// The MCP protocol versions supported, latest first.
const PROTOCOL_VERSIONS: &[&str] = &[LATEST_PROTOCOL_VERSION, "2025-03-26", "2024-11-05"];

// JSON-RPC error codes.
const CODE_PARSE_ERROR: i64 = -32700;
const CODE_INVALID_REQUEST: i64 = -32600;
const CODE_METHOD_NOT_FOUND: i64 = -32601;
const CODE_INVALID_PARAMS: i64 = -32602;

/// Reports whether an HTTP request with an `Origin` header may reach the
/// server (see [`Options::allow_origin`]).
pub type AllowOrigin = Arc<dyn Fn(&axum::http::HeaderMap) -> bool + Send + Sync>;

/// Configures a [`Server`] (Go's `mcp.Options`).
#[derive(Clone, Default)]
pub struct Options {
    /// Rejects queries that modify the database and disables loading.
    pub read_only: bool,
    /// The default commit message (e.g., its author) of a load.  For HTTP,
    /// the author may be overridden per request (the authenticated user).
    pub commit: CommitMessage,
    /// Whether [`http`] accepts a request with an `Origin` header (i.e.,
    /// from a web page), which MCP requires a server to check to prevent
    /// DNS rebinding attacks.  If `None`, such requests are rejected.
    /// Requests without an `Origin` header (e.g., from an agent) are
    /// always accepted.
    pub allow_origin: Option<AllowOrigin>,
    /// Allows the path argument of the load tool to name a file on the
    /// server's file system.  Set it only when the client is trusted with
    /// the server's files, e.g., for the stdio transport, where the client
    /// runs the server as itself.  Otherwise, as for queries, a path must
    /// be an HTTP, HTTPS, or S3 URL.
    pub local_files: bool,
    /// A directory of SuperSQL source files (e.g., shared function and
    /// constant declarations) that the include argument of the query tool
    /// may name.  A query may include only files in this directory.  If
    /// empty, the include argument isn't available.
    pub include_dir: String,
}

/// An MCP server for a database (Go's `mcp.Server`).  It is safe for
/// concurrent use by the HTTP transport.
pub struct Server {
    root: Arc<Root>,
    db: Local,
    version: String,
    opts: Options,
}

/// Go's `request` struct, as `json.Unmarshal` decodes it.
const REQUEST: Decoder = Decoder {
    struct_name: "request",
    go_type: "mcp.request",
    fields: &[
        ("jsonrpc", FieldType::String),
        ("id", FieldType::Raw),
        ("method", FieldType::String),
        ("params", FieldType::Raw),
    ],
};

/// A request decoded as Go's `request` struct.
pub(crate) struct Request<'a> {
    pub jsonrpc: String,
    /// The raw ID, if any (Go's `json.RawMessage`).
    pub id: Option<&'a [u8]>,
    pub method: String,
    pub params: Option<&'a [u8]>,
}

impl Request<'_> {
    /// Go's `isNotification`: a request without an ID needs no response.
    pub fn is_notification(&self) -> bool {
        matches!(self.id, None | Some(b"null"))
    }
}

/// Decodes `msg` as Go's `json.Unmarshal(msg, &req)`, or returns Go's
/// error message.
pub(crate) fn decode_request(msg: &[u8]) -> Result<Request<'_>, String> {
    let d = REQUEST
        .decode(msg, &|_, _| Ok(()))
        .map_err(|e| REQUEST.message(&e))?;
    Ok(Request {
        jsonrpc: d.string(0),
        id: d.raw(1),
        method: d.string(2),
        params: d.raw(3),
    })
}

/// A JSON-RPC response (Go's `response`), encoded.
fn result_response(id: &[u8], result: J) -> J {
    J::obj([
        ("jsonrpc", J::str("2.0")),
        ("id", J::Raw(id.to_vec())),
        ("result", result),
    ])
}

fn error_response(id: &[u8], code: i64, msg: &str) -> J {
    J::obj([
        ("jsonrpc", J::str("2.0")),
        ("id", J::Raw(id.to_vec())),
        (
            "error",
            J::obj([("code", J::Int(code)), ("message", J::str(msg))]),
        ),
    ])
}

impl Server {
    /// Go's `NewServer`: a server for the database at `root`, where
    /// `version` is the SuperDB version reported to clients.
    pub fn new(root: Arc<Root>, version: &str, opts: Options) -> Server {
        let db = Local::from_root(root.clone(), &superdb_db::exec::new_compiler_for_db);
        Server {
            root,
            db,
            version: version.to_string(),
            opts,
        }
    }

    /// The server's options.
    pub fn options(&self) -> &Options {
        &self.opts
    }

    /// Go's `handle`: handles `msg`, a JSON-RPC message, and returns the
    /// response, or `None` if `msg` needs none (i.e., it's a
    /// notification).  A tool call runs in `ctx`, whose type context holds
    /// its values; canceling `ctx` cancels it.  `author`, if not empty, is
    /// the author of a load's commit.
    pub fn handle(&self, ctx: &Arc<Context>, author: &str, msg: &[u8]) -> Option<J> {
        let req = match decode_request(msg) {
            Ok(req) => req,
            Err(e) => {
                return Some(error_response(
                    b"null",
                    CODE_PARSE_ERROR,
                    &format!("parse error: {e}"),
                ));
            }
        };
        if req.is_notification() {
            // Notifications (e.g., notifications/initialized) need no
            // response.
            return None;
        }
        let id = req.id.unwrap_or(b"null");
        if req.jsonrpc != "2.0" || req.method.is_empty() {
            return Some(error_response(id, CODE_INVALID_REQUEST, "invalid request"));
        }
        Some(match req.method.as_str() {
            "initialize" => self.initialize(id, req.params),
            "ping" => result_response(id, J::Obj(vec![])),
            "tools/list" => result_response(id, J::map([("tools", J::Arr(self.tools()))])),
            "tools/call" => self.tools_call(ctx, author, id, req.params),
            m => error_response(id, CODE_METHOD_NOT_FOUND, &format!("method not found: {m}")),
        })
    }

    fn initialize(&self, id: &[u8], params: Option<&[u8]>) -> J {
        const PARAMS: Decoder = Decoder {
            struct_name: "",
            go_type: r#"struct { ProtocolVersion string "json:\"protocolVersion\"" }"#,
            fields: &[("protocolVersion", FieldType::String)],
        };
        let p = match PARAMS.decode(params.unwrap_or(b""), &|_, _| Ok(())) {
            Ok(p) => p,
            Err(e) => {
                return error_response(
                    id,
                    CODE_INVALID_PARAMS,
                    &format!("invalid params: {}", PARAMS.message(&e)),
                );
            }
        };
        // Use the client's version if supported and otherwise our latest
        // version, which the client may reject.
        let client = p.string(0);
        let version = if PROTOCOL_VERSIONS.contains(&client.as_str()) {
            client
        } else {
            LATEST_PROTOCOL_VERSION.to_string()
        };
        result_response(
            id,
            J::obj([
                ("protocolVersion", J::Str(version)),
                (
                    "capabilities",
                    J::map([("tools", J::map([("listChanged", J::Bool(false))]))]),
                ),
                (
                    "serverInfo",
                    J::map([
                        ("name", J::str("superdb")),
                        ("title", J::str("SuperDB")),
                        ("version", J::str(&self.version)),
                    ]),
                ),
                ("instructions", J::Str(self.instructions())),
            ]),
        )
    }

    fn tools_call(&self, ctx: &Arc<Context>, author: &str, id: &[u8], params: Option<&[u8]>) -> J {
        const PARAMS: Decoder = Decoder {
            struct_name: "",
            go_type: r#"struct { Name string "json:\"name\""; Arguments jsontext.Value "json:\"arguments\"" }"#,
            fields: &[("name", FieldType::String), ("arguments", FieldType::Raw)],
        };
        let p = match PARAMS.decode(params.unwrap_or(b""), &|_, _| Ok(())) {
            Ok(p) => p,
            Err(e) => {
                return error_response(
                    id,
                    CODE_INVALID_PARAMS,
                    &format!("invalid params: {}", PARAMS.message(&e)),
                );
            }
        };
        let name = p.string(0);
        if !tools::is_tool(&name) {
            return error_response(id, CODE_INVALID_PARAMS, &format!("unknown tool: {name}"));
        }
        match self.call_tool(ctx, author, &name, p.raw(1)) {
            Ok(result) => result_response(id, result.to_json()),
            Err(ToolError::InvalidArgs(msg)) => error_response(
                id,
                CODE_INVALID_PARAMS,
                &format!("invalid arguments: {msg}"),
            ),
            // A tool's failure (e.g., a query error) is a result that the
            // model can see and act on.
            Err(ToolError::Failed(msg)) => result_response(id, ToolResult::error(msg).to_json()),
        }
    }
}

/// A tool's result (Go's `toolResult`).
pub(crate) struct ToolResult {
    content: Vec<String>,
    /// The result as a JSON object (see the structured argument of the
    /// query tool), raw.
    structured: Option<Vec<u8>>,
    is_error: bool,
}

impl ToolResult {
    fn text(texts: &[&str]) -> ToolResult {
        ToolResult {
            content: texts.iter().map(|s| s.to_string()).collect(),
            structured: None,
            is_error: false,
        }
    }

    fn error(msg: String) -> ToolResult {
        ToolResult {
            content: vec![msg],
            structured: None,
            is_error: true,
        }
    }

    fn to_json(&self) -> J {
        let content = J::Arr(
            self.content
                .iter()
                .map(|t| J::obj([("type", J::str("text")), ("text", J::str(t))]))
                .collect(),
        );
        let mut m = vec![("content".to_string(), content)];
        if let Some(s) = &self.structured {
            m.push(("structuredContent".into(), J::Raw(s.clone())));
        }
        if self.is_error {
            m.push(("isError".into(), J::Bool(true)));
        }
        J::Obj(m)
    }
}

/// Why a tool failed.
pub(crate) enum ToolError {
    /// The arguments are invalid (Go's `errInvalidArgs`): a JSON-RPC
    /// error.
    InvalidArgs(String),
    /// The tool failed: an error result.
    Failed(String),
}

impl<E: std::fmt::Display> From<E> for ToolError {
    fn from(e: E) -> ToolError {
        ToolError::Failed(e.to_string())
    }
}

/// Go's `invalidArgs`.
fn invalid_args(msg: impl Into<String>) -> ToolError {
    ToolError::InvalidArgs(msg.into())
}

/// Go's `unmarshalArgs`: decodes a tool's arguments, turning a type error
/// into Go's message (e.g., "limit must be an integer").
fn unmarshal_args<'a>(
    raw: Option<&'a [u8]>,
    fields: &'static [(&'static str, FieldType)],
    custom: json::CustomDecoder<'_, 'a>,
) -> Result<json::Decoded<'a>, ToolError> {
    let raw = match raw {
        None | Some(b"null") => b"{}".as_slice(),
        Some(r) => r,
    };
    let d = Decoder {
        struct_name: "",
        go_type: "",
        fields,
    };
    d.decode(raw, custom).map_err(|e| match &e {
        DecodeError::Type { field, .. } if field.is_empty() => {
            invalid_args("arguments must be an object")
        }
        DecodeError::Type { field, go_type, .. } => invalid_args(format!(
            "{field} must be {}",
            match *go_type {
                "bool" => "a boolean",
                "int" => "an integer",
                "string" => "a string",
                _ => "an object",
            }
        )),
        _ => invalid_args(d.message(&e)),
    })
}

/// Go's `plural`.
fn plural(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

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
//! The JSON-RPC is written by hand on `serde_json`.
//!
//! See <https://modelcontextprotocol.io/specification>.

pub mod http;
mod include;
mod readonly;
pub mod stdio;
mod tools;

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use serde_json::{Map, Value, json};
use superdb_db::Root;
use superdb_db::api::Local;
use superdb_db::database::CommitMessage;
use superdb_runtime::context::Context;

pub use include::check_include_dir;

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

/// A JSON-RPC request.
#[derive(Deserialize)]
#[serde(expecting = "a JSON-RPC request object")]
pub(crate) struct Request<'a> {
    pub jsonrpc: Option<String>,
    /// The ID as the client wrote it, so the response echoes it exactly.
    /// It's `None` if it's missing or null.
    #[serde(borrow)]
    pub id: Option<&'a RawValue>,
    pub method: Option<String>,
    #[serde(borrow)]
    pub params: Option<&'a RawValue>,
}

impl Request<'_> {
    pub fn method(&self) -> &str {
        self.method.as_deref().unwrap_or_default()
    }
}

/// Decodes a request's params, which must be present.
pub(crate) fn decode_params<'a, T: Deserialize<'a>>(
    params: Option<&'a RawValue>,
) -> serde_json::Result<T> {
    serde_json::from_str(params.map_or("", RawValue::get))
}

/// A JSON-RPC response.
#[derive(Serialize)]
pub struct Response {
    jsonrpc: &'static str,
    id: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ResponseError>,
}

#[derive(Serialize)]
struct ResponseError {
    code: i64,
    message: String,
}

impl Response {
    /// The response as a line of JSON.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut b = serde_json::to_vec(self).expect("a response is valid JSON");
        b.push(b'\n');
        b
    }
}

fn result_response(id: &RawValue, result: &impl Serialize) -> Response {
    Response {
        jsonrpc: "2.0",
        id: Some(id.to_owned()),
        result: Some(to_raw_value(result).expect("a result is valid JSON")),
        error: None,
    }
}

fn error_response(id: Option<&RawValue>, code: i64, message: impl Into<String>) -> Response {
    Response {
        jsonrpc: "2.0",
        id: id.map(ToOwned::to_owned),
        result: None,
        error: Some(ResponseError {
            code,
            message: message.into(),
        }),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", expecting = "an object")]
struct InitializeParams {
    protocol_version: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InitializeResult<'a> {
    protocol_version: &'a str,
    capabilities: Value,
    server_info: Value,
    instructions: String,
}

#[derive(Deserialize)]
#[serde(expecting = "an object")]
struct ToolsCallParams {
    name: Option<String>,
    arguments: Option<Value>,
}

#[derive(Serialize)]
struct ToolsListResult {
    tools: Vec<tools::Tool>,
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
    pub fn handle(&self, ctx: &Arc<Context>, author: &str, msg: &[u8]) -> Option<Response> {
        if msg.first() == Some(&b'[') {
            // MCP 2025-06-18 removed JSON-RPC batching.
            return Some(error_response(
                None,
                CODE_INVALID_REQUEST,
                "batches are not supported",
            ));
        }
        let req: Request = match serde_json::from_slice(msg) {
            Ok(req) => req,
            Err(e) => {
                return Some(error_response(
                    None,
                    CODE_PARSE_ERROR,
                    format!("parse error: {e}"),
                ));
            }
        };
        // Notifications (e.g., notifications/initialized) have no ID and
        // need no response.
        let id = req.id?;
        if req.jsonrpc.as_deref() != Some("2.0") || req.method().is_empty() {
            return Some(error_response(
                Some(id),
                CODE_INVALID_REQUEST,
                "invalid request",
            ));
        }
        Some(match req.method() {
            "initialize" => self.initialize(id, req.params),
            "ping" => result_response(id, &json!({})),
            "tools/list" => result_response(
                id,
                &ToolsListResult {
                    tools: self.tools(),
                },
            ),
            "tools/call" => self.tools_call(ctx, author, id, req.params),
            m => error_response(
                Some(id),
                CODE_METHOD_NOT_FOUND,
                format!("method not found: {m}"),
            ),
        })
    }

    fn initialize(&self, id: &RawValue, params: Option<&RawValue>) -> Response {
        let p: InitializeParams = match decode_params(params) {
            Ok(p) => p,
            Err(e) => {
                return error_response(
                    Some(id),
                    CODE_INVALID_PARAMS,
                    format!("invalid params: {e}"),
                );
            }
        };
        // Use the client's version if supported and otherwise our latest
        // version, which the client may reject.
        let protocol_version = p
            .protocol_version
            .as_deref()
            .filter(|v| PROTOCOL_VERSIONS.contains(v))
            .unwrap_or(LATEST_PROTOCOL_VERSION);
        result_response(
            id,
            &InitializeResult {
                protocol_version,
                capabilities: json!({"tools": {"listChanged": false}}),
                server_info: json!({
                    "name": "superdb",
                    "title": "SuperDB",
                    "version": self.version,
                }),
                instructions: self.instructions(),
            },
        )
    }

    fn tools_call(
        &self,
        ctx: &Arc<Context>,
        author: &str,
        id: &RawValue,
        params: Option<&RawValue>,
    ) -> Response {
        let p: ToolsCallParams = match decode_params(params) {
            Ok(p) => p,
            Err(e) => {
                return error_response(
                    Some(id),
                    CODE_INVALID_PARAMS,
                    format!("invalid params: {e}"),
                );
            }
        };
        let name = p.name.unwrap_or_default();
        if !tools::is_tool(&name) {
            return error_response(
                Some(id),
                CODE_INVALID_PARAMS,
                format!("unknown tool: {name}"),
            );
        }
        match self.call_tool(ctx, author, &name, p.arguments) {
            Ok(result) => result_response(id, &result),
            Err(ToolError::InvalidArgs(msg)) => error_response(
                Some(id),
                CODE_INVALID_PARAMS,
                format!("invalid arguments: {msg}"),
            ),
            // A tool's failure (e.g., a query error) is a result that the
            // model can see and act on.
            Err(ToolError::Failed(msg)) => result_response(id, &ToolResult::error(msg)),
        }
    }
}

/// A tool's result (Go's `toolResult`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolResult {
    content: Vec<Content>,
    /// The result as a JSON object (see the structured argument of the
    /// query tool).
    #[serde(skip_serializing_if = "Option::is_none")]
    structured_content: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    is_error: bool,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Content {
    Text { text: String },
}

impl ToolResult {
    fn text(texts: &[&str]) -> ToolResult {
        ToolResult {
            content: texts
                .iter()
                .map(|s| Content::Text {
                    text: s.to_string(),
                })
                .collect(),
            structured_content: None,
            is_error: false,
        }
    }

    fn error(msg: String) -> ToolResult {
        ToolResult {
            content: vec![Content::Text { text: msg }],
            structured_content: None,
            is_error: true,
        }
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

/// A tool's arguments.  Each method removes and returns an argument,
/// treating null as absent, and fails, naming the argument, if its type is
/// wrong (e.g., "limit must be an integer").
struct Args(Map<String, Value>);

impl Args {
    fn new(raw: Option<Value>) -> Result<Args, ToolError> {
        match raw {
            None => Ok(Args(Map::new())),
            Some(Value::Object(m)) => Ok(Args(m)),
            Some(_) => Err(invalid_args("arguments must be an object")),
        }
    }

    fn value(&mut self, name: &str) -> Option<Value> {
        self.0.remove(name).filter(|v| !v.is_null())
    }

    /// A string argument, empty if absent.
    fn string(&mut self, name: &str) -> Result<String, ToolError> {
        match self.value(name) {
            None => Ok(String::new()),
            Some(Value::String(s)) => Ok(s),
            Some(_) => Err(invalid_args(format!("{name} must be a string"))),
        }
    }

    /// A boolean argument, false if absent.
    fn bool(&mut self, name: &str) -> Result<bool, ToolError> {
        match self.value(name) {
            None => Ok(false),
            Some(Value::Bool(b)) => Ok(b),
            Some(_) => Err(invalid_args(format!("{name} must be a boolean"))),
        }
    }

    fn int(&mut self, name: &str) -> Result<Option<i64>, ToolError> {
        self.value(name)
            .map(|v| {
                v.as_i64()
                    .ok_or_else(|| invalid_args(format!("{name} must be an integer")))
            })
            .transpose()
    }
}

/// Go's `plural`.
fn plural(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

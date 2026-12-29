//! The server's instructions and tools (Go's `tools.go`).

use std::sync::Arc;

use serde::Serialize;
use serde_json::value::{RawValue, to_raw_value};
use serde_json::{Value, json};
use superdb::Type;
use superdb_compiler::srcfiles::Input;
use superdb_db::database::Database;
use superdb_db::error::ErrorKind;
use superdb_runtime::context::Context;
use superdb_runtime::vio::Puller;
use superdb_sio::anyio::{self, WriterOpts};
use superdb_vector::{Any, unlabel};

use super::{Args, Server, ToolError, ToolResult, invalid_args, plural};

/// The server's guidance to the model, which a client typically includes
/// in the model's context.
fn base_instructions() -> String {
    format!(
        r#"This server queries a SuperDB database with SuperSQL, a superset of SQL
that also supports pipe syntax, e.g., "from logs | where status >= 500 | count() by path".
Use list_tables to find tables and describe_table to see a table's type.

Query results are JSON by default.  JSON can't represent all of SuperDB's types
(e.g., int64 vs. float64, timestamp, duration, ip, net, bytes, named types, unions, and
maps with non-string keys) so they are lost or approximated in JSON.  Request
format "sup" to get SUP, SuperDB's human-readable data format, which is a superset
of JSON that preserves every value's type exactly (e.g., 1, 1.5, 2025-01-01T00:00:00Z,
10.0.0.1, 1h30m, 80::uint16).  Prefer SUP when types matter.

{SUPER_NOTES}

See https://superdb.org/super-sql/intro.html for SuperSQL and
https://superdb.org/formats/sup.html for SUP."#
    )
}

/// Where the docs describe super types.
const SUPER_DOCS: &str = "https://superdb.org/super-sql/operators/superfuse.html";

/// How to read the super types in a superfused type.  It's part of the
/// server's instructions and also accompanies any describe_table result
/// whose type has a super type, so a client that drops the instructions
/// still sees it.
const SUPER_NOTES: &str = r#"Reading types from describe_table: a superfused type summarizes heterogeneous
data in one type.  super(T1|T2|...) at a position means the values there vary
across these types in the data.  missing in a super type means the value is absent:
a record field that some values lack, or, inside an array, no element (an empty
array).  For example, tags:super(string|missing|[super(string|missing)]) means
tags is sometimes a string, sometimes absent, and sometimes an array of strings
that may be empty.  When data is defused, an empty array with no other type
becomes [none].  Use form "fused" to get a plain union type instead.
See https://superdb.org/super-sql/operators/superfuse.html."#;

const READ_ONLY_INSTRUCTIONS: &str = r#"

This server is read-only: a query that modifies the database (e.g., INSERT INTO,
CREATE TABLE, DROP TABLE, or the load operator) is rejected."#;

const LOAD_INSTRUCTIONS: &str = r#"

To add data to a table, use the load tool rather than an INSERT INTO query.  It
loads a file or inline data in a text format (e.g., JSON, SUP, CSV, or TSV)
directly, which is much faster for more than a few values.  To create
or drop a table, use the create_table or drop_table tool."#;

const INCLUDE_INSTRUCTIONS: &str = r#"

The query tool's include argument names SuperSQL source files on the server
(e.g., shared declarations of constants, functions, and operators) whose text
precedes the query, so the query may use what they declare."#;

const DEFAULT_LIMIT: i64 = 1000;

/// The output formats of the query tool.  Format "table" is CSV aligned
/// in columns for reading (see [`render_table`]).
const QUERY_FORMATS: &[&str] = &["json", "sup", "csv", "tsv", "line", "table"];

/// The input formats of the load tool.  Only text formats are offered
/// since tool arguments are JSON text.
const LOAD_FORMATS: &[&str] = &["auto", "json", "sup", "csv", "tsv", "line", "zeek"];

/// Go's `quotedList`: e.g., "a", "b", or "c".
fn quoted_list(list: &[&str]) -> String {
    let q: Vec<String> = list
        .iter()
        .map(|s| superdb_sio::go_quote(s.as_bytes()))
        .collect();
    if q.len() < 3 {
        return q.join(" or ");
    }
    format!("{}, or {}", q[..q.len() - 1].join(", "), q[q.len() - 1])
}

/// Whether `name` names a tool (Go's `toolFunc`).
pub(super) fn is_tool(name: &str) -> bool {
    matches!(
        name,
        "query"
            | "list_tables"
            | "describe_table"
            | "load"
            | "health"
            | "create_table"
            | "drop_table"
    )
}

/// A tool definition (Go's `tool`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Tool {
    name: &'static str,
    title: &'static str,
    description: String,
    input_schema: Value,
    annotations: Value,
}

fn tool(
    name: &'static str,
    title: &'static str,
    description: impl Into<String>,
    input_schema: Value,
    annotations: Value,
) -> Tool {
    Tool {
        name,
        title,
        description: description.into(),
        input_schema,
        annotations,
    }
}

fn ro_annotations() -> Value {
    json!({"readOnlyHint": true, "openWorldHint": false})
}

fn empty_schema() -> Value {
    json!({"type": "object", "properties": {}})
}

impl Server {
    /// Go's `instructions`.
    pub(super) fn instructions(&self) -> String {
        let mut text = base_instructions();
        if !self.opts.include_dir.is_empty() {
            text.push_str(INCLUDE_INSTRUCTIONS);
            let files = self.include_files();
            if !files.is_empty() {
                text.push_str(&format!("  The include files are {}.", files.join(", ")));
            }
        }
        if self.opts.read_only {
            text.push_str(READ_ONLY_INSTRUCTIONS);
        } else {
            text.push_str(LOAD_INSTRUCTIONS);
        }
        text
    }

    /// Go's `tools`.
    pub(super) fn tools(&self) -> Vec<Tool> {
        let mut query_description =
            r#"Run a SuperSQL query on the database and return its results, one value per line.
Format "json" (the default) returns JSON, which loses type information.  Format "sup"
returns SUP, which preserves SuperDB's types exactly (see the server instructions).
Format "csv" or "tsv" returns a header line and a line per record, and format "table"
returns the same in columns aligned for reading; these require the results to be
records with the same fields (nested records are flattened to dotted names), so for
records with differing fields, append "| fuse" to the query.  Format "line" returns
each string as is (e.g., a log line) and any other value in SUP.
At most limit values are returned (default 1000)."#
                .to_string();
        let query_annotations = if self.opts.read_only {
            query_description.push_str(
                "  The server is read-only, so a query that modifies the database is rejected.",
            );
            ro_annotations()
        } else {
            query_description.push_str(
                "  A query may also modify the database (e.g., INSERT INTO or CREATE TABLE).",
            );
            json!({
                "readOnlyHint": false,
                "destructiveHint": true,
                "openWorldHint": false,
            })
        };
        let mut query_props = json!({
            "query": {
                "type": "string",
                "description": r#"A SuperSQL query, e.g., "from logs | count() by status" or "SELECT count(*) FROM logs"."#,
            },
            "format": {
                "type": "string",
                "enum": QUERY_FORMATS,
                "default": "json",
                "description": format!(
                    "Output format: {}.  SUP preserves types.",
                    quoted_list(QUERY_FORMATS),
                ),
            },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "default": DEFAULT_LIMIT,
                "description": "Maximum number of values to return.",
            },
            "structured": {
                "type": "boolean",
                "default": false,
                "description": r#"With format "json", return the results as MCP structured content, i.e., an object
{"values":[...],"count":N,"truncated":false} whose values are the results, which is
also the result's text.  This is handy for a client that processes the results as
data rather than text, but the results are held in memory and sent twice, so use a
limit that keeps them small."#,
            },
        });
        if !self.opts.include_dir.is_empty() {
            query_props["include"] = self.include_schema();
        }
        let mut tools = vec![
            tool(
                "query",
                "Run a SuperSQL query",
                &query_description,
                json!({
                    "type": "object",
                    "properties": query_props,
                    "required": ["query"],
                }),
                query_annotations,
            ),
            tool(
                "list_tables",
                "List tables",
                "List the database's tables with each table's name, ID, and, if it has one, its declared type in SUP type syntax.",
                empty_schema(),
                ro_annotations(),
            ),
            tool(
                "describe_table",
                "Describe a table",
                format!(
                    r#"Return a table's type in SUP type syntax: its declared type if it has one and
otherwise the type of its data, which is computed from the type of each of its data
objects (without scanning its values).  By default, the type is superfused, i.e., a
super type shows exactly where the data's types vary (e.g., {{a:int64,b:super(string|missing)}}
means b is absent from some values, and [super(string|missing)] means an array of
strings that is sometimes empty).  If the type has a super type, the result's notes
explain how to read it.  Form "fused" returns the type without super types (e.g.,
{{a:int64,b:string|missing}}).  See {SUPER_DOCS}."#
                ),
                json!({
                    "type": "object",
                    "properties": {
                        "table": {"type": "string", "description": "The table's name."},
                        "form": {
                            "type": "string",
                            "enum": ["superfused", "fused"],
                            "default": "superfused",
                            "description": r#"The form of an undeclared type: "superfused" or "fused"."#,
                        },
                    },
                    "required": ["table"],
                }),
                ro_annotations(),
            ),
        ];
        tools.push(health_tool_def());
        if !self.opts.read_only {
            tools.push(load_tool_def(self.opts.local_files));
            tools.push(create_table_tool_def());
            tools.push(drop_table_tool_def());
        }
        tools
    }

    /// Runs tool `name` (Go's `toolFunc` and the tool's function).
    pub(super) fn call_tool(
        &self,
        ctx: &Arc<Context>,
        author: &str,
        name: &str,
        args: Option<Value>,
    ) -> Result<ToolResult, ToolError> {
        match name {
            "query" => self.query_tool(ctx, args),
            "list_tables" => self.list_tables_tool(ctx),
            "describe_table" => self.describe_table_tool(ctx, args),
            "load" => self.load_tool(ctx, author, args),
            "health" => self.health_tool(),
            "create_table" => self.create_table_tool(ctx, args),
            "drop_table" => self.drop_table_tool(ctx, args),
            _ => unreachable!("checked by is_tool"),
        }
    }

    fn query_tool(&self, ctx: &Arc<Context>, args: Option<Value>) -> Result<ToolResult, ToolError> {
        let mut args = Args::new(args)?;
        let query = args.string("query")?;
        let mut format = args.string("format")?;
        let limit = args.int("limit")?;
        let structured = args.bool("structured")?;
        let include = match args.value("include") {
            Some(v) => super::include::parse_include_arg(v)?,
            None => Vec::new(),
        };
        if query.trim().is_empty() {
            return Err(invalid_args("query is required"));
        }
        let mut inputs = self.include_inputs(&include)?;
        inputs.push(Input::Plain {
            name: String::new(),
            text: query.clone(),
        });
        if format.is_empty() {
            format = "json".into();
        }
        if !QUERY_FORMATS.contains(&format.as_str()) {
            return Err(invalid_args(format!(
                "format must be {}",
                quoted_list(QUERY_FORMATS)
            )));
        }
        if structured && format != "json" {
            return Err(invalid_args("structured requires format \"json\""));
        }
        let limit = match limit {
            Some(n) if n < 1 => return Err(invalid_args("limit must be at least 1")),
            Some(n) => n,
            None => DEFAULT_LIMIT,
        };
        if self.opts.read_only {
            // Check the included files too since they may modify the
            // database (e.g., with an operator declaration that loads).
            let list = superdb_compiler::srcfiles::concat(&inputs)?;
            super::readonly::check_read_only(list.text())?;
        }
        let write_format = if format == "table" { "csv" } else { &format };
        let quoted = superdb_sio::go_quote(format.as_bytes());
        let (mut text, truncated) = match run_query(&self.db, ctx, &inputs, write_format, limit) {
            Ok(r) => r,
            Err(e) if e == CSV_NOT_DATA_FRAME => {
                return Err(ToolError::Failed(format!(
                    "format {quoted} requires records with the same fields but the results' fields differ (append \"| fuse\" to the query to unify records)"
                )));
            }
            Err(e) => {
                if let Some(v) = e.strip_prefix(CSV_NON_RECORD) {
                    return Err(ToolError::Failed(format!(
                        "format {quoted} requires records but a result is {v}"
                    )));
                }
                return Err(ToolError::Failed(e));
            }
        };
        if format == "table" && !text.is_empty() {
            text = render_table(&text)?;
        }
        if structured {
            return structured_result(&text, truncated);
        }
        if truncated {
            let note = format!(
                "(results truncated to {}; refine the query or raise limit)",
                plural(limit as usize, "value")
            );
            return Ok(ToolResult::text(&[&text, &note]));
        }
        if text.is_empty() {
            let stmts = table_stmts(&query);
            if stmts.len() == 1 {
                // A successful CREATE TABLE or DROP TABLE has no output.
                return Ok(ToolResult::text(&[&format!("({} succeeded)", stmts[0])]));
            } else if stmts.len() > 1 {
                return Ok(ToolResult::text(&[&format!(
                    "({} statements succeeded)",
                    stmts.len()
                )]));
            }
            return Ok(ToolResult::text(&["(query produced no values)"]));
        }
        Ok(ToolResult::text(&[&text]))
    }

    fn list_tables_tool(&self, _ctx: &Arc<Context>) -> Result<ToolResult, ToolError> {
        let tables = self.root.list_tables()?;
        let sctx = superdb::Context::new();
        let mut infos = Vec::new();
        for t in tables {
            let typ = if t.typ.is_empty() {
                None
            } else {
                let typ = sctx.lookup_by_value(&t.typ)?;
                Some(superdb::sup::format_type(&typ))
            };
            infos.push(TableInfo {
                name: t.name,
                id: t.id.to_string(),
                typ,
            });
        }
        // The table store's order varies so sort by name for stable
        // results.
        infos.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(json_result(&infos))
    }

    fn describe_table_tool(
        &self,
        ctx: &Arc<Context>,
        args: Option<Value>,
    ) -> Result<ToolResult, ToolError> {
        let mut args = Args::new(args)?;
        let table = args.string("table")?;
        let mut form = args.string("form")?;
        if table.is_empty() {
            return Err(invalid_args("table is required"));
        }
        match form.as_str() {
            "" => form = "superfused".into(),
            "superfused" | "fused" => {}
            _ => return Err(invalid_args("form must be \"superfused\" or \"fused\"")),
        }
        // Find the table among all tables (rather than with a query on its
        // name) so any name works.
        let tables = self.root.list_tables()?;
        let Some(t) = tables.into_iter().find(|t| t.name == table) else {
            return Err(ToolError::Failed(format!(
                "table {} not found",
                superdb_sio::go_quote(table.as_bytes())
            )));
        };
        let sctx = superdb::Context::new();
        let desc = |typ: &str, declared: bool, notes: bool| {
            json_result(&TableDescription {
                name: &t.name,
                id: t.id.to_string(),
                typ,
                declared,
                notes: notes.then_some(SUPER_NOTES),
            })
        };
        if !t.typ.is_empty() {
            let typ = sctx.lookup_by_value(&t.typ)?;
            return Ok(desc(
                &superdb::sup::format_type(&typ),
                true,
                has_super(&typ),
            ));
        }
        // The type of the table's data is the superfused type of its data
        // objects on the main branch.
        let commit = self.db.commit_object(ctx, t.id, "main")?;
        let Some(mut typ) = self.root.table_type(&sctx, t.id, commit)? else {
            return Ok(ToolResult::text(&[&format!(
                "the type of table {} isn't known since it has no data",
                superdb_sio::go_quote(t.name.as_bytes())
            )]));
        };
        if form == "fused" {
            let mut fuser = superdb::Fuser::new(&sctx);
            fuser.fuse(&typ)?;
            if let Some(t) = fuser.super_type() {
                typ = t;
            }
        }
        Ok(desc(
            &superdb::sup::format_type(&typ),
            false,
            has_super(&typ),
        ))
    }

    fn load_tool(
        &self,
        ctx: &Arc<Context>,
        author: &str,
        args: Option<Value>,
    ) -> Result<ToolResult, ToolError> {
        if self.opts.read_only {
            return Err(ToolError::Failed(
                "the server is read-only so loading is disabled".into(),
            ));
        }
        let mut args = Args::new(args)?;
        let table = args.string("table")?;
        let mut branch = args.string("branch")?;
        let path = args.string("path")?;
        let data = args.string("data")?;
        let mut format = args.string("format")?;
        let delim = args.string("delim")?;
        let message = args.string("message")?;
        if table.is_empty() {
            return Err(invalid_args("table is required"));
        }
        if path.is_empty() == data.is_empty() {
            return Err(invalid_args("exactly one of path or data is required"));
        }
        if branch.is_empty() {
            branch = "main".into();
        }
        if format.is_empty() {
            format = "auto".into();
        }
        if !LOAD_FORMATS.contains(&format.as_str()) {
            return Err(invalid_args(format!(
                "format must be {}",
                quoted_list(LOAD_FORMATS)
            )));
        }
        let mut delim_char = None;
        if !delim.is_empty() {
            if delim.len() != 1 {
                return Err(invalid_args("delim must be a single ASCII character"));
            }
            if delim.contains(['"', '\r', '\n', '\0']) {
                return Err(invalid_args(
                    "delim cannot be a double quote, carriage return, newline, or NUL",
                ));
            }
            if format != "csv" {
                return Err(invalid_args(r#"delim requires format "csv""#));
            }
            delim_char = delim.chars().next();
        }
        let table_id = self.db.table_id(ctx, &table)?;
        let mut env = superdb_runtime::exec::Environment::new();
        env.reader_opts.format = format.clone();
        if let Some(c) = delim_char {
            env.reader_opts.csv.delim = c;
        }
        // As for queries (see Go's compiler.NewCompilerForDB), the engine
        // can't read the server's files unless LocalFiles is set, and it
        // never reads the server's standard input, which carries the stdio
        // transport.
        env.remote_only = !self.opts.local_files;
        let reader = if !path.is_empty() {
            let p = superdb_sio::uri::input_path(&path);
            if let Ok(superdb_sio::uri::Uri::Stdio { .. }) = superdb_sio::uri::Uri::parse(p) {
                return Err(ToolError::Failed(format!(
                    "{path}: scheme \"stdio\" not allowed"
                )));
            }
            env.open_unprefixed(ctx, &path, "")
                .map_err(|e| ToolError::Failed(format!("{path}: {e}")))?
        } else {
            const DATA: &str = "\0mcp:data";
            env.add_source(DATA, data.into_bytes());
            env.open_unprefixed(ctx, DATA, "")?
        };
        let mut counter = CountingPuller {
            inner: reader,
            n: 0,
        };
        let mut msg = self.opts.commit.clone();
        if !author.is_empty() {
            msg.author = author.to_string();
        }
        if !message.is_empty() {
            msg.body = message;
        }
        let commit = match self.db.load(ctx, table_id, &branch, &mut counter, &msg) {
            Ok(c) => c,
            Err(e) if is_eof(&e.to_string()) => {
                // A bare EOF from a reader means the data ended mid-value.
                return Err(ToolError::Failed(format!(
                    "load: unexpected end of data after {} (is the data truncated or not in format {}?)",
                    plural(counter.n, "value"),
                    superdb_sio::go_quote(format.as_bytes())
                )));
            }
            Err(e) => return Err(ToolError::Failed(format!("load: {e}"))),
        };
        Ok(json_result(&LoadResult {
            commit: commit.to_string(),
            values: counter.n,
        }))
    }

    fn health_tool(&self) -> Result<ToolResult, ToolError> {
        let (tables, error) = match self.root.list_tables() {
            Ok(tables) => (Some(tables.len()), None),
            Err(e) => (None, Some(e.to_string())),
        };
        let is_error = error.is_some();
        let mut r = json_result(&Health {
            status: if is_error { "error" } else { "ok" },
            version: &self.version,
            read_only: self.opts.read_only,
            tables,
            error,
        });
        r.is_error = is_error;
        Ok(r)
    }

    fn create_table_tool(
        &self,
        ctx: &Arc<Context>,
        args: Option<Value>,
    ) -> Result<ToolResult, ToolError> {
        if self.opts.read_only {
            return Err(ToolError::Failed(
                "the server is read-only so creating tables is disabled".into(),
            ));
        }
        let mut args = Args::new(args)?;
        let table = args.string("table")?;
        let typ_text = args.string("type")?;
        let order_by = args.string("orderby")?;
        let if_not_exists = args.bool("if_not_exists")?;
        if table.is_empty() {
            return Err(invalid_args("table is required"));
        }
        let sort_keys = superdb_compiler::optimizer::sortkey::parse_sort_keys(&order_by)
            .map_err(|e| invalid_args(format!("orderby: {e}")))?;
        let sctx = superdb::Context::new();
        let typ = if typ_text.is_empty() {
            None
        } else {
            Some(superdb::sup::parse_type(&sctx, &typ_text).map_err(|e| {
                invalid_args(format!(
                    "type {}: {e}",
                    superdb_sio::go_quote(typ_text.as_bytes())
                ))
            })?)
        };
        let created = self
            .db
            .create_table(ctx, &table, &sort_keys, 0, 0, typ.as_ref(), false);
        let id = match created {
            Ok(id) => id,
            Err(e) if e.kind() == ErrorKind::TableExists && if_not_exists => {
                let id = self.root.table_id(&table)?;
                return Ok(json_result(&TableResult {
                    table: &table,
                    id: Some(id.to_string()),
                    ..TableResult::default()
                }));
            }
            Err(e) => return Err(e.into()),
        };
        Ok(json_result(&TableResult {
            table: &table,
            id: Some(id.to_string()),
            created: true,
            ..TableResult::default()
        }))
    }

    fn drop_table_tool(
        &self,
        ctx: &Arc<Context>,
        args: Option<Value>,
    ) -> Result<ToolResult, ToolError> {
        if self.opts.read_only {
            return Err(ToolError::Failed(
                "the server is read-only so dropping tables is disabled".into(),
            ));
        }
        let mut args = Args::new(args)?;
        let table = args.string("table")?;
        let if_exists = args.bool("if_exists")?;
        if table.is_empty() {
            return Err(invalid_args("table is required"));
        }
        let id = match self.db.table_id(ctx, &table) {
            Ok(id) => id,
            Err(e) if e.kind() == ErrorKind::TableNotFound && if_exists => {
                return Ok(json_result(&TableResult {
                    table: &table,
                    ..TableResult::default()
                }));
            }
            Err(e) => return Err(e.into()),
        };
        self.db.remove_table(ctx, id)?;
        Ok(json_result(&TableResult {
            table: &table,
            id: Some(id.to_string()),
            dropped: true,
            ..TableResult::default()
        }))
    }
}

/// A table in the list_tables tool's result.
#[derive(Serialize)]
struct TableInfo {
    name: String,
    id: String,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    typ: Option<String>,
}

/// The describe_table tool's result.
#[derive(Serialize)]
struct TableDescription<'a> {
    name: &'a str,
    id: String,
    #[serde(rename = "type")]
    typ: &'a str,
    declared: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    notes: Option<&'a str>,
}

/// The load tool's result.
#[derive(Serialize)]
struct LoadResult {
    commit: String,
    values: usize,
}

/// The health tool's result.
#[derive(Serialize)]
struct Health<'a> {
    status: &'a str,
    version: &'a str,
    read_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    tables: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// The create_table and drop_table tools' result.
#[derive(Default, Serialize)]
struct TableResult<'a> {
    table: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    created: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    dropped: bool,
}

/// The query tool's structured result.
#[derive(Serialize)]
struct QueryResult<'a> {
    /// The values as the JSON writer wrote them.
    values: Vec<&'a RawValue>,
    count: usize,
    truncated: bool,
}

/// Go's `jsonResult`: `v` indented, as the result's text.
fn json_result(v: &impl Serialize) -> ToolResult {
    let text = serde_json::to_string_pretty(v).expect("a tool's result is valid JSON");
    ToolResult::text(&[&text])
}

/// The tool definitions that don't depend on the server's options.
fn health_tool_def() -> Tool {
    tool(
        "health",
        "Check the server's health",
        r#"Check that the server is up and its database is readable.  Returns status "ok",
the SuperDB version, whether the server is read-only, and the number of tables, or,
if the database can't be read, status "error" and the error."#,
        empty_schema(),
        json!({"readOnlyHint": true, "idempotentHint": true, "openWorldHint": false}),
    )
}

/// Go's `loadToolDef`: the load tool, whose path argument may name a file
/// on the server's file system if `local_files`.
fn load_tool_def(local_files: bool) -> Tool {
    let (path_desc, path_arg) = if local_files {
        (
            "A file path (absolute is best) or an HTTP, HTTPS, or S3 URL to load.",
            "path, a file on the server's file system or an HTTP, HTTPS, or S3 URL",
        )
    } else {
        (
            "An HTTP, HTTPS, or S3 URL to load.",
            "path, an HTTP, HTTPS, or S3 URL",
        )
    };
    let prop = |desc: &str| json!({"type": "string", "description": desc});
    tool(
        "load",
        "Load data into a table",
        format!(
            r#"Load data into a table and commit it to a branch (default "main").  This is much
faster than an INSERT INTO query, especially for more than a few values.  Give exactly
one of: {path_arg}, or data, inline text
data.  The format is detected automatically unless format is given.  If the table has a type, each value is cast to it.
Returns the commit ID and the number of values loaded."#
        ),
        json!({
            "type": "object",
            "properties": {
                "table": prop("The table's name or ID."),
                "branch": {
                    "type": "string",
                    "default": "main",
                    "description": "The branch to commit to.",
                },
                "path": prop(path_desc),
                "data": prop("Inline text data to load."),
                "format": {
                    "type": "string",
                    "enum": LOAD_FORMATS,
                    "default": "auto",
                    "description": format!(
                        r#"Input format: {}.  "auto" detects it.  Format "line" loads each line as a string."#,
                        quoted_list(LOAD_FORMATS),
                    ),
                },
                "delim": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 1,
                    "description": r#"The field delimiter for format "csv", a single ASCII character (default ","), e.g., ";"."#,
                },
                "message": prop("The commit message."),
            },
            "required": ["table"],
        }),
        write_annotations(false, false),
    )
}

fn write_annotations(destructive: bool, idempotent: bool) -> Value {
    json!({
        "readOnlyHint": false,
        "destructiveHint": destructive,
        "idempotentHint": idempotent,
        "openWorldHint": false,
    })
}

fn create_table_tool_def() -> Tool {
    tool(
        "create_table",
        "Create a table",
        r#"Create a table.  By default, a table has no type and accepts values of any type.
If type is given, each value loaded into the table is cast to it (e.g.,
{ts:timestamp,status:int64,path:string}).  If orderby is given, the table's data is
organized by those keys (e.g., "ts", "ts:desc", or "host,ts:desc").  Neither can be
changed later.
Returns the table's name and ID."#,
        json!({
            "type": "object",
            "properties": {
                "table": {"type": "string", "description": "The new table's name."},
                "type": {
                    "type": "string",
                    "description": "A SUP type to which all values loaded into the table are cast.",
                },
                "orderby": {
                    "type": "string",
                    "description": r#"Comma-separated sort keys, primary first, each with optional ":asc" or ":desc" suffix (e.g., "ts:desc" or "host,ts:desc")."#,
                },
                "if_not_exists": {
                    "type": "boolean",
                    "default": false,
                    "description": "If true, succeed without change when the table already exists.",
                },
            },
            "required": ["table"],
        }),
        write_annotations(false, false),
    )
}

fn drop_table_tool_def() -> Tool {
    tool(
        "drop_table",
        "Drop a table",
        "Drop a table, permanently deleting all of its data and branches.",
        json!({
            "type": "object",
            "properties": {
                "table": {"type": "string", "description": "The table's name or ID."},
                "if_exists": {
                    "type": "boolean",
                    "default": false,
                    "description": "If true, succeed without change when the table doesn't exist.",
                },
            },
            "required": ["table"],
        }),
        write_annotations(true, true),
    )
}

/// The message of Go's `csvio.ErrNotDataFrame`.
const CSV_NOT_DATA_FRAME: &str =
    "CSV output requires uniform records but multiple types encountered (consider 'fuse')";

/// The start of the CSV writer's error for a value that isn't a record.
const CSV_NON_RECORD: &str = "CSV output encountered non-record value: ";

/// Go's `runQuery`: runs `inputs` on `db` and returns at most `limit` of
/// its values in `format` and whether values were dropped to meet the
/// limit.
fn run_query(
    db: &dyn Database,
    ctx: &Arc<Context>,
    inputs: &[Input],
    format: &str,
    limit: i64,
) -> Result<(String, bool), String> {
    let mut q = db.query(ctx, inputs).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    let opts = WriterOpts {
        format: format.to_string(),
        sup: superdb_sio::supio::WriterOpts {
            pretty: 0,
            superfused: false,
            color: false,
        },
        defuse: Some(superdb_runtime::expr::writer_defuse()),
        ..WriterOpts::default()
    };
    let mut truncated = false;
    let res = (|| -> Result<(), String> {
        let mut w = anyio::new_writer(&ctx.sctx, &mut buf, &opts).map_err(|e| e.to_string())?;
        let mut left = limit as u64;
        // Go's vio.CopyMux to the "main" output through the limiter.
        let copied = (|| -> Result<(), String> {
            loop {
                let vec = match q.pull(false) {
                    Ok(Some(v)) => v,
                    Ok(None) => return Ok(()),
                    Err(e) => return Err(e.to_string()),
                };
                if matches!(vec, Any::Control(_)) {
                    continue;
                }
                let (vec, label) = unlabel(&vec);
                let Some(vec) = vec else {
                    continue;
                };
                if label != "main" && !label.is_empty() {
                    continue;
                }
                let n = vec.len() as u64;
                if n <= left {
                    left -= n;
                    w.push(vec).map_err(|e| e.to_string())?;
                    continue;
                }
                truncated = true;
                if left > 0 {
                    let index: Vec<u32> = (0..left as u32).collect();
                    w.push(&superdb_vector::pick(vec, &index))
                        .map_err(|e| e.to_string())?;
                }
                // Go's errLimit, which isn't an error to the caller.
                return Ok(());
            }
        })();
        let closed = w.close().map_err(|e| e.to_string());
        copied.and(closed)
    })();
    // Go's deferred Pull(true) and Close.
    let _ = q.pull(true);
    let _ = q.close();
    res?;
    let mut text = String::from_utf8(buf).map_err(|e| e.to_string())?;
    if text.ends_with('\n') {
        text.pop();
    }
    Ok((text, truncated))
}

/// Go's `structuredResult`: a result whose structured content is an
/// object holding the JSON values in `text`, one per line, and whose text
/// is the same object, as MCP recommends for clients that don't support
/// structured content.
fn structured_result(text: &str, truncated: bool) -> Result<ToolResult, ToolError> {
    let values = serde_json::Deserializer::from_str(text)
        .into_iter::<&RawValue>()
        .collect::<Result<Vec<_>, _>>()?;
    let b = to_raw_value(&QueryResult {
        count: values.len(),
        values,
        truncated,
    })?;
    let mut r = ToolResult::text(&[b.get()]);
    r.structured_content = Some(b);
    Ok(r)
}

/// Go's `renderTable`: renders CSV text as a table whose columns are
/// aligned with spaces (Go's `tabwriter` with padding 2).  A newline or
/// tab in a value is escaped so each record is a line.
fn render_table(text: &str) -> Result<String, String> {
    let records = read_csv(text)?;
    let escape = |f: &str| {
        f.replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t")
    };
    let rows: Vec<Vec<String>> = records
        .iter()
        .map(|r| r.iter().map(|f| escape(f)).collect())
        .collect();
    let ncols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let mut widths = vec![0usize; ncols];
    for r in &rows {
        // A row's last cell isn't tab-terminated, so it has no width.
        for (k, cell) in r.iter().enumerate().take(r.len().saturating_sub(1)) {
            widths[k] = widths[k].max(cell.chars().count() + 2);
        }
    }
    let mut lines = Vec::new();
    for r in &rows {
        let mut line = String::new();
        for (k, cell) in r.iter().enumerate() {
            line.push_str(cell);
            if k + 1 < r.len() {
                for _ in cell.chars().count()..widths[k] {
                    line.push(' ');
                }
            }
        }
        // Trailing spaces pad the last column, which only adds noise.
        lines.push(line.trim_end_matches(' ').to_string());
    }
    Ok(lines.join("\n"))
}

/// Go's `csv.Reader.ReadAll` (default options) of CSV that Go's CSV
/// writer wrote.
fn read_csv(text: &str) -> Result<Vec<Vec<String>>, String> {
    let b: Vec<char> = text.chars().collect();
    let mut records = Vec::new();
    let mut i = 0;
    let mut line = 1;
    let mut nfields = None;
    while i < b.len() {
        // Empty lines are skipped.
        if b[i] == '\n' {
            i += 1;
            line += 1;
            continue;
        }
        if b[i] == '\r' && b.get(i + 1) == Some(&'\n') {
            i += 2;
            line += 1;
            continue;
        }
        let start_line = line;
        let mut rec = Vec::new();
        loop {
            let mut field = String::new();
            if b.get(i) == Some(&'"') {
                i += 1;
                loop {
                    match b.get(i) {
                        None => {
                            return Err(format!(
                                "record on line {start_line}; parse error on line {}, column {}: extraneous or missing \" in quoted-field",
                                line + 1,
                                0
                            ));
                        }
                        Some('"') if b.get(i + 1) == Some(&'"') => {
                            field.push('"');
                            i += 2;
                        }
                        Some('"') => {
                            i += 1;
                            break;
                        }
                        Some('\r') if b.get(i + 1) == Some(&'\n') => {
                            field.push('\n');
                            i += 2;
                            line += 1;
                        }
                        Some(&c) => {
                            if c == '\n' {
                                line += 1;
                            }
                            field.push(c);
                            i += 1;
                        }
                    }
                }
            } else {
                while let Some(&c) = b.get(i) {
                    if c == ',' || c == '\n' || (c == '\r' && b.get(i + 1) == Some(&'\n')) {
                        break;
                    }
                    field.push(c);
                    i += 1;
                }
            }
            rec.push(field);
            match b.get(i) {
                Some(',') => i += 1,
                Some('\r') => {
                    i += 2;
                    line += 1;
                    break;
                }
                Some('\n') => {
                    i += 1;
                    line += 1;
                    break;
                }
                _ => break,
            }
        }
        match nfields {
            None => nfields = Some(rec.len()),
            Some(n) if n != rec.len() => {
                return Err(format!(
                    "record on line {start_line}: wrong number of fields"
                ));
            }
            _ => {}
        }
        records.push(rec);
    }
    Ok(records)
}

/// Go's `tableStmts`: the names of the statements in `query` if all of
/// them are CREATE TABLE or DROP TABLE statements and none otherwise.
fn table_stmts(query: &str) -> Vec<&'static str> {
    use superdb_compiler::ast::Stmt;
    let Ok(ast) = superdb_compiler::parser::parse_text(query) else {
        return Vec::new();
    };
    let Some(script) = ast.script() else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for stmt in &script.stmts {
        match stmt {
            Stmt::CreateTableStmt(_) => names.push("CREATE TABLE"),
            Stmt::DropTableStmt(_) => names.push("DROP TABLE"),
            _ => return Vec::new(),
        }
    }
    names
}

/// Go's `hasSuper`: whether `typ` is or contains a super type.
fn has_super(typ: &Type) -> bool {
    match typ.under() {
        Type::Super(_) => true,
        Type::Record(fields) => fields.iter().any(|f| has_super(&f.ty)),
        Type::Array(t) | Type::Set(t) | Type::Error(t) | Type::Option(t) => has_super(t),
        Type::Map(m) => has_super(&m.0) || has_super(&m.1),
        Type::Union(types) => types.iter().any(has_super),
        _ => false,
    }
}

/// Whether a load's error is Go's `io.EOF` or `io.ErrUnexpectedEOF`,
/// which a reader returns when the data ends mid-value.
fn is_eof(msg: &str) -> bool {
    msg == "EOF"
        || msg == "unexpected EOF"
        || msg.ends_with(": EOF")
        || msg.ends_with(": unexpected EOF")
}

/// Go's `countingPuller`: counts the values it pulls.
struct CountingPuller {
    inner: Box<dyn Puller>,
    n: usize,
}

impl Puller for CountingPuller {
    fn pull(&mut self, done: bool) -> superdb_runtime::Result<Option<Any>> {
        let vec = self.inner.pull(done)?;
        if let Some(v) = &vec {
            self.n += v.len() as usize;
        }
        Ok(vec)
    }
}

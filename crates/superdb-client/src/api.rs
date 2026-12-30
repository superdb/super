//! The service's request and response types and MIME types (Go's `api`).
//!
//! Go: `api/api.go`, `api/auth.go` and `api/mime.go`.
//!
//! The service exchanges most bodies as super-structured values (BSUP by
//! default), which Go marshals from and unmarshals into its structs by
//! reflection, naming each record's fields by their `super` (else `json`)
//! tags.  Here each request type implements [`Marshal`], giving its
//! fields those names, and each response type is decoded from a value by
//! field name with [`FromValue`].  Errors, query requests and the auth0
//! details are JSON, as in Go, through serde.

use std::path::Path;

use serde::{Deserialize, Serialize};
use superdb::marshal::GoType;
use superdb::{Marshal, Marshaler, Type, Value};
use superdb_compiler::optimizer::sortkey::{SortKey, SortKeys};
use superdb_compiler::parser;
use superdb_dag::Uuid;
use superdb_db::database::Progress;

/// The header that carries a request's ID (Go's `RequestIDHeader`).
pub const REQUEST_ID_HEADER: &str = "X-Request-ID";

/// The header that carries a commit's author, message and metadata as
/// JSON.
pub const COMMIT_HEADER: &str = "SuperDB-Commit";

/// Whether `u` names a service rather than a local database (Go's
/// `db/api.IsRemote`).
pub fn is_remote(u: &str) -> bool {
    u.starts_with("http://") || u.starts_with("https://")
}

/// An error the service reports, as the JSON body of a response with an
/// error status (Go's `api.Error`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Error {
    #[serde(rename = "type", default)]
    pub typ: String,
    #[serde(default)]
    pub kind: String,
    #[serde(rename = "error", default)]
    pub message: String,
    /// The errors of a query that didn't compile, by position in the
    /// query's text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compilation_errors: Vec<CompilationError>,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// A compilation error as the service reports it (Go's `srcfiles.Error`
/// in JSON, which has no tags, so its fields go by their Go names).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompilationError {
    #[serde(rename = "Msg", default)]
    pub msg: String,
    #[serde(rename = "Pos", default)]
    pub pos: i64,
    #[serde(rename = "End", default)]
    pub end: i64,
}

/// Go's `api.VersionResponse`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VersionResponse {
    pub version: String,
}

/// Go's `api.TablePostRequest`, which creates a table.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TablePostRequest {
    pub name: String,
    pub sort_keys: SortKeys,
    pub object_cap: u64,
    pub frame_cap: u64,
    /// The type of a SQL table's values in SUP, as a type value (e.g.,
    /// `<{a:int64}>`), or empty.
    pub typ: String,
    pub sql: bool,
}

/// Go's `api.TablePutRequest`, which renames a table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TablePutRequest {
    pub name: String,
}

/// Go's `api.BranchPostRequest`, which creates a branch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BranchPostRequest {
    pub name: String,
    pub commit: String,
}

/// Go's `api.BranchMergeRequest`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BranchMergeRequest {
    pub at: String,
}

/// Go's `api.CompactRequest`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompactRequest {
    pub object_ids: Vec<Uuid>,
}

/// Go's `api.DeleteRequest`: delete objects by ID or values by a filter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeleteRequest {
    pub object_ids: Vec<String>,
    pub where_: String,
}

/// Go's `api.CommitResponse`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitResponse {
    pub commit: Uuid,
    pub warnings: Vec<String>,
}

/// Go's `api.EventBranchCommit`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventBranchCommit {
    pub commit_id: Uuid,
    pub table_id: Uuid,
    pub branch: String,
    pub parent: String,
}

/// Go's `api.EventTable`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventTable {
    pub table_id: Uuid,
}

/// Go's `api.EventBranch`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventBranch {
    pub table_id: Uuid,
    pub branch: String,
}

/// Go's `api.QueryRequest`, the JSON body of a query.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryRequest {
    pub query: String,
    /// The strings of the query's `args` constant, if not `None`.  It's
    /// sent as `null` when `None`, since an empty array declares `args` as
    /// `[]`.
    pub args: Option<Vec<String>>,
    /// The packages the query imports, which a client locates and sends with
    /// the query.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<QueryPackage>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryPackage {
    pub name: String,
    /// The scope of the types that the package declares.
    pub scope: String,
    pub version: String,
    /// The positions of the import declarations of the package in the text
    /// of the query as linked (see [`parser::link`]).
    pub imports: Vec<i64>,
    pub files: Vec<QueryPackageFile>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryPackageFile {
    pub name: String,
    pub text: String,
}

pub fn query_packages(ast: &parser::AST) -> Vec<QueryPackage> {
    let package = |p: &parser::LinkedPackage| {
        let mut imports = p.imports.clone();
        imports.sort_unstable();
        QueryPackage {
            name: p.package.name.clone(),
            scope: p.package.scope.clone(),
            version: p.package.version.clone(),
            imports,
            files: p
                .package
                .files
                .iter()
                .map(|f| QueryPackageFile {
                    name: name_in_package(&f.name, &p.package.dir),
                    text: f.text.clone(),
                })
                .collect(),
        }
    };
    ast.packages().iter().map(package).collect()
}

/// Returns the slash-separated path of `file` in the package directory `dir`
/// or its base name if it's not there.  Only a file's text matters to the
/// service, so its name doesn't reveal the client's directories.
fn name_in_package(file: &str, dir: &str) -> String {
    let path = Path::new(file);
    let rel = match path.strip_prefix(dir) {
        Ok(rel)
            if !dir.is_empty()
                && rel
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))) =>
        {
            rel
        }
        _ => Path::new(path.file_name().unwrap_or_default()),
    };
    let elems: Vec<_> = rel.iter().map(|e| e.to_string_lossy()).collect();
    elems.join("/")
}

impl QueryRequest {
    pub fn bundle(&self) -> parser::Bundle {
        let mut b = parser::Bundle::default();
        for p in &self.packages {
            let pkg = parser::Package {
                id: p.name.clone(),
                name: p.name.clone(),
                scope: p.scope.clone(),
                version: p.version.clone(),
                files: p
                    .files
                    .iter()
                    .map(|f| parser::PackageFile {
                        name: format!("{}/{}", p.name, f.name),
                        text: f.text.clone(),
                    })
                    .collect(),
                ..Default::default()
            };
            b.paths
                .extend(p.imports.iter().map(|&pos| (pos, pkg.clone())));
            b.packages.insert(p.name.clone(), pkg);
        }
        b
    }
}

/// Go's `api.QueryChannelSet`: the values that follow are on `channel`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryChannelSet {
    pub channel: String,
}

/// Go's `api.QueryChannelEnd`: `channel` has ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryChannelEnd {
    pub channel: String,
}

/// Go's `api.QueryError`: the query failed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryError {
    pub error: String,
}

/// Go's `api.QueryStats`: how much the query has scanned.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryStats {
    /// Nanoseconds since the Unix epoch (Go's `nano.Ts`).
    pub start_time: i64,
    pub update_time: i64,
    pub progress: Progress,
}

/// Go's `api.QueryWarning`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryWarning {
    pub warning: String,
}

/// Go's `api.VacateResponse`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VacateResponse {
    pub commit_ids: Vec<Uuid>,
}

/// Go's `api.VacuumResponse`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VacuumResponse {
    pub object_ids: Vec<Uuid>,
}

/// Go's `api.AuthIdentityResponse`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthIdentityResponse {
    pub tenant_id: String,
    pub user_id: String,
}

/// Go's `api.AuthMethodNone`, the kind of a service without
/// authentication.
pub const AUTH_METHOD_NONE: &str = "";

/// Go's `api.AuthMethodAuth0`.
pub const AUTH_METHOD_AUTH0: &str = "auth0";

/// Go's `api.AuthMethodResponse`: how to authenticate with a service.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthMethodResponse {
    /// [`AUTH_METHOD_NONE`] or [`AUTH_METHOD_AUTH0`].
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth0: Option<AuthMethodAuth0Details>,
}

/// Go's `api.AuthMethodAuth0Details`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthMethodAuth0Details {
    /// The value of the "aud" claim to request an access token for the
    /// service with.
    pub audience: String,
    /// The public client ID to use with the Auth0 domain.
    pub client_id: String,
    /// The Auth0 domain, as a URL, of the OAuth flows.
    pub domain: String,
}

// ---------------------------------------------------------------------
// MIME types (Go's api/mime.go).

pub const MEDIA_TYPE_ANY: &str = "*/*";
pub const MEDIA_TYPE_ARROW_STREAM: &str = "application/vnd.apache.arrow.stream";
pub const MEDIA_TYPE_BSUP: &str = "application/x-bsup";
pub const MEDIA_TYPE_CSV: &str = "text/csv";
pub const MEDIA_TYPE_JSON: &str = "application/json";
pub const MEDIA_TYPE_LINE: &str = "application/x-line";
pub const MEDIA_TYPE_NDJSON: &str = "application/x-ndjson";
pub const MEDIA_TYPE_PARQUET: &str = "application/x-parquet";
pub const MEDIA_TYPE_SUP: &str = "application/x-sup";
pub const MEDIA_TYPE_TSV: &str = "text/tab-separated-values";
pub const MEDIA_TYPE_ZEEK: &str = "application/x-zeek";

/// Why a media type couldn't be turned into a format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaTypeError {
    /// The media type is well formed but names no format (Go's
    /// `ErrUnsupportedMimeType`).
    Unsupported(String),
    /// The media type doesn't parse (Go's `mime.ParseMediaType` error).
    Invalid(String),
}

impl std::fmt::Display for MediaTypeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MediaTypeError::Unsupported(t) => write!(f, "unsupported MIME type: {t}"),
            MediaTypeError::Invalid(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for MediaTypeError {}

/// Go's `MediaTypeToFormat`: the format name of the media type `s`, or
/// `dflt` if `s` is empty or `*/*`.  Invalid parameters are ignored.
pub fn media_type_to_format(s: &str, dflt: &str) -> Result<String, MediaTypeError> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(dflt.to_string());
    }
    let typ = parse_media_type(s).map_err(MediaTypeError::Invalid)?;
    let format = match typ.as_str() {
        MEDIA_TYPE_ANY | "" => dflt,
        MEDIA_TYPE_ARROW_STREAM => "arrows",
        MEDIA_TYPE_BSUP => "bsup",
        MEDIA_TYPE_CSV => "csv",
        MEDIA_TYPE_JSON => "json",
        MEDIA_TYPE_LINE => "line",
        MEDIA_TYPE_NDJSON => "ndjson",
        MEDIA_TYPE_PARQUET => "parquet",
        MEDIA_TYPE_SUP => "sup",
        MEDIA_TYPE_TSV => "tsv",
        MEDIA_TYPE_ZEEK => "zeek",
        _ => return Err(MediaTypeError::Unsupported(typ)),
    };
    Ok(format.to_string())
}

/// Go's `FormatToMediaType`.
pub fn format_to_media_type(format: &str) -> Result<&'static str, String> {
    Ok(match format {
        "arrows" => MEDIA_TYPE_ARROW_STREAM,
        "bsup" => MEDIA_TYPE_BSUP,
        "csv" => MEDIA_TYPE_CSV,
        "json" => MEDIA_TYPE_JSON,
        "line" => MEDIA_TYPE_LINE,
        "ndjson" => MEDIA_TYPE_NDJSON,
        "parquet" => MEDIA_TYPE_PARQUET,
        "sup" => MEDIA_TYPE_SUP,
        "tsv" => MEDIA_TYPE_TSV,
        "zeek" => MEDIA_TYPE_ZEEK,
        _ => return Err(format!("unknown format type: {format}")),
    })
}

/// Go's `mime.ParseMediaType`, returning only the media type, lower case,
/// where invalid parameters are ignored as `MediaTypeToFormat` ignores
/// Go's `ErrInvalidMediaParameter`.  A repeated parameter is an error, as
/// in Go.
fn parse_media_type(v: &str) -> Result<String, String> {
    let base = v.split(';').next().unwrap_or("");
    let mediatype = base.trim().to_ascii_lowercase();
    check_media_type_disposition(&mediatype)?;
    let mut seen = std::collections::HashSet::new();
    let mut rest = &v[base.len()..];
    loop {
        rest = rest.trim_start_matches([' ', '\t', '\n', '\r']);
        if rest.is_empty() {
            break;
        }
        // Go's consumeMediaParam: ";" then a token, "=", and a token or
        // quoted string.  A malformed parameter ends the parsing with
        // ErrInvalidMediaParameter (ignored here), unless the rest is only
        // a ";".
        let Some(r) = rest.strip_prefix(';') else {
            break;
        };
        let r = r.trim_start_matches([' ', '\t', '\n', '\r']);
        let (key, r) = consume_token(r);
        let key = key.to_ascii_lowercase();
        if key.is_empty() {
            break;
        }
        let r = r.trim_start_matches([' ', '\t', '\n', '\r']);
        let Some(r) = r.strip_prefix('=') else {
            break;
        };
        let r = r.trim_start_matches([' ', '\t', '\n', '\r']);
        let Some(r) = consume_value(r) else {
            break;
        };
        // Go keys continuations (key*0, key*1...) differently, but any
        // duplicate is an error.
        if !seen.insert(key) {
            return Err("mime: duplicate parameter name".into());
        }
        rest = r;
    }
    Ok(mediatype)
}

/// Go's `checkMediaTypeDisposition`.
fn check_media_type_disposition(s: &str) -> Result<(), String> {
    let (typ, rest) = consume_token(s);
    if typ.is_empty() {
        return Err("mime: no media type".into());
    }
    if rest.is_empty() {
        return Ok(());
    }
    let Some(rest) = rest.strip_prefix('/') else {
        return Err("mime: expected slash after first token".into());
    };
    let (sub, rest) = consume_token(rest);
    if sub.is_empty() {
        return Err("mime: expected token after slash".into());
    }
    if !rest.is_empty() {
        return Err("mime: unexpected content after media subtype".into());
    }
    Ok(())
}

/// Go's `isTokenChar` (RFC 1521 token characters).
fn is_token_char(c: char) -> bool {
    c.is_ascii() && c > ' ' && c != '\x7f' && !"()<>@,;:\\\"/[]?=".contains(c)
}

/// Go's `consumeToken`.
fn consume_token(v: &str) -> (&str, &str) {
    let n = v.find(|c| !is_token_char(c)).unwrap_or(v.len());
    v.split_at(n)
}

/// Go's `consumeValue`: a token or a quoted string, returning what
/// follows, or `None` if neither is there.
fn consume_value(v: &str) -> Option<&str> {
    let Some(r) = v.strip_prefix('"') else {
        let (tok, rest) = consume_token(v);
        return if tok.is_empty() { None } else { Some(rest) };
    };
    let mut chars = r.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Some(&r[i + 1..]),
            '\\' if i + 1 < r.len() && is_tspecial(r.as_bytes()[i + 1] as char) => {
                chars.next();
            }
            '\r' | '\n' => return None,
            _ => {}
        }
    }
    None
}

fn is_tspecial(c: char) -> bool {
    "()<>@,;:\\\"/[]?=".contains(c)
}

// ---------------------------------------------------------------------
// Marshaling the request bodies, as Go's super.Marshal does.

const API: &str = "superdb.ai/api";
const ORDER: &str = "superdb.ai/order";
const FIELD: &str = "superdb.ai/pkg/field";

/// Implements [`Marshal`] for a struct of the API as a record of the
/// given fields, named as Go names them, with the given Go type.
macro_rules! marshal_record {
    ($t:ty, $name:literal, $scope:expr, [$($field:literal => $f:ident: $ft:ty),* $(,)?]) => {
        impl Marshal for $t {
            fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
                m.lookup_type_record(vec![$(($field, m.lookup_type::<$ft>()?)),*])
            }
            fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
                m.encode_record(vec![$(($field, m.encode_value(&self.$f)?)),*])
            }
            fn go_type() -> Option<GoType> {
                Some(GoType { name: $name, scope: $scope })
            }
        }
    };
}

/// Go's `order.Which`, a named string.
struct WhichM(&'static str);

impl Marshal for WhichM {
    fn lookup_type(_: &Marshaler) -> superdb::Result<Type> {
        Ok(Type::STRING)
    }
    fn encode_any(&self, _: &Marshaler) -> superdb::Result<Value> {
        Ok(Value::String(self.0.to_string()))
    }
    fn go_type() -> Option<GoType> {
        Some(GoType {
            name: "Which",
            scope: ORDER,
        })
    }
}

/// Go's `field.Path`, a named array of strings.
struct PathM(Vec<String>);

impl Marshal for PathM {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type::<Vec<String>>()
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_array(&self.0)
    }
    fn go_type() -> Option<GoType> {
        Some(GoType {
            name: "Path",
            scope: FIELD,
        })
    }
}

/// Go's `order.SortKey`.
struct SortKeyM {
    order: WhichM,
    path: PathM,
}

marshal_record!(SortKeyM, "SortKey", ORDER, ["order" => order: WhichM, "path" => path: PathM]);

/// Go's `order.SortKeys`, a named array of sort keys.
struct SortKeysM(Vec<SortKeyM>);

impl Marshal for SortKeysM {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type::<Vec<SortKeyM>>()
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_array(&self.0)
    }
    fn go_type() -> Option<GoType> {
        Some(GoType {
            name: "SortKeys",
            scope: ORDER,
        })
    }
}

fn sort_keys_m(keys: &[SortKey]) -> SortKeysM {
    SortKeysM(
        keys.iter()
            .map(|k| SortKeyM {
                order: WhichM(k.order.as_str()),
                path: PathM(k.path.clone()),
            })
            .collect(),
    )
}

/// The wire form of [`TablePostRequest`], with its sort keys as Go's.
struct TablePostM {
    name: String,
    sort_keys: SortKeysM,
    object_cap: u64,
    frame_cap: u64,
    typ: String,
    sql: bool,
}

marshal_record!(TablePostM, "TablePostRequest", API, [
    "name" => name: String,
    "sort_keys" => sort_keys: SortKeysM,
    "object_cap" => object_cap: u64,
    "frame_cap" => frame_cap: u64,
    "type" => typ: String,
    "sql" => sql: bool,
]);

impl Marshal for TablePostRequest {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        TablePostM::lookup_type(m)
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        TablePostM {
            name: self.name.clone(),
            sort_keys: sort_keys_m(&self.sort_keys),
            object_cap: self.object_cap,
            frame_cap: self.frame_cap,
            typ: self.typ.clone(),
            sql: self.sql,
        }
        .encode_any(m)
    }
    fn go_type() -> Option<GoType> {
        TablePostM::go_type()
    }
}

marshal_record!(QueryPackage, "QueryPackage", API, [
    "name" => name: String,
    "scope" => scope: String,
    "version" => version: String,
    "imports" => imports: Vec<i64>,
    "files" => files: Vec<QueryPackageFile>,
]);
marshal_record!(QueryPackageFile, "QueryPackageFile", API, [
    "name" => name: String,
    "text" => text: String,
]);
marshal_record!(TablePutRequest, "TablePutRequest", API, ["name" => name: String]);
marshal_record!(BranchPostRequest, "BranchPostRequest", API, [
    "name" => name: String,
    "commit" => commit: String,
]);
marshal_record!(BranchMergeRequest, "BranchMergeRequest", API, ["at" => at: String]);
marshal_record!(CompactRequest, "CompactRequest", API, ["object_ids" => object_ids: Vec<Uuid>]);
marshal_record!(DeleteRequest, "DeleteRequest", API, [
    "object_ids" => object_ids: Vec<String>,
    "where" => where_: String,
]);
marshal_record!(CommitResponse, "CommitResponse", API, [
    "commit" => commit: Uuid,
    "warnings" => warnings: Vec<String>,
]);
marshal_record!(VersionResponse, "VersionResponse", API, ["version" => version: String]);
marshal_record!(EventBranchCommit, "EventBranchCommit", API, [
    "commit_id" => commit_id: Uuid,
    "table_id" => table_id: Uuid,
    "branch" => branch: String,
    "parent" => parent: String,
]);
marshal_record!(EventTable, "EventTable", API, ["table_id" => table_id: Uuid]);
marshal_record!(EventBranch, "EventBranch", API, [
    "table_id" => table_id: Uuid,
    "branch" => branch: String,
]);
marshal_record!(QueryChannelSet, "QueryChannelSet", API, ["channel" => channel: String]);
marshal_record!(QueryChannelEnd, "QueryChannelEnd", API, ["channel" => channel: String]);
marshal_record!(QueryError, "QueryError", API, ["error" => error: String]);
marshal_record!(QueryWarning, "QueryWarning", API, ["warning" => warning: String]);
marshal_record!(VacateResponse, "VacateResponse", API, ["commit_ids" => commit_ids: Vec<Uuid>]);
marshal_record!(VacuumResponse, "VacuumResponse", API, ["object_ids" => object_ids: Vec<Uuid>]);
marshal_record!(AuthIdentityResponse, "AuthIdentityResponse", API, [
    "tenant_id" => tenant_id: String,
    "user_id" => user_id: String,
]);
marshal_record!(AuthMethodAuth0Details, "AuthMethodAuth0Details", API, [
    "audience" => audience: String,
    "client_id" => client_id: String,
    "domain" => domain: String,
]);
marshal_record!(AuthMethodResponse, "AuthMethodResponse", API, [
    "kind" => kind: String,
    "auth0" => auth0: Option<AuthMethodAuth0Details>,
]);

/// Go's `vio.Progress`, embedded in [`QueryStats`] as its field
/// `Progress`.
struct ProgressM(Progress);

const PROGRESS_FIELDS: [&str; 10] = [
    "bytes_scanned",
    "values_scanned",
    "frames_scanned",
    "frames_skipped_search_filter",
    "frames_skipped_meta_filter",
    "frames_skipped_data_filter",
    "values_skipped_data_filter",
    "meta_bytes_loaded",
    "data_bytes_loaded",
    "type_bytes_loaded",
];

fn progress_values(p: &Progress) -> [i64; 10] {
    [
        p.bytes_scanned,
        p.values_scanned,
        p.frames_scanned,
        p.frames_skipped_search_filter,
        p.frames_skipped_meta_filter,
        p.frames_skipped_data_filter,
        p.values_skipped_data_filter,
        p.meta_bytes_loaded,
        p.data_bytes_loaded,
        p.type_bytes_loaded,
    ]
}

fn progress_from(vals: [i64; 10]) -> Progress {
    Progress {
        bytes_scanned: vals[0],
        values_scanned: vals[1],
        frames_scanned: vals[2],
        frames_skipped_search_filter: vals[3],
        frames_skipped_meta_filter: vals[4],
        frames_skipped_data_filter: vals[5],
        values_skipped_data_filter: vals[6],
        meta_bytes_loaded: vals[7],
        data_bytes_loaded: vals[8],
        type_bytes_loaded: vals[9],
    }
}

/// Adds `b` to `a` (Go's `Progress.Add`).
pub fn add_progress(a: &mut Progress, b: &Progress) {
    let sum = progress_values(a)
        .iter()
        .zip(progress_values(b))
        .map(|(x, y)| x + y)
        .collect::<Vec<_>>();
    *a = progress_from(sum.try_into().expect("ten fields"));
}

impl Marshal for ProgressM {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type_record(PROGRESS_FIELDS.iter().map(|f| (*f, Type::INT64)).collect())
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(
            PROGRESS_FIELDS
                .iter()
                .zip(progress_values(&self.0))
                .map(|(f, v)| (*f, Value::Int64(v)))
                .collect(),
        )
    }
    fn go_type() -> Option<GoType> {
        Some(GoType {
            name: "Progress",
            scope: "superdb.ai/vector/vio",
        })
    }
}

impl Marshal for QueryStats {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type_record(vec![
            ("start_time", Type::TIMESTAMP),
            ("update_time", Type::TIMESTAMP),
            ("Progress", m.lookup_type::<ProgressM>()?),
        ])
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![
            ("start_time", Value::Timestamp(self.start_time)),
            ("update_time", Value::Timestamp(self.update_time)),
            ("Progress", m.encode_value(&ProgressM(self.progress))?),
        ])
    }
    fn go_type() -> Option<GoType> {
        Some(GoType {
            name: "QueryStats",
            scope: API,
        })
    }
}

// ---------------------------------------------------------------------
// Decoding response values, as Go's super.Unmarshal does into a struct.

/// A type decoded from a super-structured value by its fields' names, as
/// Go's `Unmarshal` fills a struct: a missing field, or a null, leaves
/// the zero value.
pub trait FromValue: Sized {
    /// Decodes `v`, failing if a field has an incompatible type.
    fn from_value(v: &Value) -> Result<Self, String>;
}

/// The field `name` of the record `v`, if it's there and not null.
pub(crate) fn field<'a>(v: &'a Value, name: &str) -> Option<&'a Value> {
    v.field(name).filter(|f| !f.is_absent())
}

pub(crate) fn get_string(v: &Value, name: &str) -> Result<String, String> {
    match field(v, name).map(Value::under) {
        None => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(other) => Err(mismatch(name, "string", other)),
    }
}

pub(crate) fn get_uuid(v: &Value, name: &str) -> Result<Uuid, String> {
    match field(v, name).map(Value::under) {
        None => Ok(Uuid::default()),
        Some(Value::Uuid(b)) => Ok(Uuid(*b)),
        Some(other) => Err(mismatch(name, "uuid", other)),
    }
}

pub(crate) fn get_i64(v: &Value, name: &str) -> Result<i64, String> {
    match field(v, name).map(Value::under) {
        None => Ok(0),
        Some(x) => as_i64(x).ok_or_else(|| mismatch(name, "int64", x)),
    }
}

pub(crate) fn get_u64(v: &Value, name: &str) -> Result<u64, String> {
    match field(v, name).map(Value::under) {
        None => Ok(0),
        // Go's unmarshaler puts only unsigned values in a uint64.
        Some(x) => match *x {
            Value::Uint8(u) => Ok(u.into()),
            Value::Uint16(u) => Ok(u.into()),
            Value::Uint32(u) => Ok(u.into()),
            Value::Uint64(u) => Ok(u),
            _ => Err(mismatch(name, "uint64", x)),
        },
    }
}

pub(crate) fn get_bool(v: &Value, name: &str) -> Result<bool, String> {
    match field(v, name).map(Value::under) {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(other) => Err(mismatch(name, "bool", other)),
    }
}

/// The elements of the array or set `name`, decoded by `f`.
pub(crate) fn get_vec<T>(
    v: &Value,
    name: &str,
    f: impl Fn(&Value) -> Option<T>,
) -> Result<Vec<T>, String> {
    // The elements' Go type, for an error.
    let elem = if std::any::type_name::<T>().ends_with("Uuid") {
        "uuid"
    } else if std::any::type_name::<T>() == "i64" {
        "int64"
    } else {
        "string"
    };
    match field(v, name).map(Value::under) {
        None => Ok(Vec::new()),
        Some(Value::Array(_, vals) | Value::Set(_, vals)) => vals
            .iter()
            .map(|e| f(e.under()).ok_or_else(|| mismatch(name, elem, e)))
            .collect(),
        Some(other) => Err(mismatch(name, "array", other)),
    }
}

fn as_i64(v: &Value) -> Option<i64> {
    Some(match *v {
        Value::Int8(i) => i.into(),
        Value::Int16(i) => i.into(),
        Value::Int32(i) => i.into(),
        Value::Int64(i) | Value::Timestamp(i) | Value::Duration(i) => i,
        Value::Uint8(u) => u.into(),
        Value::Uint16(u) => u.into(),
        Value::Uint32(u) => u.into(),
        Value::Uint64(u) => i64::try_from(u).ok()?,
        _ => return None,
    })
}

/// Go's unmarshaler's error for a value of the field `name` that isn't
/// the `want` it needs.
fn mismatch(_name: &str, want: &str, got: &Value) -> String {
    let (go_type, go_kind) = match want {
        "array" => return "not an array".into(),
        "uuid" => ("uuid.UUID", "array"),
        other => (other, other),
    };
    let typ = got.typ(&superdb::Context::new());
    let typ = match &typ {
        superdb::Type::Primitive(_) => superdb::sup::format_type(&typ),
        _ => format!("{:?}", typ.kind()).to_lowercase(),
    };
    format!("incompatible type translation: Super type {typ}, Go type {go_type}, Go kind {go_kind}")
}

pub(crate) fn uuid_of(v: &Value) -> Option<Uuid> {
    match v.under() {
        Value::Uuid(b) => Some(Uuid(*b)),
        _ => None,
    }
}

pub(crate) fn string_of(v: &Value) -> Option<String> {
    match v.under() {
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// The record `v`, or an error if it isn't one.
fn record(v: &Value) -> Result<&Value, String> {
    match v.under() {
        r @ Value::Record(_) => Ok(r),
        // Go's unmarshaler's error.
        _ => Err("cannot unmarshal value into Go struct".into()),
    }
}

impl FromValue for VersionResponse {
    fn from_value(v: &Value) -> Result<Self, String> {
        let v = record(v)?;
        Ok(VersionResponse {
            version: get_string(v, "version")?,
        })
    }
}

impl FromValue for CommitResponse {
    fn from_value(v: &Value) -> Result<Self, String> {
        let v = record(v)?;
        Ok(CommitResponse {
            commit: get_uuid(v, "commit")?,
            warnings: get_vec(v, "warnings", string_of)?,
        })
    }
}

impl FromValue for VacateResponse {
    fn from_value(v: &Value) -> Result<Self, String> {
        let v = record(v)?;
        Ok(VacateResponse {
            commit_ids: get_vec(v, "commit_ids", uuid_of)?,
        })
    }
}

impl FromValue for VacuumResponse {
    fn from_value(v: &Value) -> Result<Self, String> {
        let v = record(v)?;
        Ok(VacuumResponse {
            object_ids: get_vec(v, "object_ids", uuid_of)?,
        })
    }
}

impl FromValue for AuthIdentityResponse {
    fn from_value(v: &Value) -> Result<Self, String> {
        let v = record(v)?;
        Ok(AuthIdentityResponse {
            tenant_id: get_string(v, "tenant_id")?,
            user_id: get_string(v, "user_id")?,
        })
    }
}

impl FromValue for AuthMethodAuth0Details {
    fn from_value(v: &Value) -> Result<Self, String> {
        let v = record(v)?;
        Ok(AuthMethodAuth0Details {
            audience: get_string(v, "audience")?,
            client_id: get_string(v, "client_id")?,
            domain: get_string(v, "domain")?,
        })
    }
}

impl FromValue for AuthMethodResponse {
    fn from_value(v: &Value) -> Result<Self, String> {
        let v = record(v)?;
        Ok(AuthMethodResponse {
            kind: get_string(v, "kind")?,
            auth0: field(v, "auth0")
                .map(AuthMethodAuth0Details::from_value)
                .transpose()?,
        })
    }
}

impl FromValue for EventBranchCommit {
    fn from_value(v: &Value) -> Result<Self, String> {
        let v = record(v)?;
        Ok(EventBranchCommit {
            commit_id: get_uuid(v, "commit_id")?,
            table_id: get_uuid(v, "table_id")?,
            branch: get_string(v, "branch")?,
            parent: get_string(v, "parent")?,
        })
    }
}

impl FromValue for EventTable {
    fn from_value(v: &Value) -> Result<Self, String> {
        let v = record(v)?;
        Ok(EventTable {
            table_id: get_uuid(v, "table_id")?,
        })
    }
}

impl FromValue for EventBranch {
    fn from_value(v: &Value) -> Result<Self, String> {
        let v = record(v)?;
        Ok(EventBranch {
            table_id: get_uuid(v, "table_id")?,
            branch: get_string(v, "branch")?,
        })
    }
}

impl FromValue for QueryChannelSet {
    fn from_value(v: &Value) -> Result<Self, String> {
        Ok(QueryChannelSet {
            channel: get_string(record(v)?, "channel")?,
        })
    }
}

impl FromValue for QueryChannelEnd {
    fn from_value(v: &Value) -> Result<Self, String> {
        Ok(QueryChannelEnd {
            channel: get_string(record(v)?, "channel")?,
        })
    }
}

impl FromValue for QueryError {
    fn from_value(v: &Value) -> Result<Self, String> {
        Ok(QueryError {
            error: get_string(record(v)?, "error")?,
        })
    }
}

impl FromValue for QueryWarning {
    fn from_value(v: &Value) -> Result<Self, String> {
        Ok(QueryWarning {
            warning: get_string(record(v)?, "warning")?,
        })
    }
}

impl FromValue for QueryStats {
    fn from_value(v: &Value) -> Result<Self, String> {
        let v = record(v)?;
        let mut vals = [0i64; 10];
        if let Some(p) = field(v, "Progress") {
            let p = record(p)?;
            for (i, f) in PROGRESS_FIELDS.iter().enumerate() {
                vals[i] = get_i64(p, f)?;
            }
        }
        Ok(QueryStats {
            start_time: get_i64(v, "start_time")?,
            update_time: get_i64(v, "update_time")?,
            progress: progress_from(vals),
        })
    }
}

// The request bodies, which the service decodes (Go's handlers unmarshal
// them with super.Unmarshal).

impl FromValue for QueryRequest {
    fn from_value(v: &Value) -> Result<Self, String> {
        let v = record(v)?;
        Ok(QueryRequest {
            query: get_string(v, "query")?,
            args: field(v, "args")
                .map(|_| get_vec(v, "args", string_of))
                .transpose()?,
            packages: get_records(v, "packages")?,
        })
    }
}

impl FromValue for QueryPackage {
    fn from_value(v: &Value) -> Result<Self, String> {
        let v = record(v)?;
        Ok(QueryPackage {
            name: get_string(v, "name")?,
            scope: get_string(v, "scope")?,
            version: get_string(v, "version")?,
            imports: get_vec(v, "imports", as_i64)?,
            files: get_records(v, "files")?,
        })
    }
}

impl FromValue for QueryPackageFile {
    fn from_value(v: &Value) -> Result<Self, String> {
        let v = record(v)?;
        Ok(QueryPackageFile {
            name: get_string(v, "name")?,
            text: get_string(v, "text")?,
        })
    }
}

/// The records of the array `name`, empty if it's missing or null.
fn get_records<T: FromValue>(v: &Value, name: &str) -> Result<Vec<T>, String> {
    match field(v, name).map(Value::under) {
        None => Ok(Vec::new()),
        Some(Value::Array(_, vals)) => vals.iter().map(T::from_value).collect(),
        Some(other) => Err(mismatch(name, "array", other)),
    }
}

impl FromValue for TablePostRequest {
    fn from_value(v: &Value) -> Result<Self, String> {
        let v = record(v)?;
        let sort_keys = match field(v, "sort_keys").map(Value::under) {
            None => Vec::new(),
            Some(Value::Array(_, keys)) => keys
                .iter()
                .map(sort_key_of)
                .collect::<Result<Vec<_>, _>>()?,
            Some(other) => return Err(mismatch("sort_keys", "array", other)),
        };
        Ok(TablePostRequest {
            name: get_string(v, "name")?,
            sort_keys,
            object_cap: get_u64(v, "object_cap")?,
            frame_cap: get_u64(v, "frame_cap")?,
            typ: get_string(v, "type")?,
            sql: get_bool(v, "sql")?,
        })
    }
}

/// An `order.SortKey` record: `{order:"asc"|"desc",path:[string]}`.
fn sort_key_of(v: &Value) -> Result<SortKey, String> {
    let v = record(v)?;
    // Go's order.Which is a string unmarshaled as is; only "desc" sorts
    // down.
    let order = match get_string(v, "order")?.as_str() {
        "desc" => superdb_dag::Which::Desc,
        _ => superdb_dag::Which::Asc,
    };
    Ok(SortKey::new(order, get_vec(v, "path", string_of)?))
}

impl FromValue for TablePutRequest {
    fn from_value(v: &Value) -> Result<Self, String> {
        Ok(TablePutRequest {
            name: get_string(record(v)?, "name")?,
        })
    }
}

impl FromValue for BranchPostRequest {
    fn from_value(v: &Value) -> Result<Self, String> {
        let v = record(v)?;
        Ok(BranchPostRequest {
            name: get_string(v, "name")?,
            commit: get_string(v, "commit")?,
        })
    }
}

impl FromValue for CompactRequest {
    fn from_value(v: &Value) -> Result<Self, String> {
        Ok(CompactRequest {
            object_ids: get_vec(record(v)?, "object_ids", uuid_of)?,
        })
    }
}

impl FromValue for DeleteRequest {
    fn from_value(v: &Value) -> Result<Self, String> {
        let v = record(v)?;
        Ok(DeleteRequest {
            object_ids: get_vec(v, "object_ids", string_of)?,
            where_: get_string(v, "where")?,
        })
    }
}

/// The scope and name of a value's named type, if it has one.
pub(crate) fn type_name(v: &Value) -> Option<(&str, &str)> {
    match v {
        Value::Named(n, _) => Some((n.scope(), n.name())),
        _ => None,
    }
}

/// Whether a named type's scope and name are those of the Go type `go`,
/// whose types are in `scope`, or `go` is its name and it's global, as those
/// of control messages, events and the commits of a log are.
pub(crate) fn binds((s, name): (&str, &str), scope: &str, go: &str) -> bool {
    name == go && (s == scope || s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_package_file_names() {
        let dir = Path::new("x").join("geo");
        let file = |elems: &[&str]| {
            let path = elems.iter().fold(dir.clone(), |p, e| p.join(e));
            parser::PackageFile {
                name: path.to_string_lossy().into_owned(),
                text: "const A = 1".into(),
            }
        };
        let geo = parser::Package {
            name: "geo".into(),
            dir: dir.to_string_lossy().into_owned(),
            files: vec![file(&["src", "a.spq"]), file(&["..", "secret", "b.spq"])],
            ..Default::default()
        };
        let mut bundle = parser::Bundle::default();
        bundle.packages.insert("geo".into(), geo);
        let mut ast = parser::parse_text("import geo values 1").unwrap();
        parser::link(&mut ast, &bundle).unwrap();
        let pkgs = query_packages(&ast);
        let names: Vec<_> = pkgs[0].files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["src/a.spq", "b.spq"]);
    }

    #[test]
    fn media_types() {
        assert_eq!(media_type_to_format("", "sup").unwrap(), "sup");
        assert_eq!(media_type_to_format("  ", "sup").unwrap(), "sup");
        assert_eq!(media_type_to_format("*/*", "json").unwrap(), "json");
        assert_eq!(media_type_to_format(MEDIA_TYPE_BSUP, "").unwrap(), "bsup");
        assert_eq!(
            media_type_to_format("Application/X-SUP; charset=utf-8", "").unwrap(),
            "sup"
        );
        // Invalid parameters are ignored, as Go's ErrInvalidMediaParameter.
        assert_eq!(
            media_type_to_format("application/json; charset", "").unwrap(),
            "json"
        );
        assert_eq!(
            media_type_to_format("text/plain", "")
                .unwrap_err()
                .to_string(),
            "unsupported MIME type: text/plain"
        );
        assert_eq!(
            media_type_to_format("application/x-www-form-urlencoded", "").unwrap_err(),
            MediaTypeError::Unsupported("application/x-www-form-urlencoded".into())
        );
        assert_eq!(
            media_type_to_format("application", "").unwrap_err(),
            MediaTypeError::Unsupported("application".into())
        );
        for (s, err) in [
            ("/json", "mime: no media type"),
            ("a b", "mime: expected slash after first token"),
            ("a/", "mime: expected token after slash"),
            ("a/b c", "mime: unexpected content after media subtype"),
            ("a/b; x=1; X=2", "mime: duplicate parameter name"),
        ] {
            assert_eq!(
                media_type_to_format(s, "").unwrap_err(),
                MediaTypeError::Invalid(err.into()),
                "{s}"
            );
        }
        for f in [
            "arrows", "bsup", "csv", "json", "line", "ndjson", "parquet", "sup", "tsv", "zeek",
        ] {
            let mt = format_to_media_type(f).unwrap();
            assert_eq!(media_type_to_format(mt, "").unwrap(), f);
        }
        assert_eq!(
            format_to_media_type("x").unwrap_err(),
            "unknown format type: x"
        );
    }

    #[test]
    fn marshal_table_post() {
        let sctx = superdb::Context::new();
        let mut m = Marshaler::new(&sctx);
        m.decorate(superdb::marshal::TypeStyle::Scoped);
        let req = TablePostRequest {
            name: "t".into(),
            sort_keys: vec![SortKey::new(superdb_dag::Which::Desc, vec!["a".into()])],
            object_cap: 1,
            frame_cap: 2,
            typ: String::new(),
            sql: false,
        };
        let v = m.marshal(&req).unwrap();
        assert_eq!(
            superdb::sup::Formatter::new().format(&v),
            r#"scope order="superdb.ai/order"
scope field="superdb.ai/pkg/field"
scope api="superdb.ai/api"
type order.Which=string
type field.Path=[string]
type order.SortKey={order:order.Which,path:field.Path}
type order.SortKeys=[order.SortKey]
type api.TablePostRequest={name:string,sort_keys:order.SortKeys,object_cap:uint64,frame_cap:uint64,type:string,sql:bool}
{name:"t",sort_keys:[{order:"desc",path:["a"]}],object_cap:1,frame_cap:2,type:"",sql:false}::api.TablePostRequest"#
        );
    }

    #[test]
    fn binds_names() {
        const COMMITS: &str = "superdb.ai/db/commits";
        assert!(binds(("", "Commit"), COMMITS, "Commit"));
        assert!(binds((COMMITS, "Commit"), COMMITS, "Commit"));
        assert!(!binds(("superdb.ai/db/data", "Commit"), COMMITS, "Commit"));
        assert!(!binds((COMMITS, "Add"), COMMITS, "Commit"));
    }

    #[test]
    fn errors_from_json() {
        let e: Error = serde_json::from_str(
            r#"{"type":"Error","kind":"invalid operation","error":"bad","compilation_errors":[{"Msg":"m","Pos":5,"End":-1}]}"#,
        )
        .unwrap();
        assert_eq!(e.to_string(), "bad");
        assert_eq!(
            e.compilation_errors,
            vec![CompilationError {
                msg: "m".into(),
                pos: 5,
                end: -1
            }]
        );
    }
}

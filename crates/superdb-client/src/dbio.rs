//! The `db` output format (Go's `sio/dbio`), with which `super db ls`,
//! `super db log` and `-f db` show the database's own values: tables,
//! branches, commits and data objects, in lines for people rather than as
//! values.
//!
//! A value is shown in this format if its named type is one of the
//! database's (as Go's unmarshaler binds them: `Config`, `tables.Config`
//! or `github.com/superdb/super/db/tables.Config`, and so on) and decodes
//! as one; any other value is written as SUP.

use std::collections::HashMap;
use std::io::Write;

use superdb::{Type, Value};
use superdb_dag::Uuid;

use crate::api::{
    binds, field, get_bool, get_i64, get_string, get_u64, get_uuid, get_vec, string_of, type_name,
};
use crate::client::parse_id;

const TABLES: &str = "github.com/superdb/super/db/tables";
const DB: &str = "github.com/superdb/super/db";
const COMMITS: &str = "github.com/superdb/super/db/commits";
const DATA: &str = "github.com/superdb/super/db/data";

/// The options of a [`Writer`] (Go's `dbio.WriterOpts`, with the color
/// setting Go takes from the global `color.Enabled`).
#[derive(Clone, Debug, Default)]
pub struct WriterOpts {
    /// The branch name or commit ID of HEAD, which is marked.
    pub head: String,
    /// Colors the output with terminal escapes.
    pub color: bool,
}

/// Writes values in the `db` format (Go's `dbio.Writer`).
pub struct Writer<W: Write> {
    writer: W,
    sup: superdb::sup::Formatter,
    /// The branches whose tips are at each commit.
    branches: HashMap<Uuid, Vec<String>>,
    width: usize,
    colors: ColorStack,
    head_id: Uuid,
    head_name: String,
}

impl<W: Write> Writer<W> {
    /// Go's `NewWriter`.  If `opts.head` is a commit ID, HEAD is detached
    /// at that commit; otherwise it's the branch of that name.
    pub fn new(w: W, opts: WriterOpts) -> Writer<W> {
        let (head_id, head_name) = match parse_id(&opts.head) {
            Ok(id) => (id, String::new()),
            Err(_) => (Uuid::default(), opts.head),
        };
        Writer {
            writer: w,
            sup: superdb::sup::Formatter::new(),
            branches: HashMap::new(),
            width: 80,
            colors: ColorStack::new(opts.color),
            head_id,
            head_name,
        }
    }

    /// Returns the underlying writer.
    pub fn into_inner(self) -> W {
        self.writer
    }

    fn format(&mut self, val: &Value) -> Option<String> {
        let name = type_name(val)?;
        let mut b = String::new();
        if binds(name, TABLES, "Config") {
            format_table_config(&mut b, val).ok()?;
        } else if binds(name, DB, "BranchMeta") {
            self.format_branch_meta(&mut b, val).ok()?;
        } else if binds(name, DATA, "Object") {
            format_data_object(&mut b, val, 0).ok()?;
        } else if binds(name, DATA, "Partition") {
            // Go's switch has a case for data.Partition, but its
            // unmarshaler makes a *data.Partition, so Go writes "database
            // format: unknown type: *data.Partition" (port/DIVERGENCES.md).
            format_partition(&mut b, val).ok()?;
        } else if binds(name, COMMITS, "Commit") {
            self.format_commit(&mut b, val).ok()?;
        } else if binds(name, DB, "BranchTip") {
            let name = get_string(val, "Name").ok()?;
            let commit = get_uuid(val, "Commit").ok()?;
            self.branches.entry(commit).or_default().push(name);
        } else if binds(name, COMMITS, "Add") || binds(name, COMMITS, "Delete") {
            // Go keeps a commit's actions but shows none of them.
            if !matches!(val.under(), Value::Record(_)) {
                return None;
            }
        } else {
            return None;
        }
        Some(b)
    }

    fn format_branch_meta(&mut self, b: &mut String, p: &Value) -> Result<(), String> {
        let table = field(p, "table").cloned().unwrap_or(Value::Null);
        let branch = field(p, "branch").cloned().unwrap_or(Value::Null);
        let table_name = get_string(&table, "name")?;
        let branch_name = get_string(&branch, "name")?;
        let commit = get_uuid(&branch, "commit")?;
        b.push_str(&table_name);
        b.push('@');
        b.push_str(&branch_name);
        b.push(' ');
        self.colors.start(b, GRAY_YELLOW);
        b.push_str("commit ");
        b.push_str(&commit.to_string());
        if self.head_id == commit || self.head_name == branch_name {
            b.push_str(" (");
            self.colors.start(b, TURQUOISE);
            b.push_str(&self.colors.embolden("HEAD"));
            self.colors.end(b);
            b.push(')');
        }
        self.colors.end(b);
        b.push('\n');
        Ok(())
    }

    fn format_commit(&mut self, b: &mut String, commit: &Value) -> Result<(), String> {
        let id = get_uuid(commit, "id")?;
        let author = get_string(commit, "author")?;
        let date = get_i64(commit, "date")?;
        let message = get_string(commit, "message")?;
        let branches = self.branches.get(&id).cloned().unwrap_or_default();
        self.colors.start(b, GRAY_YELLOW);
        b.push_str("commit ");
        b.push_str(&id.to_string());
        if !branches.is_empty() {
            b.push_str(" (");
            for (k, name) in branches.iter().enumerate() {
                if k != 0 {
                    b.push_str(", ");
                }
                if *name == self.head_name {
                    self.colors.start(b, TURQUOISE);
                    b.push_str(&self.colors.embolden("HEAD -> "));
                    self.colors.end(b);
                }
                self.colors.start(b, GREEN);
                b.push_str(name);
                self.colors.end(b);
            }
            b.push(')');
        } else if id == self.head_id {
            b.push_str(" (");
            self.colors.start(b, BLUE);
            b.push_str("HEAD");
            self.colors.end(b);
            b.push(')');
        }
        self.colors.end(b);
        b.push_str("\nAuthor: ");
        b.push_str(&author);
        b.push_str("\nDate:   ");
        b.push_str(&format_rfc3339(date));
        b.push_str("\n\n");
        if !message.is_empty() {
            let s = format_paragraph(&message, "    ", self.width);
            b.push_str(s.trim_end_matches([' ', '\n']));
            b.push_str("\n\n");
        }
        Ok(())
    }
}

impl<W: Write + Send> superdb_sio::Writer for Writer<W> {
    /// Go's `Write`: a database value in its format, any other as SUP.
    fn write(&mut self, val: &Value) -> Result<(), superdb_sio::Error> {
        match self.format(val) {
            Some(s) => self.writer.write_all(s.as_bytes())?,
            None => {
                let s = self.sup.format(val);
                self.writer.write_all(s.as_bytes())?;
                self.writer.write_all(b"\n")?;
            }
        }
        Ok(())
    }

    fn close(&mut self) -> Result<(), superdb_sio::Error> {
        self.writer.flush()?;
        Ok(())
    }
}

/// Go's `formatTableConfig`.
fn format_table_config(b: &mut String, p: &Value) -> Result<(), String> {
    let name = get_string(p, "name")?;
    let id = get_uuid(p, "id")?;
    let object_cap = get_u64(p, "objectcap")?;
    let frame_cap = get_u64(p, "framecap")?;
    let sql = get_bool(p, "sql")?;
    let typ = match field(p, "type").map(Value::under) {
        None => Vec::new(),
        Some(Value::Bytes(t)) => t.clone(),
        Some(_) => return Err("type isn't bytes".into()),
    };
    let sort_keys = match field(p, "sortkeys").map(Value::under) {
        None => Vec::new(),
        Some(Value::Array(_, keys)) => keys.clone(),
        Some(_) => return Err("sortkeys isn't an array".into()),
    };
    b.push_str(&name);
    b.push(' ');
    b.push_str(&id.to_string());
    match sort_keys.first() {
        Some(key) => {
            let path = get_vec(key, "path", string_of)?;
            let order = get_string(key, "order")?;
            b.push_str(" key ");
            if path.is_empty() {
                b.push_str("this");
            } else {
                b.push_str(&path_string(&path));
            }
            b.push_str(" order ");
            b.push_str(&order);
        }
        None => b.push_str(" unsorted"),
    }
    b.push_str(" objectcap ");
    b.push_str(&object_cap.to_string());
    b.push_str(" framecap ");
    b.push_str(&frame_cap.to_string());
    if !typ.is_empty()
        && let Ok(t) = superdb::Context::new().lookup_by_value(&typ)
    {
        match t.under() {
            Type::Record(rec) if sql => {
                b.push_str(" columns ");
                b.push_str(&format_columns(rec));
            }
            _ => {
                b.push_str(" type ");
                b.push_str(&superdb::sup::format_type(&t));
            }
        }
    }
    b.push('\n');
    Ok(())
}

/// Go's `field.Path.String`: the elements joined by dots, with `this` for
/// an empty path.
fn path_string(path: &[String]) -> String {
    if path.is_empty() {
        "this".into()
    } else {
        path.join(".")
    }
}

/// Go's `formatColumns`: the type of a SQL table as its column
/// definitions, e.g., `(a int64 not null, b string)`.
fn format_columns(fields: &[superdb::Field]) -> String {
    let cols: Vec<String> = fields
        .iter()
        .map(|f| {
            let mut col = superdb::sup::quoted_name(&f.name) + " ";
            match &f.ty {
                Type::Union(members) if members.contains(&Type::NULL) => {
                    let types: Vec<String> = members
                        .iter()
                        .filter(|t| **t != Type::NULL)
                        .map(superdb::sup::format_type)
                        .collect();
                    col.push_str(&types.join("|"));
                }
                t => {
                    col.push_str(&superdb::sup::format_type(t));
                    col.push_str(" not null");
                }
            }
            col
        })
        .collect();
    format!("({})", cols.join(", "))
}

/// Go's `formatDataObject` with no prefix.  A key that is missing is
/// absent from the object once defused (as Go's writer is, behind a
/// defuser), so an absent `min` or `max` is missing, which Go prints.
fn format_data_object(b: &mut String, object: &Value, indent: usize) -> Result<(), String> {
    let id = get_uuid(object, "id")?;
    let size = get_i64(object, "size")?;
    let count = get_u64(object, "count")?;
    let min = field(object, "min").cloned().unwrap_or(Value::Missing);
    let max = field(object, "max").cloned().unwrap_or(Value::Missing);
    let tab = " ".repeat(indent);
    b.push_str(&tab);
    b.push_str(&id.to_string());
    b.push_str(&format!(" {} bytes {count} records", abbrev_bytes(size)));
    b.push_str("\n  ");
    b.push_str(&tab);
    b.push_str(" min ");
    b.push_str(&superdb::sup::format_value(&min));
    b.push_str(" max ");
    b.push_str(&superdb::sup::format_value(&max));
    b.push('\n');
    Ok(())
}

/// Go's `formatPartition`.
fn format_partition(b: &mut String, p: &Value) -> Result<(), String> {
    let min = field(p, "min").cloned().unwrap_or(Value::Missing);
    let max = field(p, "max").cloned().unwrap_or(Value::Missing);
    let objects = match field(p, "objects").map(Value::under) {
        None => Vec::new(),
        Some(Value::Array(_, objs)) => objs.clone(),
        Some(_) => return Err("objects isn't an array".into()),
    };
    let mut out = String::new();
    out.push_str("min ");
    out.push_str(&superdb::sup::format_value(&min));
    out.push_str(" max ");
    out.push_str(&superdb::sup::format_value(&max));
    out.push('\n');
    for o in &objects {
        format_data_object(&mut out, o, 2)?;
    }
    b.push_str(&out);
    Ok(())
}

/// Go's `units.Bytes.Abbrev`, in decimal units.
pub fn abbrev_bytes(v: i64) -> String {
    const KB: i64 = 1000;
    const MB: i64 = 1000 * KB;
    const GB: i64 = 1000 * MB;
    const PB: i64 = 1000 * 1000 * GB;
    let format = |suffix: &str, unit: i64| {
        let amt = v / unit;
        if amt * unit == v {
            format!("{amt}{suffix}")
        } else {
            format!("{:.2}{suffix}", v as f64 / unit as f64)
        }
    };
    if v >= PB {
        format("PB", PB)
    } else if v >= GB {
        format("GB", GB)
    } else if v >= MB {
        format("MB", MB)
    } else if v >= 10 * KB {
        format("KB", KB)
    } else {
        format("B", 1)
    }
}

/// Go's `nano.Ts.String`: RFC 3339 in UTC without fractional seconds.
pub fn format_rfc3339(ts: i64) -> String {
    let secs = ts.div_euclid(1_000_000_000) * 1_000_000_000;
    superdb::sup::format_value(&Value::Timestamp(secs))
}

/// Go's `charm.FormatParagraph`: each paragraph of `body` wrapped to
/// `width` and indented by `tab`.
pub fn format_paragraph(body: &str, tab: &str, width: usize) -> String {
    let chunks: Vec<String> = body
        .split("\n\n")
        .map(|p| wrap(go_trim_space(p), width).replace('\n', &format!("\n{tab}")))
        .collect();
    let body = chunks.join(&format!("\n\n{tab}"));
    let body = body.trim_end_matches([' ', '\t', '\n']);
    format!("{tab}{body}\n\n")
}

/// Go's `strings.TrimSpace`.
fn go_trim_space(s: &str) -> &str {
    s.trim_matches(|c: char| {
        matches!(
            c,
            '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{85}' | '\u{A0}'
        ) || (c > '\u{FF}' && c.is_whitespace())
    })
}

/// The penalty of a line longer than the limit (kr/text's
/// `defaultPenalty`).
const PENALTY: i64 = 100_000;

/// `github.com/kr/text.Wrap`: `s` broken into lines of at most `lim` bytes
/// with minimal raggedness.
fn wrap(s: &str, lim: usize) -> String {
    let s = go_trim_space(s).replace('\n', " ");
    let words: Vec<&str> = s.split(' ').collect();
    wrap_words(&words, 1, lim as i64, PENALTY)
        .iter()
        .map(|line| line.join(" "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// kr/text's `WrapWords`: splits `words` into lines with minimal
/// raggedness, the sum over lines of the square of the difference between
/// the line's length and `lim`, with `pen` added for each line longer than
/// `lim`.  The last line costs nothing.
fn wrap_words<'a>(words: &[&'a str], spc: i64, lim: i64, pen: i64) -> Vec<Vec<&'a str>> {
    let n = words.len();
    let mut length = vec![vec![0i64; n]; n];
    for i in 0..n {
        length[i][i] = words[i].len() as i64;
        for j in i + 1..n {
            length[i][j] = length[i][j - 1] + spc + words[j].len() as i64;
        }
    }
    let mut nbrk = vec![0usize; n];
    let mut cost = vec![i64::from(i32::MAX); n];
    for i in (0..n).rev() {
        if length[i][n - 1] <= lim || i == n - 1 {
            cost[i] = 0;
            nbrk[i] = n;
        } else {
            for j in i + 1..n {
                let d = lim - length[i][j - 1];
                let mut c = d * d + cost[j];
                if length[i][j - 1] > lim {
                    c += pen;
                }
                if c < cost[i] {
                    cost[i] = c;
                    nbrk[i] = j;
                }
            }
        }
    }
    let mut lines = Vec::new();
    let mut i = 0;
    while i < n {
        lines.push(words[i..nbrk[i]].to_vec());
        i = nbrk[i];
    }
    lines
}

/// Go's `color.Code`s used here.
type Code = i32;
const RESET: Code = -1;
const BOLD: Code = -2;
const GREEN: Code = 2;
const GRAY_YELLOW: Code = 3;
const BLUE: Code = 4;
const TURQUOISE: Code = 31;

fn code_string(code: Code) -> String {
    match code {
        RESET => "\u{1b}[0m".into(),
        BOLD => "\u{1b}[1m".into(),
        c => format!("\u{1b}[38;5;{c}m"),
    }
}

/// Go's `color.Stack`, which nests colors when they're enabled.
struct ColorStack {
    enabled: bool,
    stack: Vec<Code>,
}

impl ColorStack {
    fn new(enabled: bool) -> ColorStack {
        ColorStack {
            enabled,
            stack: Vec::new(),
        }
    }

    fn start(&mut self, b: &mut String, code: Code) {
        if self.enabled {
            self.stack.push(code);
            b.push_str(&code_string(code));
        }
    }

    fn end(&mut self, b: &mut String) {
        if !self.enabled {
            return;
        }
        let n = self.stack.len();
        if n == 1 {
            self.stack.clear();
            b.push_str(&code_string(RESET));
            return;
        }
        let tos = self.stack[n - 1];
        let next = self.stack[n - 2];
        self.stack.pop();
        if tos != next {
            b.push_str(&code_string(next));
        }
    }

    /// Go's `color.Embolden`.
    fn embolden(&self, s: &str) -> String {
        if self.enabled {
            format!("{}{s}{}", code_string(BOLD), code_string(RESET))
        } else {
            s.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use superdb_sio::Writer as _;

    use super::*;

    fn write(head: &str, sup: &str) -> String {
        let sctx = superdb::Context::new();
        let mut w = Writer::new(
            Vec::new(),
            WriterOpts {
                head: head.into(),
                color: false,
            },
        );
        for v in superdb::sup::Reader::new(&sctx, sup.as_bytes()) {
            w.write(&v.unwrap()).unwrap();
        }
        w.close().unwrap();
        String::from_utf8(w.into_inner()).unwrap()
    }

    /// Go's output for the values of a lake (from `super db ls`, `log`
    /// and `-f db` on objects).
    #[test]
    fn formats_like_go() {
        let tables = r#"
type "order.Which" = string
type "field.Path" = [string]
type "order.SortKey" = {order: "order.Which", path: "field.Path"}
type "order.SortKeys" = ["order.SortKey"]
type "tables.Config" = {ts: timestamp, name: string, id: uuid, sortkeys: "order.SortKeys", objectcap: uint64, framecap: uint64, type: bytes, sql: bool}
{ts: 2026-12-16T17:22:32.664648Z, name: "p1", id: 01a27fe0-8e58-7a6a-bb3a-c5942b48a228, sortkeys: [{order: "desc", path: ["a"]}], objectcap: 1048576, framecap: 20000, type: 0x, sql: false}::tables.Config
{ts: 2026-12-16T17:22:32.762754Z, name: "p2", id: 01a27fe0-8eba-7c18-be8d-8c64f1871ab1, sortkeys: [], objectcap: 1048576, framecap: 20000, type: 0x, sql: false}::tables.Config
"#;
        assert_eq!(
            write("", tables),
            "p1 01a27fe0-8e58-7a6a-bb3a-c5942b48a228 key a order desc objectcap 1048576 framecap 20000\n\
             p2 01a27fe0-8eba-7c18-be8d-8c64f1871ab1 unsorted objectcap 1048576 framecap 20000\n"
        );

        let branches = r#"
type "branches.Config" = {ts: timestamp, name: string, commit: uuid}
type "tables.Config" = {ts: timestamp, name: string, id: uuid, sortkeys: [{order:string,path:[string]}], objectcap: uint64, framecap: uint64, type: bytes, sql: bool}
type "db.BranchMeta" = {table: "tables.Config", branch: "branches.Config"}
{table: {ts: 2026-12-16T17:22:32.664648Z, name: "p1", id: 01a27fe0-8e58-7a6a-bb3a-c5942b48a228, sortkeys: [], objectcap: 1, framecap: 2, type: 0x, sql: false}, branch: {ts: 2026-12-16T17:22:32.665622Z, name: "main", commit: 01a27fe0-8e96-7b12-acb2-d12abdb9fd36}}::db.BranchMeta
{table: {ts: 2026-12-16T17:22:32.664648Z, name: "p1", id: 01a27fe0-8e58-7a6a-bb3a-c5942b48a228, sortkeys: [], objectcap: 1, framecap: 2, type: 0x, sql: false}, branch: {ts: 2026-12-16T17:22:32.787796Z, name: "dev", commit: 01a27fe0-8e96-7b12-acb2-d12abdb9fd36}}::db.BranchMeta
"#;
        assert_eq!(
            write("main", branches),
            "p1@main commit 01a27fe0-8e96-7b12-acb2-d12abdb9fd36 (HEAD)\n\
             p1@dev commit 01a27fe0-8e96-7b12-acb2-d12abdb9fd36\n"
        );

        let log = r#"
type "db.BranchTip" = {Name: string, Commit: uuid}
{Name: "main", Commit: 01a27fe0-8e96-7b12-acb2-d12abdb9fd36}::db.BranchTip
{Name: "dev", Commit: 01a27fe0-8e96-7b12-acb2-d12abdb9fd36}::db.BranchTip
type Commit = {id: uuid, parent: uuid, retries: uint8, author: string, date: timestamp, message: string, meta: super(all)}
{id: 01a27fe0-8e96-7b12-acb2-d12abdb9fd36, parent: 00000000-0000-0000-0000-000000000000, retries: 0, author: "mccanne@bridge.local", date: 2026-12-16T17:22:32.726695Z, message: "hello world", meta: null::any}::Commit
{id: 01a27fe0-8e96-7b12-acb2-d12abdb9fd37, parent: 00000000-0000-0000-0000-000000000000, retries: 0, author: "a", date: 2026-12-16T17:22:32Z, message: "", meta: null::any}::Commit
"#;
        assert_eq!(
            write("main", log),
            "commit 01a27fe0-8e96-7b12-acb2-d12abdb9fd36 (HEAD -> main, dev)\n\
             Author: mccanne@bridge.local\n\
             Date:   2026-12-16T17:22:32Z\n\
             \n    hello world\n\n\
             commit 01a27fe0-8e96-7b12-acb2-d12abdb9fd37\n\
             Author: a\n\
             Date:   2026-12-16T17:22:32Z\n\n"
        );
        // A detached HEAD.
        assert!(
            write("01a27fe0-8e96-7b12-acb2-d12abdb9fd37", log)
                .contains("commit 01a27fe0-8e96-7b12-acb2-d12abdb9fd37 (HEAD)\n")
        );

        let objects = r#"
type "data.Object"={id:uuid,type:type,min:super(all),max:super(all),count:uint64,size:int64}
{id:01a27fe0-8e96-7441-b3d7-9894d171a4a4,type:<{a:int64}>,min:1::any,max:2::any,count:2,size:95}::data.Object
type "data.Partition"={min:super(all),max:super(all),objects:["data.Object"]}
{min:1::any,max:2::any,objects:[{id:01a27fe0-8e96-7441-b3d7-9894d171a4a4,type:<{a:int64}>,min:1::any,max:2::any,count:2,size:12340}]}::data.Partition
"#;
        assert_eq!(
            write("", objects),
            "01a27fe0-8e96-7441-b3d7-9894d171a4a4 95B bytes 2 records\n   min 1 max 2\n\
             min 1 max 2\n  01a27fe0-8e96-7441-b3d7-9894d171a4a4 12.34KB bytes 2 records\n     min 1 max 2\n"
        );

        // Actions show nothing; other values are SUP.
        let other = r#"
type "commits.Add"={commit:uuid,object:{id:uuid}}
{commit:01a27fe0-8e96-7b12-acb2-d12abdb9fd36,object:{id:01a27fe0-8e96-7441-b3d7-9894d171a4a4}}::commits.Add
1
{x:1}
type "tables.Config"={name:int64}
{name:1}::tables.Config
"#;
        assert_eq!(
            write("", other),
            "1\n{x:1}\ntype \"tables.Config\"={name:int64}\n{name:1}::tables.Config\n"
        );
    }

    #[test]
    fn sql_columns() {
        let sctx = superdb::Context::new();
        let t = superdb::sup::parse_type(&sctx, "{a:int64,\"b c\":string|null}").unwrap();
        let tv = superdb::encode_type_value(&t).unwrap();
        let v = Value::record([
            ("name", Value::String("s".into())),
            ("id", Value::Uuid([0; 16])),
            ("objectcap", Value::Uint64(1)),
            ("framecap", Value::Uint64(2)),
            ("type", Value::Bytes(tv)),
            ("sql", Value::Bool(true)),
        ]);
        let mut b = String::new();
        format_table_config(&mut b, &v).unwrap();
        assert_eq!(
            b,
            "s 00000000-0000-0000-0000-000000000000 unsorted objectcap 1 framecap 2 columns (a int64 not null, \"b c\" string)\n"
        );
        let v = Value::record([
            (
                "type",
                Value::Bytes(superdb::encode_type_value(&t).unwrap()),
            ),
            ("sql", Value::Bool(false)),
        ]);
        let mut b = String::new();
        format_table_config(&mut b, &v).unwrap();
        assert!(b.ends_with("type {a:int64,\"b c\":string|null}\n"), "{b}");
    }

    #[test]
    fn units() {
        // Go's TestBytesAbrrev.
        assert_eq!(abbrev_bytes(2), "2B");
        assert_eq!(abbrev_bytes(1234), "1234B");
        assert_eq!(abbrev_bytes(12340), "12.34KB");
        assert_eq!(abbrev_bytes(1_234_000), "1.23MB");
        assert_eq!(abbrev_bytes(1_234_000_000), "1.23GB");
        assert_eq!(abbrev_bytes(20_000), "20KB");
        assert_eq!(abbrev_bytes(3_000_000_000_000_000), "3PB");
    }

    #[test]
    fn paragraphs() {
        assert_eq!(
            format_paragraph("hello world", "    ", 80),
            "    hello world\n\n"
        );
        let long = "aaaa bbbb cccc dddd eeee ffff gggg";
        assert_eq!(
            format_paragraph(long, "  ", 10),
            "  aaaa bbbb\n  cccc dddd\n  eeee ffff\n  gggg\n\n"
        );
        assert_eq!(
            format_paragraph(" one\n\n two\nlines ", "> ", 80),
            "> one\n\n> two lines\n\n"
        );
    }

    #[test]
    fn colors() {
        let log = r#"type "db.BranchTip"={Name:string,Commit:uuid}
{Name:"main",Commit:01a27fe0-8e96-7b12-acb2-d12abdb9fd36}::db.BranchTip
type "commits.Commit"={id:uuid,author:string,date:timestamp,message:string}
{id:01a27fe0-8e96-7b12-acb2-d12abdb9fd36,author:"a",date:1970-01-01T00:00:00Z,message:""}::commits.Commit"#;
        let sctx = superdb::Context::new();
        let mut w = Writer::new(
            Vec::new(),
            WriterOpts {
                head: "main".into(),
                color: true,
            },
        );
        for v in superdb::sup::Reader::new(&sctx, log.as_bytes()) {
            w.write(&v.unwrap()).unwrap();
        }
        let out = String::from_utf8(w.into_inner()).unwrap();
        assert_eq!(
            out,
            "\u{1b}[38;5;3mcommit 01a27fe0-8e96-7b12-acb2-d12abdb9fd36 (\u{1b}[38;5;31m\u{1b}[1mHEAD -> \u{1b}[0m\u{1b}[38;5;3m\u{1b}[38;5;2mmain\u{1b}[38;5;3m)\u{1b}[0m\nAuthor: a\nDate:   1970-01-01T00:00:00Z\n\n"
        );
    }
}

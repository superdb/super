//! The errors of SQL that needs the columns of a table whose type isn't
//! known: why it isn't, and what to do about it.

use std::rc::Rc;

use superdb::Type;
use superdb_sio::anyio::read_format_from_path;

use super::Translator;
use super::schema::RelScope;
use super::sem::{self, Op};
use crate::filetype::{MAX_JSON_SCAN, Untyped};
use crate::{ast, parser};

/// Why the columns of a table aren't known.
#[derive(Clone, Debug, Default)]
pub enum Why {
    /// They depend on what the query computes, or nothing better is known.
    #[default]
    Computed,
    /// A database table with `-dynamic`.
    DynamicTable,
    File(File),
    /// The input's values, of this type, aren't records.
    NotRecords {
        source: Option<Source>,
        typ: Type,
    },
}

/// An input as a query names it.
#[derive(Clone, Debug)]
pub struct Source {
    /// A path or URL.
    path: String,
    format: String,
    delim: String,
}

/// A scan of an input whose type isn't known.
#[derive(Clone, Debug)]
pub struct File {
    /// None if the scan is of several files.
    source: Option<Source>,
    /// What `untyped` is about if the scan is of the files that match a glob
    /// in SQL (see [`Untyped::InGlob`]), and those files.
    glob: Option<(String, Vec<String>)>,
    untyped: Untyped,
    /// Whether the table is the scan alone.
    alone: bool,
}

/// What needs a table's columns.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Need<'a> {
    /// `*` or `table.*`, by the table.
    Star(&'a str),
    /// A name, as a path of identifiers.
    Name(&'a [String]),
    /// A column in a USING clause.
    Using(&'a str),
    /// The column aliases of a table alias.
    Aliases(&'a str),
}

/// An error in resolving a name or expanding `*` in a scope.
#[derive(Clone, Debug)]
pub enum ScopeError {
    Msg(String),
    /// A table's columns aren't known, which matters also to names without
    /// a table if the table is part of a join.
    Untyped {
        why: Rc<Why>,
        join: bool,
    },
}

impl From<String> for ScopeError {
    fn from(msg: String) -> ScopeError {
        ScopeError::Msg(msg)
    }
}

impl From<&str> for ScopeError {
    fn from(msg: &str) -> ScopeError {
        ScopeError::Msg(msg.into())
    }
}

impl ScopeError {
    pub fn in_join(self) -> ScopeError {
        match self {
            ScopeError::Untyped { why, .. } => ScopeError::Untyped { why, join: true },
            err => err,
        }
    }
}

impl Why {
    fn message(&self, need: Need, join: bool) -> String {
        if let Why::File(f) = self
            && let Untyped::Invalid(err) = &f.untyped
        {
            // As the query reports it when it reads the file.
            return match (&f.glob, &f.source) {
                (Some((name, _)), _) => format!("{name}: {err}"),
                (None, Some(s)) => format!("{}: {err}", s.path),
                (None, None) => err.clone(),
            };
        }
        let what = match need {
            Need::Star("") => "SELECT * needs".to_string(),
            Need::Star(table) => format!("SELECT {table}.* needs"),
            Need::Name(path) if join => format!("\"{}\" in a join needs", path.join(".")),
            Need::Name([table]) => format!("table name \"{table}\" needs"),
            Need::Name(path) => format!("table-qualified name \"{}\" needs", path.join(".")),
            Need::Using(col) => format!("\"{col}\" in a USING clause needs"),
            Need::Aliases(table) => format!("the column aliases of \"{table}\" need"),
        };
        format!("{what} to know the columns, and {}", self.clause())
    }

    /// Why the columns aren't known, to follow "and".
    fn clause(&self) -> String {
        let f = match self {
            Why::Computed => return "they aren't known until the query runs".into(),
            Why::DynamicTable => return "-dynamic says not to look for them".into(),
            Why::NotRecords { source, typ } => {
                let values = match source {
                    Some(s) => format!("the values of {}", s.name()),
                    None => "the input's values".into(),
                };
                let kind = match typ.under() {
                    Type::Array(_) => "are arrays, not records",
                    _ => "aren't records",
                };
                return format!("{values} {kind}");
            }
            Why::File(f) => f,
        };
        let path = match &f.glob {
            Some((name, _)) => name,
            None => f.source.as_ref().map_or("the input", Source::name),
        };
        match &f.untyped {
            Untyped::Big { size, gzipped } => {
                let size = human_size(*size);
                let size = if *gzipped {
                    format!("over {size} uncompressed")
                } else {
                    size
                };
                format!("finding them means reading all of {path} ({size}) first")
            }
            Untyped::Once | Untyped::NoTyper => {
                format!("finding them means reading all of {path} first")
            }
            Untyped::Complex => format!("the values of {path} have too many or too complex types"),
            Untyped::Pipe { .. } => "a pipe \"from\" doesn't look for them".into(),
            Untyped::Argument { .. } => "super doesn't look for them in file arguments".into(),
            Untyped::Expr { .. } => {
                "super doesn't look for them in a file that an expression names".into()
            }
            Untyped::Glob(pattern) => {
                format!("a pipe \"from\" doesn't look for them in the files that match {pattern}")
            }
            Untyped::BigTogether(size) => {
                let size = match size {
                    Some(size) => human_size(*size),
                    None => format!("over {} uncompressed", human_size(MAX_JSON_SCAN)),
                };
                format!(
                    "finding them means reading all of the files that match {path} ({size}) first"
                )
            }
            Untyped::ComplexTogether => {
                format!(
                    "the values of the files that match {path} have too many or too complex types"
                )
            }
            Untyped::InGlob { .. } => unreachable!("why_untyped takes it apart"),
            Untyped::Format(format) => format!("super doesn't look for them in {format} files"),
            Untyped::GzippedBsup => format!("{path} is gzipped, which hides its type"),
            Untyped::Dynamic => "-dynamic says not to look for them".into(),
            Untyped::Empty if f.source.is_none() && f.glob.is_none() => {
                "one of the inputs has no values to find them in".into()
            }
            Untyped::Empty if f.glob.is_some() => {
                format!("the files that match {path} have no values to find them in")
            }
            Untyped::Empty => format!("{path} has no values to find them in"),
            Untyped::Invalid(err) => err.clone(),
        }
    }
}

impl Source {
    fn is_stdin(&self) -> bool {
        superdb_sio::uri::input_path(&self.path) == "stdio:stdin"
    }

    /// The input as an error names it.
    fn name(&self) -> &str {
        if self.is_stdin() {
            return "standard input";
        }
        &self.path
    }

    /// The format if it isn't the one that the path implies.
    fn explicit_format(&self) -> Option<&str> {
        let implied = read_format_from_path(&self.path);
        Some(self.format.as_str()).filter(|f| !f.is_empty() && *f != implied)
    }

    /// The input as a `from` names it, if it has a name that can be read
    /// more than once.
    fn in_query(&self) -> Option<String> {
        if self.is_stdin() {
            return None;
        }
        let quoted = self.path.replace('\\', "\\\\").replace('\'', "\\'");
        let mut out = [self.path.clone(), format!("'{quoted}'")]
            .into_iter()
            .find(|text| names_path(text, &self.path))?;
        let mut args = Vec::new();
        if let Some(format) = self.explicit_format() {
            args.push(format!("format {format}"));
        }
        if !self.delim.is_empty() {
            args.push(format!("delim '{}'", self.delim));
        }
        if !args.is_empty() {
            out.push_str(&format!(" ({})", args.join(" ")));
        }
        Some(out)
    }
}

/// Reports whether `from` followed by `text` reads the input at `path`.
fn names_path(text: &str, path: &str) -> bool {
    if text.contains(char::is_control) {
        return false;
    }
    let Ok(ast) = parser::parse_text(&format!("from {text}")) else {
        return false;
    };
    matches!(ast.parsed().as_slice(), [ast::Op::FromOp(op)]
        if op.item.args.is_empty()
            && matches!(&op.item.source, ast::FromSource::Text(t) if t.text == path))
}

/// `name` as SQL names a column, or none if it can't be on one line.
fn sql_name(name: &str) -> Option<String> {
    if name.contains(char::is_control) {
        return None;
    }
    let is_name = |text: &String| {
        // A keyword is a name in some places and not in others.
        let query = format!("SELECT {text} FROM t WHERE {text}=1 GROUP BY {text}, {text}");
        let Ok(ast) = parser::parse_text(&query) else {
            return false;
        };
        let [ast::Op::SQLOp(op)] = ast.parsed().as_slice() else {
            return false;
        };
        let Some([col]) = sql_select(&op.body).map(|s| s.selection.args.as_slice()) else {
            return false;
        };
        match &col.expr {
            ast::Expr::IDExpr(id) => id.id.name == name && name != "this",
            ast::Expr::DoubleQuoteExpr(e) => e.text == name,
            _ => false,
        }
    };
    [name.to_string(), superdb::sup::quoted_string(name)]
        .into_iter()
        .find(is_name)
}

/// The SELECT that is all of `body`.
fn sql_select(body: &ast::SQLQueryBody) -> Option<&ast::SQLSelect> {
    match body {
        ast::SQLQueryBody::SQLSelect(s) => Some(s),
        ast::SQLQueryBody::SQLQuery(q)
            if q.with.is_none() && q.order_by.is_none() && q.limit.is_none() =>
        {
            sql_select(&q.body)
        }
        _ => None,
    }
}

/// Reports whether `query` is just `SELECT * FROM t`, so it's the same as
/// `from t` if the values of `t` are records.
pub fn is_bare_star(query: &ast::Seq) -> bool {
    let [ast::Op::SQLOp(op)] = query.as_slice() else {
        return false;
    };
    let Some(s) = sql_select(&op.body) else {
        return false;
    };
    let star = matches!(s.selection.args.as_slice(), [arg]
        if arg.label.is_none() && matches!(arg.expr, ast::Expr::StarExpr(_)));
    let table = matches!(&s.from, Some(ast::SQLTableExpr::SQLFromItem(f))
        if matches!(f.input, ast::SQLTableInput::FromItem(_))
            && f.ordinality.is_none()
            && f.alias.as_ref().is_none_or(|a| a.columns.is_empty()));
    star && table
        && !s.distinct
        && s.where_.is_none()
        && s.group_by.is_empty()
        && s.having.is_none()
}

fn format_help(fixes: &[(&str, String)]) -> String {
    if fixes.is_empty() {
        return String::new();
    }
    let width = fixes.iter().map(|(what, _)| what.len()).max().unwrap_or(0) + 1;
    let mut out = String::from("You can:");
    for (what, how) in fixes {
        let what = format!("{what}:");
        out.push_str(&format!("\n  {what:width$}   {how}"));
    }
    out
}

/// A size in bytes for people, in decimal units.
fn human_size(n: u64) -> String {
    let mut size = n as f64;
    let mut unit = "bytes";
    for u in ["KB", "MB", "GB", "TB", "PB"] {
        if size < 999.5 {
            break;
        }
        size /= 1000.0;
        unit = u;
    }
    if unit != "bytes" && size < 9.95 {
        let s = format!("{size:.1}");
        return format!("{} {unit}", s.strip_suffix(".0").unwrap_or(&s));
    }
    format!("{size:.0} {unit}")
}

/// `s` as a word of a shell command.
fn shell_word(s: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/');
    if !s.is_empty() && s.chars().all(plain) {
        return s.into();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// `path` as a file argument of a shell command.
fn file_arg(path: &str) -> String {
    if path.starts_with('-') {
        return shell_word(&format!("./{path}"));
    }
    shell_word(path)
}

/// Whether `paths` are regular files that aren't all empty, as `-static` needs
/// to find their type.
fn have_data(paths: &[String]) -> bool {
    let size = |p| {
        std::fs::metadata(p)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
    };
    let sizes: Option<Vec<u64>> = paths.iter().map(size).collect();
    sizes.is_some_and(|s| s.iter().any(|&n| n > 0))
}

impl Translator {
    /// Why the type `typ` of the table that `seq` produces has no columns
    /// that are known.
    pub fn why_untyped(&self, typ: Option<&Type>, seq: &sem::Seq) -> Why {
        let ops = sem::flat(seq);
        let Some((scan, rest)) = ops.split_first() else {
            return Why::Computed;
        };
        let source = match scan {
            Op::FileScan(s) if s.paths.len() == 1 => Some(Source {
                path: s.paths[0].clone(),
                format: s.formats.first().cloned().unwrap_or_default(),
                delim: s.delim.clone(),
            }),
            Op::HTTPScan(s) => Some(Source {
                path: s.url.clone(),
                format: s.format.clone(),
                delim: s.delim.clone(),
            }),
            _ => None,
        };
        let alone = rest.is_empty();
        if let Some(typ) = typ
            && !super::checker::has_unknown(typ)
        {
            return Why::NotRecords {
                source: source.filter(|_| alone),
                typ: typ.clone(),
            };
        }
        // A glob's scans are followed by a merge that combines them.
        let rest = match rest {
            [Op::Merge(m), rest @ ..] if m.exprs.is_empty() => rest,
            _ => rest,
        };
        // These ops output values of their input's type, so it's their
        // input whose type matters.
        if !rest.iter().all(|op| {
            matches!(
                op,
                Op::Filter(_)
                    | Op::Head(_)
                    | Op::Pass(_)
                    | Op::Skip(_)
                    | Op::Sort(_)
                    | Op::Tail(_)
                    | Op::Uniq(_)
            )
        }) {
            return Why::Computed;
        }
        let untyped = match scan {
            Op::FileScan(s) => &s.untyped,
            Op::HTTPScan(s) => &s.untyped,
            Op::Fork(f) => match f.paths.first().and_then(|p| sem::first_op(p)) {
                Some(Op::FileScan(s)) => &s.untyped,
                Some(Op::TableScan(_)) if self.env.dynamic => return Why::DynamicTable,
                _ => return Why::Computed,
            },
            Op::TableScan(_) if self.env.dynamic => return Why::DynamicTable,
            _ => return Why::Computed,
        };
        let Some(untyped) = untyped else {
            return Why::Computed;
        };
        let (glob, untyped) = match (scan, untyped) {
            (Op::Fork(f), Untyped::InGlob { name, why }) => {
                let paths = f.paths.iter().filter_map(|p| match sem::first_op(p) {
                    Some(Op::FileScan(s)) => Some(s.paths.clone()),
                    _ => None,
                });
                (Some((name.clone(), paths.flatten().collect())), &**why)
            }
            _ => (None, untyped),
        };
        Why::File(File {
            source,
            glob,
            untyped: untyped.clone(),
            alone,
        })
    }

    /// Reports an error of a scope for what needs a table's columns, with
    /// what to do about it if there's something that's sure to work.
    pub fn scope_error(&mut self, n: impl super::Located, need: Need, err: &ScopeError) {
        let (msg, help) = match err {
            ScopeError::Msg(msg) => (msg.clone(), String::new()),
            ScopeError::Untyped { why, join } => (
                why.message(need, *join),
                format_help(&self.remedies(need, why, *join)),
            ),
        };
        self.reporter.error_help(n.loc(), &msg, &help);
    }

    fn remedies(&self, need: Need, why: &Why, join: bool) -> Vec<(&'static str, String)> {
        // The queries suggested in place of this one are the same as it only
        // if it's no more than SELECT * FROM t.
        let bare = self.bare_star && matches!(need, Need::Star(_));
        // A database command has no -static flag and no local files.
        let local = !self.env.is_attached();
        let mut fixes = Vec::new();
        if let Need::Name(path) = need
            && !join
        {
            fixes.extend(self.without_table(path, why));
        }
        let select_this = |source: &Source| {
            let from = source.in_query().filter(|_| bare)?;
            Some(("select the whole value", format!("SELECT this FROM {from}")))
        };
        let f = match why {
            Why::Computed | Why::NotRecords { source: None, .. } => return fixes,
            Why::DynamicTable => {
                fixes.push(("leave out this flag", "-dynamic".into()));
                return fixes;
            }
            Why::NotRecords {
                source: Some(source),
                typ,
            } => {
                match typ.under() {
                    Type::Array(a) if matches!(a.under(), Type::Record(_)) => {
                        if let Some(from) = source.in_query() {
                            let query = format!("from {from} | unnest this");
                            if bare {
                                fixes.push(("use a pipe query", query.clone()));
                            }
                            if let Some(out) = self.bsup_path(source) {
                                let (out, query) = (file_arg(&out), shell_word(&query));
                                fixes.push((
                                    "unnest them once",
                                    format!("super -o {out} -c {query}"),
                                ));
                            }
                        }
                    }
                    _ => fixes.extend(select_this(source)),
                }
                return fixes;
            }
            Why::File(f) => f,
        };
        // The scan of one input, which is the whole table.
        let source = f.source.as_ref().filter(|_| f.alone);
        if matches!(&f.untyped, Untyped::Format(format) if format == "line") {
            // The values are strings.
            fixes.extend(source.and_then(select_this));
            return fixes;
        }
        if let Untyped::Big { .. }
        | Untyped::Once
        | Untyped::NoTyper
        | Untyped::Complex
        | Untyped::GzippedBsup = f.untyped
            && bare
            && let Some(from) = source.and_then(Source::in_query)
        {
            fixes.push(("use a pipe query", format!("from {from}")));
        }
        if let Untyped::Pipe { sql: true }
        | Untyped::Argument { sql: true, .. }
        | Untyped::Expr { sql: true } = f.untyped
            && local
            && let Some(from) = source.and_then(Source::in_query)
        {
            fixes.push(("name the file in SQL", format!("FROM {from}")));
        }
        if let Untyped::Complex = f.untyped
            && local
            && source.is_some_and(|s| self.typed_with_json_maps(s))
        {
            let how = "super -json.maps -c \"...\"".to_string();
            fixes.push(("read objects with many keys as maps", how));
        }
        let static_ = "super -static -c \"...\"".to_string();
        match f.untyped {
            Untyped::Big { .. }
            | Untyped::BigTogether(_)
            | Untyped::Once
            | Untyped::Pipe { .. }
            | Untyped::Argument { static_: true, .. }
            | Untyped::Format(_)
            | Untyped::GzippedBsup
                if local && f.glob.as_ref().is_none_or(|(_, paths)| have_data(paths)) =>
            {
                fixes.push(("read it anyway", static_));
            }
            Untyped::Dynamic if local => fixes.push(("use -static instead of -dynamic", static_)),
            _ => {}
        }
        if let Untyped::Big { .. }
        | Untyped::Format(_)
        | Untyped::GzippedBsup
        | Untyped::Pipe { sql: false }
        | Untyped::Argument { sql: false, .. }
        | Untyped::Expr { sql: false } = f.untyped
            && let Some(source) = source
            && let Some(out) = self.bsup_path(source)
        {
            let (out, path) = (file_arg(&out), file_arg(&source.path));
            fixes.push(("convert it once", format!("super -o {out} {path}")));
        }
        fixes
    }

    /// Whether the input's columns are known with `-json.maps`, which takes
    /// a scan of the input to find out.
    fn typed_with_json_maps(&self, source: &Source) -> bool {
        let Some(typer) = &self.env.file_typer else {
            return false;
        };
        let Source {
            path,
            format,
            delim,
        } = source;
        *self
            .json_maps
            .borrow_mut()
            .entry((path.clone(), format.clone(), delim.clone()))
            .or_insert_with(|| typer.0.typed_with_json_maps(path, format, delim))
    }

    /// The path of a new BSUP file that `super` can convert the input to
    /// without options, if it can.
    fn bsup_path(&self, source: &Source) -> Option<String> {
        if source.explicit_format().is_some()
            || !source.delim.is_empty()
            || source.path.contains(char::is_control)
        {
            return None;
        }
        self.env.file_typer.as_ref()?.0.bsup_path(&source.path)
    }

    /// How to name the value or the column that `path` names by its table
    /// without the table, if that's the same thing here.
    fn without_table(&self, path: &[String], why: &Why) -> Option<(&'static str, String)> {
        let scope = self.sql_scope()?;
        let columns = match &scope {
            // A grouped query's columns are of its groups, not its input.
            RelScope::Select(s) if path.len() == 1 && s.borrow().is_grouped() => return None,
            RelScope::Select(s) => s.borrow().columns.clone(),
            _ => Vec::new(),
        };
        let name = match path {
            [_] => return Some(("use the whole value", "this".into())),
            [_, name] => name,
            _ => return None,
        };
        let strings =
            matches!(why, Why::File(File { untyped: Untyped::Format(f), .. }) if f == "line");
        if strings || matches!(why, Why::NotRecords { .. }) {
            return None;
        }
        // The name alone could be a table or another of the query's columns.
        let (table, _, err) = scope.resolve_table(sem::NONE, name, Vec::new());
        if table.is_some() || err.is_some() || columns.iter().any(|c| c.lateral && c.name == *name)
        {
            return None;
        }
        Some(("leave out the table name", sql_name(name)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(path: &str, format: &str, delim: &str) -> Source {
        Source {
            path: path.into(),
            format: format.into(),
            delim: delim.into(),
        }
    }

    #[test]
    fn sizes() {
        for (n, want) in [
            (0, "0 bytes"),
            (999, "999 bytes"),
            (1_000, "1 KB"),
            (999_999, "1 MB"),
            (100_000_000, "100 MB"),
            (100_600_000, "101 MB"),
            (1_500_000_000, "1.5 GB"),
            (9_960_000_000, "10 GB"),
            (12_000_000_000, "12 GB"),
        ] {
            assert_eq!(human_size(n), want);
        }
    }

    #[test]
    fn names_in_queries() {
        for (src, query) in [
            (source("dir/a.json", "json", ""), Some("dir/a.json")),
            (
                source("it's a.json.gz", "json", ""),
                Some(r"'it\'s a.json.gz'"),
            ),
            (source(r"a\b.json", "json", ""), Some(r"'a\\b.json'")),
            (source("a*.json", "json", ""), Some("'a*.json'")),
            (
                source("$HOME`x`\".json", "json", ""),
                Some("'$HOME`x`\".json'"),
            ),
            (source("-a.json", "json", ""), Some("'-a.json'")),
            (source("a", "json", ""), Some("a (format json)")),
            (source("a.csv", "csv", ";"), Some("a.csv (delim ';')")),
            (
                source("https://x.com/d/a.json?q=1", "json", ""),
                Some("'https://x.com/d/a.json?q=1'"),
            ),
            (source("a\nb.json", "json", ""), None),
            (source("stdio:stdin", "", ""), None),
        ] {
            assert_eq!(src.in_query().as_deref(), query, "{}", src.path);
        }
    }

    #[test]
    fn column_names() {
        for (name, want) in [
            ("x", Some("x")),
            ("my col", Some("\"my col\"")),
            ("select", Some("select")),
            ("distinct", Some("\"distinct\"")),
            ("this", Some("\"this\"")),
            ("a\"b", Some(r#""a\"b""#)),
            ("a\nb", None),
        ] {
            assert_eq!(sql_name(name).as_deref(), want);
        }
    }

    #[test]
    fn shell_words() {
        for (path, want) in [
            ("dir/a.json", "dir/a.json"),
            ("-a.json", "./-a.json"),
            ("a`touch PWNED`.json", "'a`touch PWNED`.json'"),
            ("it's $HOME\"\\", "'it'\\''s $HOME\"\\'"),
        ] {
            assert_eq!(file_arg(path), want);
        }
    }

    #[test]
    fn bare_star() {
        for (query, want) in [
            ("SELECT * FROM t.json", true),
            ("(SELECT t.* FROM t.json t)", true),
            ("SELECT * FROM t.json WHERE id=1", false),
            ("SELECT DISTINCT * FROM t.json", false),
            ("SELECT *, 1 FROM t.json", false),
            ("SELECT * FROM t.json LIMIT 1", false),
            ("SELECT * FROM t.json ORDER BY id", false),
            ("SELECT * FROM t.json t(a)", false),
            ("SELECT * FROM t.json, u.json", false),
            ("SELECT * FROM (SELECT * FROM t.json)", false),
            ("WITH t AS (SELECT * FROM t.json) SELECT * FROM t", false),
            ("SELECT * FROM t.json | head 1", false),
            ("from t.json | SELECT *", false),
            ("SELECT *", false),
        ] {
            let ast = parser::parse_text(query).unwrap();
            assert_eq!(is_bare_star(ast.parsed()), want, "{query}");
        }
    }
}

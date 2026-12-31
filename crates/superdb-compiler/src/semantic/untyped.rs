//! The errors of SQL that needs the columns of a table whose type isn't
//! known: why it isn't, and what to do about it.

use std::rc::Rc;

use superdb::Type;
use superdb_sio::anyio::read_format_from_path;

use super::Translator;
use super::sem::{self, Op};
use crate::filetype::Untyped;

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
    /// The format of the first file.
    format: String,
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

    /// The error's message for what needs the columns, and what to do about
    /// it, if there's anything, as lines to show after the message.
    pub fn text(&self, need: Need) -> (String, String) {
        match self {
            ScopeError::Msg(msg) => (msg.clone(), String::new()),
            ScopeError::Untyped { why, join } => (why.message(need, *join), why.help(need, *join)),
        }
    }
}

impl Why {
    fn message(&self, need: Need, join: bool) -> String {
        if let Why::File(f) = self
            && let Untyped::Invalid(err) = &f.untyped
        {
            // As the query reports it when it reads the file.
            return match &f.source {
                Some(s) => format!("{}: {err}", s.path),
                None => err.clone(),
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

    fn clause(&self) -> String {
        let f = match self {
            Why::Computed => return "they aren't known until the query runs".into(),
            Why::DynamicTable => return "-dynamic says not to look for them".into(),
            Why::NotRecords { source, typ } => {
                let values = match source {
                    Some(s) => format!("the values of {}", s.path),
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
        let path = match &f.source {
            Some(s) if s.is_stdin() => "standard input",
            Some(s) => &s.path,
            None => "the input",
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
            Untyped::Once => format!("finding them means reading all of {path} first"),
            Untyped::Pipe { .. } => "a pipe \"from\" doesn't look for them".into(),
            Untyped::Argument { .. } => "super doesn't look for them in file arguments".into(),
            Untyped::Expr { .. } => {
                "super doesn't look for them in a file that an expression names".into()
            }
            Untyped::Glob(pattern) => {
                format!("super doesn't look for them in the files that match {pattern}")
            }
            Untyped::Format => format!("super doesn't look for them in {} files", f.format),
            Untyped::Dynamic => "-dynamic says not to look for them".into(),
            Untyped::Empty => format!("{path} has no values to find them in"),
            Untyped::Invalid(err) => err.clone(),
        }
    }

    /// The remedies that work for this table and need.
    fn help(&self, need: Need, join: bool) -> String {
        const STATIC: &str = "super -static -c \"...\"";
        if let Why::File(File {
            untyped: Untyped::Invalid(_),
            ..
        }) = self
        {
            return String::new();
        }
        // Whether the query's columns are just those of this table.
        let star = matches!(need, Need::Star(_)) && !join;
        let mut fixes: Vec<(&str, String)> = Vec::new();
        // A name is bound without knowing the columns if it's of a column
        // of the query's only table and doesn't name the table.
        if let Need::Name(path) = need
            && !join
        {
            match path {
                [_] => fixes.push(("select the whole value", "SELECT this".into())),
                _ => fixes.push(("leave out the table name", path[1..].join("."))),
            }
        }
        match self {
            Why::Computed => {}
            Why::DynamicTable => fixes.push(("leave out this flag", "-dynamic".into())),
            Why::NotRecords { source, typ } => {
                let Some(source) = source else {
                    return format_help(&fixes);
                };
                match typ.under() {
                    Type::Array(a) if matches!(a.under(), Type::Record(_)) => {
                        let from = format!("from {} | unnest this", source.in_query());
                        if star {
                            fixes.push(("use a pipe query", from.clone()));
                        }
                        let bsup = shell_word(&source.bsup_path());
                        fixes.push(("unnest them once", format!("super -o {bsup} -c \"{from}\"")));
                    }
                    _ if star => fixes.push((
                        "select the whole value",
                        format!("SELECT this FROM {}", source.in_query()),
                    )),
                    _ => {}
                }
            }
            Why::File(f) => {
                let big_or_once = matches!(f.untyped, Untyped::Big { .. } | Untyped::Once);
                if let Untyped::Glob(pattern) = &f.untyped {
                    if star {
                        fixes.push(("use a pipe query", format!("from {pattern}")));
                    }
                    fixes.push((
                        "convert them once",
                        format!("super -o all.bsup -c \"from {pattern}\""),
                    ));
                    return format_help(&fixes);
                }
                if f.format == "line" {
                    // The values are strings.
                    if let Some(source) = f.source.as_ref().filter(|_| star && f.alone) {
                        fixes.push((
                            "select the whole value",
                            format!("SELECT this FROM {}", source.in_query()),
                        ));
                    }
                    return format_help(&fixes);
                }
                let source = f.source.as_ref().filter(|_| f.alone);
                if let Some(source) = source
                    && star
                    && big_or_once
                    && !source.is_stdin()
                {
                    fixes.push(("use a pipe query", format!("from {}", source.in_query())));
                }
                if let Some(source) = source
                    && let Untyped::Pipe { sql: true }
                    | Untyped::Argument { sql: true }
                    | Untyped::Expr { sql: true } = f.untyped
                {
                    let select = if star { "SELECT * " } else { "" };
                    fixes.push((
                        "name the file in SQL",
                        format!("{select}FROM {}", source.in_query()),
                    ));
                }
                match f.untyped {
                    Untyped::Big { .. }
                    | Untyped::Once
                    | Untyped::Pipe { .. }
                    | Untyped::Argument { .. }
                    | Untyped::Format => fixes.push(("read it anyway", STATIC.into())),
                    Untyped::Dynamic => {
                        fixes.push(("use -static instead of -dynamic", STATIC.into()))
                    }
                    _ => {}
                }
                if let Some(source) = source
                    && matches!(
                        f.untyped,
                        Untyped::Big { .. }
                            | Untyped::Once
                            | Untyped::Format
                            | Untyped::Pipe { sql: false }
                            | Untyped::Argument { sql: false }
                            | Untyped::Expr { sql: false }
                    )
                {
                    fixes.push(("convert it once", source.convert()));
                }
            }
        }
        format_help(&fixes)
    }
}

impl Source {
    fn is_stdin(&self) -> bool {
        superdb_sio::uri::input_path(&self.path) == "stdio:stdin"
    }

    /// The format if it isn't the one that the path implies.
    fn explicit_format(&self) -> Option<&str> {
        let implied = read_format_from_path(&self.path);
        Some(self.format.as_str()).filter(|f| !f.is_empty() && *f != implied)
    }

    /// The input as a `from` names it in a query that's a double-quoted
    /// word of a shell command.
    fn in_query(&self) -> String {
        let mut out = query_path(&self.path);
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
        out
    }

    /// The command that converts the input to BSUP, which has its type.
    fn convert(&self) -> String {
        let mut cmd = format!("super -o {}", shell_word(&self.bsup_path()));
        if let Some(format) = self.explicit_format() {
            cmd.push_str(&format!(" -i {format}"));
        }
        if !self.delim.is_empty() {
            cmd.push_str(&format!(" -csv.delim {}", shell_word(&self.delim)));
        }
        let path = if self.is_stdin() { "-" } else { &self.path };
        format!("{cmd} {}", shell_word(path))
    }

    /// The name of the BSUP file to convert the input to: the input's with
    /// its extension replaced, in the current directory if it's remote.
    fn bsup_path(&self) -> String {
        if self.is_stdin() {
            return "input.bsup".into();
        }
        let path = self.path.as_str();
        let (dir, name) = match path.split_once("://") {
            Some((_, rest)) => {
                let rest = rest.split(['?', '#']).next().unwrap_or(rest);
                ("", rest.rsplit('/').next().unwrap_or(rest))
            }
            None => path.split_at(path.rfind('/').map_or(0, |i| i + 1)),
        };
        let stem = name.strip_suffix(".gz").unwrap_or(name);
        let stem = match stem.rfind('.') {
            Some(i) if i > 0 => &stem[..i],
            _ => stem,
        };
        let stem = if stem.is_empty() { "input" } else { stem };
        format!("{dir}{stem}.bsup")
    }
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

fn is_plain(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | ':'))
}

/// `path` as a query names it.
fn query_path(path: &str) -> String {
    let starts = path.starts_with(|c: char| c.is_ascii_alphabetic());
    if is_plain(path) && starts && path.contains('.') && !path.contains(['-', ':']) {
        return path.into();
    }
    format!("'{}'", path.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// `s` as a word of a shell command.
fn shell_word(s: &str) -> String {
    if is_plain(s) {
        return s.into();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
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
        let (untyped, format) = match scan {
            Op::FileScan(s) => (&s.untyped, s.formats.first()),
            Op::HTTPScan(s) => (&s.untyped, Some(&s.format)),
            Op::Fork(f) => match f.paths.first().and_then(|p| sem::first_op(p)) {
                Some(Op::FileScan(s)) => (&s.untyped, s.formats.first()),
                Some(Op::TableScan(_)) if self.env.dynamic => return Why::DynamicTable,
                _ => return Why::Computed,
            },
            Op::TableScan(_) if self.env.dynamic => return Why::DynamicTable,
            _ => return Why::Computed,
        };
        let Some(untyped) = untyped else {
            return Why::Computed;
        };
        Why::File(File {
            source,
            format: format.cloned().unwrap_or_default(),
            untyped: untyped.clone(),
            alone,
        })
    }

    /// Reports an error of a scope for what needs a table's columns.
    pub fn scope_error(&mut self, n: impl super::Located, need: Need, err: &ScopeError) {
        let (msg, help) = err.text(need);
        self.reporter.error_help(n.loc(), &msg, &help);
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
    fn names_in_commands() {
        for (src, query, convert) in [
            (
                source("dir/a.json", "json", ""),
                "dir/a.json",
                "super -o dir/a.bsup dir/a.json",
            ),
            (
                source("it's a.json.gz", "json", ""),
                r"'it\'s a.json.gz'",
                r"super -o 'it'\''s a.bsup' 'it'\''s a.json.gz'",
            ),
            (
                source("a", "json", ""),
                "'a' (format json)",
                "super -o a.bsup -i json a",
            ),
            (
                source("a.csv", "csv", ";"),
                "a.csv (delim ';')",
                "super -o a.bsup -csv.delim ';' a.csv",
            ),
            (
                source("https://x.com/d/a.json?q=1", "json", ""),
                "'https://x.com/d/a.json?q=1'",
                "super -o a.bsup 'https://x.com/d/a.json?q=1'",
            ),
            (
                source("s3://bucket/a.json", "json", ""),
                "'s3://bucket/a.json'",
                "super -o a.bsup s3://bucket/a.json",
            ),
            (
                source("stdio:stdin", "", ""),
                "'stdio:stdin'",
                "super -o input.bsup -",
            ),
        ] {
            assert_eq!(src.in_query(), query);
            assert_eq!(src.convert(), convert);
        }
    }
}

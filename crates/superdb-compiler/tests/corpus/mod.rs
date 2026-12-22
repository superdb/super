//! A minimal extractor of the queries in super's test corpus: the `spq`
//! fields of the ztest YAML files and the `mdtest-spq` examples in the book.
//!
//! This is deliberately small and isolated so it can be replaced by the real
//! ztest parser from xtask (P0-4) later.  It handles only the YAML forms
//! the corpus uses for `spq` (plain, single- and double-quoted one-line
//! scalars and `|` block scalars) and panics on anything else, so a new form
//! shows up as a failure rather than a silently skipped query.

use std::fs;
use std::path::{Path, PathBuf};

/// A query and where it came from.
pub struct Query {
    /// Path relative to the source root, plus `#n` for the nth YAML
    /// document or `:line` for a book example.
    pub source: String,
    pub text: String,
    /// Why the query's source expects it to fail or skips it (a ztest's
    /// `error` or `skip` field or an mdtest example's `fails` word), if it
    /// does.  Only such a query may fail to compile.
    pub may_fail: Option<String>,
}

/// Returns the query of every `spq` field in the YAML files under the
/// `ztests` directories of `root`, in path order.
pub fn ztest_queries(root: &Path) -> Vec<Query> {
    let mut files = Vec::new();
    walk(root, &mut files, &|p| {
        p.extension().is_some_and(|e| e == "yaml")
            && p.components().any(|c| c.as_os_str() == "ztests")
    });
    let mut out = Vec::new();
    for path in files {
        let text = fs::read_to_string(&path).unwrap();
        let rel = path.strip_prefix(root).unwrap().display().to_string();
        for (n, doc) in split_documents(&text).iter().enumerate() {
            if let Some(spq) = spq_field(doc, &rel) {
                let may_fail = ["skip:", "error:"]
                    .into_iter()
                    .find(|k| doc.iter().any(|l| l.starts_with(k)))
                    .map(|k| format!("ztest has {}", k.trim_end_matches(':')));
                out.push(Query {
                    source: format!("{rel}#{n}"),
                    text: spq,
                    may_fail,
                });
            }
        }
    }
    out
}

/// Returns the query of every `mdtest-spq` example in the Markdown files
/// under `root/book`, in path order.  As in Go's mdtest, an example's query
/// is the text between its first run of `#` lines and the next.
/// `mdtest-spq-skip` examples aren't included, as mdtest doesn't run them.
pub fn book_queries(root: &Path) -> Vec<Query> {
    let mut files = Vec::new();
    walk(&root.join("book"), &mut files, &|p| {
        p.extension().is_some_and(|e| e == "md")
    });
    let mut out = Vec::new();
    for path in files {
        let text = fs::read_to_string(&path).unwrap();
        let rel = path.strip_prefix(root).unwrap().display().to_string();
        let lines: Vec<&str> = text.lines().collect();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            let indent = line.len() - line.trim_start().len();
            let trimmed = line.trim_start();
            // A fence is a run of at least three backticks or tildes, closed
            // by a run of at least as many of the same character.
            let Some(c) = trimmed.chars().next().filter(|c| *c == '`' || *c == '~') else {
                i += 1;
                continue;
            };
            let n = trimmed.len() - trimmed.trim_start_matches(c).len();
            if n < 3 {
                i += 1;
                continue;
            }
            let info = &trimmed[n..];
            let closes = |l: &str| {
                let l = l.trim();
                l.len() >= n && l.chars().all(|x| x == c)
            };
            let start = i;
            i += 1;
            let mut body = Vec::new();
            while i < lines.len() && !closes(lines[i]) {
                body.push(lines[i].get(indent..).unwrap_or("").trim_end_matches('\r'));
                i += 1;
            }
            i += 1;
            let mut words = info.split_whitespace();
            if words.next() != Some("mdtest-spq") {
                continue;
            }
            let may_fail = words
                .any(|w| w == "fails")
                .then(|| "mdtest-spq fails".to_string());
            // Sections are separated by runs of lines starting with '#'.
            let mut j = 0;
            while j < body.len() && body[j].starts_with('#') {
                j += 1;
            }
            assert!(j > 0, "{rel}:{}: mdtest-spq must begin with '#'", start + 1);
            let mut spq = String::new();
            while j < body.len() && !body[j].starts_with('#') {
                spq.push_str(body[j]);
                spq.push('\n');
                j += 1;
            }
            out.push(Query {
                source: format!("{rel}:{}", start + 1),
                text: spq,
                may_fail,
            });
        }
    }
    out
}

/// Returns a query for each line of `path` that isn't empty or a comment
/// (starting with `#`), with `name` and the line number as its source.
/// None of them may fail.
pub fn line_queries(path: &Path, name: &str) -> Vec<Query> {
    let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty() && !l.starts_with('#'))
        .map(|(i, l)| Query {
            source: format!("{name}:{}", i + 1),
            text: l.to_string(),
            may_fail: None,
        })
        .collect()
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>, want: &dyn Fn(&Path) -> bool) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            walk(&p, out, want);
        } else if want(&p) {
            out.push(p);
        }
    }
}

fn split_documents(text: &str) -> Vec<Vec<&str>> {
    let mut docs = vec![Vec::new()];
    for line in text.lines() {
        if line == "---" || line.starts_with("--- ") {
            docs.push(Vec::new());
        } else {
            docs.last_mut().unwrap().push(line);
        }
    }
    docs
}

fn spq_field(doc: &[&str], file: &str) -> Option<String> {
    let i = doc.iter().position(|l| l.starts_with("spq:"))?;
    let rest = doc[i]["spq:".len()..].trim();
    let err = |what: &str| -> ! { panic!("{file}: spq: unsupported YAML ({what}): {rest}") };
    // A plain or quoted scalar must fit on its line: reject continuations.
    let one_line = || {
        if doc
            .get(i + 1)
            .is_some_and(|l| l.starts_with(' ') && !l.trim().is_empty())
        {
            err("multi-line scalar");
        }
    };
    if let Some(header) = rest.strip_prefix('|') {
        let (keep, strip) = match header.trim() {
            "" => (false, false),
            "-" => (false, true),
            "+" => (true, false),
            _ => err("block header"),
        };
        let lines = &doc[i + 1..];
        let Some(indent) = lines
            .iter()
            .find(|l| !l.trim().is_empty())
            .map(|l| l.len() - l.trim_start().len())
        else {
            return Some(String::new());
        };
        let mut s = String::new();
        for l in lines {
            if l.trim().is_empty() {
                s.push('\n');
                continue;
            }
            if l.len() - l.trim_start().len() < indent {
                break;
            }
            s.push_str(&l[indent..]);
            s.push('\n');
        }
        if !keep {
            let body = s.trim_end_matches('\n').len();
            s.truncate(body);
            if !strip && body > 0 {
                s.push('\n');
            }
        }
        Some(s)
    } else if let Some(q) = rest.strip_prefix('\'') {
        one_line();
        let Some(q) = q.strip_suffix('\'') else {
            err("single quote")
        };
        Some(q.replace("''", "'"))
    } else if let Some(q) = rest.strip_prefix('"') {
        one_line();
        let Some(q) = q.strip_suffix('"') else {
            err("double quote")
        };
        let mut s = String::new();
        let mut chars = q.chars();
        while let Some(c) = chars.next() {
            if c != '\\' {
                s.push(c);
                continue;
            }
            match chars.next() {
                Some('\\') => s.push('\\'),
                Some('"') => s.push('"'),
                Some('n') => s.push('\n'),
                Some('t') => s.push('\t'),
                _ => err("escape"),
            }
        }
        Some(s)
    } else {
        one_line();
        if rest.starts_with(['>', '&', '*', '!', '[', '{']) || rest.contains(" #") {
            err("plain scalar");
        }
        Some(rest.to_string())
    }
}

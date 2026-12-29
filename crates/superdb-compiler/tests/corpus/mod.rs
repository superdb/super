//! A minimal extractor of the queries in super's test corpus: the `spq`
//! fields of the ztest YAML files.
//!
//! This is deliberately small and isolated so it can be replaced by the real
//! ztest parser from xtask (P0-4) later.  It handles only the YAML forms
//! the corpus uses for `spq` (plain, single- and double-quoted one-line
//! scalars and `|` block scalars) and panics on anything else, so a new form
//! shows up as a failure rather than a silently skipped query.

use std::fs;
use std::path::{Path, PathBuf};

/// Returns the query of every `spq` field in the YAML files under the
/// `ztests` directories of `root`, in path order.
pub fn ztest_queries(root: &Path) -> Vec<String> {
    let mut files = Vec::new();
    walk(root, &mut files, &|p| {
        p.extension().is_some_and(|e| e == "yaml")
            && p.components().any(|c| c.as_os_str() == "ztests")
    });
    let mut out = Vec::new();
    for path in files {
        let text = fs::read_to_string(&path).unwrap();
        let rel = path.strip_prefix(root).unwrap().display().to_string();
        let docs = split_documents(&text);
        out.extend(docs.iter().filter_map(|doc| spq_field(doc, &rel)));
    }
    out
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

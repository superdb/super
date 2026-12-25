//! The Rust parser against Go's on every query in super's test corpus
//! (PORT.md's `--diff-ast`): the ztest and book queries, the lines of
//! `compiler/parser/valid.spq` and `invalid.spq`, the lines of
//! `data/extra.spq` (see `ast_corpus.rs`) and of `data/parser_edges.spq`,
//! and query files included with `-I`.
//!
//! For a query that Go's `super compile -f bsup` parses, the Rust parser
//! must produce the same AST, compared as `superdb::Value`s through
//! `ast::marshal`, locations included.  For one that Go rejects, the Rust
//! parser must reject it with the same error message (which includes its
//! position), except where Go panics, where it must only reject it, and
//! except for the Go bugs that Rust fixes (see port/DIVERGENCES.md),
//! which are listed here as expected differences.
//!
//! It runs `$SUPER` on the queries in the workspace's `ztests/`
//! and `book/`.  Without `SUPER` it reports that it skipped and
//! passes.
//!
//! With SUPER_TEST_SCALE=quick, the mutated queries come from about a fifth
//! of the corpus, at least one query from each directory.

#[allow(dead_code)] // `may_fail` isn't used here.
mod corpus;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use superdb::Value;
use superdb_compiler::{ast, parser};

macro_rules! report {
    ($($arg:tt)*) => {
        { let _ = writeln!(std::io::stderr(), $($arg)*); }
    };
}

#[derive(Clone, Debug)]
enum Outcome {
    /// Same AST.
    SameAst,
    /// Both reject it with the same message.
    SameError,
    /// Go panics; Rust rejects it.
    GoPanics(String),
    /// A difference listed in port/DIVERGENCES.md.
    Expected(&'static str),
    /// Anything else, with its category and details.
    Mismatch(&'static str, String),
}

#[test]
fn parser_matches_go() {
    let Some((sup, queries)) = setup("parser_matches_go") else {
        return;
    };
    let texts: Vec<&str> = queries.iter().map(|q| q.text.as_str()).collect();
    let sources: Vec<&str> = queries.iter().map(|q| q.source.as_str()).collect();
    check(&sup, &texts, &sources, "parser_corpus");
}

/// Syntax errors in the corpus are few (Go rejects only a handful of its
/// queries), so this checks the parser's errors, and more ASTs, on
/// variants of each corpus query: cut at a third and at two thirds of its
/// length, and with a stray `)` in the middle.  At the quick scale, it
/// takes a sample of the ztests' queries.
#[test]
fn mutated_queries_match_go() {
    let Some((sup, mut queries)) = setup("mutated_queries_match_go") else {
        return;
    };
    superdb_testutil::sample(&mut queries, 5, |q| q.source.clone());
    let mut seen = std::collections::HashSet::new();
    let mut texts = Vec::new();
    let mut sources = Vec::new();
    for q in &queries {
        let t = q.text.as_str();
        let at = |k: usize| {
            let mut i = t.len() * k / 6;
            while !t.is_char_boundary(i) {
                i -= 1;
            }
            i
        };
        let variants = [
            (t[..at(2)].to_string(), "cut at 1/3"),
            (t[..at(4)].to_string(), "cut at 2/3"),
            (format!("{})){}", &t[..at(3)], &t[at(3)..]), "')' in middle"),
        ];
        for (v, how) in variants {
            if !v.trim().is_empty() && !v.starts_with('-') && seen.insert(v.clone()) {
                texts.push(v);
                sources.push(format!("{} ({how})", q.source));
            }
        }
    }
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    let sources: Vec<&str> = sources.iter().map(String::as_str).collect();
    check(&sup, &texts, &sources, "parser_corpus (mutated)");
}

/// Returns `$SUPER` and the corpus, or `None` if `SUPER` isn't set.
fn setup(test: &str) -> Option<(std::ffi::OsString, Vec<corpus::Query>)> {
    let Some(sup) = std::env::var_os("SUPER") else {
        report!("SKIPPED parser_corpus::{test}: SUPER is not set");
        return None;
    };
    let src = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../ztests"));
    assert!(
        src.join("runtime/ztests").is_dir(),
        "{} doesn't hold the ztests",
        src.display()
    );
    let mut queries = corpus::ztest_queries(&src);
    queries.extend(corpus::book_queries(Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../.."
    ))));
    queries.extend(corpus::line_queries(
        &src.join("compiler/parser/valid.spq"),
        "compiler/parser/valid.spq",
    ));
    queries.extend(corpus::line_queries(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/extra.spq"),
        "superdb-compiler/tests/data/extra.spq",
    ));
    queries.extend(corpus::line_queries(
        &src.join("compiler/parser/invalid.spq"),
        "compiler/parser/invalid.spq",
    ));
    queries.extend(corpus::line_queries(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/parser_edges.spq"),
        "superdb-compiler/tests/data/parser_edges.spq",
    ));
    Some((sup, queries))
}

/// Compares the Rust parser with Go's on each of `texts` and fails if any
/// differ.
fn check(sup: &std::ffi::OsStr, texts: &[&str], sources: &[&str], name: &str) {
    let results = Mutex::new(vec![None; texts.len()]);
    let next = Mutex::new(0);
    let nthreads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
    std::thread::scope(|s| {
        for _ in 0..nthreads {
            // The parser recurses deeply on nested expressions.
            std::thread::Builder::new()
                .stack_size(64 << 20)
                .spawn_scoped(s, || {
                    loop {
                        let i = {
                            let mut next = next.lock().unwrap();
                            *next += 1;
                            *next - 1
                        };
                        let Some(q) = texts.get(i) else { break };
                        let r = compare(sup, q);
                        results.lock().unwrap()[i] = Some(r);
                    }
                })
                .unwrap();
        }
    });
    let results: Vec<Outcome> = results
        .into_inner()
        .unwrap()
        .into_iter()
        .flatten()
        .collect();

    let count = |pred: &dyn Fn(&Outcome) -> bool| results.iter().filter(|r| pred(r)).count();
    let same_ast = count(&|r| matches!(r, Outcome::SameAst));
    let same_err = count(&|r| matches!(r, Outcome::SameError));
    let panics = count(&|r| matches!(r, Outcome::GoPanics(_)));
    let expected = count(&|r| matches!(r, Outcome::Expected(_)));
    let mut mismatches = Vec::new();
    let mut by_category = std::collections::BTreeMap::<&str, usize>::new();
    for ((text, source), r) in texts.iter().zip(sources).zip(&results) {
        match r {
            Outcome::GoPanics(why) => report!("  go panics {source}: {why}"),
            Outcome::Expected(why) => report!("  expected difference {source}: {why}"),
            Outcome::Mismatch(cat, why) => {
                *by_category.entry(cat).or_default() += 1;
                mismatches.push(format!("{source} [{cat}]: {why}\n  query: {text:?}"));
            }
            _ => {}
        }
    }
    report!(
        "{name}: {} queries: {} same AST, {} same error, {} Go panics \
         (Rust rejects), {} expected differences, {} mismatches {:?}",
        texts.len(),
        same_ast,
        same_err,
        panics,
        expected,
        mismatches.len(),
        by_category
    );
    assert!(same_ast > 0, "no query matched");
    assert!(
        mismatches.is_empty(),
        "{} of {} queries mismatched:\n{}",
        mismatches.len(),
        texts.len(),
        mismatches.join("\n")
    );
}

fn compare(sup: &std::ffi::OsStr, query: &str) -> Outcome {
    if query.starts_with('-') {
        return Outcome::Mismatch("harness", "query starts with '-'".into());
    }
    let out = Command::new(sup)
        .args(["compile", "-f", "bsup", query])
        .output()
        .expect("running $SUPER");
    let rust = parser::parse_text(query);
    if !out.status.success() {
        let go_err = String::from_utf8_lossy(&out.stderr).into_owned();
        return match rust {
            Ok(_) if go_err.starts_with("panic:") => Outcome::Mismatch(
                "Go panics, Rust accepts",
                go_err.lines().next().unwrap().to_string(),
            ),
            Ok(_) => Outcome::Mismatch("Go rejects, Rust accepts", go_err),
            Err(_) if go_err.starts_with("panic:") => {
                Outcome::GoPanics(go_err.lines().next().unwrap().to_string())
            }
            Err(e) => {
                let rust_err = format!("{e}\n");
                if rust_err == go_err {
                    Outcome::SameError
                } else {
                    Outcome::Mismatch(
                        "different errors",
                        format!("\n  go:   {go_err:?}\n  rust: {rust_err:?}"),
                    )
                }
            }
        };
    }
    let mut r = superdb::bsup::Reader::new(&out.stdout[..]);
    let go_val = match r.next_value() {
        Ok(Some(v)) => v,
        _ => return Outcome::Mismatch("harness", "reading Go's BSUP".into()),
    };
    let rust = match rust {
        Ok(ast) => ast,
        Err(e) => return Outcome::Mismatch("Go accepts, Rust rejects", e.to_string()),
    };
    let rust_val = ast::marshal(rust.parsed());
    if rust_val == go_val {
        return Outcome::SameAst;
    }
    let (path, g, r) = first_difference(&go_val, &rust_val, String::new());
    if let Some(why) = expected_ast_difference(query, &path, &g, &r) {
        return Outcome::Expected(why);
    }
    Outcome::Mismatch(
        "different ASTs",
        format!("at {path}:\n  go:   {g}\n  rust: {r}"),
    )
}

/// Returns the path to the first place where `a` and `b` differ and the
/// values there.
/// The differences from Go's ASTs that port/DIVERGENCES.md lists.
fn expected_ast_difference(query: &str, path: &str, go: &str, rust: &str) -> Option<&'static str> {
    // Go's DISTINCT keyword matches "dİstinct" (with U+0130), but its
    // action tests the text with strings.EqualFold, which doesn't fold
    // U+0130, and sets distinct:false.
    if query.contains('\u{130}') && path.ends_with(".distinct") && go == "false" && rust == "true" {
        return Some("U+0130 in DISTINCT");
    }
    None
}

/// What Go does with query files included with `-I`: whether it parses
/// them as Rust does, or reports an error in a file that follows one
/// without a final newline at the wrong position (a Go bug; see
/// port/DIVERGENCES.md), as this message (with `{dir}` for the files'
/// directory).
enum Files {
    Same,
    GoOffByOne(&'static str),
}

#[test]
fn files_match_go() {
    let Some(sup) = std::env::var_os("SUPER") else {
        report!("SKIPPED parser_corpus::files_match_go: SUPER is not set");
        return;
    };
    // The files to include and the query text (which, empty, is left
    // out), and what Go does.
    let cases: &[(&[&str], &str, Files)] = &[
        (
            &["values 1", "| ,"],
            "",
            Files::GoOffByOne("parse error in {dir}/f1.spq at line 1, column 4:\n\n| \n== ^ ==="),
        ),
        (&["values 1\n", "| ,"], "", Files::Same),
        (
            &["op f: (pass)"],
            "f|,",
            Files::GoOffByOne("parse error at line 1, column 4:\n\nf|\n== ^ ==="),
        ),
        (&["op f: (pass)\n"], "f|,", Files::Same),
        (
            &["values 1 +", "| x"],
            "",
            Files::GoOffByOne("parse error in {dir}/f1.spq at line 1, column 2:\n\n| \n ^ ==="),
        ),
        (&["values ,", "| x"], "", Files::Same),
        (&["const x = 1", "values x"], "", Files::Same),
        (&["const x = 1\n", "values x"], "", Files::Same),
        (
            &["const x = 1", "\n\nvalues x |", "sort ,"],
            "",
            Files::GoOffByOne(
                "parse error in {dir}/f2.spq at line 1, column 7:\n\nsort \n  === ^ ===",
            ),
        ),
        (
            &["values 1"],
            ",",
            Files::GoOffByOne("parse error at line 1, column 3:\n\n= ^ ==="),
        ),
    ];
    let dir = std::env::temp_dir().join(format!("parser-files-{}", std::process::id()));
    let mut mismatches = Vec::new();
    for (i, (files, query, want)) in cases.iter().enumerate() {
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cmd = Command::new(&sup);
        cmd.args(["compile", "-f", "bsup"]);
        let mut inputs = Vec::new();
        for (j, text) in files.iter().enumerate() {
            let path = dir.join(format!("f{j}.spq"));
            std::fs::write(&path, text).unwrap();
            cmd.arg("-I").arg(&path);
            inputs.push(superdb_compiler::srcfiles::Input::File {
                name: path.display().to_string(),
            });
        }
        if !query.is_empty() {
            cmd.arg(query);
            inputs.push(superdb_compiler::srcfiles::Input::Plain {
                name: String::new(),
                text: query.to_string(),
            });
        }
        let out = cmd.output().expect("running $SUPER");
        let go = if out.status.success() {
            let mut r = superdb::bsup::Reader::new(&out.stdout[..]);
            Ok(r.next_value().unwrap().unwrap())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim_end().to_string())
        };
        let rust = parser::parse_files(&inputs)
            .map(|ast| ast::marshal(ast.parsed()))
            .map_err(|e| e.to_string());
        let ok = match want {
            Files::Same => go == rust,
            Files::GoOffByOne(msg) => {
                let msg = msg.replace("{dir}", &dir.display().to_string());
                go == Err(msg) && rust.is_err() && go != rust
            }
        };
        if !ok {
            mismatches.push(format!(
                "case {i} {files:?} {query:?}:\n  go:   {go:?}\n  rust: {rust:?}"
            ));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

fn first_difference(a: &Value, b: &Value, path: String) -> (String, String, String) {
    match (a, b) {
        (Value::Record(fa), Value::Record(fb))
            if fa.len() == fb.len() && fa.iter().zip(fb).all(|(x, y)| x.0 == y.0) =>
        {
            for ((name, x), (_, y)) in fa.iter().zip(fb) {
                if x != y {
                    return first_difference(x, y, format!("{path}.{name}"));
                }
            }
        }
        (Value::Array(_, xa), Value::Array(_, xb)) if xa.len() == xb.len() => {
            for (i, (x, y)) in xa.iter().zip(xb).enumerate() {
                if x != y {
                    return first_difference(x, y, format!("{path}[{i}]"));
                }
            }
        }
        (Value::Union(_, x), Value::Union(_, y)) if x != y => {
            return first_difference(x, y, path);
        }
        _ => {}
    }
    (path, a.to_string(), b.to_string())
}

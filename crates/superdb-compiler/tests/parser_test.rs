//! Go: `compiler/parser/parser_test.go`.
//!
//! The queries come from the super source tree in `$SUPER_SRC` (default
//! `~/repo/super-pin`); without one the tests report that they skipped and
//! pass.  Go's `BenchmarkParse` isn't ported.

#[allow(dead_code)] // `source` and `may_fail` aren't used here.
mod corpus;

use std::io::Write;
use std::path::PathBuf;

use superdb_compiler::{ast, parser};

/// Returns the super source tree, or `None` if there isn't one.
fn super_src(test: &str) -> Option<PathBuf> {
    let src = std::env::var_os("SUPER_SRC")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap()).join("repo/super-pin"));
    if !src.join("compiler/parser").is_dir() {
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED parser_test::{test}: no super source tree at {}",
            src.display()
        );
        return None;
    }
    Some(src)
}

fn lines(path: PathBuf) -> Vec<String> {
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .lines()
        .map(String::from)
        .collect()
}

/// Checks both that the parse is successful and that the ASTs from the
/// parser's `parse` and from `parse_text` are equal.  (Go's testQuery,
/// which compares their JSON.)
fn test_query(line: &str) {
    let raw = parser::parse(line).unwrap_or_else(|e| panic!("parse: {line:?}: {e:?}"));
    let ast = parser::parse_text(line).unwrap_or_else(|e| panic!("parse_text: {line:?}: {e}"));
    assert_eq!(
        ast::marshal(&raw),
        ast::marshal(ast.parsed()),
        "parse and parse_text mismatch: {line:?}"
    );
}

#[test]
fn valid() {
    let Some(src) = super_src("valid") else {
        return;
    };
    for line in lines(src.join("compiler/parser/valid.spq")) {
        test_query(&line);
    }
}

/// Go's searchForSuperSQL walks `compiler` (`..` from the parser's
/// directory) for the queries of its ztests.
#[test]
fn ztest_supersql() {
    let Some(src) = super_src("ztest_supersql") else {
        return;
    };
    let queries = corpus::ztest_queries(&src.join("compiler"));
    assert!(!queries.is_empty());
    for q in queries.iter().filter(|q| !q.text.is_empty()) {
        test_query(&q.text);
    }
}

#[test]
fn invalid() {
    let Some(src) = super_src("invalid") else {
        return;
    };
    for line in lines(src.join("compiler/parser/invalid.spq")) {
        assert!(parser::parse(&line).is_err(), "query: {line:?}");
    }
}

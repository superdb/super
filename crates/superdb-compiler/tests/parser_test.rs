//! Go: `compiler/parser/parser_test.go`.
//!
//! The queries come from the workspace's copy of Go's tests, `ztests/`;
//! without one the tests fail.  Go's `BenchmarkParse` isn't ported.

#[allow(dead_code)] // `source` and `may_fail` aren't used here.
mod corpus;

use std::path::PathBuf;

use superdb_compiler::{ast, parser};

/// The workspace's copy of Go's tests (see `cargo xtask import-tests`).
fn ztests_dir() -> PathBuf {
    let src = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../ztests"));
    assert!(
        src.join("compiler/parser").is_dir(),
        "no ztests at {} (see cargo xtask import-tests)",
        src.display()
    );
    src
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
    let src = ztests_dir();
    for line in lines(src.join("compiler/parser/valid.spq")) {
        test_query(&line);
    }
}

/// Go's searchForSuperSQL walks `compiler` (`..` from the parser's
/// directory) for the queries of its ztests.
#[test]
fn ztest_supersql() {
    let src = ztests_dir();
    let queries = corpus::ztest_queries(&src.join("compiler"));
    assert!(!queries.is_empty());
    for q in queries.iter().filter(|q| !q.text.is_empty()) {
        test_query(&q.text);
    }
}

#[test]
fn invalid() {
    let src = ztests_dir();
    for line in lines(src.join("compiler/parser/invalid.spq")) {
        assert!(parser::parse(&line).is_err(), "query: {line:?}");
    }
}

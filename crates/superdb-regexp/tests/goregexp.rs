//! The syntax module against Go's `regexp/syntax`: the parsed and
//! simplified tree, or the error (code and offending text), of each
//! pattern must be Go's.
//!
//! `data/goregexp.txt` holds Go's dumps (from `goregexp/main.go`) of
//! patterns from Go's own regexp tests and of edge cases, as lines of a
//! dump, a tab and the pattern.  With `go` on the PATH, the test also
//! dumps generated patterns with Go and compares, and
//! `GOREGEXP_UPDATE=1` rewrites the fixture's dumps with Go's.  Go must be
//! 1.27 or later (its `Regexp.Equal` compares case folding), which
//! `goregexp/go.mod` asks for.
//!
//! The Unicode tables are generated from Go 1.27's, so classes are
//! compared exactly, characters and all.

use superdb_regexp::syntax;

mod common;

use common::{dir, generated, go_run};

/// Go's dumps of `patterns`, or None if `go` isn't on the PATH.
fn go_dumps(patterns: &[String]) -> Option<Vec<String>> {
    let input: String = patterns.iter().map(|p| format!("{p}\n")).collect();
    let out = go_run("goregexp", input)?;
    let dumps: Vec<String> = out
        .lines()
        .map(|l| l.split_once('\t').unwrap().0.to_string())
        .collect();
    assert_eq!(dumps.len(), patterns.len());
    Some(dumps)
}

/// Compares Rust's dumps of `patterns` with `want` and panics with the
/// first few mismatches.
fn compare(what: &str, patterns: &[String], want: &[String]) {
    let mut bad = Vec::new();
    for (p, w) in patterns.iter().zip(want) {
        let got = syntax::dump(p);
        if got != *w {
            bad.push(format!("  pattern {p:?}\n    go:   {w}\n    rust: {got}"));
        }
    }
    assert!(
        bad.is_empty(),
        "{what}: {} of {} patterns differ from Go:\n{}",
        bad.len(),
        patterns.len(),
        bad[..bad.len().min(20)].join("\n")
    );
}

#[test]
fn goregexp_matches_go_fixture() {
    let path = dir().join("data/goregexp.txt");
    let text = std::fs::read_to_string(&path).unwrap();
    let (want, patterns): (Vec<String>, Vec<String>) = text
        .lines()
        .map(|l| {
            let (d, p) = l.split_once('\t').unwrap();
            (d.to_string(), p.to_string())
        })
        .unzip();
    if std::env::var_os("GOREGEXP_UPDATE").is_some() {
        let dumps = go_dumps(&patterns).expect("updating needs go");
        let out: String = dumps
            .iter()
            .zip(&patterns)
            .map(|(d, p)| format!("{d}\t{p}\n"))
            .collect();
        std::fs::write(&path, out).unwrap();
        compare("fixture", &patterns, &dumps);
        return;
    }
    compare("fixture", &patterns, &want);
}

#[test]
fn goregexp_matches_go_generated() {
    let patterns = generated(50_000);
    let Some(want) = go_dumps(&patterns) else {
        return;
    };
    compare("generated", &patterns, &want);
}

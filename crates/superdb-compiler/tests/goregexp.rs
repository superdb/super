//! goregexp against Go's `regexp/syntax`: the parsed and simplified tree,
//! or the error code, of each pattern must be Go's.
//!
//! `data/goregexp.txt` holds Go's dumps (from `goregexp/main.go`) of
//! patterns from Go's own regexp tests and of edge cases, as lines of a
//! dump, a tab and the pattern.  With `go` on the PATH, the test also
//! dumps generated patterns with Go and compares, and
//! `GOREGEXP_UPDATE=1` rewrites the fixture's dumps with Go's.  Go must be
//! 1.27 or later (its `Regexp.Equal` compares case folding), which
//! `goregexp/go.mod` asks for.
//!
//! goregexp's Unicode tables are generated from Go 1.27's, so classes are
//! compared exactly, characters and all.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use superdb_compiler::goregexp;

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests")
}

/// Go's dumps of `patterns`, or None if `go` isn't on the PATH.
fn go_dumps(patterns: &[String]) -> Option<Vec<String>> {
    let child = Command::new("go")
        .args(["run", "."])
        .current_dir(dir().join("goregexp"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn();
    let Ok(mut child) = child else {
        eprintln!("go isn't on the PATH: not comparing with Go");
        return None;
    };
    let mut stdin = child.stdin.take().unwrap();
    let input: String = patterns.iter().map(|p| format!("{p}\n")).collect();
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()).unwrap());
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    assert!(out.status.success(), "go run failed");
    let out = String::from_utf8(out.stdout).unwrap();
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
        let got = goregexp::dump(p);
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

/// The pieces generated patterns are made of: Go's syntax, nested,
/// repeated, case-folded and broken.
const PIECES: &[&str] = &[
    "a",
    "b",
    "A",
    "x",
    "ab",
    "ax",
    "K",
    "k",
    "\u{212a}",
    "ſ",
    "s",
    "é",
    "(?i:",
    "(?i)",
    "(?-i)",
    "(?i-i)",
    "(?s)",
    "(?m)",
    "(?U)",
    "(?:",
    "(",
    "(?P<n>",
    "(?<m>",
    ")",
    "|",
    "|",
    "*",
    "+",
    "?",
    "*?",
    "{2}",
    "{1,3}",
    "{,2}",
    "{2,}",
    "{1001}",
    "{2}{3}",
    ".",
    "^",
    "$",
    "\\A",
    "\\z",
    "\\b",
    "\\B",
    "\\d",
    "\\W",
    "\\pL",
    "\\p{Greek}",
    "\\p{greek}",
    "\\PN",
    "\\pX",
    "\\p{^Lu}",
    "\\pC",
    "\\p{Sidetic}",
    "(?i)\\p{Lc}",
    "(?i)\\pL",
    "(?i)[\u{a7d3}]",
    "[a-c]",
    "[^a]",
    "[a-\\d]",
    "[[:alpha:]]",
    "[[:foo:]]",
    "[A-Za-z]",
    "[ak]",
    "[]a]",
    "[",
    "]",
    "\\Q",
    "\\E",
    "\\x41",
    "\\x{41}",
    "\\x{110000}",
    "\\0",
    "\\8",
    "\\101",
    "\\",
    "\\.",
    "-",
    "{",
    "}",
];

/// Deterministic patterns built from [`PIECES`].
fn generated(n: usize) -> Vec<String> {
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    (0..n)
        .map(|_| {
            let len = 1 + next() % 10;
            (0..len)
                .map(|_| PIECES[(next() % PIECES.len() as u64) as usize])
                .collect()
        })
        .collect()
}

#[test]
fn goregexp_matches_go_generated() {
    let patterns = generated(50_000);
    let Some(want) = go_dumps(&patterns) else {
        return;
    };
    compare("generated", &patterns, &want);
}

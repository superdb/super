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
//! Classes are compared exactly, characters and all, except for the
//! characters that aren't assigned in Go but are in
//! `superdb_regexp`'s newer version of Unicode, and their case variants.

use superdb_regexp::syntax;
use superdb_regexp::unicode::simple_fold;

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

/// The ranges of a dump's class, whose brackets hold `s`.
fn ranges(s: &str) -> Vec<(u32, u32)> {
    let n: Vec<u32> = s.split_whitespace().map(|n| n.parse().unwrap()).collect();
    n.chunks(2).map(|r| (r[0], r[1])).collect()
}

/// `a` less the ranges in `b`, both sorted.
fn subtract(a: &[(u32, u32)], b: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for &(mut lo, hi) in a {
        for &(blo, bhi) in b.iter().take_while(|b| b.0 <= hi) {
            if blo > lo {
                out.push((lo, blo - 1));
            }
            lo = lo.max(bhi + 1);
        }
        if lo <= hi {
            out.push((lo, hi));
        }
    }
    out
}

/// The pattern whose dump says which characters aren't assigned.
const UNASSIGNED: &str = r"\p{^Assigned}";

/// The characters that aren't assigned in Go, by its dump of
/// [`UNASSIGNED`], but are in Rust, and their case variants, whose folding
/// differs.
fn new_characters(go: &str) -> Vec<(u32, u32)> {
    let class = |dump: &str| {
        let (_, class) = dump.split_once('[').unwrap();
        ranges(class.strip_suffix(']').unwrap())
    };
    let mut new = subtract(&class(go), &class(&syntax::dump(UNASSIGNED)));
    for r in new.clone().into_iter().flat_map(|(lo, hi)| lo..=hi) {
        let mut f = simple_fold(r);
        while f != r {
            new.push((f, f));
            f = simple_fold(f);
        }
    }
    new.sort_unstable();
    new
}

/// `dump` with the characters `new` removed from its classes.
fn without(dump: &str, new: &[(u32, u32)]) -> String {
    if dump.starts_with("err ") {
        return dump.to_string();
    }
    let mut parts = dump.split('[');
    let mut out = parts.next().unwrap().to_string();
    for part in parts {
        let node = out.rsplit(['(', ',']).next().unwrap();
        let is_class = node.starts_with("4/");
        out.push('[');
        match part.split_once(']') {
            Some((class, rest)) if is_class => {
                out += &format!("{:?}]{rest}", subtract(&ranges(class), new));
            }
            _ => out += part,
        }
    }
    out
}

/// Compares Rust's dumps of `patterns`, which include [`UNASSIGNED`], with
/// `want` and panics with the first few mismatches.
fn compare(what: &str, patterns: &[String], want: &[String]) {
    let unassigned = patterns.iter().position(|p| p == UNASSIGNED);
    let new = new_characters(&want[unassigned.expect("patterns have UNASSIGNED")]);
    let mut bad = Vec::new();
    for (p, w) in patterns.iter().zip(want) {
        let got = syntax::dump(p);
        if got != *w && without(&got, &new) != without(w, &new) {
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
    let mut patterns = generated(50_000);
    patterns.push(UNASSIGNED.to_string());
    let Some(want) = go_dumps(&patterns) else {
        return;
    };
    compare("generated", &patterns, &want);
}

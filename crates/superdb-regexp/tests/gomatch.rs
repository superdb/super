//! [`Regexp`] against Go's `regexp`: each pattern's compile error, or what
//! it matches in each of [`INPUTS`] (`MatchString`,
//! `FindStringSubmatchIndex`, `FindAllStringIndex` and `ReplaceAllString`
//! with groups expanded), must be Go's.  It runs only with `go` (1.27 or
//! later, which `gomatch/go.mod` asks for) on the PATH; see
//! `gomatch/main.go`.

use superdb_regexp::Regexp;

mod common;

use common::{generated, go_run};

/// The strings matched: ASCII, case-fold orbits (`k`, `K` and the Kelvin
/// sign), newlines, non-ASCII word characters, and Unicode 17 letters.
const INPUTS: &[&str] = &[
    "",
    "a",
    "ab",
    "aAbB",
    "xkK\u{212a}",
    "sſS",
    "x\ny\n",
    "éaé",
    "{2}",
    "a.b*c",
    "foo bar_baz 123",
    "aaaa",
    "ΑαΣσς",
    "\u{10FFFF}\u{A7CB}ɤ",
    "A\0 \t-]\u{b}",
];

/// Patterns whose matching is subtle: case folding, classes, anchors,
/// empty loops, groups and their names.
const PATTERNS: &[&str] = &[
    "(?i)k",
    "(?i)[k]",
    "(?i)[^k]",
    "(?i)ſ+",
    r"(?i)\w+",
    r"(?i)\W",
    r"(?i)[^\W]+",
    "(?i)[[:upper:]]+",
    r"(?i)\p{Lu}",
    r"(?i)\P{Lu}",
    r"(?i)\p{Greek}+",
    r"(?i)\p{Lo}",
    r"(?i)\p{Any}",
    r"\p{Lc}+",
    r"\pL+",
    r"\p{Han}|\p{Latin}+",
    r"\s",
    r"[\s\S]",
    r"\b",
    r"\B",
    r"\bfoo\b",
    "(?m)^.*$",
    "(?m)$",
    "^$",
    "$",
    "(?s).+",
    ".+",
    "[^a]",
    "(a*)*",
    "(a*)+",
    "(a*|b)*",
    "(|a)*",
    "(|a)+",
    "(a|ab)(c|bcd)?",
    "(a+)(a+)",
    "(a+?)(a*?)",
    "(?U)(a+)(a*)",
    "(?P<n>a)|(?P<n>b)",
    "(?<n>.)(?P<n>.)",
    "x*",
    "",
    "a{2,3}",
    "a{2,3}?",
    "(?:a{0}b)+",
    "fo|fa|f",
    "a|ab|abc",
    "abc|ab|a",
    r"\x{D800}|b",
    r"[\x{D800}-\x{E000}]",
    r"[^\x{D800}]",
    r"\Q.*\E+",
    r"\p{^Greek}+",
    "[[:^alpha:]]+",
];

fn hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

/// Rust's line for `pattern`, as `gomatch/main.go` prints Go's.
fn results(pattern: &str) -> String {
    let re = match Regexp::compile(pattern) {
        Ok(re) => re,
        Err(err) => return format!("err {err}"),
    };
    let mut out = re.num_subexp().to_string();
    for s in INPUTS {
        let submatch = match re.find_submatch_index(s) {
            None => String::new(),
            Some(groups) => groups
                .iter()
                .flat_map(|g| match g {
                    Some((a, b)) => [*a as i64, *b as i64],
                    None => [-1, -1],
                })
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(" "),
        };
        let all = re
            .find_all(s)
            .iter()
            .map(|(a, b)| format!("[{a} {b}]"))
            .collect::<Vec<_>>()
            .join(" ");
        let repl = re.replace_all(s, "<$1|${n}|$|$$>");
        out += &format!(" | {} [{submatch}] [{all}] {}", re.is_match(s), hex(&repl));
    }
    out
}

/// Compares Rust's results for `patterns` with Go's and panics with the
/// first few mismatches.
fn compare(patterns: &[String]) {
    let mut input = INPUTS.iter().map(|s| hex(s)).collect::<Vec<_>>().join(",");
    input.push('\n');
    for p in patterns {
        input += p;
        input.push('\n');
    }
    let Some(out) = go_run("gomatch", input) else {
        return;
    };
    let want: Vec<&str> = out.lines().collect();
    assert_eq!(want.len(), patterns.len());
    let mut bad = Vec::new();
    for (p, w) in patterns.iter().zip(want) {
        let got = results(p);
        if got != w {
            bad.push(format!("  pattern {p:?}\n    go:   {w}\n    rust: {got}"));
        }
    }
    assert!(
        bad.is_empty(),
        "{} of {} patterns differ from Go:\n{}",
        bad.len(),
        patterns.len(),
        bad[..bad.len().min(10)].join("\n")
    );
}

#[test]
fn regexp_matches_go_listed() {
    compare(&PATTERNS.iter().map(|p| p.to_string()).collect::<Vec<_>>());
}

#[test]
fn regexp_matches_go_generated() {
    compare(&generated(20_000));
}

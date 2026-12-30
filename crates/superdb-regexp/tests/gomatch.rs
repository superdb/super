//! [`compile`] against Go's `regexp`: what each pattern that both accept
//! matches in each of [`INPUTS`] (`MatchString`, `FindStringSubmatchIndex`,
//! `FindAllStringIndex` and `ReplaceAllString` with groups expanded) must
//! be Go's.  It runs only with `go` (1.27 or later, which `gomatch/go.mod`
//! asks for) on the PATH; see `gomatch/main.go`.

use superdb_regexp::compile;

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
    "(?<n>.)(?P<m>.)",
    "x*",
    "",
    "a{2,3}",
    "a{2,3}?",
    "(?:a{0}b)+",
    "fo|fa|f",
    "a|ab|abc",
    "abc|ab|a",
    "[[:^alpha:]]+",
];

fn hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

/// Rust's line for `pattern`, as `gomatch/main.go` prints Go's, or None if
/// it's invalid.
fn results(pattern: &str) -> Option<String> {
    let re = compile(pattern).ok()?;
    let mut out = (re.captures_len() - 1).to_string();
    for s in INPUTS {
        let submatch = match re.captures(s) {
            None => String::new(),
            Some(groups) => groups
                .iter()
                .flat_map(|g| match g {
                    Some(m) => [m.start() as i64, m.end() as i64],
                    None => [-1, -1],
                })
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(" "),
        };
        let all = re
            .find_iter(s)
            .map(|m| format!("[{} {}]", m.start(), m.end()))
            .collect::<Vec<_>>()
            .join(" ");
        let repl = re.replace_all(s, "<$1|${n}|$|$$>");
        out += &format!(" | {} [{submatch}] [{all}] {}", re.is_match(s), hex(&repl));
    }
    Some(out)
}

/// Compares Rust's results with Go's for the `patterns` that both accept,
/// which must be at least `min`, and panics with the first few mismatches.
fn compare(patterns: &[String], min: usize) {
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
    let mut accepted = 0;
    for (p, w) in patterns.iter().zip(want) {
        let Some(got) = results(p).filter(|_| !w.starts_with("err ")) else {
            continue;
        };
        accepted += 1;
        if got != w {
            bad.push(format!("  pattern {p:?}\n    go:   {w}\n    rust: {got}"));
        }
    }
    assert!(
        bad.is_empty(),
        "{} of {} patterns differ from Go:\n{}",
        bad.len(),
        accepted,
        bad[..bad.len().min(10)].join("\n")
    );
    assert!(accepted >= min, "{accepted}");
}

#[test]
fn regexp_matches_go_listed() {
    let patterns: Vec<_> = PATTERNS.iter().map(|p| p.to_string()).collect();
    compare(&patterns, patterns.len());
}

#[test]
fn regexp_matches_go_generated() {
    let mut patterns = generated(20_000);
    // Regex::is_match is wrong for this one (see port/DIVERGENCES.md).
    patterns.retain(|p| p != r"ſ|\B");
    compare(&patterns, 1000);
}

//! What the Go-differential test uses to run Go and generate patterns.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

pub fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests")
}

/// The output of the Go program in `tests/<program>` run on `input`, or
/// None if `go` isn't on the PATH.
pub fn go_run(program: &str, input: String) -> Option<String> {
    let child = Command::new("go")
        .args(["run", "."])
        .current_dir(dir().join(program))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn();
    let Ok(mut child) = child else {
        eprintln!("go isn't on the PATH: not comparing with Go");
        return None;
    };
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()).unwrap());
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    assert!(out.status.success(), "go run failed");
    Some(String::from_utf8(out.stdout).unwrap())
}

/// The pieces generated patterns are made of: Go's syntax, nested,
/// repeated, case-folded and broken.
pub const PIECES: &[&str] = &[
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
pub fn generated(n: usize) -> Vec<String> {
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

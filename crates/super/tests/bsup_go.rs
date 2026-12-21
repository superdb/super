//! BSUP output against Go's: Go must read what `super -f bsup` writes and
//! get the values it gets from its own output, and where Rust's runtime
//! hands the writer vectors of the shapes Go's does, the bytes must be
//! Go's.  Go's `super` is `SUPER` (as for the other tests that compare
//! with Go); without it, the test passes without checking anything.
//!
//! The inputs are the output corpora of superdb-sio's tests, written as
//! BSUP by Go (so both read the same values: Go's SUP reader differs from
//! Rust's in places, e.g. it reads `-0.` as `0.`).

use std::path::{Path, PathBuf};
use std::process::Command;

const INPUTS: &[&str] = &["output_corpus.sup", "output_flat.sup"];

/// Writer flags, and whether the bytes must be Go's.
const FORMATS: &[&[&str]] = &[
    &["-f", "bsup"],
    &["-f", "bsup", "-framecap", "2"],
    &["-f", "bsup", "-framecap", "1"],
    &["-f", "bsup", "-rows"],
    &["-f", "bsup", "-rows", "-framecap", "2"],
];

/// Queries, and whether Rust's runtime hands the writer the values Go's
/// does in vectors of the same shapes, so the bytes must be Go's.  (Go's
/// sort runs in its sequential runtime, whose values reach the writer
/// revectorized with their types in order of appearance, and Rust's
/// orders values of mixed types differently.)
const QUERIES: &[(&str, bool)] = &[
    ("pass", true),
    ("values this", true),
    ("tail 3", true),
    ("values {c:1,s:\"x\"}", true),
    ("sort -r this", false),
];

fn go() -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var_os("SUPER")?);
    p.exists().then_some(p)
}

fn run(bin: &Path, args: &[&str]) -> Vec<u8> {
    let out = Command::new(bin).args(args).output().expect("run super");
    assert!(
        out.status.success(),
        "{} {}: {}",
        bin.display(),
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

#[test]
fn bsup_against_go() {
    let Some(go) = go() else {
        return;
    };
    let rust = PathBuf::from(env!("CARGO_BIN_EXE_super"));
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../superdb-sio/tests/data");
    let dir = tempfile::tempdir().unwrap();
    let mut failed = Vec::new();
    for input in INPUTS {
        let src = dir.path().join(format!("{input}.bsup"));
        let path = data.join(input);
        std::fs::write(&src, run(&go, &["-f", "bsup", path.to_str().unwrap()])).unwrap();
        let src = src.to_str().unwrap();
        for (query, same_bytes) in QUERIES {
            for flags in FORMATS {
                let mut args = vec!["-i", "bsup"];
                args.extend_from_slice(flags);
                args.extend(["-c", query, src]);
                let want = run(&go, &args);
                let got = run(&rust, &args);
                let what = format!("super {}", args.join(" "));
                if *same_bytes && got != want {
                    failed.push(format!("{what}: bytes differ from Go's"));
                }
                // Go reads Rust's output as it reads its own, or as it reads
                // Rust's row frames of the same values.
                let want = if *same_bytes {
                    want
                } else {
                    let mut rows = vec!["-i", "bsup", "-f", "bsup", "-rows"];
                    rows.extend(["-c", query, src]);
                    run(&rust, &rows)
                };
                let (gf, rf) = (dir.path().join("go.bsup"), dir.path().join("rust.bsup"));
                std::fs::write(&gf, &want).unwrap();
                std::fs::write(&rf, &got).unwrap();
                let read = |f: &Path| run(&go, &["-i", "bsup", "-s", f.to_str().unwrap()]);
                if read(&rf) != read(&gf) {
                    failed.push(format!("{what}: Go reads different values"));
                }
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

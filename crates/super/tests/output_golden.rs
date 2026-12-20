//! The output of every format, byte for byte, against golden files: the
//! output corpora of superdb-sio's tests (varied values of every type, and
//! flat records for CSV), written by `super -f <format>` with each
//! writer's flags, in queries that hand the writer vectors of different
//! shapes.  The golden files were written by `super` before the output
//! path was reworked to write vectors, so they pin its output.  BSUP
//! output is compared by its values (as `super -i bsup -s` reads them),
//! since the column writer, a port of Go's, encodes the vectors it's
//! handed, whose shapes may differ from those Go's runtime hands its
//! writer (tests/bsup_go.rs checks the bytes against Go's).
//!
//! To rewrite them with another binary (e.g., main's, to check a change
//! of the output path against), set `OUTPUT_GOLDEN_SUPER` to it:
//!
//!   OUTPUT_GOLDEN_SUPER=path/to/super cargo test -p super --test output_golden

use std::path::{Path, PathBuf};
use std::process::Command;

const INPUTS: &[&str] = &["output_corpus.sup", "output_flat.sup"];

/// Writer flags, by a name for the golden file.
const FORMATS: &[(&str, &[&str])] = &[
    ("bsup", &["-f", "bsup"]),
    ("bsup-cap2", &["-f", "bsup", "-framecap", "2"]),
    ("bsup-rows", &["-f", "bsup", "-rows"]),
    ("sup", &["-f", "sup"]),
    ("sup-s", &["-s"]),
    ("sup-pretty4", &["-f", "sup", "-pretty", "4"]),
    ("sup-superfused", &["-s", "-superfused"]),
    ("json", &["-f", "json"]),
    ("json-J", &["-J"]),
    ("csv", &["-f", "csv"]),
    ("csv-noheader", &["-f", "csv", "-noheader"]),
    ("csv-delim", &["-f", "csv", "-csv.delim", ";"]),
    ("tsv", &["-f", "tsv"]),
    ("line", &["-f", "line"]),
    ("zeek", &["-f", "zeek"]),
];

/// Queries whose outputs reach the writer as different vectors: the
/// input's, values remade by an expression, a sort's (views), and
/// values that are constants of the query.
const QUERIES: &[(&str, &str)] = &[
    ("pass", "pass"),
    ("values", "values this"),
    ("sort", "sort -r this"),
    ("tail", "tail 3"),
    ("const", "values {c:1,s:\"x\"}"),
];

fn data() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../superdb-sio/tests/data")
}

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/output_golden")
}

/// The standard output, then the standard error and exit status if
/// there's an error, of `bin` with `args`.
fn run(bin: &Path, args: &[&str], input: &Path) -> Vec<u8> {
    let out = Command::new(bin)
        .args(args)
        .arg(input)
        .output()
        .expect("run super");
    let mut b = out.stdout;
    if !out.status.success() || !out.stderr.is_empty() {
        // Unix's wording of an exit, which ExitStatus's Display has only
        // on Unix (Windows' is "exit code: 1").
        let status = match out.status.code() {
            Some(c) => format!("exit status: {c}"),
            None => out.status.to_string(),
        };
        b.extend_from_slice(b"\n--- stderr (");
        b.extend_from_slice(status.as_bytes());
        b.extend_from_slice(b")\n");
        b.extend_from_slice(&out.stderr);
    }
    b
}

/// The values of BSUP `b` as `bin -i bsup -s` writes them.
fn read_bsup(bin: &Path, b: &[u8]) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("out.bsup");
    std::fs::write(&file, b).unwrap();
    run(bin, &["-i", "bsup", "-s"], &file)
}

/// The first line where `got` differs from `want`, with both lines
/// (escaped, so a "\r" or other unprintable byte shows).
fn first_difference(want: &[u8], got: &[u8]) -> String {
    let (mut w, mut g) = (want.split(|&b| b == b'\n'), got.split(|&b| b == b'\n'));
    for n in 1.. {
        let (a, b) = (w.next(), g.next());
        if a != b {
            let show = |l: Option<&[u8]>| match l {
                Some(l) => format!("{:?}", String::from_utf8_lossy(l)),
                None => "(end)".to_string(),
            };
            return format!("\n  line {n}:\n    want {}\n    got  {}", show(a), show(b));
        }
        if a.is_none() {
            break;
        }
    }
    String::new()
}

#[test]
fn golden() {
    let update = std::env::var_os("OUTPUT_GOLDEN_SUPER").map(PathBuf::from);
    let bin = update
        .clone()
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_super")));
    if update.is_some() {
        std::fs::create_dir_all(golden_dir()).unwrap();
    }
    let mut failed = Vec::new();
    let mut n = 0;
    for input in INPUTS {
        for (qname, query) in QUERIES {
            for (fname, flags) in FORMATS {
                let mut args = flags.to_vec();
                args.extend(["-c", query]);
                let got = run(&bin, &args, &data().join(input));
                let file = golden_dir().join(format!("{input}.{qname}.{fname}"));
                n += 1;
                if update.is_some() {
                    std::fs::write(&file, &got).unwrap();
                    continue;
                }
                let want =
                    std::fs::read(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
                let same = if fname.starts_with("bsup") {
                    read_bsup(&bin, &got) == read_bsup(&bin, &want)
                } else {
                    got == want
                };
                if !same {
                    failed.push(format!(
                        "{}: super {} {}{}",
                        file.display(),
                        args.join(" "),
                        input,
                        if fname.starts_with("bsup") {
                            String::new()
                        } else {
                            first_difference(&want, &got)
                        }
                    ));
                }
            }
        }
    }
    assert!(n > 0);
    assert!(failed.is_empty(), "output differs:\n{}", failed.join("\n"));
}

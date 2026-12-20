//! The fuse, superfuse and infer operators on the Rust runtime checked
//! against Go's `super`.
//!
//! Each query is compiled by Go (`super compile`, as the ztest runner
//! does) and run on the Rust runtime, and its output is compared, line by
//! line, with Go running the query itself.  The inputs are random values
//! of many shapes (records of varying fields, nested records, arrays and
//! sets of mixed types, maps, unions, named types, options, null, missing,
//! errors and super values), enough of them that both runtimes read them
//! in many batches.  `superfuse` is written with `-superfused`, so its
//! output shows each value's super types and subtypes, and `typeof`
//! queries show the fused types themselves.
//!
//! The Rust operators are also checked to give the same output however
//! their input is split into vectors (see the unit tests in
//! `src/op/fuse.rs` and `src/op/infer.rs`).
//!
//! These tests need Go's `super`: set SUPER to its path.  Without it,
//! they pass without checking anything.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_vector::{to_values, unlabel};

fn go_super() -> Option<PathBuf> {
    std::env::var_os("SUPER")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Runs `super` with `args` and `input` on standard input, on one path
/// (`GOMAXPROCS=1`) as the Rust runtime runs Go's one-path DAG: on
/// parallel paths, Go's aggregate fuses types in another order, which
/// can change the order of a fused record's fields.  Returns its
/// standard output or, if it fails, its standard error in `Err`.
fn run_go(sup: &Path, args: &[&str], input: &str) -> Result<String, String> {
    let mut child = Command::new(sup)
        .args(args)
        .env("GOMAXPROCS", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("running super");
    // `super compile` may not read its input, so write it on a thread of
    // its own and ignore a broken pipe.
    let mut stdin = child.stdin.take().unwrap();
    let input = input.as_bytes().to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim_end().to_string());
    }
    Ok(String::from_utf8(out.stdout).unwrap())
}

/// Go's DAG for `query` on standard input, as the ztest runner compiles
/// it (one path).
fn compile(sup: &Path, query: &str, input: &str) -> Result<dag::Main, String> {
    let args = [
        "compile",
        "-dag",
        "-O",
        "-P",
        "1",
        "-f",
        "bsup",
        query,
        "stdio:stdin",
    ];
    let mut child = Command::new(sup)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("running super");
    let mut stdin = child.stdin.take().unwrap();
    let input = input.as_bytes().to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim_end().to_string());
    }
    Ok(dag::Main::from_bsup(&out.stdout).expect("reading DAG"))
}

/// Runs `main` on `input` and returns its output as SUP lines, with super
/// values shown as they are if `superfused`.
fn run_rust(main: &dag::Main, input: &str, superfused: bool) -> Result<Vec<String>, String> {
    let mut env = Environment::new();
    env.add_source("stdio:stdin", input.as_bytes().to_vec());
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let mut q = Query::new(&rctx, Arc::new(env), main).map_err(|e| e.to_string())?;
    let mut f = superdb::sup::Formatter::new();
    if superfused {
        f = f.superfused();
    }
    let mut out = Vec::new();
    while let Some(vec) = q.pull(false).map_err(|e| e.to_string())? {
        if let (Some(vec), _) = unlabel(&vec) {
            for v in to_values(vec).map_err(|e| e.to_string())? {
                out.extend(f.format(&v).lines().map(String::from));
            }
        }
    }
    Ok(out)
}

/// A deterministic pseudo-random sequence.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// The type declarations the random values refer to.
const DECLS: &str = "type port=int64\ntype pair={x:int64,y:string}\n";

/// A random value as SUP text, nested at most `depth` more levels.
fn value(r: &mut Rng, depth: u32) -> String {
    let leaf = depth == 0 || r.below(3) == 0;
    if leaf {
        return match r.below(16) {
            0 | 1 => r.below(5).to_string(),
            2 | 3 => format!(
                "\"{}\"",
                ["a", "b", "1", "10.0.0.1", "true"][r.below(5) as usize]
            ),
            4 => format!("{}.5", r.below(3)),
            5 => ["true", "false"][r.below(2) as usize].to_string(),
            6 => "null".to_string(),
            7 => format!("{}::port", 80 + r.below(3)),
            8 => format!("{{x:{},y:\"p\"}}::pair", r.below(3)),
            9 => format!("{}::(int64|string)", r.below(3)),
            10 => "\"u\"::(int64|string)".to_string(),
            11 => format!("error(\"e{}\")", r.below(2)),
            12 => "10.0.0.1".to_string(),
            13 => format!("{}::uint8", r.below(3)),
            14 => format!("super({}::(int64|string),<int64>)", r.below(3)),
            _ => "1s".to_string(),
        };
    }
    let d = depth - 1;
    match r.below(10) {
        0..=4 => {
            // A record with a random subset of fields, in one of two
            // orders, sometimes with an optional field.
            let mut names = vec!["a", "b", "c"];
            if r.below(4) == 0 {
                names.reverse();
            }
            let mut fields = Vec::new();
            for name in names {
                match r.below(6) {
                    0 | 1 => continue,
                    2 if r.below(3) == 0 => fields.push(format!("{name}?:{}", r.below(3))),
                    2 if r.below(2) == 0 => fields.push(format!("{name}?:none::int64")),
                    _ => fields.push(format!("{name}:{}", value(r, d))),
                }
            }
            format!("{{{}}}", fields.join(","))
        }
        5..=7 => {
            let n = r.below(4);
            let elems: Vec<String> = (0..n).map(|_| value(r, d)).collect();
            format!("[{}]", elems.join(","))
        }
        8 => {
            let n = r.below(3) + 1;
            let elems: Vec<String> = (0..n).map(|_| value(r, 0)).collect();
            format!("set[{}]", elems.join(","))
        }
        _ => {
            let n = r.below(3);
            // (Not super values, whose maps Go defuses wrongly; see
            // `divergent`.)
            let entries: Vec<String> = (0..n)
                .map(|i| format!("\"k{i}\":{}", value(r, 0)))
                .filter(|e| !e.contains("super("))
                .collect();
            format!("map{{{}}}", entries.join(","))
        }
    }
}

/// `n` random values, one per line, after [`DECLS`].
fn input(n: usize, seed: u64, depth: u32) -> String {
    let mut r = Rng(seed);
    let mut s = DECLS.to_string();
    for _ in 0..n {
        s.push_str(&value(&mut r, depth));
        s.push('\n');
    }
    s
}

/// Records whose fields hold strings of the kinds infer infers, or other
/// values, in a few shapes.
///
/// The strings are chosen so that whether a field's strings are all
/// times is never decided by a layout the port of dateparse leaves out
/// (see `expr/cast/dateparse.rs`): each column is either never tried as
/// times or has a string that certainly isn't one.
fn infer_input(n: usize, seed: u64) -> String {
    let mut r = Rng(seed);
    let nums = ["\"1\"", "\"2\"", "\"1.5\""];
    let addrs = ["\"10.0.0.1\"", "\"192.168.1.2\"", "\"x\""];
    let times = ["\"2025-06-01\"", "\"Jun 1, 2025\"", "\"true\"", "\"x\""];
    let mut s = String::new();
    for i in 0..n {
        // Mostly values that infer to one type per field, with an
        // occasional string that doesn't fit.
        let a = if r.below(50) == 0 {
            "\"oops\"".to_string()
        } else {
            nums[(i / 13) % 3].to_string()
        };
        let b = if r.below(40) == 0 {
            addrs[2]
        } else {
            addrs[(i / 7) % 2]
        };
        let line = match r.below(6) {
            0 => format!("{{a:{a},b:{b}}}"),
            1 => format!("{{a:{a},c:[{b},{b}]}}"),
            2 => format!("{{b:{b},n:{}}}", r.below(9)),
            3 => format!("{{a:{a}::(string|int64)}}"),
            4 => format!("{{d:{}}}", times[(i / 11) % 4]),
            _ => format!("[{a},{a}]"),
        };
        s.push_str(&line);
        s.push('\n');
    }
    s
}

/// Checks each query on `input` against Go.  A query whose name ends in
/// `superfuse` and that has no `typeof` is written with `-superfused`.
fn check_queries(sup: &Path, queries: &[&str], input: &str) {
    check(sup, queries, input, |q| q.ends_with("superfuse"));
}

/// Checks each query on `input` against Go, written as `super` writes it
/// by default (super values defused for display).
fn check_display(sup: &Path, queries: &[&str], input: &str) {
    check(sup, queries, input, |_| false);
}

/// Checks each query on `input` against Go, written with `-superfused`
/// if `superfused` says so for the query.
fn check(sup: &Path, queries: &[&str], input: &str, superfused: impl Fn(&str) -> bool) {
    let mut failures = Vec::new();
    for &q in queries {
        let superfused = superfused(q);
        let mut args = vec!["-s"];
        if superfused {
            args.push("-superfused");
        }
        args.extend(["-c", q, "-"]);
        let want = match run_go(sup, &args, input) {
            Ok(out) => out.lines().map(String::from).collect::<Vec<_>>(),
            Err(e) => panic!("Go fails on {q}: {e}"),
        };
        let main = compile(sup, q, input).expect("compiling");
        let got = match run_rust(&main, input, superfused) {
            Ok(got) => got,
            Err(e) => {
                failures.push(format!("{q}: Rust fails: {e}"));
                continue;
            }
        };
        if got != want {
            let i = got
                .iter()
                .zip(&want)
                .position(|(a, b)| a != b)
                .unwrap_or(got.len().min(want.len()));
            failures.push(format!(
                "{q}: {} lines, want {}; first difference at line {i}\nwant: {:?}\ngot:  {:?}",
                got.len(),
                want.len(),
                want.get(i),
                got.get(i)
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

const FUSE_QUERIES: &[&str] = &[
    "fuse",
    "superfuse",
    "fuse | values typeof(this)",
    "superfuse | values supertypeof(this)",
    "fuse | superfuse",
    "superfuse | fuse",
    "superfuse | superfuse",
    "aggregate f:=fuse(this), s:=superfuse(this)",
];

/// Queries whose super values are written as `super` writes them by
/// default, defused for display.
const DISPLAY_QUERIES: &[&str] = &["superfuse", "fuse | superfuse", "superfuse | superfuse"];

/// Fusing random values of many shapes, read in many batches.
#[test]
fn random_values() {
    let Some(sup) = go_super() else {
        return;
    };
    // Fewer and smaller inputs at the small scale (see
    // superdb_testutil::SCALE_VAR), still spanning several batches.
    let cases: &[(u64, usize, u32)] = superdb_testutil::scaled(
        &[(1, 600, 2), (2, 300, 3), (4, 30, 3)],
        &[(1, 1500, 2), (2, 1200, 3), (3, 400, 1), (4, 30, 3)],
    );
    for &(seed, n, depth) in cases {
        let input = input(n, seed, depth);
        check_queries(&sup, FUSE_QUERIES, &input);
        check_display(&sup, DISPLAY_QUERIES, &input);
    }
}

/// Fusing the values of one shape (so the fused type is the values' own
/// type) and of no values.
#[test]
fn uniform_and_empty() {
    let Some(sup) = go_super() else {
        return;
    };
    let uniform: String = (0..500).map(|i| format!("{{a:{i},b:\"s\"}}\n")).collect();
    check_queries(&sup, FUSE_QUERIES, &uniform);
    check_display(&sup, DISPLAY_QUERIES, &uniform);
    check_queries(&sup, &["fuse", "superfuse"], "");
}

/// Infer on records of strings read in many batches, with and without a
/// limit.  Its output is sorted since the order in which Go writes the
/// values of different types is random (see port/DIVERGENCES.md).
#[test]
fn infer() {
    let Some(sup) = go_super() else {
        return;
    };
    let queries = [
        "infer | sort this",
        "infer 5 | sort this",
        "infer 1 | sort this",
        "infer 1000 | sort this",
        "fuse | infer | sort this",
        "infer | values typeof(this) | sort this",
    ];
    check_queries(
        &sup,
        &queries,
        &infer_input(superdb_testutil::scaled(600, 1300), 9),
    );
}

/// Cases where the port fixes a Go bug (see port/DIVERGENCES.md), with
/// the port's output: (query, input, expected lines).
const DIVERGENT: &[(&str, &str, &[&str])] = &[
    // Go's superdefuse drops the entries of a map of super values and
    // gives it a union type with duplicate members, on which superfuse
    // panics ("NewUnion: multiple vectors with the same type int64") and
    // fuse gives map{}.
    (
        "superfuse",
        r#"map{"k0":super(1::(int64|string),<int64>),"k1":4}"#,
        &[r#"map{"k0":1,"k1":4}"#],
    ),
    (
        "fuse",
        r#"map{"k0":super(1::(int64|string),<int64>),"k1":4}"#,
        &[r#"map{"k0":1,"k1":4}"#],
    ),
    // Go's infer loads an empty string for an option's none, so no string
    // type with nones is inferred.
    (
        "infer",
        r#"{x?:"1"} {x?:none::string} {x?:"2"}"#,
        &["{x?:1}", "{x?:none::int64}", "{x?:2}"],
    ),
];

#[test]
fn divergent() {
    let Some(sup) = go_super() else {
        return;
    };
    for (q, input, want) in DIVERGENT {
        let main = compile(&sup, q, input).expect("compiling");
        let got = run_rust(&main, input, q.ends_with("superfuse")).expect("running");
        assert_eq!(got, *want, "{q} on {input}");
    }
}

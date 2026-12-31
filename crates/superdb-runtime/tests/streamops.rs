//! The stream operators `uniq` (with and without `-c`), `skip`,
//! `distinct` and `debug` on the Rust runtime, checked against Go's
//! `super`.
//!
//! Each query is compiled by Go (`super compile -dynamic`, as the ztest
//! runner does for a dynamic test) and run on the Rust runtime, and its
//! output is compared line for line with Go running the query itself.
//! For `debug`, the values it sends to the "debug" output (which Go's
//! `super` writes to standard error) are compared too.
//!
//! Inputs of random values span many batches (the readers batch 100
//! values) and mix types: numbers (with NaN, -0 and +0), strings, nulls,
//! errors (including missing), unions, named types, records with optional
//! fields and arrays.  Values repeat often, so runs and duplicates cross
//! batch boundaries.  Queries that start with `skip N` or a filter shift
//! the boundaries that the next operator sees, so its results are checked
//! not to depend on them.
//!
//! Where the port fixes a Go bug, the case gives its expected output (see
//! [`DIVERGENT`] and port/DIVERGENCES.md).
//!
//! These tests need Go's `super`: set SUPER to its path.  Without it,
//! they pass without checking anything, except those that compile with
//! the Rust compiler and give their expected output.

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

/// The output of a query: its main output and its debug output, as SUP
/// lines.
#[derive(Debug, Default, PartialEq)]
struct Output {
    main: Vec<String>,
    debug: Vec<String>,
}

fn lines(s: &str) -> Vec<String> {
    s.lines().map(String::from).collect()
}

/// Runs Go's `super` on `query` with `input` on standard input.  Returns
/// its standard output and standard error, or, if it fails, its standard
/// error in `Err`.
fn run_go(sup: &Path, query: &str, input: &str) -> Result<Output, String> {
    let mut child = Command::new(sup)
        .args(["-dynamic", "-i", "sup", "-s", "-c", query, "-"])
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
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if !out.status.success() {
        return Err(stderr.trim_end().to_string());
    }
    Ok(Output {
        main: lines(&String::from_utf8(out.stdout).unwrap()),
        debug: lines(&stderr),
    })
}

/// Go's DAG for `query` on standard input.
fn compile(sup: &Path, query: &str) -> Result<dag::Main, String> {
    compile_as(sup, query, "sup")
}

/// Go's DAG for `query` on standard input in `format`.
fn compile_as(sup: &Path, query: &str, format: &str) -> Result<dag::Main, String> {
    let args = [
        "compile",
        "-dag",
        "-O",
        "-P",
        "1",
        "-dynamic",
        "-i",
        format,
        "-f",
        "bsup",
        query,
        "stdio:stdin",
    ];
    let out = Command::new(sup)
        .args(args)
        .output()
        .expect("running super");
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim_end().to_string());
    }
    Ok(dag::Main::from_bsup(&out.stdout).expect("reading DAG"))
}

/// Runs `main` on `input` on the Rust runtime and returns its output, or
/// the error it fails with.
fn run_rust(main: &dag::Main, input: &str) -> Result<Output, String> {
    run_rust_cap(main, input, 0)
}

/// Like [`run_rust`], but values are read `cap` a vector (if not 0) where
/// the format is detected, as `-inputcap` sets.
fn run_rust_cap(main: &dag::Main, input: &str, cap: usize) -> Result<Output, String> {
    let mut env = Environment::new();
    env.reader_opts.input_cap = cap;
    env.add_source("stdio:stdin", input.as_bytes().to_vec());
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let mut q = Query::new(&rctx, Arc::new(env), main).map_err(|e| e.to_string())?;
    // Each output has a writer of its own, as in Go's `super`, so each
    // declares the named types it uses.
    let (mut main_f, mut debug_f) = (
        superdb::sup::Formatter::new(),
        superdb::sup::Formatter::new(),
    );
    let mut out = Output::default();
    while let Some(vec) = q.pull(false).map_err(|e| e.to_string())? {
        let (Some(vec), label) = unlabel(&vec) else {
            continue;
        };
        let (dst, f) = if label == "debug" {
            (&mut out.debug, &mut debug_f)
        } else {
            (&mut out.main, &mut main_f)
        };
        for v in to_values(vec).map_err(|e| e.to_string())? {
            dst.extend(f.format(&v).lines().map(go_zero));
        }
    }
    Ok(out)
}

/// `line` as Go formats it: Go formats -0 as `0.`, a Go bug the Rust
/// formatter fixes (see "SUP formats -0.0 as `0.`" in
/// port/DIVERGENCES.md).  Inputs hold no other numbers that start with
/// `-0.`.
fn go_zero(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(k) = rest.find("-0.") {
        let after = &rest[k + 3..];
        out.push_str(&rest[..k]);
        if after.starts_with(|c: char| c.is_ascii_digit()) {
            out.push_str("-0.");
        } else {
            out.push_str("0.");
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Cases whose expected output differs from Go's because the port fixes
/// a Go bug (see port/DIVERGENCES.md): (query, input, expected main
/// output, expected debug output).
const DIVERGENT: &[(&str, &str, &[&str], &[&str])] = &[
    // uniq passed done: Go returns the pending run instead of EOS, and
    // the subquery hangs.
    (
        "values [(unnest this | uniq | head 1)]",
        "[1,1,2] [3,4] [5,6]",
        &["[1]", "[3]", "[5]"],
        &[],
    ),
    (
        "values [(unnest this | uniq -c | head 1)]",
        "[1,2] [3,3,4]",
        &["[{value:1,count:1}]", "[{value:3,count:2}]"],
        &[],
    ),
    // debug with a filter that's false for a whole vector: Go evaluates
    // the expression on a nil vector and panics.
    ("debug {x:this} filter (this>5)", "1 2", &["1", "2"], &[]),
    ("debug [this] filter (this>5) | count()", "1 2", &["2"], &[]),
    // distinct: Go inserts a Dynamic key a type at a time and passes the
    // row it inserts first with a new key, here {x?:1}, where {x:1}::rec
    // has the same key (1) earlier.
    (
        "distinct x",
        "type rec={x:int64}\n{x?:0} {x:1}::rec {x?:1}",
        &["{x?:0}", "type rec={x:int64}", "{x:1}::rec"],
        &[],
    ),
    (
        "distinct this?.x",
        "type rec={x:int64}\n{x?:0} {x:1}::rec {x?:1}",
        &["{x?:0}", "type rec={x:int64}", "{x:1}::rec"],
        &[],
    ),
    // distinct: Go takes a value in a union as different from the value.
    (
        "distinct this",
        "1 1 1::(int64|null) {x:1} {x?:1} {x?:1} NaN NaN -0. 0.",
        &["1", "{x:1}", "{x?:1}", "NaN", "0.", "0."],
        &[],
    ),
];

/// Queries whose output is checked not against Go but against the Rust
/// runtime reading one value a vector, since Go gives the wrong rows
/// (see the distinct cases of [`DIVERGENT`]): with one value a vector,
/// each key is inserted in row order, so the rows that pass are the first
/// with each key whatever the implementation.
const FIRST_ROWS: &[&str] = &["distinct x", "distinct this?.x", "distinct {a:x}"];

/// Queries whose keys may be unions, which Go takes as different from
/// their values, so they're checked against Go only on input with no unions
/// and otherwise as [`FIRST_ROWS`] are.
const UNION_KEYS: &[&str] = &[
    "distinct this",
    "skip 1 | distinct this",
    "skip 61 | distinct this",
    "where this!=1 | distinct this",
    "distinct this | distinct typeof(this)",
    "distinct this | head 7",
];

/// What the output of a query is checked against.
#[derive(Clone, Copy, PartialEq)]
enum Oracle {
    Go,
    /// The Rust runtime reading one value a vector.
    OneAVector,
}

/// Checks `query` on `input` against Go, or against [`DIVERGENT`], and
/// returns a description of the difference, if any.
fn check(sup: &Path, query: &str, input: &str, oracle: Oracle) -> Option<String> {
    let want = match DIVERGENT
        .iter()
        .find(|(q, i, _, _)| *q == query && *i == input)
    {
        Some((_, _, main, debug)) => Output {
            main: main.iter().map(|s| s.to_string()).collect(),
            debug: debug.iter().map(|s| s.to_string()).collect(),
        },
        None if oracle == Oracle::OneAVector || FIRST_ROWS.contains(&query) => {
            match compile_as(sup, query, "auto").and_then(|main| run_rust_cap(&main, input, 1)) {
                Ok(out) => out,
                Err(err) => return Some(format!("{query:?}: one a vector fails: {err}")),
            }
        }
        None => match run_go(sup, query, input) {
            Ok(out) => out,
            Err(err) => return Some(format!("{query:?}: Go fails: {err}")),
        },
    };
    let main = match compile(sup, query) {
        Ok(main) => main,
        Err(err) => return Some(format!("{query:?}: compile error {err}")),
    };
    let mut got = match run_rust(&main, input) {
        Ok(got) => got,
        Err(err) => return Some(format!("{query:?}: Rust error {err}")),
    };
    let mut want = want;
    if query.contains("count()") {
        // An order-insensitive aggregate lets Go scan its input out of
        // order, so the values debug sees before it come in any order.
        want.debug.sort();
        got.debug.sort();
    }
    for (what, want, got) in [
        ("main", &want.main, &got.main),
        ("debug", &want.debug, &got.debug),
    ] {
        if want == got {
            continue;
        }
        let at = got
            .iter()
            .zip(want)
            .position(|(g, w)| g != w)
            .unwrap_or(got.len().min(want.len()));
        let line = |v: &[String]| v.get(at).cloned().unwrap_or_else(|| "<end>".into());
        return Some(format!(
            "{query:?}: {what} line {at} of {} (want) vs {} (got)\n  want {}\n  got  {}",
            want.len(),
            got.len(),
            line(want),
            line(got),
        ));
    }
    None
}

/// Checks each of `queries` on `input` and fails with every difference.
fn check_all(queries: &[&str], input: &str) {
    check_all_with(queries, input, Oracle::Go);
}

fn check_all_with(queries: &[&str], input: &str, oracle: Oracle) {
    let Some(sup) = go_super() else {
        return;
    };
    let failures: Vec<String> = std::thread::scope(|s| {
        let handles: Vec<_> = queries
            .iter()
            .map(|q| s.spawn(|| check(&sup, q, input, oracle)))
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().unwrap())
            .collect()
    });
    assert!(failures.is_empty(), "{}", failures.join("\n"));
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

/// The type declarations at the head of a random input.
const DECLS: &str = "type port=uint16\ntype rec={x:int64}";

/// A random value from a small pool, so that values repeat often.
fn value(r: &mut Rng, depth: u32) -> String {
    let n = if depth == 0 { 18 } else { 22 };
    match r.below(n) {
        0..=2 => r.below(3).to_string(),
        3 => format!("\"s{}\"", r.below(2)),
        4 => "null".into(),
        5 => format!("{}::(int64|null)", r.below(2)),
        6 => "null::(int64|null)".into(),
        7 => format!("error(\"e{}\")", r.below(2)),
        8 => "error(\"missing\")".into(),
        9 => "NaN".into(),
        10 => "-0.".into(),
        11 => "0.".into(),
        12 => format!("{}.5", r.below(2)),
        13 => format!("{}::port", r.below(2)),
        14 => format!("{}::(int64|string)", r.below(2)),
        15 => "\"u\"::(int64|string)".into(),
        16 => format!("{}::int32", r.below(2)),
        17 => "true".into(),
        18 => format!("{{x:{}}}", value(r, depth - 1)),
        19 => format!("{{x?:{}}}", r.below(2)),
        20 => format!("{{x:{}}}::rec", r.below(2)),
        _ => format!("[{},{}]", r.below(2), value(r, depth - 1)),
    }
}

/// `n` random values, one per line, after the declarations.  Half of the
/// time a value repeats the one before it, so runs are common.
fn random_input(n: usize, seed: u64) -> String {
    let mut r = Rng(seed);
    let mut vals: Vec<String> = Vec::with_capacity(n);
    for _ in 0..n {
        let v = match vals.last() {
            Some(last) if r.below(2) == 0 => last.clone(),
            _ => value(&mut r, 2),
        };
        vals.push(v);
    }
    format!("{DECLS}\n{}", vals.join("\n"))
}

/// `n` random arrays of up to 12 values each, for subqueries.
fn random_arrays(n: usize, seed: u64) -> String {
    let mut r = Rng(seed);
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let len = r.below(13) as usize;
        let mut elems: Vec<String> = Vec::with_capacity(len);
        for _ in 0..len {
            let v = match elems.last() {
                Some(last) if r.below(2) == 0 => last.clone(),
                _ => value(&mut r, 1),
            };
            elems.push(v);
        }
        out.push(format!("[{}]", elems.join(",")));
    }
    format!("{DECLS}\n{}", out.join("\n"))
}

/// The queries run over random values.
const RANDOM_QUERIES: &[&str] = &[
    // uniq
    "uniq",
    "uniq -c",
    "uniq | uniq",
    "uniq -c | uniq -c",
    "skip 1 | uniq",
    "skip 37 | uniq -c",
    "skip 99 | uniq",
    "where typeof(this)!=<string> | uniq -c",
    "where this!=1 | uniq",
    "values x | uniq -c",
    "uniq | count()",
    // skip
    "skip 0",
    "skip 1",
    "skip 99",
    "skip 100",
    "skip 101",
    "skip 777",
    "skip 1199",
    "skip 5000",
    "skip 3 | skip 150",
    "where typeof(this)!=<string> | skip 50",
    "skip 250 | head 5",
    // distinct
    "distinct this",
    "distinct x",
    "distinct this?.x",
    "distinct typeof(this)",
    "distinct {a:x}",
    "distinct [this, x]",
    "skip 1 | distinct this",
    "skip 61 | distinct this",
    "where this!=1 | distinct this",
    "distinct this | distinct typeof(this)",
    "distinct this | head 7",
    // debug
    "debug",
    "debug {d:this}",
    "debug {d:this} | count()",
    "debug x",
    "debug ok(x)",
    "debug this filter (this==1)",
    "debug {d:this} filter (typeof(this)==<int64>) | uniq",
    "debug [this] | head 3",
    "skip 13 | debug {d:this} | skip 200",
];

/// The queries run over random arrays, with subqueries.
const ARRAY_QUERIES: &[&str] = &[
    "values [(unnest this | uniq)]",
    "values [(unnest this | uniq -c)]",
    "unnest this into (uniq)",
    "unnest this into (uniq -c | count())",
    "values [(unnest this | skip 2)]",
    "unnest this into (skip 1 | skip 1)",
    "values [(unnest this | distinct this)]",
    "unnest this into (distinct typeof(this))",
    "unnest this into (distinct this | count())",
    "values [(unnest this | skip 1 | distinct this | uniq)]",
    "unnest this into (debug {d:this} | count())",
    "values (unnest this | distinct this | head 1)",
    "values [(unnest this | skip 1 | head 2)]",
];

#[test]
fn random_values() {
    // 1,200 values (twelve batches), or 600 at the small scale.
    let n = superdb_testutil::scaled(600, 1200);
    check_random(&random_input(n, 0x5eed));
}

/// Checks [`RANDOM_QUERIES`] on `input`.
fn check_random(input: &str) {
    let of = |keep: &dyn Fn(&str) -> bool| -> Vec<&str> {
        RANDOM_QUERIES.iter().copied().filter(|q| keep(q)).collect()
    };
    let no_unions: Vec<&str> = input.lines().filter(|l| !l.contains("::(")).collect();
    let no_unions = no_unions.join("\n");
    // The key is a record that a union is in, not a union, so whether it
    // equals another still depends on the other keys in its vector.
    let in_record = |q: &str| q == "distinct {a:x}";
    let unions = |q: &str| UNION_KEYS.contains(&q);
    check_all(&of(&|q| !unions(q) && !in_record(q)), input);
    check_all(&of(&|q| unions(q) || in_record(q)), &no_unions);
    check_all_with(&of(&unions), input, Oracle::OneAVector);
}

/// A second seed, at full scale only (see `superdb_testutil::SCALE_VAR`).
#[test]
fn random_values_other_seed() {
    if superdb_testutil::scale() != superdb_testutil::Scale::Full {
        return;
    }
    check_random(&random_input(1530, 0xbeef_cafe));
}

#[test]
fn random_arrays_in_subqueries() {
    // 400 arrays (four batches), or 200 at the small scale.
    let n = superdb_testutil::scaled(200, 400);
    check_all(ARRAY_QUERIES, &random_arrays(n, 0xa77a));
}

/// Checks that shifting where the batches begin and end doesn't change
/// what an operator outputs: `skip k` before it drops the first `k` values,
/// which shifts every later boundary by `k`.  The output must equal the
/// output of the unshifted query with the first `k` values removed from
/// its input.
#[test]
fn batch_boundaries() {
    let Some(sup) = go_super() else {
        return;
    };
    let input = random_input(500, 0x0bad_5eed);
    let (decls, vals) = input.split_at(DECLS.len() + 1);
    let vals: Vec<&str> = vals.lines().collect();
    for op in ["uniq", "uniq -c", "distinct this", "debug {d:this}"] {
        for k in [1, 17, 50, 99, 100, 101, 263] {
            let shifted = format!("skip {k} | {op}");
            let main = compile(&sup, &shifted).unwrap();
            let got = run_rust(&main, &input).unwrap();
            let rest = format!("{decls}{}", vals[k..].join("\n"));
            let main = compile(&sup, op).unwrap();
            let want = run_rust(&main, &rest).unwrap();
            assert_eq!(got, want, "{shifted}");
        }
    }
}

#[test]
fn edge_cases() {
    check_all(&["uniq", "uniq -c", "distinct this", "skip 1", "debug"], "");
    check_all(
        &["uniq -c", "distinct this", "skip 2"],
        "1 1 1::(int64|null) {x:1} {x?:1} {x?:1} NaN NaN -0. 0.",
    );
    // Nothing downstream wants values, so debug sees none.
    check_all(
        &[
            "debug {d:this} | head 0",
            "debug {d:this} | fork (head 0) (head 0)",
            "values 1 | debug {d:this} | head 0",
        ],
        "1 2",
    );
    // An option key matches a key equal to its payload, and an option's
    // none matches a plain none (a missing field).
    check_all(
        &["distinct this?.x", "distinct x"],
        "{x?:1} {x:1} {x?:none::int64} {y:2} {x:1::int32}",
    );
}

#[test]
fn go_bugs() {
    let Some(sup) = go_super() else {
        return;
    };
    let failures: Vec<String> = DIVERGENT
        .iter()
        .filter_map(|(q, i, _, _)| check(&sup, q, i, Oracle::Go))
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Compiles `query` with the Rust compiler.
fn compile_rust(query: &str) -> dag::Main {
    use superdb_compiler::{compiler, parser};
    let ast = parser::parse_text(query).expect("parsing");
    let env = compiler::Environment {
        dynamic: true,
        ..Default::default()
    };
    let mut main = compiler::analyze(&ast, &env, false).expect("analyzing");
    compiler::optimize(&mut main, &env, 1).expect("optimizing");
    main
}

/// A fork whose branches all want nothing gets done in each subquery
/// stream before it starts, passes it up to the outer fork, and the next
/// stream reaches both.  (A router that loses the done, or doesn't pass it
/// up, hangs here: there's no timeout, so a regression shows as a hang.)
/// Needs no Go.
#[test]
fn fork_of_head_zeros_in_subqueries() {
    let main = compile_rust(
        "values {a:[1,2]}, {a:[3]}, {a:[]}, {a:[4,5,6]}, {a:[7]} \
         | values [unnest a | fork (fork (head 0) (head 0)) (pass)] \
         | sum(len(this))",
    );
    let got = run_rust(&main, "").unwrap();
    assert_eq!(got.main, ["7"]);
    assert!(got.debug.is_empty());
}

//! Sorting (`sort` and `top`) on the Rust runtime checked against Go's
//! `super`.
//!
//! Each query is compiled by Go (`super compile`, as the ztest runner
//! does) twice: unsplit (`-P 1`) and as Go parallelizes it (`-P 2`),
//! which sorts each of two parallel paths and merges them.  The Rust
//! runtime has no scatter yet, so the parallel DAG runs with its scatter
//! replaced by a fork of paths that each scan a chunk of the input, in
//! order, which is how Go's scatter splits it.
//!
//! Go's own output orders values with equal sort keys as its parallel
//! paths happen to split them, so Go's reference output comes from a
//! query that breaks ties by each input value's `seq` field, which a
//! stable sort must match.  (Queries with no ties, or over inputs small
//! enough that Go sorts them on one path, are their own references.)
//!
//! These tests need Go's `super`: set SUPER to its path.  Without it,
//! they pass without checking anything.
//!
//! The random queries run on 12 inputs, or 4 with SUPER_TEST_SCALE=quick.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::op::sort::MEM_MAX_BYTES;
use superdb_runtime::vio::Puller;
use superdb_vector::{to_values, unlabel};

/// Held by tests that change [`MEM_MAX_BYTES`].
static MEM_MAX_LOCK: Mutex<()> = Mutex::new(());

/// Runs `f` with [`MEM_MAX_BYTES`] set to `n`.
fn with_mem_max<T>(n: usize, f: impl FnOnce() -> T) -> T {
    let _lock = MEM_MAX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let old = MEM_MAX_BYTES.swap(n, Ordering::Relaxed);
    let out = f();
    MEM_MAX_BYTES.store(old, Ordering::Relaxed);
    out
}

fn go_super() -> Option<PathBuf> {
    std::env::var_os("SUPER")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Runs `super` with `args` and `input` on standard input.  Returns its
/// standard output or, if it fails, its standard error in `Err`.
fn run_go(sup: &Path, args: &[&str], input: &str) -> Result<String, String> {
    let mut child = Command::new(sup)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("running super");
    // `super compile` doesn't read its input, so write it on a thread of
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

/// Go's DAG for `query` on standard input with `parallel` paths.
fn compile(sup: &Path, query: &str, parallel: usize) -> Result<dag::Main, String> {
    let p = parallel.to_string();
    let args = [
        "compile",
        "-dag",
        "-O",
        "-P",
        &p,
        "-f",
        "bsup",
        query,
        "stdio:stdin",
    ];
    let bsup = Command::new(sup)
        .args(args)
        .output()
        .expect("running super");
    if !bsup.status.success() {
        return Err(String::from_utf8_lossy(&bsup.stderr).trim_end().to_string());
    }
    Ok(dag::Main::from_bsup(&bsup.stdout).expect("reading DAG"))
}

/// Runs `main` with `sources` and returns its output as SUP lines.
fn run(main: &dag::Main, sources: &[(String, String)]) -> Result<Vec<String>, String> {
    let mut env = Environment::new();
    for (name, input) in sources {
        env.add_source(name, input.as_bytes().to_vec());
    }
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let mut q = Query::new(&rctx, Arc::new(env), main).map_err(|e| e.to_string())?;
    let mut f = superdb::sup::Formatter::new();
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

/// Replaces the scatter that follows the scan of `main` with a fork whose
/// paths each scan one of `chunks` (named `chunk0`, ...), as Go's
/// scatter splits a scan among its paths.  Returns `None` if `main` has
/// no such scatter.
fn split(main: &dag::Main, input: &[String]) -> Option<(dag::Main, Vec<(String, String)>)> {
    let body = &main.body;
    let (Some(dag::Op::FileScan(scan)), Some(dag::Op::ScatterOp(scatter))) =
        (body.first(), body.get(1))
    else {
        return None;
    };
    let n = scatter.paths.len();
    let mut sources = Vec::new();
    let mut paths = Vec::new();
    for (i, path) in scatter.paths.iter().enumerate() {
        let name = format!("chunk{i}");
        let (lo, hi) = (i * input.len() / n, (i + 1) * input.len() / n);
        sources.push((name.clone(), input[lo..hi].join("\n")));
        let mut scan = scan.clone();
        scan.paths = vec![name];
        let mut seq = vec![dag::Op::FileScan(scan)];
        seq.extend(path.iter().cloned());
        paths.push(seq);
    }
    let mut split = main.clone();
    split.body = vec![dag::ForkOp { paths }.into()];
    split.body.extend(body[2..].iter().cloned());
    Some((split, sources))
}

fn lines(s: &str) -> Vec<String> {
    s.lines().map(String::from).collect()
}

/// A query, its reference query, and an input, one value per line.
struct Case {
    query: String,
    reference: String,
    input: Vec<String>,
    /// Check the query run as Go parallelizes it.
    split: bool,
}

fn case(query: impl Into<String>, reference: impl Into<String>, input: &[String]) -> Case {
    Case {
        query: query.into(),
        reference: reference.into(),
        input: input.to_vec(),
        split: true,
    }
}

/// Checks the case's query, unsplit and split as Go parallelizes it,
/// against Go's output for its reference.  Returns whether it ran split.
/// `go_args` are more flags for Go.
fn check(sup: &Path, c: &Case, go_args: &[&str]) -> Result<bool, String> {
    let (query, reference, input) = (c.query.as_str(), c.reference.as_str(), &c.input);
    let text = input.join("\n");
    let ctx = format!("query: {query}\ninput: {}", abbrev(&input.join(" ")));
    let go = |q: &str| {
        let mut args = go_args.to_vec();
        args.extend(["-s", "-c", q, "-"]);
        run_go(sup, &args, &text).map(|s| lines(&s))
    };
    let want = go(reference).map_err(|e| format!("Go fails on {reference}: {e}\n{ctx}"))?;
    let sources = vec![("stdio:stdin".to_string(), text.clone())];
    let unsplit = compile(sup, query, 1).map_err(|e| format!("Go fails to compile: {e}"))?;
    let mut runs = vec![("unsplit".to_string(), run(&unsplit, &sources))];
    let par = compile(sup, query, 2).map_err(|e| format!("Go fails to compile: {e}"))?;
    let mut ran_split = false;
    if c.split
        && let Some((main, sources)) = split(&par, input)
    {
        runs.push(("split".to_string(), run(&main, &sources)));
        ran_split = true;
    }
    for (what, got) in runs {
        // A part of the runtime that isn't ported yet leaves nothing to
        // check.
        if let Err(e) = &got
            && e.starts_with("not yet supported by the Rust runtime")
        {
            eprintln!("SKIPPED {query}: {e}");
            continue;
        }
        let got = got.map_err(|e| format!("{what}: Rust fails: {e}\n{ctx}"))?;
        // Go's SUP formats -0. as 0. (see port/DIVERGENCES.md).
        let got: Vec<String> = got.iter().map(|l| go_zero(l)).collect();
        if got != want {
            return Err(first_diff(&what, &ctx, &want, &got));
        }
    }
    Ok(ran_split)
}

/// `line` with each -0. as Go's SUP formats it, 0. (see
/// port/DIVERGENCES.md).
fn go_zero(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(i) = rest.find("-0.") {
        let after = &rest[i + 3..];
        let digit = after.starts_with(|c: char| c.is_ascii_digit() || c == 'e');
        let before = rest[..i].chars().last();
        // Not part of a number, such as 1e-0.5 (which SUP doesn't write).
        let number = before.is_some_and(|c| c.is_ascii_alphanumeric());
        out.push_str(&rest[..i]);
        out.push_str(if digit || number { "-0." } else { "0." });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Describes the first difference of `got` from `want`.
fn first_diff(what: &str, ctx: &str, want: &[String], got: &[String]) -> String {
    let i = got
        .iter()
        .zip(want)
        .position(|(a, b)| a != b)
        .unwrap_or(got.len().min(want.len()));
    format!(
        "{what}\n{ctx}\n{} lines, want {}; first difference at line {i}\nwant: {:?}\ngot:  {:?}",
        got.len(),
        want.len(),
        want.get(i),
        got.get(i)
    )
}

fn abbrev(s: &str) -> String {
    if s.len() <= 200 {
        return s.to_string();
    }
    let mut end = 200;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... ({} bytes)", &s[..end], s.len())
}

/// The queries for each list of sort keys, with their reference queries:
/// sort, and top with limits below, at, and above the input's length.
fn sort_and_top(keys: &str, n: usize) -> Vec<(String, String)> {
    let mut out = vec![(format!("sort {keys}"), format!("sort {keys}, seq"))];
    for limit in [1, 2, 7, n.saturating_sub(1).max(1), n, n + 5] {
        out.push((
            format!("top {limit} {keys}"),
            format!("sort {keys}, seq | head {limit}"),
        ));
    }
    out
}

/// Runs the checks of `cases` in parallel and fails with every
/// difference, or if no case ran split.
fn check_all(cases: Vec<Case>, go_args: &[&str]) {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let any_split = cases.iter().any(|c| c.split);
    let cases = Arc::new(cases);
    let next = Arc::new(AtomicUsize::new(0));
    let splits = Arc::new(AtomicUsize::new(0));
    let failures = Arc::new(Mutex::new(Vec::new()));
    let go_args: Vec<String> = go_args.iter().map(|s| s.to_string()).collect();
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let (sup, cases, next, splits, failures, go_args) = (
                sup.clone(),
                cases.clone(),
                next.clone(),
                splits.clone(),
                failures.clone(),
                go_args.clone(),
            );
            std::thread::spawn(move || {
                let go_args: Vec<&str> = go_args.iter().map(String::as_str).collect();
                while let Some(c) = cases.get(next.fetch_add(1, Ordering::Relaxed)) {
                    match check(&sup, c, &go_args) {
                        Ok(true) => _ = splits.fetch_add(1, Ordering::Relaxed),
                        Ok(false) => {}
                        Err(e) => failures.lock().unwrap().push(e),
                    }
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let failures = failures.lock().unwrap();
    assert!(
        failures.is_empty(),
        "{} failures:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
    assert!(
        !any_split || splits.load(Ordering::Relaxed) > 0,
        "no case ran as Go parallelizes it"
    );
}

/// Values of every kind, including values that compare equal across
/// types (1, 1::uint8, 1.), NaN, -0. and 0., nulls of several types,
/// unions, errors, and containers.  (Named types need declarations on
/// lines of their own, so [`guessed_key`] has them.)
const MIXED: &[&str] = &[
    "1",
    "-1",
    "0",
    "1::uint8",
    "255::uint8",
    "-128::int8",
    "18446744073709551615",
    "9223372036854775807",
    "-9223372036854775808",
    "1.",
    "1.5",
    "-0.",
    "0.",
    "NaN",
    "+Inf",
    "-Inf",
    "1e300",
    "-1e-300",
    "3.5::float32",
    "2.5::float16",
    "\"a\"",
    "\"\"",
    "\"b\"",
    "\"ab\"",
    "\"B\"",
    "\"é\"",
    "0x00",
    "0x",
    "0xff",
    "0x0001",
    "true",
    "false",
    "null",
    "null::(int64|null)",
    "null::(string|null)",
    "null::(null|{a:int64})",
    "1.2.3.4",
    "10.0.0.1",
    "::1",
    "ffff::",
    "10.0.0.0/8",
    "10.0.0.0/16",
    "1s",
    "-1s",
    "1ns",
    "2020-01-01T00:00:00Z",
    "1970-01-01T00:00:00Z",
    "{a:1}",
    "{a:\"x\"}",
    "{a:1,b:2}",
    "{b:1}",
    "{}",
    "[1,2]",
    "[1]",
    "[]::[int64]",
    "[2]",
    "[1,null]",
    "[null]::[int64|null]",
    "[\"a\"]",
    "[1,\"a\"]",
    "[[1,2],[3]]",
    "[[1],[3]]",
    "set[1,2]",
    "set[2]",
    "map{1:2}",
    "map{1:1}",
    "error(\"x\")",
    "error(\"a\")",
    "error(1)",
    "error(\"missing\")",
    "<int64>",
    "<string>",
    "<{a:int64}>",
    "1::(int64|string)",
    "\"x\"::(int64|string)",
    "null::(int64|string|null)",
    "[1::(int64|string),\"a\"::(int64|string)]",
    "\"a\"::enum(a,b)",
    "\"b\"::enum(a,b)",
    "00000000-0000-0000-0000-000000000001",
];

/// `{seq:i,v:x}` for each `x` of `vals`, then each again (so every key
/// ties with another), and three values with no `v`.
fn records(vals: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for v in vals.iter().chain(vals) {
        out.push(format!("{{seq:{},v:{v}}}", out.len()));
    }
    for _ in 0..3 {
        out.push(format!("{{seq:{},w:1}}", out.len()));
    }
    out
}

#[test]
fn mixed_types() {
    check_all(mixed_types_cases(), &[]);
}

/// [`mixed_types`] and [`many_keys`] with every vector a sort receives
/// spilled.
#[test]
fn mixed_types_and_many_keys_spilled() {
    let mut cases = mixed_types_cases();
    cases.extend(many_keys_cases());
    with_mem_max(1, || check_all(cases, &[]));
}

fn mixed_types_cases() -> Vec<Case> {
    let input = records(MIXED);
    let mut cases = Vec::new();
    for keys in [
        "v",
        "v desc",
        "v nulls first",
        "v desc nulls first",
        "v asc nulls last",
        "typeof(v), v desc",
        "v.a, v desc",
    ] {
        for (q, r) in sort_and_top(keys, input.len()) {
            cases.push(case(q, r, &input));
        }
    }
    cases
}

/// Nets whose order differs if prefix length is compared before masked
/// address: super (built with Go 1.27, whose `netip.Prefix.Compare`
/// orders by masked address, with IPv4 first, then by prefix length)
/// puts 10.0.0.0/16 before 11.0.0.0/8, and 2001::/16 before
/// 2001:db8::/32 before 2001:db8:1::/48 but after ::1/128.
const NETS: &[&str] = &[
    "11.0.0.0/8",
    "10.0.0.0/16",
    "10.0.0.0/8",
    "9.0.0.0/24",
    "192.168.0.0/16",
    "10.0.0.0/32",
    "2001:db8:1::/48",
    "2001:db8::/32",
    "2001::/16",
    "::1/128",
    "::/0",
];

/// Sort, top and compare() order nets as Go does.
#[test]
fn nets() {
    let input = records(NETS);
    let mut cases = Vec::new();
    for keys in ["v", "v desc"] {
        for (q, r) in sort_and_top(keys, input.len()) {
            cases.push(case(q, r, &input));
        }
    }
    let pairs: Vec<String> = NETS
        .iter()
        .flat_map(|a| NETS.iter().map(move |b| format!("{{a:{a},b:{b}}}")))
        .collect();
    let q = "values compare(a, b), a < b, a == b";
    cases.push(case(q, q, &pairs));
    check_all(cases, &[]);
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

/// Records of six fields of few distinct values (often null, sometimes
/// of other types or absent), so sorts compare many keys.
fn many_keys_input(n: usize, seed: u64) -> Vec<String> {
    let mut r = Rng(seed);
    (0..n)
        .map(|i| {
            let mut fields = vec![format!("seq:{i}")];
            for name in ["a", "b", "c", "d", "e", "f"] {
                let v = match r.below(12) {
                    0 => continue,
                    1 => "null".to_string(),
                    2 => format!("\"{}\"", r.below(3)),
                    3 => format!("{}.5", r.below(3)),
                    _ => r.below(3).to_string(),
                };
                fields.push(format!("{name}:{v}"));
            }
            format!("{{{}}}", fields.join(","))
        })
        .collect()
}

#[test]
fn many_keys() {
    check_all(many_keys_cases(), &[]);
}

fn many_keys_cases() -> Vec<Case> {
    let input = many_keys_input(500, 7);
    let mut cases = Vec::new();
    for keys in [
        "a",
        "a, b",
        "a, b desc, c nulls first, d, e desc nulls first, f",
        "f desc, e, d desc, c, b nulls first, a desc nulls last",
        "a+b, c",
    ] {
        for (q, r) in sort_and_top(keys, input.len()) {
            cases.push(case(q, r, &input));
        }
    }
    cases
}

/// `sort` and `top` with no keys guess one from the first value, which Go
/// doesn't parallelize.
#[test]
fn guessed_key() {
    let inputs: &[&[&str]] = &[
        &["{s:\"b\",x:2}", "{s:\"a\",x:1}", "{s:\"c\",x:1}", "{x:0}"],
        &["{s:\"b\",f:2.5}", "{s:\"a\",f:1.}", "{f:-1.,s:\"c\"}"],
        &[
            "{ts:2020-01-01T00:00:00Z,s:\"b\"}",
            "{ts:2021-01-01T00:00:00Z,s:\"a\"}",
        ],
        &["{ts:2020-01-01T00:00:00Z}", "{ts:2019-01-01T00:00:00Z}"],
        &["{r:{s:\"x\",n:{i:2}}}", "{r:{s:\"y\",n:{i:1}}}"],
        &["{a:{b:\"x\"},c:1.5}", "{a:{b:\"a\"},c:0.5}"],
        &["{a:{b:\"x\"}}", "{a:{b:\"a\"}}", "{a:{b:\"m\"}}"],
        &["3", "1", "\"a\"", "2", "null"],
        &["type foo={x:int64}", "{x:1}::foo", "{x:0}::foo", "{x:2}"],
        &["type p=uint16", "{p:3::p,s:\"a\"}", "{p:1::p,s:\"b\"}"],
        &["{u:1::uint8,s:\"x\"}", "{u:0::uint8,s:\"y\"}"],
    ];
    let mut cases = Vec::new();
    for input in inputs {
        let input: Vec<String> = input.iter().map(|s| s.to_string()).collect();
        for q in ["sort", "sort -r", "top 2", "top -r 1", "top 10"] {
            cases.push(Case {
                split: false,
                ..case(q, q, &input)
            });
        }
    }
    // Go's sort evaluates a guessed key as its sam package does, so a
    // value that isn't a record has the key error("missing"), as does a
    // record without the field.  Go's top and the port evaluate it as the
    // vector runtime does, which gives the first an error of its own (see
    // port/DIVERGENCES.md).
    let input: Vec<String> = ["{x:1}", "{y:0}", "{x:0}", "3"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    for (q, r) in [("sort", "top 10"), ("sort -r", "top -r 10")] {
        cases.push(Case {
            split: false,
            ..case(q, r, &input)
        });
    }
    check_all(cases, &[]);
}

/// Inputs big enough that Go reads them in many batches over both of its
/// parallel paths, and the Rust sort spills them to disk many times (as
/// does Go's, with `-sortmem`).
#[test]
fn large() {
    let mut r = Rng(1);
    let input: Vec<String> = (0..100_000)
        .map(|i| match r.below(20) {
            0 => format!("{{seq:{i},k:null}}"),
            1 => format!("{{seq:{i},k:\"s{}\"}}", r.below(30)),
            2 => format!("{{seq:{i},k:{}.5}}", r.below(30)),
            3 => format!("{{seq:{i}}}"),
            _ => format!("{{seq:{i},k:{}}}", r.below(100)),
        })
        .collect();
    let many = many_keys_input(50_000, 3);
    let mut cases = Vec::new();
    for keys in ["k", "k desc nulls first"] {
        cases.push(case(
            format!("sort {keys}"),
            format!("sort {keys}, seq"),
            &input,
        ));
        for limit in [1, 100, 5000] {
            cases.push(case(
                format!("top {limit} {keys}"),
                format!("sort {keys}, seq | head {limit}"),
                &input,
            ));
        }
    }
    let keys = "a, b desc, c nulls first, d, e desc nulls first, f";
    cases.push(case(
        format!("sort {keys}"),
        format!("sort {keys}, seq"),
        &many,
    ));
    cases.push(case(
        format!("top 1000 {keys}"),
        format!("sort {keys}, seq | head 1000"),
        &many,
    ));
    with_mem_max(64 << 10, || check_all(cases, &["-sortmem", "64KiB"]));
}

/// Sorts followed by operators that stop them early, and subqueries
/// that sort several streams through one pipeline.
#[test]
fn early_stop_and_streams() {
    let input = many_keys_input(3000, 11);
    let mut cases = Vec::new();
    for (q, r) in [
        ("sort a, b | head 3", "sort a, b, seq | head 3"),
        // (Not sort followed by tail: Go's optimizer turns it into a top
        // that gives other values; see port/DIVERGENCES.md.)
        ("sort a desc", "sort a desc, seq"),
        ("top 5 a | head 1", "sort a, seq | head 1"),
        (
            "sort a | head 10 | sort b desc | head 4",
            "sort a, seq | head 10 | sort b desc, seq | head 4",
        ),
        (
            "fork (sort a | head 2) (top 2 b) | sort seq",
            "fork (sort a, seq | head 2) (sort b, seq | head 2) | sort seq",
        ),
        (
            "values {s:seq,t:(values 3,1,2 | sort this | collect(this))} | head 3",
            "values {s:seq,t:[1,2,3]} | head 3",
        ),
        (
            "values {s:seq,t:(values 3,1,2 | top 2 this | collect(this))} | head 3",
            "values {s:seq,t:[1,2]} | head 3",
        ),
    ] {
        cases.push(case(q, r, &input));
    }
    check_all(cases, &[]);
}

/// Numbers of several types near 2^53, where an int64 or uint64 and a
/// float64 compare as float64s, so comparisons aren't transitive (2^53+1
/// equals 2^53. equals 2^53, but 2^53 < 2^53+1) and the order a sort gives
/// depends on its algorithm.  These are few enough that Go sorts them on
/// one path (with 150, it sometimes splits them), and the order of merged
/// parallel paths would differ, so they run only unsplit.
#[test]
fn intransitive_numbers() {
    let mut r = Rng(5);
    let base: u64 = 1 << 53;
    let input: Vec<String> = (0..80)
        .map(|i| {
            let d = r.below(6);
            let v = match r.below(4) {
                0 => format!("{}.", base + 2 * (d / 2)),
                1 => format!("{}::uint64", base + d),
                2 => format!("-{}", base + d),
                _ => format!("{}", base + d),
            };
            format!("{{seq:{i},x:{v}}}")
        })
        .collect();
    let mut cases = Vec::new();
    for q in [
        "sort x",
        "sort x desc",
        "top 1 x",
        "top 7 x",
        "top 25 x desc",
        "top 79 x",
        "top 80 x",
    ] {
        cases.push(Case {
            split: false,
            ..case(q, q, &input)
        });
    }
    check_all(cases, &[]);
}

/// The DAG of `from stdin | <op> | output main`.
fn dag_of(op: dag::Op) -> dag::Main {
    let scan = dag::FileScan {
        paths: vec!["stdio:stdin".into()],
        formats: vec!["sup".into()],
        delim: String::new(),
        pushdown: dag::Pushdown {
            has_projection: false,
            projection: vec![],
            type_projection: vec![],
            assert_projection: vec![],
            guard_projection: Vec::new(),
            type_paths: Vec::new(),
            data_filter: None,
            meta_filter: None,
            search_filter: None,
            unordered: false,
        },
        r#type: String::new(),
    };
    dag::Main {
        types: dag::TypeDefs(vec![]),
        funcs: vec![],
        materialized_defs: vec![],
        body: vec![
            scan.into(),
            op,
            dag::OutputOp {
                name: "main".into(),
            }
            .into(),
        ],
        ref_commits: Vec::new(),
    }
}

/// Sorts and tops of values nested nearly as deeply as a reader takes, by
/// the whole value, held in memory and spilled, on a thread with a
/// default-sized stack, as the runtime's threads have.  Comparing and
/// copying such values must grow the stack rather than overflow it.
#[test]
fn deep_values() {
    let depth = superdb::MAX_DEPTH - 1;
    let nest = |inner: &str| "[".repeat(depth) + inner + &"]".repeat(depth);
    let input: Vec<String> = ["3", "1", "null", "2", "1"]
        .iter()
        .map(|v| nest(v))
        .collect();
    let key = || dag::SortExpr {
        key: Some(dag::ThisExpr { chain: vec![] }.into()),
        order: dag::Which::Asc,
        nulls: dag::Nulls::Last,
    };
    let sort = dag_of(
        dag::SortOp {
            exprs: vec![key()],
            reverse: false,
        }
        .into(),
    );
    let top = dag_of(
        dag::TopOp {
            limit: 3,
            exprs: vec![key()],
            reverse: false,
        }
        .into(),
    );
    let sources = vec![("stdio:stdin".to_string(), input.join("\n"))];
    let inner = |out: Vec<String>| -> Vec<String> {
        out.iter()
            .map(|l| l.trim_matches(|c| c == '[' || c == ']').to_string())
            .collect()
    };
    for mem_max in [usize::MAX, 1] {
        let (sort, top, sources) = (sort.clone(), top.clone(), sources.clone());
        let (sorted, topped) = with_mem_max(mem_max, || {
            std::thread::Builder::new()
                .stack_size(2 << 20)
                .spawn(move || (run(&sort, &sources), run(&top, &sources)))
                .unwrap()
                .join()
                .unwrap()
        });
        assert_eq!(inner(sorted.unwrap()), ["1", "1", "2", "3", "null"]);
        assert_eq!(inner(topped.unwrap()), ["1", "1", "2"]);
    }
}

/// Values of super(all) sort by the values under them, as Go's top
/// sorts them.  (Go's sort compares their bodies byte by byte, giving
/// `2 0 null {x:1} 1 "a"`; see port/DIVERGENCES.md.)
#[test]
fn super_all_values() {
    let input = vec![r#"1::any "a"::any 0::any {x:1}::any null::any 2"#.to_string()];
    let sources = vec![("stdio:stdin".to_string(), input.join("\n"))];
    let key = || dag::SortExpr {
        key: Some(dag::ThisExpr { chain: vec![] }.into()),
        order: dag::Which::Asc,
        nulls: dag::Nulls::Last,
    };
    let sort = dag_of(
        dag::SortOp {
            exprs: vec![key()],
            reverse: false,
        }
        .into(),
    );
    let top = dag_of(
        dag::TopOp {
            limit: 10,
            exprs: vec![key()],
            reverse: false,
        }
        .into(),
    );
    let want = ["0", "1", "2", "\"a\"", "{x:1}", "null"];
    for main in [sort, top] {
        let got = run(&main, &sources).unwrap();
        let got: Vec<&str> = got.iter().map(|l| l.trim_end_matches("::any")).collect();
        assert_eq!(got, want);
    }
    check_all(
        vec![Case {
            split: false,
            ..case("sort this", "top 10 this", &input)
        }],
        &[],
    );
}

/// Inputs with super values at the top level and nested in arrays, sets,
/// maps, records and unions, including values of super types other than
/// super(all), each listed in the order in which they sort by `this`
/// ascending, which is the order of their defused values.  Each is a
/// value as read and as written by the SUP formatter, which writes
/// super values as the values under them.
const SUPER_VALUES: &[&[(&str, &str)]] = &[
    &[
        ("0::any", "0"),
        ("1::any", "1"),
        ("2", "2"),
        ("\"a\"::any", "\"a\""),
        ("{x:1}::any", "{x:1}"),
        ("null::any", "null"),
    ],
    &[
        ("[-1]", "[-1]"),
        ("[0::any]", "[0]"),
        ("[1]", "[1]"),
        ("[2::any]", "[2]"),
        ("[3::any,1::any]", "[3,1]"),
        ("[1.5]", "[1.5]"),
        ("[\"a\"::any]", "[\"a\"]"),
        ("[3::any,\"a\"::any]", "[3,\"a\"]"),
    ],
    &[
        ("{x:0}", "{x:0}"),
        ("{x:1::any}", "{x:1}"),
        ("{x:2::any}", "{x:2}"),
        ("{x:1.5}", "{x:1.5}"),
        ("{x:\"a\"::any}", "{x:\"a\"}"),
        ("{x:null::any}", "{x:null}"),
    ],
    &[
        ("set[0]", "set[0]"),
        ("set[1::any]", "set[1]"),
        ("set[2::any]", "set[2]"),
        ("set[1.5]", "set[1.5]"),
        ("set[\"a\"::any]", "set[\"a\"]"),
    ],
    // Maps compare by their bodies once their types match, as Go's do.
    &[
        ("map{0:1}", "map{0:1}"),
        ("map{-1::any:0}", "map{-1:0}"),
        ("map{2::any:0}", "map{2:0}"),
        ("map{1::any:\"x\"}", "map{1:\"x\"}"),
        ("map{1:[0]}", "map{1:[0]}"),
        ("map{1:[-1::any]}", "map{1:[-1]}"),
        ("map{1:[2::any]}", "map{1:[2]}"),
    ],
    &[
        ("\"b\"::([super(all)]|string)", "\"b\""),
        ("{x:-1::any}::({x:super(all)}|int64)", "{x:-1}"),
        ("{x:5}", "{x:5}"),
        ("[-2]", "[-2]"),
        ("[0]", "[0]"),
        ("[1::any]::([super(all)]|string)", "[1]"),
    ],
    &[
        ("[-7]", "[-7]"),
        ("[super(-5::(int64|string),<int64>)]", "[-5]"),
        ("[2]", "[2]"),
        ("[super(3::(int64|string),<int64>)]", "[3]"),
        ("[super(\"a\"::(int64|string),<string>)]", "[\"a\"]"),
    ],
];

/// Super values nested in a super value's subtype, as [`SUPER_VALUES`]
/// lists them.  The records compare by x and then by s.  Go's defuse
/// leaves the super values under a super value as they are (see
/// port/DIVERGENCES.md), so its order of the defused values isn't a
/// reference for these.
const SUPER_IN_SUPER_VALUES: &[(&str, &str)] = &[
    ("{x:[1::any]::any,s:5}", "{x:[1],s:5}"),
    ("{x:[2::any]::any,s:1}", "{x:[2],s:1}"),
    ("{x:[2],s:2}", "{x:[2],s:2}"),
    ("{x:[2::any],s:3}", "{x:[2],s:3}"),
    (
        "{x:super([2::any]::([super(all)]|string),<[super(all)]>),s:6}",
        "{x:[2],s:6}",
    ),
    ("{x:[3],s:0}", "{x:[3],s:0}"),
    ("{x:[1.5],s:4}", "{x:[1.5],s:4}"),
];

/// The values of `sorted` in a mixed-up order: those at odd indexes,
/// last first, then those at even indexes.
fn shuffle<T: Copy>(sorted: &[T]) -> Vec<T> {
    let odd = sorted.iter().skip(1).step_by(2).rev();
    odd.chain(sorted.iter().step_by(2)).copied().collect()
}

/// `this` ascending with nulls last.
fn this_asc() -> dag::SortExpr {
    dag::SortExpr {
        key: Some(dag::ThisExpr { chain: vec![] }.into()),
        order: dag::Which::Asc,
        nulls: dag::Nulls::Last,
    }
}

/// Sort keys are defused, so super values sort by the values under them
/// at every level, in sort (held in memory and spilled) and top: `1::any`
/// sorts as `1` and `[1::any]` as `[1]`.  (Go's sort compares the bodies
/// of super values byte by byte, and its top unwraps only a top-level
/// super value; see port/DIVERGENCES.md.)  With SUPER set, the order is
/// checked against Go's order of the defused values.
#[test]
fn super_values_sort_and_top() {
    let mut failures = Vec::new();
    let mut check = |what: String, got: Vec<String>, want: &[String]| {
        if got != want {
            failures.push(format!("{what}\n  got:  {got:?}\n  want: {want:?}"));
        }
    };
    let cases = SUPER_VALUES.iter().map(|c| (*c, true));
    for (case, go_agrees) in cases.chain([(SUPER_IN_SUPER_VALUES, false)]) {
        let input: Vec<&str> = shuffle(case).iter().map(|(v, _)| *v).collect();
        let want: Vec<String> = case.iter().map(|(_, w)| w.to_string()).collect();
        let sources = vec![("stdio:stdin".to_string(), input.join("\n"))];
        let sort = dag_of(
            dag::SortOp {
                exprs: vec![this_asc()],
                reverse: false,
            }
            .into(),
        );
        let top = dag_of(
            dag::TopOp {
                limit: case.len() as i64,
                exprs: vec![this_asc()],
                reverse: false,
            }
            .into(),
        );
        for mem_max in [usize::MAX, 1] {
            let got = with_mem_max(mem_max, || run(&sort, &sources)).unwrap();
            check(format!("sort, mem_max {mem_max}: {input:?}"), got, &want);
        }
        let got = run(&top, &sources).unwrap();
        check(format!("top: {input:?}"), got, &want);
        if let Some(sup) = go_super().filter(|_| go_agrees) {
            let go = run_go(
                &sup,
                &["-s", "-c", "values defuse(this) | sort this", "-"],
                &input.join("\n"),
            )
            .unwrap();
            check(format!("Go, defused: {input:?}"), lines(&go), &want);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Sort keys guessed from the first value are defused too: `sort` and
/// `top` with no key sort these records by `x`, whose values are arrays
/// of super values or of numbers, as `[0] [1] [2] [1.5]`.
#[test]
fn super_values_guessed_key() {
    let input = ["{x:[2::any]}", "{x:[1.5]}", "{x:[0]}", "{x:[1::any]}"];
    let want = ["{x:[0]}", "{x:[1]}", "{x:[2]}", "{x:[1.5]}"];
    let sources = vec![("stdio:stdin".to_string(), input.join("\n"))];
    let sort = dag_of(
        dag::SortOp {
            exprs: vec![],
            reverse: false,
        }
        .into(),
    );
    let top = dag_of(
        dag::TopOp {
            limit: want.len() as i64,
            exprs: vec![],
            reverse: false,
        }
        .into(),
    );
    assert_eq!(run(&sort, &sources).unwrap(), want);
    assert_eq!(run(&top, &sources).unwrap(), want);
}

/// Merge compares super values by the values under them too: merging
/// two inputs, each in that order, keeps it.
#[test]
fn super_values_merge() {
    let mut failures = Vec::new();
    for case in SUPER_VALUES.iter().chain([&SUPER_IN_SUPER_VALUES]) {
        let want: Vec<String> = case.iter().map(|(_, w)| w.to_string()).collect();
        // The values at even indexes in chunk0 and odd ones in chunk1.
        let chunks: [Vec<&str>; 2] = [0, 1].map(|k| {
            case.iter()
                .skip(k)
                .step_by(2)
                .map(|(v, _)| *v)
                .collect::<Vec<_>>()
        });
        let mut main = dag_of(
            dag::MergeOp {
                exprs: vec![this_asc()],
            }
            .into(),
        );
        let dag::Op::FileScan(scan) = &main.body[0] else {
            unreachable!()
        };
        let scan = scan.clone();
        let mut sources = Vec::new();
        let mut paths = Vec::new();
        for (i, chunk) in chunks.iter().enumerate() {
            let name = format!("chunk{i}");
            sources.push((name.clone(), chunk.join("\n")));
            let mut scan = scan.clone();
            scan.paths = vec![name];
            paths.push(vec![dag::Op::FileScan(scan)]);
        }
        main.body[0] = dag::ForkOp { paths }.into();
        let got = run(&main, &sources).unwrap();
        if got != want {
            failures.push(format!("{chunks:?}\n  got:  {got:?}\n  want: {want:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A random value for [`fuzz_input`], at most `depth` containers deep:
/// numbers of several types that tie (1, 1.), -0. and NaN, strings,
/// nulls (typed and not), unions, named types (declared by
/// [`FUZZ_TYPES`]), records, arrays, sets, maps, errors, and absent
/// fields (missing).
fn fuzz_value(r: &mut Rng, depth: u32) -> String {
    let leaf = |r: &mut Rng| -> String {
        match r.below(17) {
            0 | 1 => format!("{}", r.below(5) as i64 - 2),
            2 => format!("{}.", r.below(3) as i64 - 1),
            3 => ["-0.", "0.", "NaN", "1.5", "+Inf"][r.below(5) as usize].to_string(),
            4 => format!("{}::uint8", r.below(3)),
            5 | 6 => format!("\"{}\"", ["a", "b", "", "ab", "B"][r.below(5) as usize]),
            7 => "null".to_string(),
            8 => ["null::(int64|null)", "null::(string|null)"][r.below(2) as usize].to_string(),
            9 => format!("{}::(int64|string)", r.below(3)),
            10 => format!("\"{}\"::(int64|string)", ["a", "b"][r.below(2) as usize]),
            11 => format!("{}::n1", r.below(3)),
            12 => ["true", "false"][r.below(2) as usize].to_string(),
            13 => ["1.2.3.4", "10.0.0.1", "1s", "2020-01-01T00:00:00Z"][r.below(4) as usize]
                .to_string(),
            14 => format!("error(\"{}\")", ["x", "missing", "a"][r.below(3) as usize]),
            15 => format!("{}::int32", r.below(3)),
            _ => format!("0x{:02x}", r.below(3)),
        }
    };
    if depth == 0 || r.below(3) != 0 {
        return leaf(r);
    }
    match r.below(7) {
        0 | 1 => {
            // A record, sometimes without a field.
            let mut fields = Vec::new();
            for f in ["x", "y"] {
                if r.below(5) != 0 {
                    fields.push(format!("{f}:{}", fuzz_value(r, depth - 1)));
                }
            }
            format!("{{{}}}", fields.join(","))
        }
        2 => format!(
            "{{x:{},y:\"{}\"}}::nr",
            r.below(3),
            ["a", "b"][r.below(2) as usize]
        ),
        // (Not empty: Go's SUP writes some empty arrays without their
        // types; see port/DIVERGENCES.md.)
        3 => {
            let n = 1 + r.below(2);
            let elems: Vec<String> = (0..n).map(|_| fuzz_value(r, depth - 1)).collect();
            format!("[{}]", elems.join(","))
        }
        4 => format!("set[{},{}]", r.below(3), r.below(3)),
        // (SUP can't parse a map value with a type decorator.)
        5 => format!(
            "map{{{}:{}}}",
            r.below(2),
            ["1", "\"a\"", "null", "[1,2]", "{x:1}", "-0."][r.below(6) as usize]
        ),
        _ => format!("error({})", fuzz_value(r, depth - 1)),
    }
}

/// The type declarations of [`fuzz_value`]'s named types.
const FUZZ_TYPES: &[&str] = &["type n1=int64", "type nr={x:int64,y:string}"];

/// `n` records `{seq,a,b,c}` of [`fuzz_value`]s (each field sometimes
/// absent), with runs of repeated values, after [`FUZZ_TYPES`].
fn fuzz_input(r: &mut Rng, n: usize) -> Vec<String> {
    let mut out: Vec<String> = FUZZ_TYPES.iter().map(|s| s.to_string()).collect();
    let mut seq = 0;
    while seq < n {
        let mut fields = vec![String::new(); 3];
        for f in &mut fields {
            if r.below(8) != 0 {
                *f = fuzz_value(r, 2);
            }
        }
        // A run of the record, or of its fields' values with new seqs.
        for _ in 0..1 + r.below(3) {
            let mut rec = format!("{{seq:{seq}");
            for (name, v) in ["a", "b", "c"].iter().zip(&fields) {
                if !v.is_empty() {
                    rec += &format!(",{name}:{v}");
                }
            }
            out.push(rec + "}");
            seq += 1;
        }
    }
    out
}

/// Random lists of sort keys (of fields, nested fields and whole values,
/// ascending and descending, nulls first and last).
fn fuzz_keys(r: &mut Rng) -> String {
    let exprs = ["a", "b", "c", "a.x", "b.y", "this"];
    let n = 1 + r.below(3);
    (0..n)
        .map(|_| {
            let mut k = exprs[r.below(exprs.len() as u64) as usize].to_string();
            match r.below(3) {
                0 => k += " desc",
                1 => k += " asc",
                _ => {}
            }
            match r.below(3) {
                0 => k += " nulls first",
                1 => k += " nulls last",
                _ => {}
            }
            k
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Sort, top and uniq of random values against Go: random inputs, keys,
/// orders and limits, each held in memory and spilled.  The inputs
/// declare named types on lines of their own, so they aren't split as
/// Go parallelizes them (which [`mixed_types`] and others check).
fn fuzz_cases(seed: u64, ninputs: usize) -> Vec<Case> {
    let mut r = Rng(seed);
    let mut cases = Vec::new();
    for _ in 0..ninputs {
        let n = 20 + r.below(400) as usize;
        let input = fuzz_input(&mut r, n);
        let mut add = |q: String, reference: String| {
            cases.push(Case {
                split: false,
                ..case(q, reference, &input)
            });
        };
        for _ in 0..3 {
            let keys = fuzz_keys(&mut r);
            add(format!("sort {keys}"), format!("sort {keys}, seq"));
            let limit = 1 + r.below(n as u64 + 5);
            add(
                format!("top {limit} {keys}"),
                format!("sort {keys}, seq | head {limit}"),
            );
            // uniq over the keys' values, sorted with ties in input order
            // (so values that compare equal but differ, like 1 and 1.,
            // stay apart in runs).
            let q = format!(
                "sort {keys}, seq | values {{{}}} | uniq -c",
                key_values(&keys)
            );
            add(q.clone(), q);
        }
        for f in ["a", "b", "c", "this"] {
            for q in [
                format!("values {f} | uniq"),
                format!("values {f} | uniq -c"),
                format!("sort {f}, seq | values {f} | uniq -c"),
            ] {
                add(q.clone(), q);
            }
        }
    }
    cases
}

/// A record's fields of the expressions of a list of sort keys, without
/// their orders.
fn key_values(keys: &str) -> String {
    keys.split(", ")
        .enumerate()
        .map(|(i, k)| format!("k{i}:{}", k.split(' ').next().unwrap()))
        .collect::<Vec<_>>()
        .join(",")
}

#[test]
fn fuzz_sort_top_uniq() {
    check_all(fuzz_cases(17, superdb_testutil::scaled3(4, 12, 12)), &[]);
}

/// The reference is Go's sort in memory: Go's spilled sort orders keys
/// of different types differently (see port/DIVERGENCES.md).
#[test]
fn fuzz_sort_top_uniq_spilled() {
    let ninputs = superdb_testutil::scaled3(4, 12, 12);
    with_mem_max(1, || check_all(fuzz_cases(29, ninputs), &[]));
}

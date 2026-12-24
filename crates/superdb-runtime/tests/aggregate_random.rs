//! Aggregation over random inputs on the Rust runtime, checked against
//! Go's `super`.
//!
//! Each input is a thousand values or more, so it spans many batches (100
//! values each, in Go and in the port).  Its group-by keys mix types:
//! numbers, strings, nulls, missing fields, errors, unions, named types,
//! NaNs and containers.  Its aggregated values mix nulls, missing fields,
//! errors, unions, named types, options, plain nones, and huge and tiny
//! numbers.  One
//! query runs every aggregate function at once, with no keys, one key and
//! two keys, with filters that keep some values and with a filter that
//! keeps none (so that every group is empty).
//!
//! Each query is checked these ways:
//!
//! * The Rust runtime, on the DAG Go compiles without parallel paths,
//!   against Go run on one path (`GOMAXPROCS=1`), every function but the
//!   order-sensitive ones (see [`in_order`]).  Both consume a batch's
//!   values as Go does, ripped by the types of the keys and all the
//!   arguments together, so they see the values of a batch grouped by
//!   type, and even the functions whose results depend on that order
//!   (any, fuse, float sums and averages) must match.
//! * The order-sensitive functions (collect, array_agg), which the port
//!   gives their values in input order, against Go running each alone,
//!   which does so too where the keys don't reorder them (see
//!   DIVERGENCES.md, "aggregate: collect out of order within a batch").
//! * The Rust runtime, and Go for the functions that don't depend on
//!   order, with a varying number of values in front of the input that
//!   the query filters out, which moves every batch boundary.  A result
//!   that changes with the boundaries is a bug, except for the functions
//!   whose input order is undefined (any, fuse, float sums and averages).
//! * The Rust runtime with the aggregate split into partial aggregates
//!   over random chunks of the input, whose partial results combine in a
//!   random order, as parallel paths split it, and Go on several parallel
//!   paths (`GOMAXPROCS=4`), which split the aggregate in the same way.
//!   These compare the functions whose results don't depend on the
//!   order of their values (see [`order_independent`]) exactly, and the
//!   order-sensitive ones as their elements in any order, since the
//!   partial results combine in any order.
//!
//! Outputs are compared as values, each line read and formatted again,
//! and sorted, since Go returns the groups of different key types in an
//! order of its own.  On arm64, Go fuses multiplies and adds, which
//! changes the last bits of median and quantile, so they aren't compared
//! with Go there (see [`go_comparable`]).
//!
//! Each test checks one random input of 1,000 values, or several of a few
//! thousand with SUPER_TEST_SCALE=full.  With quick, each runs a third of
//! the pairs of a filter and keys, so that two of the six tests run each.
//!
//! These tests need Go's `super`: set SUPER to its path.  Without it,
//! they pass without checking anything.  Set AGGREGATE_RANDOM_DUMP to a
//! directory to write each input there, for reproducing a failure.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_vector::{to_values, unlabel};

/// A small, deterministic pseudo-random generator (SplitMix64), so that a
/// failure reproduces from its seed without another dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number in `0..n`.
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    /// One of `items`.
    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

/// The named types the inputs use, declared at their start.
const DECLS: &str = "type n=int64\ntype s=string\ntype u=int64|string\n";

/// Group-by keys of mixed types.  Missing (`-`) leaves the field out.
const KEYS: &[&str] = &[
    "0",
    "1",
    "2",
    "3",
    "-1",
    "9223372036854775807",
    "1::uint8",
    "1::int32",
    "1.5",
    "5e-324",
    "-1e308",
    "NaN",
    "\"a\"",
    "\"b\"",
    "\"\"",
    "null",
    "null::(string|null)",
    "-",
    "error(\"k\")",
    "error(1)",
    "1::(int64|string)",
    "\"a\"::(int64|string)",
    "1::n",
    "\"a\"::s",
    "1::u",
    "true",
    "[1,2]",
    "{a:1}",
    "1.2.3.4",
    "<int64>",
    "1ms",
];

/// The second key of two.
const KEYS2: &[&str] = &["1", "\"a\"", "null", "-", "2::n"];

/// Integers, including the extremes of int64 (whose sums wrap).
const INTS: &[&str] = &[
    "0",
    "1",
    "2",
    "-3",
    "7",
    "100",
    "9223372036854775807",
    "-9223372036854775808",
    "4611686018427387904",
    "null",
    "-",
];

/// Numbers of several types, huge and tiny, which aggregate on Go's slow
/// path.  No uint64 too large for int64: Go's slow path skips those when
/// they mix with signed values (see DIVERGENCES.md, "aggregate: sum, min
/// and max of signed and unsigned values").
const NUMBERS: &[&str] = &[
    "0",
    "1",
    "2",
    "-3",
    "9223372036854775807",
    "-9223372036854775808",
    "3::uint8",
    "200::uint8",
    "-5::int32",
    "7::uint32",
    "1.5",
    "-2.25",
    "0.1",
    "1e308",
    "-1e308",
    "5e-324",
    "1e-300",
    "+Inf",
    "-Inf",
    "NaN",
    "1.5::float32",
    "3.4028234663852886e+38::float32",
    "2.5::float16",
    "null",
    "1.5::(float64|null)",
    "null::(float64|null)",
    "-",
    "1::n",
    "2::(int64|string)",
    "1::u",
];

/// Finite integers and floats, whose sums and averages depend on the
/// order they add in (NUMBERS's NaNs and infinities hide that).
const FINITE: &[&str] = &[
    "341",
    "918",
    "-7",
    "120.89",
    "0.1",
    "-2.5",
    "1e16",
    "1e-300",
    "1.5::float32",
    "3::uint8",
    "null",
    "-",
];

/// Unsigned integers, up to the largest uint64.
const UNSIGNED: &[&str] = &[
    "0::uint64",
    "1::uint64",
    "18446744073709551615",
    "18446744073709551614",
    "9223372036854775808",
    "3::uint8",
    "255::uint8",
    "65535::uint16",
    "null::(uint64|null)",
    "-",
];

/// Values of every kind.
const MIXED: &[&str] = &[
    "1",
    "2",
    "-1",
    "9223372036854775807",
    "2.5",
    "1e-300",
    "NaN",
    "\"a\"",
    "\"b\"",
    "\"\"",
    "true",
    "false",
    "null",
    "-",
    "error(\"e\")",
    "error({m:1})",
    "1::(int64|string)",
    "\"x\"::(int64|string)",
    "1::n",
    "\"a\"::s",
    "\"z\"::u",
    "1ms",
    "-2h",
    "2024-01-01T00:00:00Z",
    "[1,2]",
    "[]",
    "[\"a\",1]",
    "set[1]",
    "{a:1}",
    "{a:\"x\",b:[1]}",
    "{}",
    "map{\"a\":1}",
    "1.2.3.4",
    "10.0.0.0/8",
    "<string>",
    "0x0102",
];

/// Strings and Booleans, for min, max, and, and or.
const STRINGS_AND_BOOLS: &[&str] = &[
    "\"a\"",
    "\"b\"",
    "\"\"",
    "\"zz\"",
    "\"é\"",
    "\"a\"::s",
    "true",
    "false",
    "null",
    "null::(bool|null)",
    "-",
];

/// Returns `n` random records `{k,j,x}` as SUP, one per line, with `k`
/// from [`KEYS`], `j` from [`KEYS2`] and `x` from `xs`.  A field whose
/// value is `-` is left out, a `k` or an `x` is sometimes an option, and
/// an `x` is sometimes a plain none.
fn gen_input(seed: u64, n: usize, xs: &[&str]) -> String {
    let mut rng = Rng(seed);
    let mut out = String::new();
    for _ in 0..n {
        // Some keys are much more common than others, so groups vary in
        // size from one value to hundreds.
        let k = if rng.below(3) == 0 {
            rng.pick(KEYS)
        } else {
            rng.pick(&KEYS[..4])
        };
        let j = rng.pick(KEYS2);
        let x = rng.pick(xs);
        let mut fields = Vec::new();
        if k != "-" {
            // An option key groups with its payload.
            if rng.below(16) == 0 {
                fields.push(format!("k?:{k}"));
            } else {
                fields.push(format!("k:{k}"));
            }
        }
        if j != "-" {
            fields.push(format!("j:{j}"));
        }
        if x != "-" {
            // An option field (`x?:`), with or without a value, or a
            // plain none.
            match rng.below(16) {
                0 => fields.push(format!("x?:{x}")),
                1 if !x.contains("::") && x != "null" && !x.starts_with("error") => {
                    fields.push("x?:none::int64".into())
                }
                2 if rng.below(2) == 0 => fields.push("x:none".into()),
                _ => fields.push(format!("x:{x}")),
            }
        }
        out.push_str(&format!("{{{}}}\n", fields.join(",")));
    }
    out
}

/// The aggregate functions every query runs.
const FUNCS: &[&str] = &[
    "count()",
    "count(x)",
    "sum(x)",
    "avg(x)",
    "min(x)",
    "max(x)",
    "any(x)",
    "union(x)",
    "collect(x)",
    "array_agg(x)",
    "dcount(x)",
    "fuse(x)",
    "and(x)",
    "or(x)",
    "median(x)",
    "quantile(x, 0.9)",
    "count(distinct x)",
    "sum(distinct x)",
    "avg(distinct x)",
    "min(distinct x)",
    "collect(distinct x)",
    "union(distinct x)",
];

/// Reports whether `f`'s result doesn't depend on the order of its
/// values, so whether a split aggregate must give the same result as a
/// whole one, however the batches fall.  A sum depends on the order when
/// it adds floats, which only `ints` (the INTS and UNSIGNED inputs) leave
/// out; an average always does, since it adds floats (1e18 + 1 is 1e18).
/// any takes the first value and fuse fuses types in order.
fn order_independent(f: &str, ints: bool) -> bool {
    if f.starts_with("sum(") {
        return ints;
    }
    !(["avg(", "any(", "fuse("].iter().any(|p| f.starts_with(p)) || in_order(f))
}

/// Reports whether `f` is order-sensitive: its input order is defined,
/// and the port gives it its values in input order (port/DIVERGENCES.md,
/// "aggregate: collect out of order within a batch").  Go does too when
/// it runs alone and its keys don't reorder its values, since it asks
/// for its argument unripped.
fn in_order(f: &str) -> bool {
    ["collect(", "array_agg("].iter().any(|p| f.starts_with(p))
}

/// Reports whether `f`'s results compare with Go's on this machine: on
/// arm64, Go fuses multiplies and adds (FMA) where the port doesn't, so
/// median and quantile differ in their last bits.
fn go_comparable(f: &str) -> bool {
    !(cfg!(target_arch = "aarch64") && (f.starts_with("median(") || f.starts_with("quantile(")))
}

/// The filters of the queries: none, one that keeps some values, one
/// that fails on some values (comparing incompatible types), and one
/// that keeps no values, so that every group is empty.
const FILTERS: &[&str] = &["", "x != 2", "k != 1", "false"];

/// The keys of the queries.
const BYS: &[&str] = &["", " by k", " by k, j", " by j"];

/// An aggregate query over `funcs`, each with `filter` (if not empty),
/// grouped by `by`.
fn query(funcs: &[&str], filter: &str, by: &str) -> String {
    let aggs: Vec<String> = funcs
        .iter()
        .enumerate()
        .map(|(i, f)| {
            if filter.is_empty() {
                format!("r{i}:={f}")
            } else {
                format!("r{i}:={f} filter ({filter})")
            }
        })
        .collect();
    format!("aggregate {}{by}", aggs.join(", "))
}

fn go_super() -> Option<PathBuf> {
    std::env::var_os("SUPER")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Runs `super` with `args`, `input` on standard input and GOMAXPROCS
/// set to `procs`.  Returns its standard output or, if it fails, its
/// standard error in `Err`.
fn run_go(sup: &Path, args: &[&str], input: &str, procs: usize) -> Result<Vec<u8>, String> {
    let mut child = Command::new(sup)
        .args(args)
        .env("GOMAXPROCS", procs.to_string())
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
    Ok(out.stdout)
}

/// Runs `main` on `input` on the Rust runtime and returns its output as
/// SUP lines (with any type declarations on lines of their own).
fn run_rust(main: &dag::Main, input: &str) -> Result<Vec<String>, String> {
    run_rust_in(&superdb::Context::new(), main, input)
}

/// [`run_rust`] in the type context `sctx`.  Parallel paths share one,
/// and dcount's hashes depend on its type IDs, so the partial aggregates
/// of one query run in one context.
fn run_rust_in(
    sctx: &superdb::Context,
    main: &dag::Main,
    input: &str,
) -> Result<Vec<String>, String> {
    let mut env = Environment::new();
    env.add_source("stdio:stdin", input.as_bytes().to_vec());
    let rctx = superdb_runtime::Context::new(sctx.clone());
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

/// Compiles `query` with Go, without parallel paths, as the ztest runner
/// does.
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
    let bsup = run_go(sup, &args, input, 1)?;
    dag::Main::from_bsup(&bsup).map_err(|e| e.to_string())
}

/// `out`'s lines as values, each read and formatted again so that Go's
/// output and the port's compare as values rather than as text, and
/// sorted.  Type declarations are dropped: a declaration comes before
/// the first value that uses its type, which depends on the order of the
/// output.
fn normalize(out: Vec<String>) -> Vec<String> {
    let sctx = superdb::Context::new();
    let mut lines: Vec<String> = out
        .into_iter()
        .filter(|l| !l.starts_with("type "))
        .map(|l| superdb::sup::format_value(&read_line(&sctx, &l)))
        .collect();
    lines.sort();
    lines
}

fn go_lines(out: Vec<u8>) -> Vec<String> {
    String::from_utf8(out)
        .unwrap()
        .lines()
        .map(String::from)
        .collect()
}

/// Describes how `got` differs from `want`: for a few lines only in
/// each, the fields whose values differ when the lines pair up by their
/// position among such lines, else the lines themselves.
fn diff(want: &[String], got: &[String]) -> String {
    let only = |a: &[String], b: &[String]| -> Vec<String> {
        a.iter().filter(|l| !b.contains(l)).cloned().collect()
    };
    let (w, g) = (only(want, got), only(got, want));
    let mut out = format!("{} lines want, {} got", want.len(), got.len());
    let sctx = superdb::Context::new();
    let fields = |line: &str| -> Option<Vec<(String, String)>> {
        // The type declarations the line may need come first.
        let text = format!("{DECLS}{line}");
        let v = superdb::sup::Reader::new(&sctx, text.as_bytes())
            .next()?
            .ok()?;
        let superdb::Value::Record(fields) = &v else {
            return None;
        };
        Some(
            fields
                .iter()
                .map(|(name, v)| (name.clone(), superdb::sup::format_value(v)))
                .collect(),
        )
    };
    for (wl, gl) in w.iter().zip(&g).take(4) {
        match (fields(wl), fields(gl)) {
            (Some(wf), Some(gf)) if wf.len() == gf.len() => {
                let keys: Vec<String> = wf
                    .iter()
                    .filter(|(n, _)| !n.starts_with('r'))
                    .map(|(n, v)| format!("{n}:{v}"))
                    .collect();
                out += &format!("\ngroup {{{}}}:", keys.join(","));
                for ((n, wv), (_, gv)) in wf.iter().zip(&gf) {
                    if wv != gv {
                        out += &format!("\n  {n}: want {}\n  {n}: got  {}", clip(wv), clip(gv));
                    }
                }
            }
            _ => out += &format!("\nwant: {}\ngot:  {}", clip(wl), clip(gl)),
        }
    }
    if w.len() != g.len() {
        out += &format!("\nonly in want: {:?}\nonly in got: {:?}", w.len(), g.len());
    }
    out
}

/// `s`, shortened to a few hundred characters.
fn clip(s: &str) -> String {
    match s.char_indices().nth(300) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s.to_string(),
    }
}

/// Inserts `pad` values that the query filters out (strings, as the
/// input's values are all records) after the input's type declarations,
/// which moves every batch boundary.
fn padded(input: &str, pad: usize) -> String {
    format!("{DECLS}{}{input}", "\"pad\"\n".repeat(pad))
}

/// The query with the padding filtered out.
fn unpadded_query(query: &str) -> String {
    format!("where typeof(this) != <string> | {query}")
}

/// The input's values as SUP split into random chunks, each with the type
/// declarations it needs.
fn chunks(rng: &mut Rng, input: &str, n: usize) -> Vec<String> {
    let sctx = superdb::Context::new();
    let vals = superdb::sup::Reader::new(&sctx, input.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("reading input");
    let mut cuts: Vec<usize> = (0..n - 1).map(|_| rng.below(vals.len() + 1)).collect();
    cuts.push(0);
    cuts.push(vals.len());
    cuts.sort();
    cuts.windows(2)
        .map(|w| {
            let mut f = superdb::sup::Formatter::new();
            vals[w[0]..w[1]]
                .iter()
                .map(|v| f.format(v) + "\n")
                .collect()
        })
        .collect()
}

/// Splits `main`'s one aggregate into a partial aggregate run on each of
/// `chunks` and an aggregate that combines their partial results, read in
/// the order of `order`, as parallel paths run it (Go's
/// `liftIntoParPaths`).
fn run_chunked(
    main: &dag::Main,
    chunks: &[String],
    order: &[usize],
) -> Result<Vec<String>, String> {
    let body = &main.body;
    let i = body
        .iter()
        .position(|op| matches!(op, dag::Op::AggregateOp(_)))
        .expect("an aggregate");
    let dag::Op::AggregateOp(agg) = &body[i] else {
        unreachable!()
    };
    let output = body.last().filter(|op| matches!(op, dag::Op::OutputOp(_)));
    let mut partial = main.clone();
    let mut partial_agg = agg.clone();
    partial_agg.partials_out = true;
    partial.body = body[..i].to_vec();
    partial.body.push(dag::Op::AggregateOp(partial_agg));
    partial.body.extend(output.cloned());
    let sctx = superdb::Context::new();
    let mut partials = Vec::new();
    for chunk in chunks {
        partials.push(run_rust_in(&sctx, &partial, chunk)?.join("\n"));
    }
    // The combining aggregate reads the partial results, which have none
    // of the fields of the scan's projection.
    let mut scan = body[0].clone();
    let dag::Op::FileScan(s) = &mut scan else {
        panic!("not a scan: {:?}", body[0]);
    };
    let p = &mut s.pushdown;
    p.has_projection = false;
    p.projection.clear();
    p.type_projection.clear();
    p.assert_projection.clear();
    p.data_filter = None;
    p.meta_filter = None;
    p.search_filter = None;
    let mut combine_agg = agg.clone();
    combine_agg.partials_in = true;
    for k in &mut combine_agg.keys {
        k.rhs = k.lhs.clone();
    }
    let mut combine = main.clone();
    combine.body = vec![scan, dag::Op::AggregateOp(combine_agg)];
    combine.body.extend(body[i + 1..].iter().cloned());
    let input: Vec<&str> = order.iter().map(|&k| partials[k].as_str()).collect();
    run_rust_in(&sctx, &combine, &input.join("\n"))
}

/// Checks the queries of every function, filter and key on `input` (see
/// the module comment).  `ints` says whether the input's values are all
/// integers, so sums don't depend on their order.  At the quick scale, only
/// the `third` (0, 1 or 2) of the pairs of a filter and keys is checked.
/// Returns the differences found.
fn check_input(sup: &Path, seed: u64, input: &str, ints: bool, third: usize) -> Vec<String> {
    let mut rng = Rng(seed ^ 0x5eed);
    let mut failures = Vec::new();
    let full_input = format!("{DECLS}{input}");
    let independent: Vec<&str> = FUNCS
        .iter()
        .copied()
        .filter(|f| order_independent(f, ints) && go_comparable(f))
        .collect();
    let go_run = |q: &str, input: &str, procs: usize| {
        run_go(sup, &["-s", "-c", q, "-"], input, procs).map(|o| normalize(go_lines(o)))
    };
    let quick = superdb_testutil::scale() == superdb_testutil::Scale::Quick;
    for (i, filter) in FILTERS.iter().enumerate() {
        for (j, by) in BYS.iter().enumerate() {
            if quick && (i + j) % 3 != third {
                continue;
            }
            // Every function at once on the Rust runtime.
            let q = query(FUNCS, filter, by);
            let ctx = format!("seed {seed}, query: {q}");
            let main = compile(sup, &q, &full_input).expect("compiling");
            let all = match run_rust(&main, &full_input) {
                Ok(got) => normalize(got),
                Err(e) => {
                    failures.push(format!("{ctx}\nRust fails: {e}"));
                    continue;
                }
            };
            // Every function but the order-sensitive ones gives Go's
            // result on one path.  Go's any and fuse take in the nones a
            // filter makes of the values it drops (port/DIVERGENCES.md,
            // "aggregate: any with a filter takes a dropped value's none"
            // and "aggregate: fuse with a filter fuses in none"), so
            // they're compared only without filters.
            let names = |keep: &dyn Fn(&str) -> bool| -> Vec<String> {
                FUNCS
                    .iter()
                    .enumerate()
                    .filter(|(_, f)| keep(f))
                    .map(|(i, _)| format!("r{i}"))
                    .collect()
            };
            let like_go = names(&|f| {
                let filtered_bug = f.starts_with("any(") || f.starts_with("fuse(");
                !in_order(f) && go_comparable(f) && !(filtered_bug && !filter.is_empty())
            });
            match go_run(&q, &full_input, 1) {
                Ok(go) => {
                    let (want, got) = (project_all(&go, &like_go), project_all(&all, &like_go));
                    if got != want {
                        failures.push(format!("{ctx}\nagainst Go\n{}", diff(&want, &got)));
                    }
                }
                Err(e) => failures.push(format!("{ctx}\nGo fails: {e}")),
            }
            // Moving the batch boundaries changes nothing but the results
            // of the functions whose input order is undefined.
            let stable = names(&|f| order_independent(f, ints) || in_order(f));
            let all_stable = project_all(&all, &stable);
            let pq = unpadded_query(&q);
            let pmain = compile(sup, &pq, &full_input).expect("compiling");
            for pad in [1, 37, 99] {
                let got = run_rust(&pmain, &padded(input, pad)).map(normalize);
                let got = got.map(|g| project_all(&g, &stable));
                if got.as_ref() != Ok(&all_stable) {
                    failures.push(format!(
                        "{ctx}\nRust after {pad} values filtered out\n{}",
                        diff(&all_stable, &got.unwrap_or_default())
                    ));
                }
            }
            // The order-sensitive functions against Go running each
            // alone, which gives them their values in order where the
            // keys don't reorder them: without keys, Go running each
            // alone; by j, Go running each alone without keys on the
            // values of each group (picked by its filter); and by k, the
            // elements of Go's collections in any order.  Go orders
            // distinct values of one type by how they fall into tags, so
            // they're compared in any order.
            for (i, f) in FUNCS.iter().enumerate() {
                if !in_order(f) {
                    continue;
                }
                let name = format!("r{i}");
                let got = project(&all, &name);
                let any_order = |q1: String| {
                    let got = sorted_elements(&got, &name);
                    vec![(q1, "elements in any order: ".to_string(), got)]
                };
                let checks: Vec<(String, String, Vec<String>)> = match *by {
                    _ if f.contains("distinct") => any_order(query_named(&name, f, filter, by)),
                    "" => {
                        let q1 = query_named(&name, f, filter, "");
                        vec![(q1, String::new(), got.clone())]
                    }
                    " by j" => got
                        .iter()
                        .map(|line| {
                            let (j, result) = split_key(line, "j", &name);
                            let pick = group_filter(&j);
                            let filter = if filter.is_empty() {
                                pick
                            } else {
                                format!("({pick}) and ({filter})")
                            };
                            let q1 = query_named(&name, f, &filter, "");
                            (q1, format!("group j={j}: "), vec![result])
                        })
                        .collect(),
                    _ => any_order(query_named(&name, f, filter, by)),
                };
                for (q1, what, got) in checks {
                    let want = match go_run(&q1, &full_input, 1) {
                        Ok(want) if what.starts_with("elements") => {
                            sorted_elements(&project(&want, &name), &name)
                        }
                        Ok(want) => project(&want, &name),
                        Err(e) => {
                            failures.push(format!("seed {seed}, query: {q1}\nGo fails: {e}"));
                            continue;
                        }
                    };
                    if got != want {
                        failures.push(format!(
                            "{ctx}\n{what}Rust's {name} against Go's {q1}\n{}",
                            diff(&want, &got)
                        ));
                    }
                }
            }
            // The order-sensitive functions, split into partial aggregates
            // and on Go's parallel paths, give the same elements as whole,
            // in an order that depends on how the partials combine.
            let ordered: Vec<&str> = FUNCS.iter().copied().filter(|f| in_order(f)).collect();
            let oq = query(&ordered, filter, by);
            let octx = format!("seed {seed}, query: {oq}");
            let omain = compile(sup, &oq, &full_input).expect("compiling");
            let elements = |lines: &[String]| -> Vec<String> {
                (0..ordered.len())
                    .flat_map(|i| {
                        let name = format!("r{i}");
                        sorted_elements(&project(lines, &name), &name)
                    })
                    .collect()
            };
            match run_rust(&omain, &full_input).map(normalize) {
                Ok(whole) => {
                    let want = elements(&whole);
                    for n in [2, 5, 17] {
                        let chunks = chunks(&mut rng, &full_input, n);
                        let mut order: Vec<usize> = (0..n).collect();
                        for i in (1..n).rev() {
                            order.swap(i, rng.below(i + 1));
                        }
                        let got = run_chunked(&omain, &chunks, &order).map(normalize);
                        let got = got.map(|g| elements(&g));
                        if got.as_ref() != Ok(&want) {
                            failures.push(format!(
                                "{octx}\nRust split into {n} chunks combined in order \
                                 {order:?}, elements in any order\n{}",
                                diff(&want, &got.unwrap_or_default())
                            ));
                        }
                    }
                    let go = go_run(&oq, &full_input, 4).map(|g| elements(&g));
                    if go.as_ref() != Ok(&want) {
                        failures.push(format!(
                            "{octx}\nGo on parallel paths, elements in any order\n{}",
                            diff(&want, &go.unwrap_or_default())
                        ));
                    }
                }
                Err(e) => failures.push(format!("{octx}\nRust fails: {e}")),
            }
            // The functions that don't depend on order give Go's results,
            // with the aggregate whole and split into partial aggregates,
            // however the batches fall.
            let q = query(&independent, filter, by);
            let ctx = format!("seed {seed}, query: {q}");
            let main = compile(sup, &q, &full_input).expect("compiling");
            let want = match go_run(&q, &full_input, 1) {
                Ok(want) => want,
                Err(e) => {
                    failures.push(format!("{ctx}\nGo fails: {e}"));
                    continue;
                }
            };
            let got = run_rust(&main, &full_input).map(normalize);
            if got.as_ref() != Ok(&want) {
                failures.push(format!("{ctx}\n{}", diff(&want, &got.unwrap_or_default())));
            }
            let pq = unpadded_query(&q);
            for pad in [1, 37, 99] {
                let go = go_run(&pq, &padded(input, pad), 1);
                if go.as_ref() != Ok(&want) {
                    failures.push(format!(
                        "{ctx}\nGo after {pad} values filtered out\n{}",
                        diff(&want, &go.unwrap_or_default())
                    ));
                }
            }
            for n in [2, 5, 17] {
                let chunks = chunks(&mut rng, &full_input, n);
                let mut order: Vec<usize> = (0..n).collect();
                for i in (1..n).rev() {
                    order.swap(i, rng.below(i + 1));
                }
                let got = run_chunked(&main, &chunks, &order).map(normalize);
                if got.as_ref() != Ok(&want) {
                    failures.push(format!(
                        "{ctx}\nRust split into {n} chunks combined in order {order:?}\n{}",
                        diff(&want, &got.unwrap_or_default())
                    ));
                }
            }
            let go = go_run(&q, &full_input, 4);
            if go.as_ref() != Ok(&want) {
                failures.push(format!(
                    "{ctx}\nGo on parallel paths\n{}",
                    diff(&want, &go.unwrap_or_default())
                ));
            }
        }
    }
    failures
}

/// An aggregate query of one function, `f`, named `name`, with `filter`
/// (if not empty), grouped by `by`.
fn query_named(name: &str, f: &str, filter: &str, by: &str) -> String {
    let q = query(&[f], filter, by);
    q.replacen("r0:=", &format!("{name}:="), 1)
}

/// The lines of the records of `lines` (sorted, as from [`normalize`])
/// with only their keys (the fields not named r<N>) and the field `name`,
/// sorted.
fn project(lines: &[String], name: &str) -> Vec<String> {
    project_all(lines, &[name.to_string()])
}

/// [`project`] for the fields `names`.
fn project_all(lines: &[String], names: &[String]) -> Vec<String> {
    let sctx = superdb::Context::new();
    let mut out: Vec<String> = lines
        .iter()
        .map(|line| {
            let v = read_line(&sctx, line);
            let superdb::Value::Record(fields) = &v else {
                panic!("not a record: {line}");
            };
            let kept = fields
                .iter()
                .filter(|(n, _)| names.contains(n) || !is_result_name(n))
                .map(|(n, v)| (n.clone(), v.clone()))
                .collect();
            superdb::sup::format_value(&superdb::Value::Record(kept))
        })
        .collect();
    out.sort();
    out
}

/// Splits a projected line (see [`project`]) of a query by `key` into the
/// key's value and a record of the field `name` alone, both as SUP.
fn split_key(line: &str, key: &str, name: &str) -> (String, String) {
    let sctx = superdb::Context::new();
    let v = read_line(&sctx, line);
    let superdb::Value::Record(fields) = &v else {
        panic!("not a record: {line}");
    };
    let field = |n: &str| fields.iter().find(|(f, _)| f == n).map(|(_, v)| v.clone());
    let k = superdb::sup::format_value(&field(key).expect("the key"));
    let r = superdb::Value::Record(vec![(name.to_string(), field(name).expect("the result"))]);
    (k, superdb::sup::format_value(&r))
}

/// A filter that keeps the values of the group of j whose key is `j` (a
/// value of [`KEYS2`], or the error of a missing j).
fn group_filter(j: &str) -> String {
    match j {
        "1" => "typeof(j)==<int64> and j==1".into(),
        "null" => "j is null".into(),
        "2::n" => "j==2".into(),
        j if j.starts_with("error(") => "is_error(j)".into(),
        j => format!("j=={j}"),
    }
}

/// The lines of `lines` with the array or set in field `name` replaced by
/// its elements, sorted, so collections compare in any order.
fn sorted_elements(lines: &[String], name: &str) -> Vec<String> {
    let sctx = superdb::Context::new();
    let mut out: Vec<String> = lines
        .iter()
        .map(|line| {
            let v = read_line(&sctx, line);
            let superdb::Value::Record(fields) = &v else {
                panic!("not a record: {line}");
            };
            let mut parts = Vec::new();
            for (n, v) in fields {
                let elems = match v.under() {
                    superdb::Value::Array(_, e) | superdb::Value::Set(_, e) if n == name => e,
                    _ => {
                        parts.push(format!("{n}:{}", superdb::sup::format_value(v)));
                        continue;
                    }
                };
                let mut elems: Vec<String> = elems.iter().map(superdb::sup::format_value).collect();
                elems.sort();
                parts.push(format!("{n}:<{}>", elems.join(",")));
            }
            parts.join(",")
        })
        .collect();
    out.sort();
    out
}

/// Reads the value of an output line, after the type declarations it may
/// need.
fn read_line(sctx: &superdb::Context, line: &str) -> superdb::Value {
    let text = format!("{DECLS}{line}");
    superdb::sup::Reader::new(sctx, text.as_bytes())
        .next()
        .expect("a value")
        .expect("reading output")
}

/// Reports whether `name` is the name of a function's result (r<N>).
fn is_result_name(name: &str) -> bool {
    name.len() > 1 && name.starts_with('r') && name[1..].bytes().all(|b| b.is_ascii_digit())
}

/// Generates an input of `n` values from `xs` for each seed and checks
/// it, the seeds in parallel.  Only the first seed runs, on 1,000 values,
/// except with SUPER_TEST_SCALE=full.  (See [`check_input`] for `third`.)
fn check(xs: &[&str], seeds: &[u64], n: usize, ints: bool, third: usize) {
    let Some(sup) = go_super() else {
        return;
    };
    let (seeds, n) = superdb_testutil::scaled((&seeds[..1], 1000), (seeds, n));
    let failures = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for &seed in seeds {
            let (sup, failures) = (&sup, &failures);
            s.spawn(move || {
                let input = gen_input(seed, n, xs);
                // To reproduce a failure by hand, AGGREGATE_RANDOM_DUMP
                // names a directory for the inputs (seed-N.sup).
                if let Some(dir) = std::env::var_os("AGGREGATE_RANDOM_DUMP") {
                    let path = Path::new(&dir).join(format!("seed-{seed}.sup"));
                    std::fs::write(path, format!("{DECLS}{input}")).unwrap();
                }
                let f = check_input(sup, seed, &input, ints, third);
                failures.lock().unwrap().extend(f);
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    assert!(
        failures.is_empty(),
        "{} differences:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

#[test]
fn random_ints() {
    check(INTS, &[1, 2], 3000, true, 0);
}

#[test]
fn random_unsigned() {
    check(UNSIGNED, &[3], 2500, true, 1);
}

#[test]
fn random_numbers() {
    check(NUMBERS, &[4, 5], 3000, false, 2);
}

#[test]
fn random_finite() {
    check(FINITE, &[9], 3000, false, 0);
}

#[test]
fn random_strings_and_bools() {
    check(STRINGS_AND_BOOLS, &[6], 2500, false, 1);
}

#[test]
fn random_mixed() {
    check(MIXED, &[7, 8], 3000, false, 2);
}

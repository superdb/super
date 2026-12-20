//! Aggregation on the Rust runtime checked against Go's `super`.
//!
//! Each case's query is compiled by Go (`super compile`, as the ztest
//! runner does) and run on the Rust runtime, and its output is compared
//! with Go running the query itself.  Go runs a query over parallel
//! paths, splitting its aggregate in two (the first giving partial
//! results and the second combining them), when the query doesn't depend
//! on the order of its input, so a case is compared with Go's output on
//! the DAG Go runs: the split one if Go splits it.
//!
//! Go returns the groups of different key types in an order of its own
//! (it iterates a Go map), and the groups that parallel paths combine in
//! the order they arrive, so outputs are compared as sorted lines unless
//! Go's order is deterministic (one key type, no split).
//!
//! Every case must succeed in Go: a case that fails in both would check
//! nothing.  A case may fail on the Rust runtime only for want of a part
//! of the runtime that isn't ported yet.  Cases where the port fixes a Go
//! bug give their expected output (see [`DIVERGENT`]).
//!
//! These tests need Go's `super`: set SUPER to its path.  Without it,
//! they pass without checking anything.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_vector::{to_values, unlabel};

/// Cases whose expected output differs from Go's because the port fixes
/// a Go bug or a dependence of Go's on the machine (see DIVERGENCES.md):
/// (query, input, sorted expected lines).
const DIVERGENT: &[(&str, &str, &[&str])] = &[
    // Go skips a value that its slow path can't promote, so the first
    // type it sees wins.
    (
        "max(x)",
        "{x:-1} {x:18446744073709551615}",
        &["18446744073709551615::uint64"],
    ),
    ("min(x)", "{x:18446744073709551615} {x:-1}", &["-1"]),
    (
        "aggregate r:=sum(x)",
        "{x:1} {x:18446744073709551615}",
        &["{r:0}"],
    ),
    (
        "aggregate r:=sum(distinct x)",
        "{k:1,x:9223372036854775807} {k:1,x:1} {k:2,x:-9223372036854775808} {k:2,x:-1} {k:3,x:18446744073709551615} {k:3,x:1::uint64}",
        &["{r:-1}"],
    ),
    (
        "aggregate r:=sum(x) by k",
        "{k:1,x:9223372036854775807} {k:1,x:1} {k:2,x:-9223372036854775808} {k:2,x:-1} {k:3,x:18446744073709551615} {k:3,x:1::uint64} {k:4,x:-1} {k:4,x:18446744073709551615} {k:4,x:2::uint8}",
        &[
            "{k:1,r:-9223372036854775808}",
            "{k:2,r:9223372036854775807}",
            "{k:3,r:0::uint64}",
            "{k:4,r:0}",
        ],
    ),
    (
        "aggregate lo:=min(x), hi:=max(x) by k",
        "{k:1,x:-1} {k:1,x:18446744073709551615} {k:2,x:18446744073709551615} {k:2,x:-1} {k:3,x:5::uint8} {k:3,x:-2::int8}",
        &[
            "{k:1,lo:-1,hi:18446744073709551615::uint64}",
            "{k:2,lo:-1,hi:18446744073709551615::uint64}",
            "{k:3,lo:-2,hi:5}",
        ],
    ),
    // The integer sum converts to a float when the first float arrives,
    // signed and unsigned values together in two's complement.  (Go skips
    // the uint64, giving -1.)
    (
        "aggregate r:=sum(x)",
        "{x:-1} {x:18446744073709551615} {x:0.}",
        &["{r:-2.}"],
    ),
    // Go on arm64 fuses a multiply and an add into one instruction,
    // rounding once (1.2000000000000006); the port rounds twice, as Go
    // on amd64 does.
    (
        "quantile(x,0.34)",
        "{x:0} {x:1} {x:11} {x:12}",
        &["1.2000000000000002"],
    ),
    // Go keys NaNs by their bits inside arrays.  (0./0. has other bits
    // than the NaN literal.)
    (
        "values {k:[NaN]}, {k:[0./0.]}, {k:[NaN]} | count() by k",
        "{}",
        &["{k:[NaN],count:3}"],
    ),
    // The first input of big_ints.  Go's slow path skips values it can't
    // promote; the port wraps.
    (
        "aggregate r:=sum(x)",
        BIG_INTS,
        &["{r:-9223372036854775806}"],
    ),
    (
        "aggregate r:=max(x)",
        BIG_INTS,
        &["{r:18446744073709551615::uint64}"],
    ),
    // Averages of 2^63, which Go's SUP formats as 9223372036854775807.
    // (see "SUP float formatting at the int64 limits").
    (
        "aggregate r:=avg(x) filter (x != 2) by k",
        BIG_INTS,
        &[
            "{k:1,r:4611686018427387904.}",
            "{k:2,r:9.223372036854776e+18}",
        ],
    ),
    (
        "aggregate r:=median(x) filter (x != 2) by k",
        BIG_INTS,
        &[
            "{k:1,r:4611686018427387904.}",
            "{k:2,r:9.223372036854776e+18}",
        ],
    ),
    (
        "aggregate r:=avg(distinct x) filter (x != 2) by k",
        BIG_INTS,
        &[
            "{k:1,r:4611686018427387904.}",
            "{k:2,r:9.223372036854776e+18}",
        ],
    ),
    // Go's any drops a value the filter keeps when the filter fails on
    // another value.
    (
        "aggregate r:=any(x) filter (x != 2) by k",
        "{k:1,x:1ms} {k:1,x:2ms} {k:2,x:2024-01-01T00:00:00Z} {k:2,x:1}",
        &["{k:1,r:null}", "{k:2,r:1}"],
    ),
    (
        "aggregate r:=any(x) filter (x != 2) by k",
        r#"{k:2,x:"a"} {k:2,x:1}"#,
        &["{k:2,r:1}"],
    ),
    (
        "aggregate r:=any(x) filter (x != 2)",
        r#"{x:"a"} {x:1}"#,
        &["{r:1}"],
    ),
    // Go's dcount hashes a type ID and a body that can run together, so
    // 16::uint8 and 0 count as one (DIVERGENCES.md, "aggregate: dcount
    // counts values of different types as one").
    ("aggregate d:=dcount(this)", "16::uint8 0", &["{d:2}"]),
    (
        "aggregate d:=dcount(x) by k",
        r#"{k:1,x:58::uint8} {k:1,x:""} {k:2,x:1}"#,
        &["{k:1,d:2}", "{k:2,d:1}"],
    ),
    // Go's any takes the none a filter makes of a value it drops.
    (
        "aggregate a:=any(x) filter (y!=1)",
        "{x:1,y:1} {x:2,y:0}",
        &["{a:2}"],
    ),
    (
        "aggregate a:=any(x) filter (y!=1) by k",
        "{k:1,x:1,y:1} {k:1,x:2,y:0} {k:2,x:3,y:1}",
        &["{k:1,a:2}", "{k:2,a:null}"],
    ),
    // fuse skips the nones a filter makes of the values it drops (Go
    // fuses them in: <int64|none> and <none>; DIVERGENCES.md,
    // "aggregate: fuse with a filter fuses in none").
    (
        "aggregate f:=fuse(x) filter (x==1)",
        "{x:1} {x:2}",
        &["{f:<int64>}"],
    ),
    (
        "aggregate f:=fuse(x) filter (x==1) by k",
        "{k:1,x:1} {k:1,x:2} {k:2,x:2}",
        &["{k:1,f:<int64>}", "{k:2,f:null}"],
    ),
];

/// Cases like [`DIVERGENT`] for the order-sensitive functions (collect,
/// array_agg, collect_map), whose values Go's aggregate gives grouped by
/// type within a batch, so in an order that depends on the batch
/// boundaries, the keys and the other functions of the aggregate
/// (DIVERGENCES.md, "aggregate: collect out of order within a batch");
/// the port gives them in input order.  They don't run on chunks combined
/// out of order (see [`values_in_order`]).
const DIVERGENT_ORDER: &[(&str, &str, &[&str])] = &[
    // sum rips x, so collect sees the ints of the batch before its
    // string (Go: [1,2,"a"]; collect(x) alone gives [1,"a",2]).
    (
        "aggregate c:=collect(x), s:=sum(x)",
        r#"{x:1} {x:"a"} {x:2}"#,
        &[r#"{c:[1,"a",2],s:error("mixture of string and numeric values")}"#],
    ),
    // A union key is ripped apart from the plain keys of its group.
    (
        "aggregate c:=collect(x) by k",
        "{k:1,x:1} {k:1::(int64|string),x:2} {k:1,x:3}",
        &["{k:1,c:[1,2,3]}"],
    ),
    // The key j comes from records of different types, which Go rips
    // apart although the values of j have one type.
    (
        "aggregate c:=collect(x) by j",
        r#"{j:"a",x:1} {j:1,x:"s"} {j:"a",x:"t"} {j:"a",x:2}"#,
        &[r#"{j:"a",c:[1,"t",2]}"#, r#"{j:1,c:["s"]}"#],
    ),
    // distinct rips the values of x (strings from records of different
    // types) by their tags.
    (
        "aggregate c:=collect(distinct x)",
        r#"{x:"b"} {y:1,x:"a"} {x:"c"} {x:"b"}"#,
        &[r#"{c:["b","a","c"]}"#],
    ),
    // The last value of a key wins, so its order matters (Go rips m by
    // type and keeps "x").
    (
        "aggregate m:=collect_map(m)",
        r#"{m:map{"a":1}} {m:map{"a":"x"}} {m:map{"a":2}}"#,
        &[r#"{m:map{"a":2}}"#],
    ),
];

/// The first input of the big_ints test.
const BIG_INTS: &str = "{k:1,x:9223372036854775807} {k:1,x:1} {k:2,x:18446744073709551615} {k:2,x:1::uint8} {k:2,x:2::uint8}";

fn go_super() -> Option<PathBuf> {
    std::env::var_os("SUPER")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Runs `super` with `args` and `input` on standard input.  Returns its
/// standard output or, if it fails, its standard error in `Err`.
fn run_go(sup: &Path, args: &[&str], input: &str) -> Result<Vec<u8>, String> {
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
        let err = String::from_utf8_lossy(&out.stderr).trim_end().to_string();
        return Err(err);
    }
    Ok(out.stdout)
}

/// The output of a Rust run: SUP lines and whether the values all have
/// one type.
type RustOut = Result<(Vec<String>, bool), String>;

/// Runs `main` on `input` on the Rust runtime.
fn run_rust(main: &dag::Main, input: &str) -> RustOut {
    let mut env = Environment::new();
    env.add_source("stdio:stdin", input.as_bytes().to_vec());
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let mut q = Query::new(&rctx, Arc::new(env), main).map_err(|e| e.to_string())?;
    let mut f = superdb::sup::Formatter::new();
    let mut out = Vec::new();
    let mut types = Vec::new();
    while let Some(vec) = q.pull(false).map_err(|e| e.to_string())? {
        if let (Some(vec), _) = unlabel(&vec) {
            for v in to_values(vec).map_err(|e| e.to_string())? {
                // A value may come with type definitions on lines of
                // their own.
                out.extend(f.format(&v).lines().map(String::from));
                types.push(v.typ(&rctx.sctx));
            }
        }
    }
    let one_type = types.windows(2).all(|w| w[0] == w[1]);
    Ok((out, one_type))
}

/// Splits each aggregate of `seq` into a partial aggregate and an
/// aggregate of its partials, as Go's optimizer does over parallel paths
/// (`liftIntoParPaths`).
fn split_aggregates(seq: &mut dag::Seq) -> bool {
    let mut split = false;
    let mut out = Vec::new();
    for op in seq.drain(..) {
        if let dag::Op::AggregateOp(a) = &op {
            let mut partial = a.clone();
            partial.partials_out = true;
            let mut combine = a.clone();
            combine.partials_in = true;
            for k in &mut combine.keys {
                k.rhs = k.lhs.clone();
            }
            out.push(dag::Op::AggregateOp(partial));
            out.push(dag::Op::AggregateOp(combine));
            split = true;
            continue;
        }
        out.push(op);
    }
    *seq = out;
    split
}

/// Runs `main` as parallel paths would, with its one aggregate split in
/// two: the partial aggregate runs on each of `chunks`, and the combining
/// aggregate on their partial results in the order of `order`.  Returns
/// `None` if `main` isn't a scan followed by one aggregate.
fn run_chunked(main: &dag::Main, chunks: &[String], order: &[usize]) -> Option<RustOut> {
    let body = &main.body;
    if !matches!(body.first(), Some(dag::Op::FileScan(_))) {
        return None;
    }
    let mut aggs = body
        .iter()
        .enumerate()
        .filter(|(_, op)| matches!(op, dag::Op::AggregateOp(_)));
    let (i, dag::Op::AggregateOp(agg)) = aggs.next()? else {
        return None;
    };
    if aggs.next().is_some() {
        return None;
    }
    let output = body.last().filter(|op| matches!(op, dag::Op::OutputOp(_)));
    let mut partial = main.clone();
    let mut partial_agg = agg.clone();
    partial_agg.partials_out = true;
    partial.body = body[..i].to_vec();
    partial.body.push(dag::Op::AggregateOp(partial_agg));
    partial.body.extend(output.cloned());
    let mut partials = Vec::new();
    for chunk in chunks {
        match run_rust(&partial, chunk) {
            Ok((lines, _)) => partials.push(lines.join("\n")),
            Err(e) => return Some(Err(e)),
        }
    }
    // The combining aggregate reads the partial results, which have no
    // fields of the scan's projection.
    let mut combine = main.clone();
    let mut scan = body[0].clone();
    if let dag::Op::FileScan(s) = &mut scan {
        s.pushdown.has_projection = false;
        s.pushdown.projection.clear();
        s.pushdown.type_projection.clear();
        s.pushdown.assert_projection.clear();
        s.pushdown.data_filter = None;
        s.pushdown.meta_filter = None;
        s.pushdown.search_filter = None;
    }
    let mut combine_agg = agg.clone();
    combine_agg.partials_in = true;
    for k in &mut combine_agg.keys {
        k.rhs = k.lhs.clone();
    }
    combine.body = vec![scan, dag::Op::AggregateOp(combine_agg)];
    combine.body.extend(body[i + 1..].iter().cloned());
    let input: Vec<&str> = order.iter().map(|&k| partials[k].as_str()).collect();
    Some(run_rust(&combine, &input.join("\n")))
}

/// The ways [`check`] splits an input into chunks for [`run_chunked`]:
/// each a list of chunks (as SUP) and orders in which to combine them.
fn chunkings(input: &str) -> Vec<(Vec<String>, Vec<Vec<usize>>)> {
    let sctx = superdb::Context::new();
    let Ok(vals) =
        superdb::sup::Reader::new(&sctx, input.as_bytes()).collect::<Result<Vec<_>, _>>()
    else {
        return Vec::new();
    };
    let chunk = |vals: &[superdb::Value]| {
        let mut f = superdb::sup::Formatter::new();
        vals.iter()
            .map(|v| f.format(v))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let n = vals.len();
    let mut out = Vec::new();
    if n >= 2 {
        let h = n / 2;
        out.push((
            vec![chunk(&vals[..h]), chunk(&vals[h..])],
            vec![vec![0, 1], vec![1, 0]],
        ));
    }
    if n >= 3 {
        let (a, b) = (n / 3, 2 * n / 3);
        let chunks = vec![chunk(&vals[..a]), chunk(&vals[a..b]), chunk(&vals[b..])];
        out.push((chunks, vec![vec![0, 1, 2], vec![2, 0, 1], vec![1, 2, 0]]));
    }
    // Every value in a chunk of its own.
    if (2..=12).contains(&n) {
        let chunks = vals
            .iter()
            .map(|v| chunk(std::slice::from_ref(v)))
            .collect();
        out.push((chunks, vec![(0..n).collect(), (0..n).rev().collect()]));
    }
    out
}

/// Reports whether a query failed for want of a part of Go's runtime that
/// isn't ported yet, which leaves nothing to check.
fn unsupported(res: &RustOut) -> bool {
    matches!(res, Err(e) if e.starts_with("not yet supported by the Rust runtime"))
}

fn sorted(mut lines: Vec<String>) -> Vec<String> {
    lines.sort();
    lines
}

fn lines(out: &[u8]) -> Vec<String> {
    String::from_utf8(out.to_vec())
        .unwrap()
        .lines()
        .map(String::from)
        .collect()
}

/// Parts of queries whose results depend on the order in which the
/// aggregate sees its values, so on the order in which partial results
/// combine (as they do in Go): avg's float sum rounds differently in
/// another order.
const ORDER_DEPENDENT: &[&str] = &["any(", "collect", "array_agg", "head", "fuse(", "avg("];

/// Checks `query` on `input` against Go, returning a description of any
/// difference.  With `chunks`, the query also runs with the input
/// split into chunks, as parallel paths split it.
fn check(sup: &Path, query: &str, input: &str, chunks: bool) -> Result<(), String> {
    let ctx = format!("query: {query}\ninput: {input}");
    let divergent = DIVERGENT
        .iter()
        .chain(DIVERGENT_ORDER)
        .find(|(q, i, _)| *q == query && *i == input)
        .map(|(_, _, want)| want.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    let want = match run_go(sup, &["-s", "-c", query, "-"], input) {
        Ok(out) => lines(&out),
        Err(e) => return Err(format!("Go fails: {e}\n{ctx}")),
    };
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
    let main = match run_go(sup, &args, input) {
        Ok(bsup) => dag::Main::from_bsup(&bsup).expect("reading DAG"),
        Err(e) => return Err(format!("Go fails to compile: {e}\n{ctx}")),
    };
    let par = [
        "compile",
        "-dag",
        "-O",
        "-P",
        "2",
        "-C",
        query,
        "stdio:stdin",
    ];
    let go_splits = String::from_utf8(run_go(sup, &par, input).unwrap_or_default())
        .unwrap()
        .contains("partials-out");
    let got = run_rust(&main, input);
    if unsupported(&got) {
        eprintln!("SKIPPED {query} {input}: {:?}", got.err());
        return Ok(());
    }
    // Runs with the aggregate split, as over parallel paths.
    let mut splits = Vec::new();
    let mut split = main.clone();
    if split_aggregates(&mut split.body) {
        splits.push(("split".to_string(), run_rust(&split, input), false));
    }
    let order_dependent = ORDER_DEPENDENT.iter().any(|f| query.contains(f));
    for (chunks, orders) in chunks.then(|| chunkings(input)).into_iter().flatten() {
        for order in orders {
            if let Some(got) = run_chunked(&main, &chunks, &order) {
                let what = format!(
                    "split into {} chunks, combined in order {order:?}",
                    chunks.len()
                );
                let in_order = order.windows(2).all(|w| w[0] < w[1]);
                splits.push((what, got, order_dependent && !in_order));
            }
        }
    }
    if let Some(expect) = divergent {
        // The port's result, which doesn't depend on the plan's shape.
        let runs = std::iter::once((String::new(), got, false)).chain(splits);
        for (what, got, _) in runs {
            let got = got.map(|(lines, _)| sorted(lines));
            if got != Ok(expect.clone()) {
                return Err(format!(
                    "{what}\n{ctx}\nwant: {expect:?}\ngot:  {got:?}\nGo:   {want:?}"
                ));
            }
        }
        return Ok(());
    }
    if !go_splits {
        let (got, one_type) = got.map_err(|e| format!("Rust fails: {e}\n{ctx}"))?;
        // With one type of output value, there's one table of groups,
        // which Go returns in the order of first appearance.
        let (got, want_cmp) = if one_type {
            (got, want.clone())
        } else {
            (sorted(got), sorted(want.clone()))
        };
        if got != want_cmp {
            return Err(format!("{ctx}\nwant: {want_cmp:?}\ngot:  {got:?}"));
        }
    }
    let want = sorted(want);
    for (what, got, reordered) in splits {
        let got = got
            .map(|(lines, _)| sorted(lines))
            .map_err(|e| format!("{what}: Rust fails: {e}\n{ctx}"))?;
        if go_splits && !reordered {
            if got != want {
                return Err(format!("{what}\n{ctx}\nwant: {want:?}\ngot:  {got:?}"));
            }
        } else if got.len() != want.len() {
            // Go doesn't split an order-dependent query, and combining
            // partials, or combining them out of order, may change the
            // order of the values it sees.
            return Err(format!("{what}\n{ctx}\nwant: {want:?}\ngot:  {got:?}"));
        }
    }
    Ok(())
}

/// Checks each query on each input, running cases in parallel.
fn check_all(queries: &[&str], inputs: &[&str]) {
    check_all_with(queries, inputs, true)
}

/// [`check_all`], with or without runs on chunks of the input.
fn check_all_with(queries: &[&str], inputs: &[&str], chunks: bool) {
    let Some(sup) = go_super() else {
        return;
    };
    let cases: Vec<(&str, &str)> = inputs
        .iter()
        .flat_map(|i| queries.iter().map(move |q| (*q, *i)))
        .collect();
    let next = AtomicUsize::new(0);
    let failures = Mutex::new(Vec::new());
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
    std::thread::scope(|s| {
        for _ in 0..workers.min(cases.len()) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((q, input)) = cases.get(i) else {
                        break;
                    };
                    if let Err(e) = check(&sup, q, input, chunks) {
                        failures.lock().unwrap().push(e);
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    assert!(
        failures.is_empty(),
        "{} of {} cases failed:\n\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n\n")
    );
}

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
    "quantile(x, 0.25)",
    "count(distinct x)",
    "sum(distinct x)",
    "avg(distinct x)",
    "collect(distinct x)",
    "array_agg(distinct x)",
];

fn queries_for(funcs: &[&str]) -> Vec<String> {
    let mut qs = Vec::new();
    for f in funcs {
        qs.push(format!("aggregate r:={f}"));
        qs.push(format!("aggregate r:={f} by k"));
        // Go's fuse fuses in the nones a filter makes, which the port
        // doesn't (see DIVERGENT).
        if !f.starts_with("fuse(") {
            qs.push(format!("aggregate r:={f} filter (x != 2) by k"));
        }
    }
    qs
}

fn check_funcs(inputs: &[&str]) {
    let qs = queries_for(FUNCS);
    let qs: Vec<&str> = qs.iter().map(String::as_str).collect();
    check_all(&qs, inputs);
}

#[test]
fn empty_input() {
    check_funcs(&[""]);
}

#[test]
fn ints() {
    check_funcs(&["{k:1,x:1} {k:1,x:2} {k:2,x:3} {k:1,x:2} {k:2,x:-7}"]);
}

#[test]
fn all_nulls() {
    check_funcs(&["{k:1,x:null} {k:2,x:null} {k:1,x:null}"]);
}

#[test]
fn mixed_types() {
    check_funcs(&[
        r#"{k:1,x:1} {k:1,x:"a"} {k:2,x:2.5} {k:2,x:3::uint8} {k:3,x:null} {k:3,x:true} {k:1,x:[1,2]}"#,
        r#"{k:"a",x:1} {k:1,x:2.5} {k:"a",x:3::uint64} {k:null,x:4} {k:1,x:"b"}"#,
        r#"{k:1,x:1::(int64|string)} {k:1,x:"s"::(int64|string)} {k:2,x:2}"#,
        r#"{k:1,x:1ms} {k:1,x:2ms} {k:2,x:2024-01-01T00:00:00Z} {k:2,x:1}"#,
        r#"{k:1,x:false} {k:1,x:true} {k:2,x:true} {k:3,x:1}"#,
    ]);
}

#[test]
fn floats() {
    check_funcs(&[
        // No -0.: Go's SUP formats it as 0. (see "SUP formats -0.0 as
        // `0.`" in DIVERGENCES.md).
        "{k:1,x:NaN} {k:1,x:1.} {k:2,x:0.} {k:2,x:2.} {k:3,x:+Inf} {k:3,x:-Inf} {k:3,x:NaN}",
        "{k:NaN,x:1} {k:NaN,x:2} {k:0.,x:3} {k:0.,x:4} {k:1.5::float32,x:5}",
        "{k:1,x:1.5::float32} {k:1,x:2.25} {k:2,x:1::float16}",
    ]);
}

#[test]
fn big_ints() {
    check_funcs(&[
        BIG_INTS,
        "{k:1,x:18446744073709551615} {k:1,x:1::uint8} {k:1,x:0::uint8} {k:2,x:-9223372036854775808} {k:2,x:-1}",
    ]);
}

/// Sums, mins and maxes of signed and unsigned values together, which
/// don't depend on the order of the values in the port (see
/// [`DIVERGENT`]), except for sums with floats, which don't run on
/// chunks of their input.
#[test]
fn signed_and_unsigned() {
    for (q, input, _) in DIVERGENT {
        let float_sum = q.contains("sum(") && input.contains('.');
        check_all_with(&[q], &[input], !float_sum);
    }
    // Overflow of one type wraps, as in Go and as the binary + does.
    check_all(
        &["aggregate r:=sum(x) by k"],
        &[
            "{k:1,x:9223372036854775807} {k:1,x:1} {k:2,x:18446744073709551615::uint64} {k:2,x:2::uint64}",
        ],
    );
}

/// Sums of integers and floats, which add as Go's do, a batch's values
/// grouped by type.  They depend on how parallel paths split the input,
/// as float sums do, so they don't run on chunks of their input.
#[test]
fn int_and_float_sums() {
    check_all_with(
        &[
            "aggregate r:=sum(x)",
            "aggregate r:=sum(x) by k",
            "aggregate r:=avg(x) by k",
        ],
        &[
            "{k:1,x:120.89} {k:1,x:341} {k:1,x:918}",
            "{k:1,x:341} {k:1,x:120.89} {k:1,x:918}",
            "{k:1,x:1e16} {k:1,x:1} {k:1,x:1}",
            "{k:1,x:1} {k:1,x:1e16} {k:1,x:1::uint64} {k:2,x:0.1} {k:2,x:3::uint8}",
        ],
        false,
    );
}

/// Constant arguments (Go's sumVec handles a Const vector in one step).
#[test]
fn constants() {
    check_all(
        &[
            "aggregate s:=sum(1), f:=sum(0.1), a:=avg(2), c:=count(1), m:=min(3), x:=max(3)",
            "aggregate s:=sum(1), f:=sum(0.1), a:=avg(2) by k",
            "aggregate s:=sum(1), m:=max(2), c:=count(3) by k",
        ],
        &["{k:1} {k:2} {k:1}", ""],
    );
}

/// Grouping by an option groups it with its payload and its none with a
/// plain none.
#[test]
fn option_keys() {
    check_all(
        &["count() by x", "aggregate c:=count(), s:=sum(y) by x"],
        &["{x?:1,y:1} {x:1,y:2} {x?:none::int64,y:3} {x:2,y:4} {x:1::int32,y:5} {x?:2,y:6}"],
    );
}

#[test]
fn strings() {
    check_funcs(&[r#"{k:1,x:"b"} {k:1,x:"a"} {k:2,x:"c"} {k:2,x:""} {k:1,x:"b"}"#]);
}

#[test]
fn keys_of_every_kind() {
    let qs = [
        "count() by k",
        "sum(x) by k",
        "collect(x) by k",
        "count() by this",
    ];
    check_all(
        &qs,
        &[
            r#"type s=string {k:"a",x:1} {k:0x61,x:2} {k:"a"::s,x:3} {k:"a",x:4}"#,
            "{k:1.2.3.4,x:1} {k:::1,x:2} {k:1.2.3.4,x:3} {k:10.0.0.0/8,x:4} {k:10.0.0.0/8,x:5}",
            "{k:[1,2],x:1} {k:[1,2],x:2} {k:set[1],x:3} {k:map{1:2},x:4} {k:[],x:5}",
            "{k:{a:1,b:NaN},x:1} {k:{a:1,b:NaN},x:2} {k:{},x:3} {k:{},x:4}",
            "{k:<int64>,x:1} {k:<string>,x:2} {k:<int64>,x:3}",
            "{k:true,x:1} {k:false,x:2} {k:true,x:3} {k:null,x:4}",
            "{k:error(\"e\"),x:1} {k:error(\"e\"),x:2} {k:1::(int64|string),x:3} {k:1,x:4}",
            r#"{k:"a"::enum(a,b),x:1} {k:"b"::enum(a,b),x:2} {k:"a"::enum(a,b),x:3}"#,
            "{k:00000000-0000-0000-0000-000000000001,x:1} {k:00000000-0000-0000-0000-000000000001,x:2}",
            "{k:1ms,x:1} {k:2024-01-01T00:00:00Z,x:2} {k:1ms,x:3}",
        ],
    );
}

/// The cases of [`DIVERGENT_ORDER`], whole and split into partial
/// aggregates over the whole input.
#[test]
fn values_in_order() {
    for (q, input, _) in DIVERGENT_ORDER {
        check_all_with(&[q], &[input], false);
    }
}

/// A plain none in the input is a value to any and fuse, as in Go (but
/// a vector of nones only is skipped by any, as in Go).
#[test]
fn plain_none() {
    check_all_with(
        &[
            "aggregate a:=any(x)",
            "aggregate a:=any(x) by k",
            "aggregate f:=fuse(x)",
            "aggregate f:=fuse(x) by k",
            "aggregate f:=fuse(this)",
            "aggregate a:=any(this)",
            "aggregate a:=any(x), f:=fuse(x), c:=collect(x), n:=count(x)",
        ],
        &[
            "{x:1} {x:none}",
            "{x:none} {x:2}",
            "{k:1,x:none} {k:1,x:2} {k:2,x:none}",
            "none",
            "none 1",
        ],
        false,
    );
}

/// any skips an option's none, as Go's does.
#[test]
fn any_skips_option_none() {
    check_all(
        &[
            "any(x)",
            "any(x) by k",
            "aggregate a:=any(x), c:=collect(x) by k",
        ],
        &["{k:1,x?:none::int64} {k:1,x:1} {k:2,x?:none::int64} {k:2,x?:3}"],
    );
}

#[test]
fn two_keys() {
    check_all(
        &["count() by k, j", "sum(x) by j, k"],
        &[r#"{k:1,j:"a",x:1} {k:1,j:"b",x:2} {k:1,j:"a",x:3} {k:2,j:"a",x:4}"#],
    );
}

#[test]
fn many_groups() {
    let mut input = String::new();
    for i in 0..5000 {
        input.push_str(&format!("{{k:{},s:\"s{}\",x:{}}}\n", i % 1500, i % 7, i));
    }
    check_all(
        &[
            "aggregate c:=count(),s:=sum(x),m:=max(x),d:=dcount(x) by k",
            "aggregate c:=count(),u:=union(k) by s",
            "aggregate d:=dcount(x),q:=median(x),a:=avg(x)",
            "aggregate c:=count(distinct k),t:=sum(distinct k) by s",
        ],
        &[&input],
    );
}

#[test]
fn options_and_none() {
    check_all(
        &[
            "count() by k:=a?.b",
            "aggregate c:=count(a?.b),s:=sum(a?.b),col:=collect(a?.b),d:=dcount(a?.b)",
            "aggregate c:=count(distinct a?.b)",
        ],
        &["{a:{b:1}} {a:{c:2}} {a:{b:1}} {a:{b:\"x\"}}"],
    );
}

#[test]
fn head_and_subquery() {
    check_all(
        &[
            "count() by k | head 1",
            "aggregate c:=count() | head 1",
            "values {s:(values 1,2,3 | aggregate sum(this))}",
            "values (values 1,2,3 | aggregate sum(this))",
            "unnest [1,2,3] into ( aggregate sum(this) )",
        ],
        &["{k:1} {k:2} {k:1}"],
    );
}

#[test]
fn collect_map_and_named() {
    check_all(
        &[
            "collect_map(m) by k",
            "aggregate u:=union(x), c:=collect(x), a:=any(x), s:=sum(x) by k",
        ],
        &[
            r#"type n=int64 {k:1,m:map{"a":1},x:1::n} {k:1,m:map{"b":"x"},x:2::n} {k:2,m:map{"a":2},x:3}"#,
            r#"{k:1,m:map{1:2},x:[1]} {k:1,m:map{1:3},x:["a"]} {k:2,m:null,x:null}"#,
        ],
    );
}

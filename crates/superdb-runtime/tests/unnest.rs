//! Unnest and subqueries on the Rust runtime checked against Go's `super`.
//!
//! Each query is compiled by Go (`super compile`, as the ztest runner
//! does), run on the Rust runtime, and its output compared with Go running
//! the query itself.  The inputs are random records whose `a` field is an
//! array, set, nested array, empty array, null, error, union, non-array or
//! absent, and there are thousands of them, so they span many of the
//! runtime's batches (100 values each) and most batches mix types.
//!
//! These tests need Go's `super`: set SUPER to its path.  Without it,
//! they pass without checking anything.  SUPER_TEST_SCALE=full checks
//! more random inputs, and SUPER_TEST_SCALE=quick checks one random JSON
//! input rather than two.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_vector::{to_values, unlabel};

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

/// Go's DAG for `query` on standard input.
fn compile(sup: &Path, query: &str, format: &str) -> Result<dag::Main, String> {
    let args = [
        "compile",
        "-dag",
        "-O",
        "-P",
        "1",
        "-i",
        format,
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

/// Runs `main` on `input` and returns its output as SUP lines.
fn run(main: &dag::Main, input: &str) -> Result<Vec<String>, String> {
    let mut env = Environment::new();
    env.add_source("stdio:stdin", input.as_bytes().to_vec());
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

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len() as u64) as usize]
    }
}

/// A random scalar: mostly small ints (so sorts and counts have ties),
/// sometimes another type, a null or an error.
fn scalar(r: &mut Rng) -> String {
    match r.below(10) {
        0 => format!("\"s{}\"", r.below(4)),
        1 => "null".to_string(),
        2 => format!("{}.5", r.below(3)),
        3 => "error(\"e\")".to_string(),
        _ => r.below(6).to_string(),
    }
}

/// A random array (or set) of up to four elements, nested `depth` more
/// levels at most.
fn list(r: &mut Rng, depth: u32) -> String {
    let n = r.below(5);
    let elems: Vec<String> = (0..n)
        .map(|_| {
            if depth > 0 && r.below(3) == 0 {
                list(r, depth - 1)
            } else if r.below(8) == 0 {
                format!("{{x:{}}}", scalar(r))
            } else {
                scalar(r)
            }
        })
        .collect();
    let body = elems.join(",");
    match r.below(6) {
        0 => format!("set[{body}]"),
        _ => format!("[{body}]"),
    }
}

/// The value of a record's `a` field, or `None` for an absent field.
fn field_a(r: &mut Rng) -> Option<String> {
    Some(match r.below(20) {
        0 => return None,
        1 => "null".to_string(),
        2 => "null::([int64]|null)".to_string(),
        3 => "[]".to_string(),
        4 => "[]::[string]".to_string(),
        5 => "error(\"bad\")".to_string(),
        6 => "\"notarray\"".to_string(),
        7 => "{x:1}".to_string(),
        8 => format!("{}::(int64|[int64])", r.below(3)),
        9 => "[1,2]::(int64|[int64])".to_string(),
        10 => "[1,2]::named".to_string(),
        11 => "map{\"k\":1}".to_string(),
        _ => list(r, 2),
    })
}

/// `n` random records `{id, a, b}`, one per line.  `b` is a small int or
/// string, a field for `unnest a with b` to copy.
fn input(n: usize, seed: u64) -> String {
    let mut r = Rng(seed);
    let mut out = "type named=[int64]\n".to_string();
    for id in 0..n {
        let b = r.pick(&["1", "2", "\"x\"", "null"]);
        match field_a(&mut r) {
            Some(a) => out.push_str(&format!("{{id:{id},a:{a},b:{b}}}\n")),
            None => out.push_str(&format!("{{id:{id},b:{b}}}\n")),
        }
    }
    out
}

/// Records whose `a` is an array of ints with nones from `?.` or `ok`
/// style optional fields and optional fields that are none, so unnested
/// values and copied fields may be plain nones.
const OPTIONAL: &str = r#"{id:1,a?:[1,2],b:1}
{id:2,a?:none::[int64],b:2}
{id:3,a:[1,2],b?:none::int64}
{id:4,a:[{x?:1},{x?:none::int64}],b?:3}
{id:5,a:[1,2]::[int64|string],b:"s"}
{id:6,a:["a",1,null]::[int64|string|null],b:1}
{id:7,a?:[3]::[int64],b?:none::string}
"#;

/// Queries whose output order is fixed (unnest keeps its input's order).
const ORDERED: &[&str] = &[
    "unnest a",
    "unnest a with b",
    "unnest a with id,b",
    "unnest v:=a with id,b",
    "unnest a with b | values a",
    "unnest a | unnest this",
    "unnest a | unnest this | unnest this",
    "unnest [a,a]",
    "unnest [a,b] | unnest this",
    "unnest set[a,b]",
    "values (unnest [a,b,a] | count())",
    "unnest a with id into (values [a,id])",
    "unnest a with id | unnest a with id",
    "unnest a with id | unnest a",
    "unnest a | where this==1",
    "unnest a | head 7",
    "unnest a | tail 7",
    "unnest a into (count())",
    "unnest a into (sort this)",
    "unnest a into (sort -r this | head 1)",
    "unnest a into (tail 1)",
    "unnest a into (collect(this))",
    "unnest a with id into (count())",
    "unnest a with id into (sort a | collect(a))",
    "unnest a with id,b into (values {id,b,a})",
    "unnest a with id into (where a==1 | count())",
    "unnest a with id into (head 1)",
    "unnest a into (unnest this into (count()))",
    "unnest a into (sum(this))",
    "values (unnest a | count())",
    "values {id,c:(unnest a | count())}",
    "values {id,s:(unnest a | sort this | head 1)}",
    "values (unnest a | tail 1)",
    "values (unnest a)",
    "values (unnest a | where this==2)",
    "values {id,n:(unnest a | unnest this | count())}",
    "values (values a | unnest this | head 2 | count())",
    "values {id,x:(values 1)}",
    "where (unnest a | count())>2 | values id",
    "unnest v:=a with id,b:=b+1",
];

/// Queries that need parts of the runtime that aren't ported yet, so the
/// runtime refuses them.  Each is checked like the others, but a refusal
/// passes, and running at all fails the test, so it gets moved to
/// [`ORDERED`] once its parts are ported.
const UNSUPPORTED: &[&str] = &[];

/// Queries whose subquery bodies have a fork, whose branches merge in no
/// fixed order, so their outputs are compared as sorted lines.
///
/// None passes done after the fork's branches merge (e.g., `fork (...)
/// (...) | head 1`): that can hang, in Go always and in Rust sometimes
/// (port/DIVERGENCES.md, "subquery: done after a fork or switch merges
/// hangs").  A head inside a branch is fine.
const UNORDERED: &[&str] = &[
    "unnest a into (fork (count()) (sort this | head 1))",
    "unnest a with id into (fork (count()) (values a))",
    "values {id,n:(unnest a | fork (head 1) (tail 1) | count())}",
    "fork (unnest a) (unnest a with id) (values (unnest a | count()))",
];

/// A query, the query whose output Go gives as the reference (the same
/// query unless the port fixes a Go bug), and whether the output's order
/// is fixed.  If it isn't, outputs are compared as sorted lines.
/// `unsupported` says the runtime is expected to refuse the query (see
/// [`UNSUPPORTED`]).
#[derive(Clone, Copy)]
struct Case {
    query: &'static str,
    reference: &'static str,
    ordered: bool,
    unsupported: bool,
}

/// Checks the case on `input`, in `format`, against Go.  Where Go fails
/// at run time, the Rust runtime must fail with the same message.
fn check(sup: &Path, c: Case, input: &str, format: &str) -> Result<(), String> {
    let (query, reference) = (c.query, c.reference);
    let go = run_go(sup, &["-i", format, "-s", "-c", reference, "-"], input);
    let main =
        compile(sup, query, format).map_err(|e| format!("Go fails to compile {query}: {e}"))?;
    let got = run(&main, input);
    match &got {
        Err(e) if e.starts_with("not yet supported by the Rust runtime") => {
            if c.unsupported {
                return Ok(());
            }
            return Err(format!("{query}: {e}"));
        }
        _ if c.unsupported => {
            return Err(format!(
                "{query}: the runtime runs it now, so move it from UNSUPPORTED to ORDERED"
            ));
        }
        _ => {}
    }
    let (mut want, mut got) = match (go, got) {
        (Ok(want), Ok(got)) => (want.lines().map(String::from).collect::<Vec<_>>(), got),
        (Err(want), Err(got)) if want == got => return Ok(()),
        (Err(want), Err(got)) => {
            return Err(format!(
                "{query}: errors differ\n  rust: {got}\n  go:   {want}"
            ));
        }
        (Err(want), Ok(_)) => return Err(format!("{query}: Go fails ({want}), Rust doesn't")),
        (Ok(_), Err(got)) => return Err(format!("{query}: Rust fails: {got}")),
    };
    // Go drops the decorator of an empty container at the top level
    // (port/DIVERGENCES.md, "SUP: an empty container at the top level
    // loses its type"), so compare Go's form of Rust's lines.
    got = got.into_iter().map(go_top_level_form).collect();
    if !c.ordered {
        want.sort();
        got.sort();
    }
    if got != want {
        let k = got
            .iter()
            .zip(&want)
            .position(|(a, b)| a != b)
            .unwrap_or(got.len().min(want.len()));
        return Err(format!(
            "{query}: outputs differ at line {k} ({} lines vs Go's {})\n  rust: {:?}\n  go:   {:?}",
            got.len(),
            want.len(),
            got.get(k),
            want.get(k)
        ));
    }
    Ok(())
}

/// How Go formats `line`, a top-level value in SUP: without the
/// decorator if it's an empty array, set or map.
fn go_top_level_form(line: String) -> String {
    for empty in ["[]::", "set[]::", "map{}::"] {
        if let Some(rest) = line.strip_prefix(empty)
            && !rest.is_empty()
        {
            return empty.trim_end_matches("::").to_string();
        }
    }
    line
}

/// Checks every query on `input`, in `format`, in parallel.
fn check_all(sup: &Path, cases: &[Case], input: &str, format: &str) {
    let next = AtomicUsize::new(0);
    let failures = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&c) = cases.get(i) else {
                        return;
                    };
                    if let Err(e) = check(sup, c, input, format) {
                        failures.lock().unwrap().push(e);
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn case(query: &'static str, ordered: bool) -> Case {
    Case {
        query,
        reference: query,
        ordered,
        unsupported: false,
    }
}

fn all_queries() -> Vec<Case> {
    let ordered = ORDERED.iter().map(|q| case(q, true));
    let unordered = UNORDERED.iter().map(|q| case(q, false));
    let unsupported = UNSUPPORTED.iter().map(|q| Case {
        unsupported: true,
        ..case(q, true)
    });
    ordered.chain(unordered).chain(unsupported).collect()
}

#[test]
fn random_inputs() {
    let Some(sup) = go_super() else {
        return;
    };
    for &seed in superdb_testutil::scaled(&[1][..], &[1, 2, 3]) {
        check_all(&sup, &all_queries(), &input(3000, seed), "sup");
    }
}

#[test]
fn optional_fields() {
    let Some(sup) = go_super() else {
        return;
    };
    check_all(&sup, &all_queries(), OPTIONAL, "sup");
}

/// A single input value, and inputs of one value per batch boundary, so
/// the subquery's per-value streams start and end at batch edges.
#[test]
fn small_inputs() {
    let Some(sup) = go_super() else {
        return;
    };
    for n in [1, 99, 100, 101, 201] {
        check_all(&sup, &all_queries(), &input(n, 7), "sup");
    }
}

/// Checks that Rust gives `want` for `query` on `input`, for queries where
/// the port fixes a Go bug (see port/DIVERGENCES.md), so Go's output
/// can't be the reference.
fn check_expected(sup: &Path, query: &str, input: &str, want: &[&str]) -> Result<(), String> {
    let main =
        compile(sup, query, "sup").map_err(|e| format!("Go fails to compile {query}: {e}"))?;
    let got = run(&main, input).map_err(|e| format!("{query}: Rust fails: {e}"))?;
    if got != want {
        return Err(format!("{query}:\n  rust: {got:?}\n  want: {want:?}"));
    }
    Ok(())
}

/// Go hangs when a subquery's body passes done before it pulls its input
/// (e.g., `head 0`) and there's more than one input value: the value it
/// didn't pull stays in the subquery's channel, whose buffer of one is
/// then full, so sending the next value blocks forever.  (The outputs are
/// those of the same queries with `where false` for `head 0`.)
#[test]
fn done_before_pull() {
    let Some(sup) = go_super() else {
        return;
    };
    let input = "{a:[1]}\n{a:[2]}\n{a:[3]}\n";
    let cases: &[(&str, &[&str])] = &[
        ("values (head 0)", &[]),
        ("values {x:(unnest a | head 0)}", &["{}", "{}", "{}"]),
        ("values (unnest a | head 0 | count())", &["0", "0", "0"]),
        ("unnest a into (head 0)", &[]),
        (
            "values {a,n:(unnest a | head 0 | count()),m:(unnest a | count())}",
            &["{a:[1],n:0,m:1}", "{a:[2],n:0,m:1}", "{a:[3],n:0,m:1}"],
        ),
    ];
    let failures: Vec<String> = cases
        .iter()
        .filter_map(|(q, want)| check_expected(&sup, q, input, want).err())
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Subquery bodies with a fork whose branches have `head 0`, which hang
/// in Go for the reasons in port/DIVERGENCES.md, "runtime: done after EOS
/// or head 0 in a branch hangs a fork or switch".  Each value's stream in
/// the body is a new stream for the router, so these check that the
/// router's fix holds across a subquery's streams.  (Done that arrives
/// after the branches merge isn't fixed and can hang in Rust too, so no
/// test runs it; see "subquery: done after a fork or switch merges
/// hangs".)
#[test]
fn head_zero_in_branch_go_hangs() {
    let Some(sup) = go_super() else {
        return;
    };
    let input = "{a:[1,2,3]}\n{a:[4,5]}\n{a:[]}\n{a:[6]}\n";
    let cases: &[(&str, &[&str])] = &[
        (
            "values (unnest a | fork (head 0) (pass) | count())",
            &["3", "2", "0", "1"],
        ),
        (
            "values (unnest a | fork (head 0) (head 0) | count())",
            &["0", "0", "0", "0"],
        ),
    ];
    let failures: Vec<String> = cases
        .iter()
        .filter_map(|(q, want)| check_expected(&sup, q, input, want).err())
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A random JSON value for an array element: mostly objects whose fields
/// vary, so the JSON reader fuses arrays of them into super values.
fn json_elem(r: &mut Rng, depth: u32) -> String {
    match r.below(8) {
        0 => "null".to_string(),
        1 => format!("\"s{}\"", r.below(3)),
        2 => r.below(4).to_string(),
        3 if depth > 0 => json_list(r, depth - 1),
        _ => {
            let mut fields = Vec::new();
            if r.below(2) == 0 {
                fields.push(format!("\"x\":{}", r.below(3)));
            }
            if r.below(2) == 0 {
                fields.push(format!("\"y\":\"{}\"", r.pick(&["s", "t"])));
            }
            if r.below(4) == 0 {
                fields.push(format!("\"z\":{}", json_list(r, 0)));
            }
            format!("{{{}}}", fields.join(","))
        }
    }
}

fn json_list(r: &mut Rng, depth: u32) -> String {
    let elems: Vec<String> = (0..r.below(5)).map(|_| json_elem(r, depth)).collect();
    format!("[{}]", elems.join(","))
}

/// `n` random JSON objects `{id, a, b}`, one per line.
fn json_input(n: usize, seed: u64) -> String {
    let mut r = Rng(seed);
    let mut out = String::new();
    for id in 0..n {
        let b = r.pick(&["1", "\"x\"", "null"]);
        let a = match r.below(10) {
            0 => "null".to_string(),
            1 => "\"notarray\"".to_string(),
            2 => "{\"x\":1}".to_string(),
            3 => "[]".to_string(),
            _ => json_list(&mut r, 2),
        };
        if r.below(15) == 0 {
            out.push_str(&format!("{{\"id\":{id},\"b\":{b}}}\n"));
        } else {
            out.push_str(&format!("{{\"id\":{id},\"a\":{a},\"b\":{b}}}\n"));
        }
    }
    out
}

/// Queries of [`ORDERED`] and [`UNORDERED`] whose references on JSON
/// inputs undo Go's bug with errors in fused records.
const FUSED_WITH: &[(&str, &str)] = &[
    (
        "unnest a with b",
        "unnest a with b | values kind(this)==\"record\" and is_error(a) ? a : this",
    ),
    (
        "unnest a with id,b",
        "unnest a with id,b | values kind(this)==\"record\" and is_error(a) ? a : this",
    ),
    (
        "unnest v:=a with id,b",
        "unnest v:=a with id,b | values kind(this)==\"record\" and is_error(v) ? v : this",
    ),
    (
        "unnest v:=a with id,b:=b+1",
        "unnest v:=a with id,b:=b+1 | values kind(this)==\"record\" and is_error(v) ? v : this",
    ),
    (
        "fork (unnest a) (unnest a with id) (values (unnest a | count()))",
        "fork (unnest a) (unnest a with id | values kind(this)==\"record\" and is_error(a) ? a : this) (values (unnest a | count()))",
    ),
];

/// JSON input, whose mixed arrays the reader fuses into super values, so
/// unnest sees fused arrays (whose elements stay fused) and other super
/// values (which it defuses).
#[test]
fn json_inputs() {
    let Some(sup) = go_super() else {
        return;
    };
    let mut queries = all_queries();
    queries.extend(
        [
            "unnest a | where x==2 or y==\"s\" | values y",
            "unnest a | values z",
            "unnest a | unnest z",
            "unnest a with id | values a.x",
            "unnest a into (sort x | collect(x))",
            "values (unnest a | where y==\"t\" | count())",
        ]
        .map(|q| case(q, true)),
    );
    // Go puts the error for a non-array value in the record when the
    // record's field is a fused value whose batch also has arrays (see
    // port/DIVERGENCES.md), so its reference output takes the error out.
    // JSON has no error values, so every error in the field is one.
    for c in queries.iter_mut() {
        if let Some(&(_, reference)) = FUSED_WITH.iter().find(|(q, _)| *q == c.query) {
            c.reference = reference;
        }
    }
    for &seed in superdb_testutil::scaled3(&[11][..], &[11, 12], &[11, 12]) {
        check_all(&sup, &queries, &json_input(2000, seed), "json");
    }
}

/// `unnest a with id` where `a` is a fused value that is a record in one
/// slot and arrays in others, all in one record vector.  Go puts the
/// error for the record in a record (`{a:error(...),id:1}`), but alone,
/// or in a batch without arrays, it's output as it is, as it is here.
/// An error that is an element of an array still goes in a record.
#[test]
fn nonarray_error_in_fused_record() {
    let Some(sup) = go_super() else {
        return;
    };
    let input = r#"{id:1,a:super({x:1}::({x:int64}|[int64]),<{x:int64}>)}
{id:2,a:super([1,2]::({x:int64}|[int64]),<[int64]>)}
{id:3,a:super([]::[int64]::({x:int64}|[int64]),<[int64]>)}
{id:4,a:super([error("e")]::({x:int64}|[error(string)]),<[error(string)]>)}
"#;
    let err = r#"error({message:"unnest: encountered non-array value",on:{x:1}})"#;
    let cases: &[(&str, &[&str])] = &[
        (
            "unnest a with id",
            &[err, "{a:1,id:2}", "{a:2,id:2}", "{a:error(\"e\"),id:4}"],
        ),
        (
            "unnest v:=a with id",
            &[err, "{v:1,id:2}", "{v:2,id:2}", "{v:error(\"e\"),id:4}"],
        ),
    ];
    let failures: Vec<String> = cases
        .iter()
        .filter_map(|(q, want)| check_expected(&sup, q, input, want).err())
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Subqueries nested 1,500 deep, whose evaluation recurses through each
/// level's body, so it must grow the stack.  (Much deeper, Go can't
/// serialize the DAG for the Rust runtime: BSUP nests 10,000 deep at
/// most.)  Nested `values` subqueries give their input, so Go only
/// compiles the query, which at this depth is slow.
#[test]
fn deep_subqueries() {
    let Some(sup) = go_super() else {
        return;
    };
    let n = 1500;
    let query = format!("{}values this{}", "values (".repeat(n), ")".repeat(n));
    let input = "[1,2]\n{a:3}\n\"s\"\n";
    let want = ["[1,2]", "{a:3}", "\"s\""];
    check_expected(&sup, &query, input, &want).unwrap();
}

/// An input whose third batch has a syntax error, so Go fails at run
/// time, and the Rust runtime must fail with Go's message.
#[test]
fn input_error() {
    let Some(sup) = go_super() else {
        return;
    };
    let mut input = input(250, 5);
    input.push_str("{id:250,a:[1,\n");
    check_all(&sup, &all_queries(), &input, "sup");
}

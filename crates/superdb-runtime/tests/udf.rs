//! User-defined functions, user-defined operators, lambdas, `map` and
//! materialized queries on the Rust runtime, checked against Go's `super`.
//!
//! Each query is compiled by Go (`super compile`, as the ztest runner
//! does), run on the Rust runtime, and its output compared with Go running
//! the query itself.  The inputs are a thousand or more random records with
//! fields of mixed types (ints, floats, strings, null, errors, arrays and
//! absent fields), so they span many of the runtime's batches (100 values
//! each) and most batches mix types.  Small inputs put values at the batch
//! boundaries.  The queries are hand-written (nested calls, recursion,
//! mutual recursion, recursion past the depth limit, closures over
//! constants, functions in aggregates and subqueries, lambdas, `map`,
//! user-defined operators and materialized queries) and random (functions
//! whose bodies are random expressions calling one another).  Go
//! compiles each query once for all its inputs.
//!
//! Normally, the hand-written queries run on one random input of 1,000
//! records and 100 random queries run; with SUPER_TEST_SCALE=full, they
//! run on two of 2,500 and 600 run, and with quick, on one of 201 and 40
//! run.
//!
//! These tests need Go's `super`: set SUPER to its path.  Without it,
//! they pass without checking anything.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};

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
fn compile(sup: &Path, query: &str) -> Result<dag::Main, String> {
    let args = [
        "compile",
        "-dag",
        "-O",
        "-P",
        "1",
        "-i",
        "sup",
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

/// A query compiled by Go, shared by every input and test that runs it.
struct Compiled {
    main: Result<dag::Main, String>,
    /// How many runs of the query on the Rust runtime may still start
    /// (see [`MAX_RUST_RUNS`]).
    permits: Mutex<usize>,
    released: Condvar,
}

/// The most runs of one query on the Rust runtime at once.  Some
/// queries take gigabytes (fn loop(v): loop(v+1) takes 4.5 GB on two
/// values), and [`check_all`] queues the checks of a query on all its
/// inputs together, so without a bound six copies of one ran at once and
/// exhausted CI's 16 GB runner.  Two is as many as ran at once before
/// the checks shared a queue (one in each of two tests).  Go's runs
/// aren't bounded.
const MAX_RUST_RUNS: usize = 2;

impl Compiled {
    /// Runs `main` on `input` on the Rust runtime, waiting while
    /// [`MAX_RUST_RUNS`] other runs of the query are going.
    fn run(&self, main: &dag::Main, input: &str) -> Result<Vec<String>, String> {
        let mut permits = self.permits.lock().unwrap();
        while *permits == 0 {
            permits = self.released.wait(permits).unwrap();
        }
        *permits -= 1;
        drop(permits);
        let out = run(main, input);
        *self.permits.lock().unwrap() += 1;
        self.released.notify_one();
        out
    }
}

/// Go's DAG for `query`, as [`compile`] gives it, compiled once for all
/// the inputs and tests that run it.
fn compile_cached(sup: &Path, query: &str) -> Arc<Compiled> {
    type Cache = HashMap<String, Arc<Compiled>>;
    static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);
    if let Some(c) = CACHE.lock().unwrap().get(query) {
        return c.clone();
    }
    // Compiled without the lock held, so other queries compile meanwhile.
    let c = Arc::new(Compiled {
        main: compile(sup, query),
        permits: Mutex::new(MAX_RUST_RUNS),
        released: Condvar::new(),
    });
    CACHE
        .lock()
        .unwrap()
        .entry(query.to_string())
        .or_insert(c)
        .clone()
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

/// A random scalar: mostly small ints, sometimes another type, a null or
/// an error.
fn scalar(r: &mut Rng) -> String {
    match r.below(12) {
        0 => format!("\"s{}\"", r.below(4)),
        1 => "null".to_string(),
        2 => format!("{}.5", r.below(3)),
        3 => "error(\"e\")".to_string(),
        4 => format!("{}::uint8", r.below(4)),
        _ => r.below(8).to_string(),
    }
}

/// A random array of up to four scalars, sometimes a set, null or not a
/// list at all.
fn list(r: &mut Rng) -> String {
    match r.below(12) {
        0 => "null".to_string(),
        1 => "\"notarray\"".to_string(),
        2 => "[]".to_string(),
        3 => format!("set[{},{}]", r.below(3), r.below(3)),
        _ => {
            let n = r.below(5);
            let elems: Vec<String> = (0..n).map(|_| scalar(r)).collect();
            format!("[{}]", elems.join(","))
        }
    }
}

/// `n` random records `{id, x, n, a, m}`: `x` is a scalar, `n` is a
/// small count for recursions (sometimes null, a string or absent), `a`
/// is a list and `m` is a small int.  `x`, `n` and `a` may be absent.
fn input(n: usize, seed: u64) -> String {
    let mut r = Rng(seed);
    let mut out = String::new();
    for id in 0..n {
        let mut fields = vec![format!("id:{id}")];
        if r.below(15) != 0 {
            fields.push(format!("x:{}", scalar(&mut r)));
        }
        if r.below(15) != 0 {
            let k = match r.below(12) {
                0 => "null".to_string(),
                1 => "\"s\"".to_string(),
                2 => "error(\"n\")".to_string(),
                _ => r.below(7).to_string(),
            };
            fields.push(format!("n:{k}"));
        }
        if r.below(15) != 0 {
            fields.push(format!("a:{}", list(&mut r)));
        }
        fields.push(format!("m:{}", r.below(6)));
        out.push_str(&format!("{{{}}}\n", fields.join(",")));
    }
    out
}

/// Hand-written queries whose output order is fixed.
const ORDERED: &[&str] = &[
    // Simple and nested calls.
    "fn inc(v): v+1 values inc(x)",
    "fn inc(v): v+1 values inc(inc(x))",
    "fn add(p,q): p+q fn twice(v): add(v,v) values twice(x)",
    "fn add(p,q): p+q values add(x,n), add(n,x), add(add(x,1),add(n,2))",
    "fn pair(p,q): {p,q} values pair(x,a)",
    "fn first(p,q): p values first(x,n)",
    "fn id(v): v values id(this)",
    "fn k(): 42 values k()",
    "fn k(): {x:1} values k(), k().x",
    "fn get(r): r.x values get(this)",
    "fn kind_of(v): kind(v) values kind_of(x), kind_of(a)",
    "fn safe(v): v ?? \"none\" values safe(x)",
    "fn cond(v): v > 3 ? \"big\" : \"small\" values cond(x)",
    "fn cmp(p,q): p < q values cmp(x,n)",
    "fn wrap(v): [v,v] values wrap(x)",
    "fn len_of(v): len(v) values len_of(a)",
    "fn f(v): v+1 where f(x) > 3 | values id",
    "fn f(v): v+1 values f(x) | where this > 3",
    "fn f(v): v*2 put y:=f(x) | values {id,y}",
    "fn f(v): v*2 sort f(n), id | values id",
    // Closures over constants.
    "const K = 3 fn addk(v): v+K values addk(x)",
    "const K = {a:1,b:\"s\"} fn getk(v): [v, K.a, K.b] values getk(x)",
    "const K = 2 fn f(v): v*K fn g(v): f(v)+K values g(x)",
    // Recursion, with a base case and a depth that depends on the input.
    // A null or string `n` never reaches the base case, so it recurses to
    // the depth limit.  Recursions whose cost grows faster than their
    // depth (building arrays, two calls per level, subqueries, which Go
    // doesn't limit) use `m`, which is always a small int.
    "fn fact(k): k <= 1 ? 1 : k*fact(k-1) values fact(m)",
    "fn sumto(k): k <= 0 ? 0 : k + sumto(k-1) values sumto(m)",
    // Past the limit, each level of these wraps the error of the one
    // below, giving a value nested deeper than Rust outputs
    // (port/DIVERGENCES.md, "Nesting is depth-bounded"), so the query
    // outputs only whether it's an error.
    "fn fact(k): k <= 1 ? 1 : k*fact(k-1) values is_error(fact(n)) ? \"overflow\" : fact(n)",
    "fn sumto(k): k <= 0 ? 0 : k + sumto(k-1) values is_error(sumto(n)) ? \"overflow\" : sumto(n)",
    "fn fib(k): k < 2 ? k : fib(k-1) + fib(k-2) values fib(m)",
    "fn pow2(k): k == 0 ? 1 : 2*pow2(k-1) values pow2(m)",
    "fn pow2(k): k == 0 ? 1 : 2*pow2(k-1) values {id, e:is_error(pow2(n))}",
    "fn rep(v,k): k <= 0 ? [] : [v, ...rep(v,k-1)] values rep(x,m)",
    "fn down(k): k <= 0 ? [k] : [k, ...down(k-1)] values down(m)",
    // Mutual recursion.
    "fn even(k): k == 0 ? true : odd(k-1) fn odd(k): k == 0 ? false : even(k-1) values even(n), odd(n)",
    "fn a1(k): k <= 0 ? \"a\" : b1(k-1) fn b1(k): k <= 0 ? \"b\" : a1(k-1) values a1(n)",
    // Recursion that never ends returns Go's stack overflow error.
    "fn loop(v): loop(v) values loop(x)",
    "fn loop(v): loop(v+1) values loop(n)",
    "fn ping(v): pong(v) fn pong(v): ping(v) values ping(x)",
    // A recursion that ends for most values but not for some (null and
    // strings never reach the base case).
    "fn walk(k): k == 0 ? 0 : walk(k-1) values walk(n)",
    // Recursion through a subquery.
    "fn total(arr): (unnest arr | sum(this)) values total(a)",
    "fn build(k): (values k <= 0 ? [] : [k, ...build(k-1)]) values build(m)",
    "fn depth(v): (values kind(v) == \"array\" ? 1 + (unnest v | max(depth(this))) : 0) values depth(a)",
    "fn f(v): (values v+1) fn g(v): (values f(v)*2) values g(x)",
    // Functions in subqueries and aggregates.
    "fn sq(v): v*v values (unnest a | values sq(this) | collect(this))",
    "fn sq(v): v*v values (unnest a | sum(sq(this)))",
    "fn sq(v): v*v unnest a into (values sq(this))",
    "fn sq(v): v*v values [unnest a | values sq(this)]",
    "fn f(v): v+1 values {id, s:(unnest a | where f(this) > 2 | count())}",
    "fn f(v): v ?? 0 aggregate c:=count(), s:=sum(f(x)) by k:=id%3 | sort k",
    "fn f(v): v ?? 0 fn g(v): f(v)*2 aggregate s:=sum(g(n)) by k:=f(n) | sort k",
    "fn key(v): typeof(v) aggregate c:=count() by key(x) | sort this",
    // collect is out of order in Go when its batch mixes types, as the
    // input records do (port/DIVERGENCES.md, "aggregate: collect out of
    // order within a batch"), so its values are sorted.
    "fn f(v): v+1 aggregate m:=max(f(x)), c:=collect(f(id)) by k:=id%2 | values {k,m,c:(unnest c | sort this | collect(this))} | sort k",
    "fn lst(v): [v] aggregate c:=count() by l:=lst(n) | sort this",
    // Lambdas and functions passed as arguments.
    "values map(a, lambda v: v+1)",
    "values map(a, lambda v: [v,v])",
    "values map(a, lambda v: typeof(v))",
    "values map(a, lambda v: v ?? \"null\")",
    "fn inc(v): v+1 values map(a, &inc)",
    "fn apply(g, v): g(v) values apply(lambda y: y*2, x)",
    "fn apply(g, v): g(v) fn inc(v): v+1 values apply(&inc, x), apply(&inc, n)",
    "fn twice(g, v): g(g(v)) values twice(lambda y: y+1, x)",
    "fn m(g, l): map(l, g) values m(lambda v: v*10, a)",
    "values (lambda v: v+1)(x), (lambda p,q: p+q)(x,n)",
    "values map(map(a, lambda v: v+1), lambda v: v*2)",
    "fn rec(g, k): k <= 0 ? [] : [g(k), ...rec(g, k-1)] values rec(lambda v: v*v, m)",
    // User-defined operators.
    "op double: ( values this*2 ) values x | double",
    "op addk k: ( values this+k ) values x | addk 3",
    "op add f, v: ( values f(v) ) add lambda y:y+1, 10",
    "op pick fld: ( values {id, v:fld} ) pick x",
    "fn inc(v): v+1 op incop: ( values inc(this) ) values n | incop",
    "op twice: ( values this, this ) op quad: ( twice | twice ) values x | quad",
    "op sq f: ( values f(f(x)) ) sq lambda v: v*v",
    "op foo f : (values f(x)) call foo lambda v:v+1",
    // Materialized queries.
    "let q = (values 1,2,3) values {id, q:[q]} | head 5",
    "let q = (values 1) values {id, q}",
    "let q = (values [1,2,3]) values {id, s:(unnest q | sum(this))}",
    "let q = (values 10) fn f(v): v+q values f(x)",
    "let q = (values 10) fn f(v): (values v+q) values f(x)",
    "values {id, t:(values 1,2 | sum(this))}",
    "values materialized (values 7), id",
    "values {id, m:materialized [values this, this]}",
];

/// Hand-written queries whose output order isn't fixed (forks and
/// unordered aggregates), compared as sorted lines.
const UNORDERED: &[&str] = &[
    "fn f(v): v+1 fork (values f(x)) (values f(n))",
    "fn f(v): v+1 fork (values f(x) | count()) (values f(n) | count())",
    "fn build(k): (values k <= 0 ? [] : [k, ...build(k-1)]) fork (values build(m)) (values build(id%4))",
    "fn sq(v): v*v aggregate s:=sum(sq(n)) by k:=id%5",
    "let q = (values 1,2) fork (values {id, q:[q]}) (values {x, q:[q]})",
    "fn f(k): ( case when k<=0 then 0 else (fork (values k) (values f(k-1)) | max(this)) end ) values f(m)",
];

/// Random functions: `f0` .. `f{k-1}`, each a random expression of its
/// parameters `p` and `q` and calls of earlier functions, and a query
/// that calls them on the input.  The bodies mix arithmetic,
/// comparisons, conditionals, `??`, records, arrays, functions of the
/// library and subqueries.
fn random_query(r: &mut Rng) -> String {
    let k = 1 + r.below(4) as usize;
    let mut decls = Vec::new();
    for i in 0..k {
        let body = random_expr(r, i, 3);
        decls.push(format!("fn f{i}(p,q): {body}"));
    }
    let a = r.pick(&["x", "n", "id", "a", "this", "1", "\"s\""]);
    let b = r.pick(&["x", "n", "id", "a", "null"]);
    let top = k - 1;
    let tail = match r.below(4) {
        0 => format!("values f{top}({a},{b})"),
        1 => format!("values {{id, v:f{top}({a},{b})}}"),
        2 => format!("aggregate c:=count() by v:=f{top}({a},{b}) | sort this"),
        _ => format!("values (unnest a | values f{top}(this,{b}) | collect(this))"),
    };
    format!("{} {tail}", decls.join(" "))
}

/// A random expression over `p` and `q` that may call `f0` .. `f{i-1}`.
fn random_expr(r: &mut Rng, i: usize, depth: u32) -> String {
    if depth == 0 || r.below(4) == 0 {
        return r
            .pick(&["p", "q", "1", "2", "\"s\"", "null", "p.x"])
            .to_string();
    }
    let sub = |r: &mut Rng| random_expr(r, i, depth - 1);
    match r.below(10) {
        0 | 1 if i > 0 => {
            let f = r.below(i as u64);
            let (a, b) = (sub(r), sub(r));
            format!("f{f}({a},{b})")
        }
        0 => format!("({}+{})", sub(r), sub(r)),
        1 => format!("({}*{})", sub(r), sub(r)),
        2 => format!("({} < {})", sub(r), sub(r)),
        3 => format!("({} ? {} : {})", sub(r), sub(r), sub(r)),
        4 => format!("({} ?? {})", sub(r), sub(r)),
        5 => format!("{{a:{},b:{}}}", sub(r), sub(r)),
        6 => format!("[{},{}]", sub(r), sub(r)),
        7 => format!("typeof({})", sub(r)),
        8 => format!("(values {})", sub(r)),
        _ => format!("({}-{})", sub(r), sub(r)),
    }
}

/// A query, and whether the order of its output is fixed.  If it isn't,
/// outputs are compared as sorted lines.
#[derive(Clone)]
struct Case {
    query: String,
    ordered: bool,
    /// Whether Go must compile it (random queries may not compile).
    must_compile: bool,
}

/// Checks the case on `input` against Go.  Where Go fails at run time,
/// the Rust runtime must fail with the same message.  Returns whether the
/// case ran, which it doesn't if Go can't compile it.
fn check(sup: &Path, c: &Case, input: &str) -> Result<bool, String> {
    let query = &c.query;
    let compiled = compile_cached(sup, query);
    let main = match &compiled.main {
        Ok(main) => main,
        Err(e) if c.must_compile => return Err(format!("Go fails to compile {query}: {e}")),
        // A random query can fail to compile (e.g., a type error found
        // at compile time), leaving nothing to run.
        Err(_) => return Ok(false),
    };
    let go = run_go(sup, &["-i", "sup", "-s", "-c", query, "-"], input);
    let got = compiled.run(main, input);
    let (mut want, mut got) = match (go, got) {
        (Ok(want), Ok(got)) => (want.lines().map(String::from).collect::<Vec<_>>(), got),
        (Err(want), Err(got)) if want == got => return Ok(true),
        (Err(want), Err(got)) => {
            return Err(format!(
                "{query}: errors differ\n  rust: {got}\n  go:   {want}"
            ));
        }
        (Err(want), Ok(_)) if is_known_go_panic(&want) => return Ok(true),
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
    Ok(true)
}

/// Go's panics from bugs that Rust fixes (port/DIVERGENCES.md), which a
/// random query may run into.  [`go_bugs_fixed`] checks Rust's results.
const KNOWN_GO_PANICS: &[&str] = &[
    // "subquery: an error constant from a subquery panics".
    "panic: interface conversion: vector.Any is *vector.Const, not *vector.Error",
];

fn is_known_go_panic(stderr: &str) -> bool {
    KNOWN_GO_PANICS.iter().any(|p| stderr.starts_with(p))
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

/// Checks every case on every input, in parallel, and returns how many
/// checks ran.  The checks of one case on all the inputs are next to one
/// another in the queue, so that a slow case runs on several of them at
/// once (Go on all, the Rust runtime on up to [`MAX_RUST_RUNS`]) rather
/// than holding up each input in turn.
fn check_all(sup: &Path, cases: &[Case], inputs: &[String]) -> usize {
    let jobs: Vec<(&Case, &str)> = cases
        .iter()
        .flat_map(|c| inputs.iter().map(move |i| (c, i.as_str())))
        .collect();
    let next = AtomicUsize::new(0);
    let ran = AtomicUsize::new(0);
    let failures = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&(c, input)) = jobs.get(i) else {
                        return;
                    };
                    match check(sup, c, input) {
                        Ok(true) => _ = ran.fetch_add(1, Ordering::Relaxed),
                        Ok(false) => {}
                        Err(e) => failures.lock().unwrap().push(e),
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    ran.into_inner()
}

fn hand_written() -> Vec<Case> {
    let ordered = ORDERED.iter().map(|q| Case {
        query: q.to_string(),
        ordered: true,
        must_compile: true,
    });
    let unordered = UNORDERED.iter().map(|q| Case {
        query: q.to_string(),
        ordered: false,
        must_compile: true,
    });
    ordered.chain(unordered).collect()
}

#[test]
fn hand_written_queries() {
    let Some(sup) = go_super() else {
        return;
    };
    // Recursions to the depth limit take milliseconds a value, in Go and
    // in the Rust runtime, so the normal scale checks a smaller input.
    let (n, seeds) = superdb_testutil::scaled3((201, &[1][..]), (1000, &[1]), (2500, &[1, 2]));
    let inputs: Vec<String> = seeds.iter().map(|&seed| input(n, seed)).collect();
    check_all(&sup, &hand_written(), &inputs);
}

/// A single input value, and inputs of one value per batch boundary.
#[test]
fn small_inputs() {
    let Some(sup) = go_super() else {
        return;
    };
    let sizes: &[usize] =
        superdb_testutil::scaled3(&[1], &[1, 99, 100, 101, 201], &[1, 99, 100, 101, 201]);
    let inputs: Vec<String> = sizes.iter().map(|&n| input(n, 7)).collect();
    check_all(&sup, &hand_written(), &inputs);
}

#[test]
fn random_queries() {
    let Some(sup) = go_super() else {
        return;
    };
    let mut r = Rng(0x5eed);
    let cases: Vec<Case> = (0..superdb_testutil::scaled3(40, 100, 600))
        .map(|_| Case {
            query: random_query(&mut r),
            ordered: true,
            must_compile: false,
        })
        .collect();
    let ran = check_all(&sup, &cases, &[input(1500, 3)]);
    // Most random queries compile.
    assert!(
        ran >= cases.len() / 2,
        "only {ran} of {} queries ran",
        cases.len()
    );
    eprintln!("{ran} of {} random queries ran", cases.len());
}

/// Checks that Rust gives `want` for `query` on `input`, where the port
/// fixes a Go bug (see port/DIVERGENCES.md), so Go's output can't be the
/// reference.
fn check_expected(sup: &Path, query: &str, input: &str, want: &[&str]) -> Result<(), String> {
    let main = compile(sup, query).map_err(|e| format!("Go fails to compile {query}: {e}"))?;
    let got = run(&main, input).map_err(|e| format!("{query}: Rust fails: {e}"))?;
    if got != want {
        return Err(format!("{query}:\n  rust: {got:?}\n  want: {want:?}"));
    }
    Ok(())
}

/// Go bugs that the port fixes.
#[test]
fn go_bugs_fixed() {
    let Some(sup) = go_super() else {
        return;
    };
    let missing = r#"error({message:"no such field 'x'",on:<int64>})"#;
    let cases: &[(&str, &str, &[&str])] = &[
        // An error constant from a subquery panics in Go
        // ("subquery: an error constant from a subquery panics").
        ("values (values this.x)", "<int64>", &[missing]),
        (
            "values (values (values this.x))",
            "<int64>\n<int64>",
            &[missing, missing],
        ),
        (
            "fn f(p): (values p.x) values f(this)",
            "<int64>",
            &[missing],
        ),
        // Go's limit drops with each overflow ("UDFs: an overflow lowers
        // the depth limit for later calls"): f(9999) alone succeeds in Go.
        (
            "fn f(k): k <= 0 ? 0 : f(k-1) values is_error(f(k))",
            "{k:10000}\n{k:9999,s:1}",
            &["true", "false"],
        ),
        // Go's recursive call overwrites the arguments of the call it's
        // in ("UDFs: a recursive call changes the arguments of the call it
        // re-enters"): Go gives 4, 2, 2, though f(10) alone is 4.
        (
            "fn f(n): n<=0 ? 0 : g(f(n-1)%3)+1 fn g(n): n<=0 ? 1 : f(n-1)+g(n-1) values f(this)",
            "8\n9\n10",
            &["4", "2", "4"],
        ),
        // Go crashes ("UDFs: recursion through a subquery has no depth
        // limit").
        (
            "fn b(k): (values b(k+1)) values b(this)",
            "1",
            &[r#"error("stack overflow in function \"b\"")"#],
        ),
    ];
    let failures: Vec<String> = cases
        .iter()
        .filter_map(|(q, input, want)| check_expected(&sup, q, input, want).err())
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

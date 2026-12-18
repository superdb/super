//! The Rust semantic pass and optimizer against Go's on every query in
//! super's test corpus (PORT.md's `--diff-dag`): the ztest and book
//! queries and the lines of `compiler/parser/valid.spq` and
//! `data/extra.spq`.
//!
//! For each query, `$SUPER compile -dag -dynamic -f bsup` (and with `-O`
//! for the optimized DAG and `-P 2` for the parallelized one) must agree with the Rust compiler: the same DAG,
//! compared as `superdb::Value`s through `superdb_dag::Marshal`, or the
//! same error message (which includes its position).  `-dynamic` keeps Go
//! from reading the files a query names to type them, so the comparison
//! doesn't depend on the working directory.  The Go bugs that Rust fixes
//! (see port/DIVERGENCES.md) are listed here as expected differences.
//!
//! It runs `$SUPER` on the queries in `$SUPER_SRC` (default
//! `~/repo/super-pin`).  Without `SUPER` it reports that it skipped and
//! passes.  `DAG_CORPUS_FILTER`, if set, keeps only the queries whose
//! text contains it, and `DAG_CORPUS_VERBOSE` prints every mismatch
//! before the assertion's (truncated) list.

#[allow(dead_code)] // `may_fail` isn't used here.
mod corpus;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;

use superdb::Value;
use superdb_compiler::{compiler, parser};

macro_rules! report {
    ($($arg:tt)*) => {
        { let _ = writeln!(std::io::stderr(), $($arg)*); }
    };
}

#[derive(Clone, Debug)]
enum Outcome {
    /// Same DAG.
    SameDag,
    /// Both reject it with the same message.
    SameError,
    /// Go panics on a query port/DIVERGENCES.md lists; Rust rejects it.
    GoPanics(String),
    /// A difference listed in port/DIVERGENCES.md.
    Expected(&'static str),
    /// Rust rejects a query in [`NEEDS_RUNTIME_QUERIES`] because
    /// compile-time evaluation needs the runtime, which isn't ported yet
    /// (the semantic pass's local interpreter is minimal), and its other
    /// errors are Go's.  These are reported but don't fail the test.
    NeedsRuntime(String),
    /// Anything else, with its category and details.
    Mismatch(String, String),
}

#[test]
fn dag_matches_go() {
    run(false, 0);
}

#[test]
fn optimized_dag_matches_go() {
    run(true, 0);
}

#[test]
fn parallelized_dag_matches_go() {
    run(true, 2);
}

/// Compares the DAGs, optimized if `optimize` and parallelized over
/// `parallel` paths if it's more than 1.
fn run(optimize: bool, parallel: usize) {
    let name = match (optimize, parallel) {
        (_, 2..) => "parallelized_dag_matches_go",
        (true, _) => "optimized_dag_matches_go",
        _ => "dag_matches_go",
    };
    let Some(sup) = std::env::var_os("SUPER") else {
        report!("SKIPPED dag_corpus::{name}: SUPER is not set");
        return;
    };
    let src = std::env::var_os("SUPER_SRC")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap()).join("repo/super-pin"));
    assert!(
        src.join("compiler/parser").is_dir(),
        "SUPER_SRC: {} is not a super source tree",
        src.display()
    );
    let mut queries = corpus::ztest_queries(&src);
    queries.extend(corpus::book_queries(&src));
    queries.extend(corpus::line_queries(
        &src.join("compiler/parser/valid.spq"),
        "compiler/parser/valid.spq",
    ));
    queries.extend(corpus::line_queries(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/extra.spq"),
        "superdb-compiler/tests/data/extra.spq",
    ));
    queries.extend(corpus::line_queries(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/dag_edges.spq"),
        "superdb-compiler/tests/data/dag_edges.spq",
    ));
    if let Ok(filter) = std::env::var("DAG_CORPUS_FILTER") {
        queries.retain(|q| q.text.contains(&filter) || q.source.contains(&filter));
    }
    // A query starting with '-' would be read as a flag.
    queries.retain(|q| !q.text.starts_with('-'));
    let texts: Vec<&str> = queries.iter().map(|q| q.text.as_str()).collect();
    let sources: Vec<&str> = queries.iter().map(|q| q.source.as_str()).collect();
    check(&sup, &texts, &sources, name, optimize, parallel);
}

/// Compares the Rust compiler with Go's on each of `texts` and fails if any
/// differ.
fn check(
    sup: &std::ffi::OsStr,
    texts: &[&str],
    sources: &[&str],
    name: &str,
    optimize: bool,
    parallel: usize,
) {
    let results = Mutex::new(vec![None; texts.len()]);
    let next = Mutex::new(0);
    let nthreads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
    std::thread::scope(|s| {
        let sources = &sources;
        for _ in 0..nthreads {
            std::thread::Builder::new()
                .stack_size(64 << 20)
                .spawn_scoped(s, || {
                    loop {
                        let i = {
                            let mut next = next.lock().unwrap();
                            *next += 1;
                            *next - 1
                        };
                        let Some(q) = texts.get(i) else { break };
                        let r = compare(sup, q, sources[i], optimize, parallel);
                        results.lock().unwrap()[i] = Some(r);
                    }
                })
                .unwrap();
        }
    });
    let results: Vec<Outcome> = results
        .into_inner()
        .unwrap()
        .into_iter()
        .flatten()
        .zip(texts)
        .map(|(r, text)| match r {
            Outcome::SameDag | Outcome::SameError if is_pinned(text, optimize, parallel) => {
                Outcome::Mismatch(
                    "a pinned query now matches Go (remove its pin)".into(),
                    String::new(),
                )
            }
            r => r,
        })
        .collect();

    let count = |pred: &dyn Fn(&Outcome) -> bool| results.iter().filter(|r| pred(r)).count();
    let same_dag = count(&|r| matches!(r, Outcome::SameDag));
    let same_err = count(&|r| matches!(r, Outcome::SameError));
    let panics = count(&|r| matches!(r, Outcome::GoPanics(_)));
    let expected = count(&|r| matches!(r, Outcome::Expected(_)));
    let needs_runtime = count(&|r| matches!(r, Outcome::NeedsRuntime(_)));
    let mut mismatches = Vec::new();
    let mut by_category = BTreeMap::<&str, usize>::new();
    let verbose = std::env::var_os("DAG_CORPUS_VERBOSE").is_some();
    for ((text, source), r) in texts.iter().zip(sources).zip(&results) {
        match r {
            Outcome::GoPanics(why) => report!("  go panics {source}: {why}"),
            Outcome::Expected(why) => report!("  expected difference {source}: {why}"),
            Outcome::NeedsRuntime(why) => report!("  needs runtime {source}: {why}"),
            Outcome::Mismatch(cat, why) => {
                *by_category.entry(cat).or_default() += 1;
                let m = format!("{source} [{cat}]: {why}\n  query: {text:?}");
                if verbose {
                    report!("{m}");
                }
                mismatches.push(m);
            }
            _ => {}
        }
    }
    // With every query compared, each pin must name one of them.
    if std::env::var_os("DAG_CORPUS_FILTER").is_none() {
        for q in pinned_queries().filter(|q| !texts.contains(q)) {
            *by_category
                .entry("a pinned query isn't in the corpus")
                .or_default() += 1;
            mismatches.push(format!("a pinned query isn't in the corpus: {q:?}"));
        }
    }
    let mut cats: Vec<_> = by_category.into_iter().collect();
    cats.sort_by_key(|c| std::cmp::Reverse(c.1));
    report!(
        "{name}: {} queries: {} same DAG, {} same error, {} Go panics \
         (Rust rejects), {} expected differences, {} need the runtime, \
         {} mismatches {:?}",
        texts.len(),
        same_dag,
        same_err,
        panics,
        expected,
        needs_runtime,
        mismatches.len(),
        cats
    );
    assert!(same_dag > 0, "no query matched");
    const SHOW: usize = 50;
    assert!(
        mismatches.is_empty(),
        "{} of {} queries mismatched (first {SHOW}):\n{}",
        mismatches.len(),
        texts.len(),
        mismatches
            .iter()
            .take(SHOW)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

fn compare(
    sup: &std::ffi::OsStr,
    query: &str,
    source: &str,
    optimize: bool,
    parallel: usize,
) -> Outcome {
    let mut cmd = Command::new(sup);
    cmd.args(["compile", "-dag", "-dynamic", "-f", "bsup"]);
    if parallel > 1 {
        cmd.args(["-P", &parallel.to_string()]);
    } else if optimize {
        cmd.arg("-O");
    }
    // Run where no file a query names exists.
    let out = cmd
        .arg(query)
        .current_dir(std::env::temp_dir())
        .output()
        .expect("running $SUPER");
    let rust = std::panic::catch_unwind(|| rust_dag(query, optimize, parallel))
        .unwrap_or_else(|e| Err(RustErr::Panic(panic_message(&e))));
    if let Err(RustErr::Panic(msg)) = &rust {
        return Outcome::Mismatch("Rust panics".into(), msg.clone());
    }
    if let Err(RustErr::Compile(msg)) = &rust
        && let Some(line) = msg.lines().find(|l| is_unported(l))
    {
        return needs_runtime(optimize, parallel, query, source, msg, line, &out);
    }
    if !out.status.success() {
        let go_err = String::from_utf8_lossy(&out.stderr).into_owned();
        return match rust {
            Ok(v) if go_err.starts_with("panic:") => match expected(query, optimize, parallel) {
                Some(pin) => pin.check_holds(&v),
                None => Outcome::Mismatch(
                    "Go panics, Rust accepts".into(),
                    go_err.lines().next().unwrap().to_string(),
                ),
            },
            Ok(v) => match expected(query, optimize, parallel) {
                Some(pin) => pin.check_holds(&v),
                None => Outcome::Mismatch("Go rejects, Rust accepts".into(), go_err),
            },
            Err(e) if go_err.starts_with("panic:") => match expected(query, optimize, parallel) {
                Some(pin) => match pin.check_errors(&e.to_string()) {
                    Outcome::Expected(_) => {
                        Outcome::GoPanics(go_err.lines().next().unwrap().to_string())
                    }
                    other => other,
                },
                None => Outcome::Mismatch(
                    "Go panics on a query DIVERGENCES.md doesn't list".into(),
                    go_err.lines().next().unwrap().to_string(),
                ),
            },
            Err(e) => {
                let rust_err = format!("{e}\n");
                if rust_err == go_err {
                    Outcome::SameError
                } else if let Some(pin) = expected(query, optimize, parallel) {
                    pin.check_errors(&rust_err)
                } else {
                    Outcome::Mismatch(
                        format!("different errors: {}", error_category(&rust_err)),
                        format!("\n  go:   {go_err:?}\n  rust: {rust_err:?}"),
                    )
                }
            }
        };
    }
    let go_val = match superdb::bsup::Reader::new(&out.stdout[..]).next_value() {
        Ok(Some(mut v)) => {
            sort_projections(&mut v);
            v
        }
        _ => return Outcome::Mismatch("harness".into(), "reading Go's BSUP".into()),
    };
    let rust_val = match rust {
        Ok(mut v) => {
            sort_projections(&mut v);
            v
        }
        Err(e) => {
            if let Some(pin) = expected(query, optimize, parallel) {
                return pin.check_errors(&e.to_string());
            }
            let e = e.to_string();
            return Outcome::Mismatch(
                format!("Go accepts, Rust rejects: {}", error_category(&e)),
                e,
            );
        }
    };
    if rust_val == go_val {
        return Outcome::SameDag;
    }
    if let Some(name) = subquery_name(query) {
        return one_line_names(&go_val, &rust_val, name);
    }
    let mut diffs = Vec::new();
    differences(&go_val, &rust_val, String::new(), &mut diffs);
    // Rust reads a scan in order wherever Go does and more often (never
    // the other way), wherever the query's results depend on the order.
    let n = diffs.len();
    diffs.retain(|(path, g, r)| {
        !(path.ends_with(".pushdown.unordered") && g == "true" && r == "false")
    });
    if diffs.is_empty() {
        return Outcome::Expected(UNORDERED);
    }
    if let Some(pin) = expected(query, optimize, parallel) {
        return pin.check_dag(&diffs);
    }
    if diffs.len() < n {
        let (path, g, r) = &diffs[0];
        return Outcome::Mismatch(
            format!("different DAGs at {}", path_category(path)),
            format!("at {path}:\n  go:   {g}\n  rust: {r}"),
        );
    }
    let (path, g, r) = first_difference(&go_val, &rust_val, String::new());
    Outcome::Mismatch(
        format!("different DAGs at {}", path_category(&path)),
        format!("at {path}:\n  go:   {g}\n  rust: {r}"),
    )
}

/// The DIVERGENCES.md section of the scans Rust reads in order and Go
/// doesn't.
const UNORDERED: &str = "optimizer: an unordered scan changes the results of head, tail, uniq, distinct and sort (Go bug, fixed in Rust)";

/// The tails of the semantic pass's errors for what isn't ported yet: an
/// expression its local interpreter can't evaluate at compile time.
const UNPORTED: &[&str] = &["requires the runtime (not yet ported)"];

fn is_unported(line: &str) -> bool {
    UNPORTED.iter().any(|u| line.contains(u))
}

/// The queries that Rust rejects because compile-time
/// evaluation needs the runtime (see port/DIVERGENCES.md), by their text.
/// Pinned so a change that sends another query here fails the test.
const NEEDS_RUNTIME_QUERIES: &[&str] = &[
    "const ABC = [\n  values 'a', 'b', 'c'\n  | upper(this)\n]\nvalues ABC\n",
    "const c = upcast({a:1}, <any>)\nvalues c, typeof(c)\n| values {v:this, c, d:upcast({b:\"x\"}, <any>)}\n| values c.a, d.b\n",
    "const m = map{\"a\":1,\"b\":2}\nvalues {b1: x in m,b2: \"a\" in a}\n",
    "const m = map{\"x\":1,\"y\":\"s\"}\nvalues (m.x.(int64) ?? 0) + 1, m.y, m.zz, m?.zz ?? 0\n",
    "const networks = map{\n    192.168.1.0/24:\"private net 1\",\n    192.168.2.0/24:\"private net 2\",\n    10.0.0.0/8:\"net 10\"\n}\nnote:=coalesce(networks[network_of(host)], f\"unknown network for host {host}\")\n",
    "const s = some(1)\nconst n = none::int64\nconst r = some({x:1})\nconst a = some([1,2])\nconst f = {x:some(1),y:none::int64}\nvalues unwrap(s), unwrap(n), unwrap(s), r?.x, unwrap(a)[0], unwrap(f.x), unwrap(f.y)\n",
    "const t1 = now()\nvalues t1, now()\n| values this::string ~ '[0-9TZ:\\\\-\\\\.]+'\n",
    "const x = (0.0/0.0)==(0.0/0.0) values x",
    "const x = (values 1 | pass) values x",
    "const x = (values 1,2 | join (values 2,3) on left=right)\nvalues x\n",
    "const x = (values y+1)\nconst y = 2\nvalues x\n",
    "const x = -(-9223372036854775807-1) values x",
    "const x = 0x0102::string values x",
    "const x = [0.0/0.0]==[0.0/0.0] values x",
    "const x = cast(0.0,<string>) values x",
    "const x = cast(1.0,<string>) values x",
    "const x = cast(100.0,<string>) values x",
    "const x = cast(null,<string>) values x",
    "const x = lower(\"ΑΣ\") values x",
    "const x = upper(\"ß\") values x",
    "const x = upper(\"ﬁ\") values x",
    "const x = {a:0.0/0.0}=={a:0.0/0.0} values x",
    "const x = {a:missing} values x",
    "fn u(s): upper(s)\nconst foo=u('bar')\nvalues foo\n",
    "from f\"http://a.com/{coalesce(this.x,'a')}\"",
    "from f\"{1.0}.json\"",
    "from f\"{coalesce(this.x,'a')}.json\"",
    "from f\"{trim(' a ')}.json\"",
    "from f\"{typeof(this)}.json\"",
    "head (values 1 | pass)",
    "let q = materialized (values 1,2)\nconst c = [q]\nvalues c\n",
    "let q = materialized (values <int64>)\ntype T = (values q)\nvalues 1::T\n| typeof(this)\n",
    "op addEm: (sum(this))\nfn foo(a) : (\n  unnest a | addEm\n)\nconst bar = [\n  values {a:[1,2,3],b:[10]}, {a:[4,5],b:[11,23]}\n  | {a:foo(a),b:foo(b)}\n]\nvalues bar,bar\n",
    "type conn = {_path:string, id:{src:ip,dst:ip}, etc:string}\ntype dns = {_path:string, id:{src:ip,dst:ip}, query:string, query_size:uint64}\nconst schemas = map{\n  \"conn\": <conn>,\n  \"dns\": <dns>\n}\nvalues cast(this,schemas[_path])\n",
    "type conn = {_path:string, id:{src:ip,dst:ip}, etc:string}\ntype dns = {_path:string, id:{src:ip,dst:ip}, query:string, query_size:uint64}\nconst schemas = map{\n  \"conn\": conn,\n  \"dns\": dns\n}\nswitch schemas[_path].is_ok()\n  case true ( cut schema:=schemas[_path] )\n  case false ( put _UNCLASSIFIED:=true )\n| sort this\n",
    "type port = uint16\nconst p = 2::port\nvalues p\n",
    "values a | from f\"{trim(' a ')}.json\"",
    "values grep(trim(\" a \"), this)",
    "values {a:1} | values this[trim(\" a \")]",
    "values 'a' | values (this=='a') ? (values 1,2 | head is_error({a:1}.b) ? 1 : 2) : 'z'",
    "values 'a' | values (this=='a') ? (values 1,2 | head len(f\"{1.5}{is_error({a:1}.b)}\")) : 'z'",
    "values 'a' | values (this=='a') ? (const x = f\"{1.5}{is_error({a:1}.b)}\" values x) : 'z'",
    "values 'a' | where true ? grep(f\"{1.5}{is_error({a:1}.b)}\", this) : false",
    "values {a:1} | values (this.a==1) ? this[f\"{1.5}{is_error({a:1}.b)}\"] : 1",
];

/// The outcome for a query on which Rust reports `msg`, whose line `line`
/// says it needs the runtime: the query must be pinned, and Rust's other
/// errors must be among Go's, if Go rejects it.
fn needs_runtime(
    optimize: bool,
    parallel: usize,
    query: &str,
    source: &str,
    msg: &str,
    line: &str,
    go: &std::process::Output,
) -> Outcome {
    if !NEEDS_RUNTIME_QUERIES.contains(&query) {
        return Outcome::Mismatch(
            "needs the runtime but isn't in NEEDS_RUNTIME_QUERIES".into(),
            format!("{source}: {line}\n  query: {query:?}"),
        );
    }
    if !go.status.success() {
        let go_err = String::from_utf8_lossy(&go.stderr).into_owned();
        if go_err.starts_with("panic:") {
            match expected(query, optimize, parallel).map(|pin| pin.check_errors(msg)) {
                None => {
                    return Outcome::Mismatch(
                        "Go panics on a query DIVERGENCES.md doesn't list".into(),
                        go_err.lines().next().unwrap().to_string(),
                    );
                }
                Some(Outcome::Expected(_)) => {}
                Some(mismatch) => return mismatch,
            }
        } else {
            let go_errs = error_blocks(&go_err);
            let extra: Vec<_> = error_blocks(msg)
                .into_iter()
                .filter(|b| !is_unported(b) && !go_errs.contains(b))
                .collect();
            if !extra.is_empty() {
                return Outcome::Mismatch(
                    "needs the runtime, with errors Go doesn't report".into(),
                    format!("\n  go:   {go_err:?}\n  rust: {msg:?}"),
                );
            }
        }
    }
    Outcome::NeedsRuntime(line.to_string())
}

/// Splits an error message into its errors: a line with a position
/// (" at line N, column M:") and the two lines that show it, or a line
/// alone.
fn error_blocks(msg: &str) -> Vec<String> {
    let lines: Vec<&str> = msg.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let n = if lines[i].contains(" at line ") && lines[i].ends_with(':') {
            3
        } else {
            1
        };
        let end = (i + n).min(lines.len());
        blocks.push(lines[i..end].join("\n"));
        i = end;
    }
    blocks
}

enum RustErr {
    Compile(String),
    Panic(String),
}

impl std::fmt::Display for RustErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RustErr::Compile(s) | RustErr::Panic(s) => f.write_str(s),
        }
    }
}

fn rust_dag(query: &str, optimize: bool, parallel: usize) -> Result<Value, RustErr> {
    let ast = parser::parse_text(query).map_err(|e| RustErr::Compile(e.to_string()))?;
    let env = compiler::Environment {
        dynamic: true,
        ..Default::default()
    };
    let mut main =
        compiler::analyze(&ast, &env, false).map_err(|e| RustErr::Compile(e.to_string()))?;
    if optimize {
        compiler::optimize(&mut main, &env, parallel)
            .map_err(|e| RustErr::Compile(e.to_string()))?;
    }
    main.to_value()
        .map_err(|e| RustErr::Compile(format!("marshaling the DAG: {e}")))
}

/// Sorts the projections in `v`, which Go builds from a map and so emits
/// in random order (the Rust optimizer emits them sorted).
fn sort_projections(v: &mut Value) {
    match v {
        Value::Record(fields) => {
            for (name, f) in fields.iter_mut() {
                if let (
                    "projection" | "type_projection" | "assert_projection",
                    Value::Array(_, vals),
                ) = (name.as_str(), &mut *f)
                {
                    vals.sort_by_cached_key(|v| v.to_string());
                } else {
                    sort_projections(f);
                }
            }
        }
        Value::Array(_, vals) | Value::Set(_, vals) => vals.iter_mut().for_each(sort_projections),
        Value::Union(_, x) => sort_projections(x),
        _ => {}
    }
}

fn panic_message(e: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = e.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = e.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic".into()
    }
}

/// The first line of an error, without its position, to group mismatches.
fn error_category(err: &str) -> String {
    let line = err.lines().next().unwrap_or("");
    let line = line.split(" at line ").next().unwrap_or(line);
    line.chars().take(60).collect()
}

/// The path of a difference without array indexes, to group mismatches.
fn path_category(path: &str) -> String {
    let mut s = String::new();
    let mut in_index = false;
    for c in path.chars() {
        match c {
            '[' => {
                in_index = true;
                s.push_str("[]");
            }
            ']' => in_index = false,
            _ if !in_index => s.push(c),
            _ => {}
        }
    }
    s
}

/// The queries whose results differ from Go's because of the Go bugs that
/// port/DIVERGENCES.md lists (by its section titles).  The queries are in
/// data/dag_edges.spq.
const EXPECTED: &[Pin] = &[
    Pin {
        query: "values {(values 1 | skip 1)}",
        why: "semantic: formatting some operators in a subquery's column name panics",
        rust: Rust::Sup("name:\"(values 1 | skip 1)\""),
    },
    Pin {
        query: "values {(values 1 | assert this==1)}",
        why: "semantic: formatting some operators in a subquery's column name panics",
        rust: Rust::Sup("name:\"(values 1 | assert this==1)\""),
    },
    Pin {
        query: "values {(values 1 | shapes)}",
        why: "semantic: formatting some operators in a subquery's column name panics",
        rust: Rust::Sup("name:\"(values 1 | shapes)\""),
    },
    Pin {
        query: "values {(values 1 | infer)}",
        why: "semantic: formatting some operators in a subquery's column name panics",
        rust: Rust::Sup("name:\"(values 1 | infer)\""),
    },
    Pin {
        query: "values {(values 1 | count)}",
        why: "semantic: formatting some operators in a subquery's column name panics",
        rust: Rust::Sup("name:\"(values 1 | count)\""),
    },
    Pin {
        query: "values {(values 1 | cross join (values 2))}",
        why: "semantic: formatting some operators in a subquery's column name panics",
        rust: Rust::Sup("name:\"(values 1 | cross join (values 2))\""),
    },
    Pin {
        query: "values {(from :branches)}",
        why: "semantic: formatting some operators in a subquery's column name panics",
        rust: Rust::Sup("name:\"(from :branches)\""),
    },
    Pin {
        query: "values -0.0",
        why: "SUP formats -0.0 as `0.`",
        rust: Rust::Dag(".body[1].exprs[0].value", "\"0.\"", "\"-0.\""),
    },
    Pin {
        query: "fn f(x,x): 1 values 1",
        why: "semantic: duplicate function parameters panic",
        rust: Rust::Errors("duplicate parameter \"x\" at line 1, column 8:"),
    },
    Pin {
        query: "fn f(g,g): g(1) values f(&upper,&lower)",
        why: "semantic: duplicate function parameters panic",
        rust: Rust::Errors("duplicate parameter \"g\" at line 1, column 8:"),
    },
    Pin {
        query: "values map([1], lambda x,x: x)",
        why: "semantic: duplicate function parameters panic",
        rust: Rust::Errors(
            "duplicate parameter \"x\" at line 1, column 26:\n\"lambda\": expected 2 params but called with 1 at line 1, column 17:",
        ),
    },
    Pin {
        query: "drop this",
        why: "semantic: `drop this` panics",
        rust: Rust::Errors("cannot use 'this' as a field reference at line 1, column 6:"),
    },
    Pin {
        query: "select a from (values {a:1}) group by 99999999999999999999",
        why: "semantic: an out-of-range ordinal panics",
        rust: Rust::Errors(
            "invalid integer: 99999999999999999999 at line 1, column 39:\ncolumn \"a\" must appear in GROUP BY clause at line 1, column 8:",
        ),
    },
    Pin {
        query: "select a from (values {a:1}) order by 99999999999999999999",
        why: "semantic: an out-of-range ordinal panics",
        rust: Rust::Errors(
            "invalid integer: 99999999999999999999 at line 1, column 39:\ninvalid integer: 99999999999999999999 at line 1, column 39:",
        ),
    },
    Pin {
        query: "values (&upper)",
        why: "semantic: a function reference used as a value panics",
        rust: Rust::Errors("function reference used as a value at line 1, column 9:"),
    },
    Pin {
        query: "fn f(g): g values f(&upper)",
        why: "semantic: a function reference used as a value panics",
        rust: Rust::Errors("function reference used as a value at line 1, column 10:"),
    },
    Pin {
        query: "fn f(g): [g] values f(&upper)",
        why: "semantic: a function reference used as a value panics",
        rust: Rust::Errors("function reference used as a value at line 1, column 11:"),
    },
    Pin {
        query: "select (values 1 | put x:=1) as y from (values {a:1})",
        why: "semantic: an assignment in a SQL expression's pipe subquery panics",
        rust: Rust::Errors(
            "assignments in a pipe subquery of a SQL expression are not supported at line 1, column 24:",
        ),
    },
    Pin {
        query: "select (values 1 | cut x:=1) as y from (values {a:1})",
        why: "semantic: an assignment in a SQL expression's pipe subquery panics",
        rust: Rust::Errors(
            "assignments in a pipe subquery of a SQL expression are not supported at line 1, column 24:",
        ),
    },
    Pin {
        query: "select (values {a:1} | rename b:=a) as y from (values {a:1})",
        why: "semantic: an assignment in a SQL expression's pipe subquery panics",
        rust: Rust::Errors(
            "assignments in a pipe subquery of a SQL expression are not supported at line 1, column 31:\nno such field \"in\" at line 1, column 34:",
        ),
    },
    Pin {
        query: "select (values 1 | count() by k:=this) as y from (values {a:1})",
        why: "semantic: an assignment in a SQL expression's pipe subquery panics",
        rust: Rust::Errors(
            "assignments in a pipe subquery of a SQL expression are not supported at line 1, column 31:\naggregate: output must call an aggregate function at line 1, column 20:\nno such field \"in\": . applied to int64 at line 1, column 34:",
        ),
    },
    Pin {
        query: "select * from (values {a:1}) where exists (values 1 | put x:=1)",
        why: "semantic: an assignment in a SQL expression's pipe subquery panics",
        rust: Rust::Errors(
            "assignments in a pipe subquery of a SQL expression are not supported at line 1, column 59:",
        ),
    },
    Pin {
        query: "select * from (values {a:1}) order by (values 1 | put x:=1)",
        why: "semantic: an assignment in a SQL expression's pipe subquery panics",
        rust: Rust::Errors(
            "assignments in a pipe subquery of a SQL expression are not supported at line 1, column 55:\nassignments in a pipe subquery of a SQL expression are not supported at line 1, column 55:",
        ),
    },
    Pin {
        query: "select [values 1 | put x:=1] as y from (values {a:1})",
        why: "semantic: an assignment in a SQL expression's pipe subquery panics",
        rust: Rust::Errors(
            "assignments in a pipe subquery of a SQL expression are not supported at line 1, column 24:",
        ),
    },
    Pin {
        query: "fn f(x,x): x values f(1,2)",
        why: "semantic: duplicate function parameters panic",
        rust: Rust::Errors("duplicate parameter \"x\" at line 1, column 8:"),
    },
    Pin {
        query: "values (lambda x,x: x)(1,2)",
        why: "semantic: duplicate function parameters panic",
        rust: Rust::Errors("duplicate parameter \"x\" at line 1, column 18:"),
    },
    Pin {
        query: "select * from (values 1) order by 1",
        why: "semantic: an ORDER BY ordinal over a dynamic select panics",
        rust: Rust::Errors(
            "the all-columns (*) pattern cannot be used for dynamic inputs at line 1, column 8:\ncolumn 1 is out of range at line 1, column 35:",
        ),
    },
    Pin {
        query: "select t.* from (values {a:1,b:2}) order by 1",
        why: "semantic: an ORDER BY ordinal over a dynamic select panics",
        rust: Rust::Errors("column 1 is out of range at line 1, column 45:"),
    },
    Pin {
        query: "const x = (values 1 | pass) values x",
        why: "semantic: compile-time evaluation of `pass` or `count` panics",
        rust: Rust::Errors(
            "compile-time evaluation of this expression requires the runtime (not yet ported) at line 1, column 12:",
        ),
    },
    Pin {
        query: "head (values 1 | pass)",
        why: "semantic: compile-time evaluation of `pass` or `count` panics",
        rust: Rust::Errors(
            "compile-time evaluation of this expression requires the runtime (not yet ported) at line 1, column 7:",
        ),
    },
    Pin {
        query: "select (values 1 | count) as x from (values {a:1}) group by (values 1 | count)",
        why: "semantic: comparing expressions panics on some operators",
        rust: Rust::Sup("name:\"x\",value:{kind:\"ThisExpr\",chain:[{ID:\"g\""),
    },
    Pin {
        query: "select (values 1 | pass) as x from (values {a:1}) group by (values 1 | pass)",
        why: "semantic: comparing expressions panics on some operators",
        rust: Rust::Sup("name:\"x\",value:{kind:\"ThisExpr\",chain:[{ID:\"g\""),
    },
    Pin {
        query: "select map{1:2,3:4} as x from (values {a:1}) group by map{1:2}",
        why: "semantic: comparing map expressions ignores their lengths",
        rust: Rust::Sup("name:\"x\",value:{kind:\"MapExpr\""),
    },
    Pin {
        query: "select map{1:2} as x from (values {a:1}) group by map{1:2,3:4}",
        why: "semantic: comparing map expressions ignores their lengths",
        rust: Rust::Dag(
            ".body[5].exprs[0].elems[1].value.elems[0].value.kind",
            "ThisExpr",
            "MapExpr",
        ),
    },
    Pin {
        query: "where grep(is_error(this) ? 'a' : 'b', this)",
        why: "semantic: an expression on each value that refers to `this` is folded (Go bug)",
        rust: Rust::Dag(".body[1].expr.kind", "RegexpSearchExpr", "CallExpr"),
    },
    Pin {
        query: "values {a:1} | values this[is_error(this) ? 'a' : 'b']",
        why: "semantic: an expression on each value that refers to `this` is folded (Go bug)",
        rust: Rust::Dag(".body[2].exprs[0].kind", "ThisExpr", "IndexExpr"),
    },
    Pin {
        query: "values this[is_error(this) ? 'a' : 'b']",
        why: "semantic: an expression on each value that refers to `this` is folded (Go bug)",
        rust: Rust::Errors("indexed entity is not indexable at line 1, column 8:"),
    },
    Pin {
        query: "values 1 | from f\"{is_error(this) ? 'a.json' : 'b.json'}\"",
        why: "semantic: an expression on each value that refers to `this` is folded (Go bug)",
        rust: Rust::Sup(
            "{kind:\"RobotScan\",expr:{kind:\"CallExpr\",tag:\"cast\",args:[{kind:\"CondExpr\"",
        ),
    },
    Pin {
        query: "values {(values {a:1} | cut a)}",
        why: "semantic: column names derived from subqueries are on one line (Go bug)",
        rust: Rust::Dag(
            ".body[1].exprs[0].elems[0].name",
            "\"(  values {a:1}\\n  | cut a:=a\\n)\"",
            "\"(values {a:1} | cut a)\"",
        ),
    },
    Pin {
        query: "values {(values f\"x\\ny\")}",
        why: "semantic: column names derived from subqueries are on one line (Go bug)",
        rust: Rust::Dag(
            ".body[1].exprs[0].elems[0].name",
            "\"(  values f\\\"x\\ny\\\"\\n)\"",
            "\"(values f\\\"x\\ny\\\")\"",
        ),
    },
    Pin {
        query: "values (from /a/)",
        why: "semantic: a subquery whose from fails panics",
        rust: Rust::Errors(
            "cannot use regular expression with from operator on local file system at line 1, column 14:",
        ),
    },
    Pin {
        query: "values [from /a/]",
        why: "semantic: a subquery whose from fails panics",
        rust: Rust::Errors(
            "cannot use regular expression with from operator on local file system at line 1, column 14:",
        ),
    },
    Pin {
        query: "where exists (from /a/)",
        why: "semantic: a subquery whose from fails panics",
        rust: Rust::Errors(
            "cannot use regular expression with from operator on local file system at line 1, column 20:",
        ),
    },
    Pin {
        query: "values {(from /a/)}",
        why: "semantic: a subquery whose from fails panics",
        rust: Rust::Errors(
            "cannot use regular expression with from operator on local file system at line 1, column 15:",
        ),
    },
];

/// Pins for the parallelized DAG that differ from those in
/// [`EXPECTED_OPTIMIZED`]: the same Go bugs, seen in a parallel path.
const EXPECTED_PARALLELIZED: &[Pin] = &[
    Pin {
        query: "from 'x.json' | sort a | tail 2000000",
        why: "optimizer: `sort | tail` past the limit of `top` reverses the sort (Go bug)",
        rust: Rust::Dags(&[
            (".body[1].paths[0][0].exprs[0].order", "\"desc\"", "\"asc\""),
            (".body[1].paths[1][0].exprs[0].order", "\"desc\"", "\"asc\""),
            (".body[2].exprs[0].order", "\"desc\"", "\"asc\""),
        ]),
    },
    Pin {
        query: "from 'x.json' | skip 3 | count()",
        why: "optimizer: skip runs in each parallel path (Go bug)",
        // Go's scatter of skip and a partial count, combine and count
        // are Rust's skip and count.
        rust: Rust::Dags(&[
            (".body[1].kind", "ScatterOp", "SkipOp"),
            (".body[2].kind", "CombineOp", "AggregateOp"),
            (".body[3].kind", "AggregateOp", "ValuesOp"),
            (".body[4].kind", "ValuesOp", "OutputOp"),
            (".body.len", "6", "5"),
        ]),
    },
];

/// Pins for the optimized DAG that differ from those in [`EXPECTED`]: the
/// same Go bugs, seen after the optimizer has moved things around.
const EXPECTED_OPTIMIZED: &[Pin] = &[
    Pin {
        query: "from 'a.json' | where a.b.c >= 1.5 and x == null",
        why: "optimizer: zone-map pruning skips frames holding a matching bool (Go bug, fixed in Rust)",
        // Go's meta filter also prunes on x == null, which no zone map
        // bounds; Rust's is only the a.b.c half.
        rust: Rust::Dags(&[
            (".body[0].pushdown.meta_filter.projection.len", "3", "1"),
            (".body[0].pushdown.meta_filter.expr.op", "\"and\"", "\">=\""),
            (
                ".body[0].pushdown.meta_filter.expr.lhs.kind",
                "BinaryExpr",
                "CallExpr",
            ),
            (
                ".body[0].pushdown.meta_filter.expr.rhs.kind",
                "BinaryExpr",
                "PrimitiveExpr",
            ),
        ]),
    },
    Pin {
        query: "select (values 1 | count) as x from (values {a:1}) group by (values 1 | count)",
        why: "semantic: comparing expressions panics on some operators",
        rust: Rust::Sup("name:\"x\",value:{kind:\"ThisExpr\",chain:[{ID:\"k0\""),
    },
    Pin {
        query: "select (values 1 | pass) as x from (values {a:1}) group by (values 1 | pass)",
        why: "semantic: comparing expressions panics on some operators",
        rust: Rust::Sup("name:\"x\",value:{kind:\"ThisExpr\",chain:[{ID:\"k0\""),
    },
    Pin {
        query: "select map{1:2} as x from (values {a:1}) group by map{1:2,3:4}",
        why: "semantic: comparing map expressions ignores their lengths",
        rust: Rust::Dag(
            ".body[3].exprs[0].elems[0].value.kind",
            "ThisExpr",
            "MapExpr",
        ),
    },
    Pin {
        query: "values {a:1} | values this[is_error(this) ? 'a' : 'b']",
        why: "semantic: an expression on each value that refers to `this` is folded (Go bug)",
        rust: Rust::Dags(&[
            (".body[1].exprs[0].kind", "PrimitiveExpr", "RecordExpr"),
            (".body[2].kind", "OutputOp", "ValuesOp"),
            (".body.len", "3", "4"),
        ]),
    },
    Pin {
        query: "from 'x.json' | sort a | tail 2000000",
        why: "optimizer: `sort | tail` past the limit of `top` reverses the sort (Go bug)",
        rust: Rust::Dag(".body[1].exprs[0].order", "\"desc\"", "\"asc\""),
    },
    Pin {
        query: "values 1 | sort this | tail 2000000",
        why: "optimizer: `sort | tail` past the limit of `top` reverses the sort (Go bug)",
        rust: Rust::Dag(".body[2].exprs[0].order", "\"desc\"", "\"asc\""),
    },
    Pin {
        query: "from 'a.json' | join (from 'b.json') on left.x=right.y | where left.x==left.y",
        why: "optimizer: a filter on a join input of one operator panics (Go bug)",
        rust: Rust::Sup(
            "tuple:false},{kind:\"FilterOp\",expr:{kind:\"BinaryExpr\",op:\"==\",lhs:{kind:\"ThisExpr\",chain:[{ID:\"left\"",
        ),
    },
    Pin {
        query: "from 'a.json' | join (from 'b.json') on left.x=right.y | where right.x==right.y",
        why: "optimizer: a filter on a join input of one operator panics (Go bug)",
        rust: Rust::Sup(
            "tuple:false},{kind:\"FilterOp\",expr:{kind:\"BinaryExpr\",op:\"==\",lhs:{kind:\"ThisExpr\",chain:[{ID:\"right\"",
        ),
    },
    Pin {
        query: "from 'a.json' | values this | join (from 'b.json' | values this) on left.x=right.y | where this==this",
        why: "optimizer: a filter on `this` after a join panics (Go bug)",
        rust: Rust::Sup(
            "tuple:false},{kind:\"FilterOp\",expr:{kind:\"BinaryExpr\",op:\"==\",lhs:{kind:\"ThisExpr\",chain:[]::",
        ),
    },
];

/// The queries with a column name derived from a subquery, which Rust
/// writes on one line where Go writes it on several (port/DIVERGENCES.md,
/// "column names derived from subqueries are on one line"), and that name.
const SUBQUERY_NAMES: &[(&str, &str)] = &[
    ("select (select 1)", "(select 1)"),
    ("select exists (select 1)", "exists (select 1)"),
    ("values {(values 1)}", "(values 1)"),
    ("select [values 1]", "[values 1]"),
    ("select 1 in (select 1)", "1 in (select 1)"),
    ("values {(values 1 | put x:=1)}", "(values 1 | put x:=1)"),
    (
        "select (select t.a, count(*) as c from (values {a:1}) as t join (values {a:1}) as u on t.a=u.a where t.a>0 group by t.a having count(*)>0 order by t.a limit 1)",
        "(select t.a, count() as c from (values {a:1}) as t inner join (values {a:1}) as u on t.a=u.a where t.a>0 group by t.a having count()>0 order by t.a limit 1)",
    ),
    (
        "select (select (select (select 1)))",
        "(select (select (select 1)))",
    ),
    (
        "values {(values 1 | fork (pass) (pass) | sort this | aggregate count() by k:=this | head 1)}",
        "(values 1 | fork (pass) (pass) | sort this | aggregate count() by k:=this | head 1)",
    ),
    (
        "values {(unnest [1,2] | switch this case 1 (pass) default (pass) | where this>0 | count())}",
        "(unnest [1,2] | switch this case 1 (pass) default (pass) | where this>0 | aggregate count())",
    ),
    (
        "values {(fn f(x): (x+1) values f(1))}",
        "((fn f(x): (x+1) values f(1)))",
    ),
    (
        "values {[unnest [1] into (values this)]}",
        "[unnest [1] into (values this)]",
    ),
    (
        "select (with c as (select 1) select * from c union all select 2)",
        "(with c as (select 1) select * from c union all select 2)",
    ),
];

fn subquery_name(query: &str) -> Option<&'static str> {
    SUBQUERY_NAMES
        .iter()
        .find(|(q, _)| *q == query)
        .map(|(_, name)| *name)
}

/// The outcome for a query in [`SUBQUERY_NAMES`]: Rust's DAG must be Go's
/// with its multi-line strings on one line, and hold `name`.
fn one_line_names(go: &Value, rust: &Value, name: &str) -> Outcome {
    let go = collapse_strings(go);
    if &go != rust {
        let (path, g, r) = first_difference(&go, rust, String::new());
        return Outcome::Mismatch(
            "different DAGs, after putting Go's subquery names on one line".into(),
            format!("at {path}:\n  go:   {g}\n  rust: {r}"),
        );
    }
    if !holds_string(rust, name) {
        return Outcome::Mismatch(
            "a pinned subquery name isn't in the DAG".into(),
            format!("{name:?}"),
        );
    }
    Outcome::Expected("column names derived from subqueries are on one line")
}

/// `v` with each string Go's formatter wrote on several lines on one.
fn collapse_strings(v: &Value) -> Value {
    match v {
        Value::String(s) if s.contains('\n') => Value::String(one_line(s)),
        Value::Record(fields) => Value::Record(
            fields
                .iter()
                .map(|(n, x)| (n.clone(), collapse_strings(x)))
                .collect(),
        ),
        Value::Array(t, xs) => Value::Array(t.clone(), xs.iter().map(collapse_strings).collect()),
        Value::Union(t, x) => Value::Union(t.clone(), Box::new(collapse_strings(x))),
        _ => v.clone(),
    }
}

/// Go's multi-line formatting of `s` on one line: a run of spaces that
/// holds a newline or is an indent (two or more) is a single space, or
/// nothing after an opening bracket or before a closing one; and Go's
/// `exists(` is spaced as it's typed.
fn one_line(s: &str) -> String {
    let s = s.replace("exists(", "exists (");
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == ' ' || chars[i] == '\n' {
            let start = i;
            while i < chars.len() && (chars[i] == ' ' || chars[i] == '\n') {
                i += 1;
            }
            let run = &chars[start..i];
            if run.len() == 1 && run[0] == ' ' {
                out.push(' ');
                continue;
            }
            let after_open = matches!(out.chars().last(), None | Some('(' | '['));
            let before_close = matches!(chars.get(i), None | Some(')' | ']'));
            if !after_open && !before_close {
                out.push(' ');
            }
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn holds_string(v: &Value, s: &str) -> bool {
    match v {
        Value::String(x) => x == s,
        Value::Record(fields) => fields.iter().any(|(_, x)| holds_string(x, s)),
        Value::Array(_, xs) => xs.iter().any(|x| holds_string(x, s)),
        Value::Union(_, x) => holds_string(x, s),
        _ => false,
    }
}

/// The queries pinned in [`EXPECTED`], [`NEEDS_RUNTIME_QUERIES`] and
/// [`SUBQUERY_NAMES`].
fn pinned_queries() -> impl Iterator<Item = &'static str> {
    EXPECTED
        .iter()
        .chain(EXPECTED_OPTIMIZED)
        .chain(EXPECTED_PARALLELIZED)
        .map(|p| p.query)
        .chain(NEEDS_RUNTIME_QUERIES.iter().copied())
        .chain(SUBQUERY_NAMES.iter().map(|(q, _)| *q))
}

/// Whether `query` is pinned for the DAG compared: an optimized-only pin
/// doesn't apply to the unoptimized DAG.
fn is_pinned(query: &str, optimize: bool, parallel: usize) -> bool {
    expected(query, optimize, parallel).is_some()
        || NEEDS_RUNTIME_QUERIES.contains(&query)
        || SUBQUERY_NAMES.iter().any(|(q, _)| *q == query)
}

/// The pin for `query`: in [`EXPECTED_PARALLELIZED`] for the
/// parallelized DAG or in [`EXPECTED_OPTIMIZED`] for the optimized (or
/// parallelized) DAG, if it's there, and otherwise in [`EXPECTED`].
fn expected(query: &str, optimize: bool, parallel: usize) -> Option<&'static Pin> {
    let par = EXPECTED_PARALLELIZED.iter().filter(|_| parallel > 1);
    let opt = EXPECTED_OPTIMIZED.iter().filter(|_| optimize);
    par.chain(opt).chain(EXPECTED).find(|p| p.query == query)
}

/// A query whose result differs from Go's because of a Go bug that
/// port/DIVERGENCES.md lists, by its section title (`why`), and what Rust
/// does with it.
struct Pin {
    query: &'static str,
    why: &'static str,
    rust: Rust,
}

/// What Rust does with a [`Pin`]'s query.
enum Rust {
    /// It rejects it with these errors: the first line of each, joined by
    /// newlines.
    Errors(&'static str),
    /// It makes a DAG that differs from Go's only at a path, where Go has
    /// one value and Rust another.
    Dag(&'static str, &'static str, &'static str),
    /// It makes a DAG that differs from Go's only at these paths (see
    /// [`differences`]).
    Dags(&'static [(&'static str, &'static str, &'static str)]),
    /// Go panics or rejects it, and Rust makes a DAG whose SUP text
    /// holds this string.
    Sup(&'static str),
}

impl Pin {
    fn mismatch(&self, got: String) -> Outcome {
        Outcome::Mismatch(
            "a pinned difference isn't the one pinned".into(),
            format!("({}) got {got}", self.why),
        )
    }

    fn check_errors(&self, err: &str) -> Outcome {
        let got = error_lines(err);
        match self.rust {
            Rust::Errors(want) if want == got => Outcome::Expected(self.why),
            _ => self.mismatch(format!("Rust::Errors({got:?})")),
        }
    }

    /// Checks that `diffs`, all of the differences between Go's DAG and
    /// Rust's, are the pinned ones.
    fn check_dag(&self, diffs: &[(String, String, String)]) -> Outcome {
        let pinned: &[(&str, &str, &str)] = match &self.rust {
            Rust::Dag(p, g, r) => &[(*p, *g, *r)],
            Rust::Dags(d) => d,
            _ => &[],
        };
        let same = pinned.len() == diffs.len()
            && pinned
                .iter()
                .zip(diffs)
                .all(|(p, d)| p.0 == d.0 && p.1 == d.1 && p.2 == d.2);
        if same {
            return Outcome::Expected(self.why);
        }
        let got = match diffs {
            [(p, g, r)] => format!("Rust::Dag({p:?}, {g:?}, {r:?})"),
            _ => format!("Rust::Dags(&{diffs:?})"),
        };
        self.mismatch(got)
    }

    fn check_holds(&self, dag: &Value) -> Outcome {
        match self.rust {
            Rust::Sup(s) if superdb::sup::format_value(dag).contains(s) => {
                Outcome::Expected(self.why)
            }
            _ => self.mismatch("a DAG without the pinned string".into()),
        }
    }
}

/// The first line of each error in `msg`, joined by newlines.
fn error_lines(msg: &str) -> String {
    error_blocks(msg)
        .iter()
        .map(|b| b.lines().next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Reports whether `a` and `b` are the same apart from the types of
/// unions, which change with any of an array's elements.
fn same_values(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Union(_, x), Value::Union(_, y)) => same_values(x, y),
        (Value::Record(fa), Value::Record(fb)) => {
            fa.len() == fb.len()
                && fa
                    .iter()
                    .zip(fb)
                    .all(|(x, y)| x.0 == y.0 && same_values(&x.1, &y.1))
        }
        (Value::Array(_, xa), Value::Array(_, xb)) => {
            xa.len() == xb.len() && xa.iter().zip(xb).all(|(x, y)| same_values(x, y))
        }
        _ => a == b,
    }
}

/// Appends every difference between `a` and `b` to `out`, as
/// [`first_difference`] finds the first: the paths where they differ, with
/// a value from each.  Where arrays differ in length, it lists their
/// elements' differences up to the shorter length, then the lengths.
fn differences(a: &Value, b: &Value, path: String, out: &mut Vec<(String, String, String)>) {
    match (a, b) {
        (Value::Record(fa), Value::Record(fb))
            if fa.len() == fb.len() && fa.iter().zip(fb).all(|(x, y)| x.0 == y.0) =>
        {
            for ((name, x), (_, y)) in fa.iter().zip(fb) {
                if !same_values(x, y) {
                    differences(x, y, format!("{path}.{name}"), out);
                }
            }
            return;
        }
        (Value::Array(_, xa), Value::Array(_, xb)) => {
            for (i, (x, y)) in xa.iter().zip(xb).enumerate() {
                if !same_values(x, y) {
                    differences(x, y, format!("{path}[{i}]"), out);
                }
            }
            if xa.len() != xb.len() {
                out.push((
                    format!("{path}.len"),
                    xa.len().to_string(),
                    xb.len().to_string(),
                ));
            }
            return;
        }
        (Value::Union(_, x), Value::Union(_, y)) => return differences(x, y, path, out),
        _ => {}
    }
    let (p, x, y) = first_difference(a, b, path);
    out.push((p, x, y));
}

/// Returns the path to the first place where `a` and `b` differ and the
/// values there.
fn first_difference(a: &Value, b: &Value, path: String) -> (String, String, String) {
    match (a, b) {
        (Value::Record(fa), Value::Record(fb))
            if fa.len() == fb.len() && fa.iter().zip(fb).all(|(x, y)| x.0 == y.0) =>
        {
            for ((name, x), (_, y)) in fa.iter().zip(fb) {
                if !same_values(x, y) {
                    return first_difference(x, y, format!("{path}.{name}"));
                }
            }
        }
        (Value::Record(fa), Value::Record(fb)) => {
            if let (Some(Value::String(ka)), Some(Value::String(kb))) = (
                fa.iter().find(|f| f.0 == "kind").map(|f| &f.1),
                fb.iter().find(|f| f.0 == "kind").map(|f| &f.1),
            ) && ka != kb
            {
                return (format!("{path}.kind"), ka.clone(), kb.clone());
            }
        }
        (Value::Array(_, xa), Value::Array(_, xb)) if xa.len() == xb.len() => {
            for (i, (x, y)) in xa.iter().zip(xb).enumerate() {
                if !same_values(x, y) {
                    return first_difference(x, y, format!("{path}[{i}]"));
                }
            }
        }
        (Value::Array(_, xa), Value::Array(_, xb)) => {
            for (i, (x, y)) in xa.iter().zip(xb).enumerate() {
                if !same_values(x, y) {
                    return first_difference(x, y, format!("{path}[{i}]"));
                }
            }
            return (
                format!("{path}.len"),
                xa.len().to_string(),
                xb.len().to_string(),
            );
        }
        (Value::Union(_, x), Value::Union(_, y)) if !same_values(x, y) => {
            return first_difference(x, y, path);
        }
        _ => {}
    }
    (path, a.to_string(), b.to_string())
}

//! Fork, switch, merge and combine: queries compiled by Go and run here,
//! compared with Go's output (when `SUPER` names Go's `super`), plus DAGs
//! built here for what Go can't run (a diamond Go's merge hangs on) or
//! what the ztests can't reach (nesting).
//!
//! Where Go's output order depends on scheduling (a combine joins the
//! paths of a fork or switch), both outputs are sorted before they're
//! compared.  A merge's order doesn't, so with a merge they're compared
//! as they are.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_vector::{to_values, unlabel};

/// Queries and their inputs.
const CASES: &[(&str, &str)] = &[
    ("fork (pass) (pass)", "{x:1} {x:2}"),
    (
        "fork (pass) (values {y:x}) (where x>1)",
        "{x:1} {x:2} {x:3}",
    ),
    ("fork (head 1) (tail 1)", "{x:3} {x:1} {x:2}"),
    ("fork (count()) (pass)", "{x:3} {x:1} {x:2}"),
    ("fork (pass) (pass) | head 1", "{x:1} {x:1}"),
    ("fork (pass) (pass) | count()", "{x:1} {x:2} {x:3}"),
    (
        "fork (fork (pass) (where x==2)) (where x>2) (fork (pass))",
        "{x:1} {x:2} {x:3}",
    ),
    ("fork (values 1) (values 2)", ""),
    (
        "fork (where x>1) (where x<=1) | merge x",
        "{x:1} {x:2} {x:3} {x:0}",
    ),
    (
        "fork (where x>1) (where x<=1) | merge x | head 2",
        "{x:1} {x:2} {x:3}",
    ),
    (
        "fork (pass) (pass) | merge x",
        r#"{x:3} {x:1} {x:2} {x:null} {x:"a"}"#,
    ),
    (
        "fork (pass) (pass) | merge x desc nulls first",
        r#"{x:3} {x:1} {x:2} {x:null} {x:"a"}"#,
    ),
    (
        "fork (pass) (where x!=null) | merge x",
        r#"{x:-1} {x:1::uint8} {x:2.5} {x:"b"} {x:"a"} {x:0x01} {x:true} {x:false} {x:1.2.3.4} {x:1s} {x:2025-01-01T00:00:00Z} {x:[1,2]} {x:[1]} {x:{a:1}} {x:<int64>} {x:null} {x:NaN} {x:-Inf} {x:18446744073709551615} {x:-9223372036854775808}"#,
    ),
    (
        "fork (pass) (pass) | merge x nulls first, y desc",
        "{x:1,y:1} {x:1,y:2} {x:null,y:3} {x:0,y:4}",
    ),
    (
        "fork (pass) (pass) | merge x",
        "{x:1} {y:1} {x:2} {x:[1,\"a\"]} {x:1::(int64|string)} {x:\"b\"::(int64|string)}",
    ),
    (
        "switch x case 1 (values 10) case 2 (values 20) default (pass)",
        "{x:1} {x:2} {x:3}",
    ),
    (
        "switch x case null (values \"N\") case 1 (pass) default (values 9)",
        r#"{x:3} {x:1} {x:2} {x:null} {x:"a"}"#,
    ),
    ("switch x case 1 (pass) case 1 (values 0)", "{x:1} {x:2}"),
    (
        "switch x case \"a\" (pass) case 1 (values 0)",
        "{x:1} {x:\"a\"} {y:1}",
    ),
    (
        "switch x case 1 (values 1) case 1.0 (values 2) default (values 3)",
        "{x:1} {x:1.0} {x:1::uint8} {x:1::(int64|string)}",
    ),
    (
        "switch this case null (values 1) case [1] (values 2) default (values 3)",
        "null [1] [2] {a:1}",
    ),
    (
        "switch case x>2 (pass) case x>1 (values 0) default (values -1)",
        r#"{x:3} {x:1} {x:2} {x:null} {x:"a"}"#,
    ),
    (
        "switch case x.y==1 (pass) case true (values 0)",
        "{x:{y:1}} {x:{y:2}} {x:1}",
    ),
    (
        "switch case x>1 (pass) case x>2 (values 0) | head 1",
        "{x:1} {x:2} {x:3}",
    ),
    (
        "switch x case 1 (pass) default (pass) | switch x case 2 (values 0) default (pass)",
        "{x:1} {x:2} {x:3}",
    ),
];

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

fn compile(sup: &Path, query: &str) -> dag::Main {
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
    let bsup = run_go(sup, &args, "").unwrap_or_else(|e| panic!("{query}: {e}"));
    dag::Main::from_bsup(&bsup).expect("reading DAG")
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

/// Runs `f` on a thread and fails if it takes longer than `secs`.
fn within<T: Send + 'static>(secs: u64, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = crossbeam_channel::bounded(1);
    let handle = std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(out) => out,
        Err(crossbeam_channel::RecvTimeoutError::Timeout) => panic!("timed out after {secs}s"),
        Err(_) => std::panic::resume_unwind(handle.join().unwrap_err()),
    }
}

/// Each case gives Go's output (sorted unless the query merges), run
/// several times to shake out scheduling.
#[test]
fn compare_with_go() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let mut failures = Vec::new();
    for &(query, input) in CASES {
        let want = match run_go(&sup, &["-s", "-c", query, "-"], input) {
            Ok(out) => String::from_utf8(out).unwrap(),
            Err(e) => panic!("Go fails on {query}: {e}"),
        };
        let mut want: Vec<String> = want.lines().map(String::from).collect();
        let ordered = query.contains("merge");
        if !ordered {
            want.sort();
        }
        let main = Arc::new(compile(&sup, query));
        for _ in 0..20 {
            let m = main.clone();
            let input = input.to_string();
            let got = within(10, move || run(&m, &input));
            let mut got = match got {
                Err(e) if e.starts_with("not yet supported by the Rust runtime") => {
                    eprintln!("SKIPPED {query}: {e}");
                    break;
                }
                Err(e) => {
                    failures.push(format!("{query}\n  error: {e}"));
                    break;
                }
                Ok(got) => got,
            };
            if !ordered {
                got.sort();
            }
            if got != want {
                failures.push(format!("{query}\n  want: {want:?}\n  got:  {got:?}"));
                break;
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Queries Go hangs on, with the output they should give (sorted unless
/// the query merges).  See port/DIVERGENCES.md, "runtime: done after EOS
/// or head 0 in a branch hangs a fork or switch".
const GO_HANGS: &[(&str, &[&str])] = &[
    ("fork (pass) (count() | head 1) | count()", &["4"]),
    (
        "fork (pass) (summarize c:=count() by y | head 1) | count()",
        &["4"],
    ),
    (
        "fork (pass) (count() | head 1) | merge this",
        &["3", "{x:1}", "{x:2}", "{x:3}"],
    ),
    (
        "switch case x>1 (pass) default (count() | head 1) | count()",
        &["3"],
    ),
    (
        "fork (pass) (head 0) | merge x",
        &["{x:1}", "{x:2}", "{x:3}"],
    ),
    ("fork (pass) (head 0) | count()", &["3"]),
    ("fork (pass) (head 0)", &["{x:1}", "{x:2}", "{x:3}"]),
];

#[test]
fn go_hangs() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let mut failures = Vec::new();
    for &(query, want) in GO_HANGS {
        let main = Arc::new(compile(&sup, query));
        for _ in 0..20 {
            let m = main.clone();
            let mut got = within(10, move || run(&m, "{x:1} {x:2} {x:3}")).unwrap();
            if !query.contains("merge") {
                got.sort();
            }
            if got != want {
                failures.push(format!("{query}\n  want: {want:?}\n  got:  {got:?}"));
                break;
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Go's merge hangs on this diamond (port/DIVERGENCES.md, "runtime: merge
/// deadlocks on a diamond DAG"); this one finishes, with or without the
/// branches swapped.
#[test]
fn diamond() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let input: String = (0..200_000).map(|i| format!("{{x:{i}}}\n")).collect();
    let want: Vec<String> = (0..200_000).map(|i| format!("{{x:{i}}}")).collect();
    for query in [
        "fork (where x>=150000) (where x<150000) | merge x",
        "fork (where x<150000) (where x>=150000) | merge x",
    ] {
        let main = compile(&sup, query);
        let input = input.clone();
        let got = within(120, move || run(&main, &input)).unwrap();
        assert!(got == want, "{query}: {} values", got.len());
    }
}

fn file_scan() -> dag::Op {
    dag::FileScan {
        paths: vec!["stdio:stdin".into()],
        formats: vec!["auto".into()],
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
    }
    .into()
}

fn main_of(body: Vec<dag::Op>) -> dag::Main {
    dag::Main {
        types: dag::TypeDefs(vec![]),
        funcs: vec![],
        materialized_defs: vec![],
        body,
        ref_commits: Vec::new(),
    }
}

fn output() -> dag::Op {
    dag::OutputOp {
        name: "main".into(),
    }
    .into()
}

/// `fork (fork (...(fork (pass) (pass))...) (pass)) (pass)`, `depth`
/// forks deep.  The exits flatten into one combine after them all.
fn nested_forks(depth: usize) -> dag::Op {
    let mut op: dag::Op = dag::PassOp {}.into();
    for _ in 0..depth {
        op = dag::ForkOp {
            paths: vec![vec![op], vec![dag::PassOp {}.into()]],
        }
        .into();
    }
    op
}

/// Builds `main` on a large stack (superdb-dag recurses without growing
/// it), runs it with `f` on a small one, and drops it on the large one.
fn with_deep<T: Send + 'static>(
    main: impl FnOnce() -> dag::Main + Send + 'static,
    f: impl FnOnce(&dag::Main) -> T + Send + 'static,
) -> T {
    std::thread::Builder::new()
        .stack_size(512 << 20)
        .spawn(move || {
            let main = Arc::new(main());
            let m = main.clone();
            std::thread::Builder::new()
                .stack_size(2 << 20)
                .spawn(move || f(&m))
                .unwrap()
                .join()
                .unwrap()
        })
        .unwrap()
        .join()
        .unwrap()
}

/// Forks nested a few hundred deep run, each value coming out once per
/// leaf.  (Each level takes threads, so this is far from the parser's
/// limit; see port/DIVERGENCES.md, "runtime: fork and switch nesting is
/// bounded by threads".)
#[test]
fn nested_forks_run() {
    const DEPTH: usize = 300;
    let out = with_deep(
        || main_of(vec![file_scan(), nested_forks(DEPTH), output()]),
        |main| run(main, "1 2"),
    )
    .unwrap();
    assert_eq!(out.len(), 2 * (DEPTH + 1));
}

/// As deeply as the parser allows, forks build and drop on a small
/// stack without running.
#[test]
fn nested_forks_build() {
    const DEPTH: usize = 5_000;
    with_deep(
        || main_of(vec![file_scan(), nested_forks(DEPTH), output()]),
        |main| {
            let mut env = Environment::new();
            env.add_source("stdio:stdin", b"1".to_vec());
            let rctx = superdb_runtime::Context::new(superdb::Context::new());
            let q = Query::new(&rctx, Arc::new(env), main).unwrap();
            drop(q);
        },
    );
}

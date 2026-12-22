//! A query frees everything it built once it's dropped: operators,
//! evaluators, materialized results and the copies of recursive
//! functions' bodies.  Those copies are compiled by builders that the
//! functions hold, and the builders refer to the query's state (its pool
//! of copies and its materialized queries), so a strong reference there
//! would make a cycle and leak the query, which matters to a service
//! that runs many queries in one process.  Each check runs a query to the
//! end, drops it, and checks that nothing holds its runtime context.
//!
//! There's no case with a `fork`: a fork's router thread isn't joined
//! when the query is dropped, so it can still hold the runtime context
//! for a few microseconds afterward, and the count here would race with
//! it.  Joining the router on drop isn't safe yet, because the router
//! can be blocked pulling from its parent, which doesn't watch for
//! cancellation (the known router hang).
//!
//! The queries are compiled by Go's `super` (`super compile`, as the
//! ztest runner does): set SUPER to its path.  Without it, these tests
//! pass without checking anything.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;

/// Go's DAG for `query` on standard input.
fn compile(sup: &Path, query: &str) -> dag::Main {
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
    let out = Command::new(sup).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{query}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    dag::Main::from_bsup(&out.stdout).unwrap()
}

/// Runs `query` to the end, drops it, and returns the number of strong
/// references left to its runtime context.
fn references_left(sup: &Path, query: &str) -> usize {
    let main = compile(sup, query);
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let weak = Arc::downgrade(&rctx);
    let mut env = Environment::new();
    env.add_source("stdio:stdin", b"{x:1}\n{x:2}\n".to_vec());
    let mut q = Query::new(&rctx, Arc::new(env), &main).unwrap();
    while q.pull(false).unwrap().is_some() {}
    drop(q);
    drop(rctx);
    weak.strong_count()
}

#[test]
fn queries_are_freed() {
    let Some(sup) = std::env::var_os("SUPER").filter(|s| !s.is_empty()) else {
        return;
    };
    let sup = Path::new(&sup);
    let queries = [
        // A control: no recursion.
        "fn h(n): n+1 fn g(x): x+1 values {a:h(3), b:materialized (values g(1))}",
        // Recursion beside a materialized query with a function call.
        "fn f(n): n<=0 ? 0 : f(n-1) fn g(x): x+1 values {a:f(3), b:materialized (values g(1))}",
        "fn f(n): n<=0 ? 0 : f(n-1) fn g(x): x+1 values {a:f(0), b:materialized (values g(1))}",
        "fn f(n): n<=0 ? 0 : f(n-1) values {a:f(3), b:materialized (values abs(1))}",
        "fn f(n): n<=0 ? 0 : f(n-1) fn g(x): x+1 values {a:f(3)} | values {a, b:materialized (values g(1))}",
        // Recursion inside a materialized query.
        "fn f(n): n<=0 ? 0 : f(n-1) values {a:materialized (values f(1), f(2))}",
        "fn f(n): n<=0 ? 0 : f(n-1) let q = (values f(5)) values {x, q}",
        // Recursion through a subquery.
        "fn b(k): (values k <= 0 ? [] : [k, ...b(k-1)]) values b(x)",
    ];
    let leaks: Vec<String> = queries
        .iter()
        .filter_map(|q| {
            let n = references_left(sup, q);
            (n != 0).then(|| format!("{q}: {n} references left"))
        })
        .collect();
    assert!(leaks.is_empty(), "{}", leaks.join("\n"));
}

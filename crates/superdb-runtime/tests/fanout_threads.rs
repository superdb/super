//! Forks nested more deeply than the threads a process may have: the
//! query fails with an error rather than crashing.  On its own in this
//! test binary, since it uses up the process's threads.

use std::sync::Arc;

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;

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

/// See port/DIVERGENCES.md, "runtime: fork and switch nesting is bounded
/// by threads".  Each level of these forks takes two threads, so 5,000
/// levels take more than macOS allows a process (4,096); where the
/// system allows that many, the query succeeds.
#[test]
fn too_many_threads() {
    const DEPTH: usize = 5_000;
    let res = std::thread::Builder::new()
        .stack_size(512 << 20)
        .spawn(|| {
            let mut op: dag::Op = dag::PassOp {}.into();
            for _ in 0..DEPTH {
                op = dag::ForkOp {
                    paths: vec![vec![op], vec![dag::PassOp {}.into()]],
                }
                .into();
            }
            let out = dag::OutputOp {
                name: "main".into(),
            };
            let main = dag::Main {
                types: dag::TypeDefs(vec![]),
                funcs: vec![],
                materialized_defs: vec![],
                body: vec![file_scan(), op, out.into()],
                ref_commits: Vec::new(),
            };
            let mut env = Environment::new();
            env.add_source("stdio:stdin", b"1".to_vec());
            let rctx = superdb_runtime::Context::new(superdb::Context::new());
            let mut q = Query::new(&rctx, Arc::new(env), &main).unwrap();
            let mut n = 0;
            let res = loop {
                match q.pull(false) {
                    Ok(Some(_)) => n += 1,
                    Ok(None) => break Ok(n),
                    Err(e) => break Err(e.to_string()),
                }
            };
            drop(q);
            res
        })
        .unwrap()
        .join()
        .unwrap();
    match res {
        // A value for each leaf, and an end of channel.
        Ok(n) => assert_eq!(n, DEPTH + 2),
        Err(e) => assert!(e.contains("thread"), "{e}"),
    }
}

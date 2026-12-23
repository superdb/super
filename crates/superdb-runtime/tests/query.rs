//! Queries on DAGs built here, so these tests need no Go `super`.  They
//! cover what the ztests can't: inputs and expressions nested as deeply
//! as the readers and the parser allow, run on threads with the default
//! 2 MiB stack, and stopping a query.

use std::sync::Arc;

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_vector::{Any, to_values, unlabel};

/// A thread's default stack, where the mux runs operators.
const STACK: usize = 2 << 20;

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

fn output() -> dag::Op {
    dag::OutputOp {
        name: "main".into(),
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

/// Runs `main` on `input` and returns its output as SUP, one value per
/// line, or its error.
fn run(main: &dag::Main, input: &str) -> Result<String, String> {
    let mut env = Environment::new();
    env.add_source("stdio:stdin", input.as_bytes().to_vec());
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let mut q = Query::new(&rctx, Arc::new(env), main).map_err(|e| e.to_string())?;
    let mut f = superdb::sup::Formatter::new();
    let mut out = String::new();
    while let Some(vec) = q.pull(false).map_err(|e| e.to_string())? {
        if let (Some(vec), _) = unlabel(&vec) {
            for v in to_values(vec).map_err(|e| e.to_string())? {
                out.push_str(&f.format(&v));
                out.push('\n');
            }
        }
    }
    Ok(out)
}

/// Runs `f` on a thread with a default-sized stack.
fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap()
}

/// Values nested as deeply as the SUP reader takes (10,000 levels,
/// counting the innermost value) and JSON as deeply as the JSON reader
/// takes (4,096) pass through a query, and through pass, head and tail,
/// which pick from their vectors.
#[test]
fn deep_input() {
    let n = 9_999;
    let nest = |open: &str, close: &str, n: usize| open.repeat(n) + "1" + &close.repeat(n);
    let cases = [
        nest("[", "]", n),
        nest("{a:", "}", n),
        nest("error(", ")", n),
        nest("{a?:", "}", 9_000),
        nest("[", "]", 4_095),
        nest("{\"a\":", "}", 4_095),
    ];
    // A name, the operator after the scan if any, and the values out.
    type Case = (&'static str, fn() -> Option<dag::Op>, usize);
    let ops: [Case; 4] = [
        ("scan", || None, 2),
        ("pass", || Some(dag::PassOp {}.into()), 2),
        ("head 1", || Some(dag::HeadOp { count: 1 }.into()), 1),
        ("tail 1", || Some(dag::TailOp { count: 1 }.into()), 1),
    ];
    for (i, value) in cases.into_iter().enumerate() {
        for (name, op, want) in ops {
            let input = format!("{value}\n{value}\n");
            let got = on_small_stack(move || {
                let body = [Some(file_scan()), op(), Some(output())];
                let main = main_of(body.into_iter().flatten().collect());
                run(&main, &input)
            });
            let out = got.unwrap_or_else(|e| panic!("case {i}, {name}: {e}"));
            assert_eq!(out.lines().count(), want, "case {i}, {name}");
            // SUP output of a JSON object loses the quotes around "a".
            assert!(
                out.len() <= value.len() * want + want,
                "case {i}, {name}: {} bytes of output",
                out.len()
            );
        }
    }
}

/// `where this == 1 or this == 1 or ...`, nested as deeply as the parser
/// allows, builds, runs and drops.  (The DAG itself is built and dropped
/// on a large stack: superdb-dag recurses without growing it.)
#[test]
fn deep_expression() {
    let terms = 10_000;
    let big = std::thread::Builder::new().stack_size(512 << 20);
    big.spawn(move || {
        let eq = || -> dag::Expr {
            dag::BinaryExpr {
                op: "==".into(),
                lhs: Some(dag::ThisExpr { chain: vec![] }.into()),
                rhs: Some(dag::PrimitiveExpr { value: "1".into() }.into()),
            }
            .into()
        };
        let mut e = eq();
        for _ in 1..terms {
            e = dag::BinaryExpr {
                op: "or".into(),
                lhs: Some(e),
                rhs: Some(eq()),
            }
            .into();
        }
        let filter = dag::FilterOp { expr: Some(e) }.into();
        let main = Arc::new(main_of(vec![file_scan(), filter, output()]));
        let m = main.clone();
        let out = on_small_stack(move || run(&m, "1 2 1"));
        assert_eq!(out.unwrap(), "1\n1\n");
    })
    .unwrap()
    .join()
    .unwrap();
}

/// Builds the DAG `main` on a large stack, since superdb-dag recurses
/// without growing it, and runs it on `input` on a default-sized one.
fn run_deep(main: impl FnOnce() -> dag::Main + Send + 'static, input: &'static str) -> String {
    std::thread::Builder::new()
        .stack_size(512 << 20)
        .spawn(move || {
            let main = Arc::new(main());
            let m = main.clone();
            on_small_stack(move || run(&m, input)).unwrap()
        })
        .unwrap()
        .join()
        .unwrap()
}

/// `where a.a.(...).a == 1` on records nested as deeply as the path is
/// long: as long a path as the parser allows, and one far longer, as Go
/// compiles.
#[test]
fn deep_path() {
    let path = |n: usize| -> dag::Op {
        let path = dag::ThisExpr {
            chain: vec![
                dag::ChainElem {
                    id: "a".into(),
                    noneish: false,
                    nullish: false,
                };
                n
            ],
        };
        let e = dag::BinaryExpr {
            op: "==".into(),
            lhs: Some(path.into()),
            rhs: Some(dag::PrimitiveExpr { value: "1".into() }.into()),
        };
        dag::FilterOp {
            expr: Some(e.into()),
        }
        .into()
    };
    const N: usize = 9_999;
    let input: &'static str =
        Box::leak(format!("{}1{} 2", "{a:".repeat(N), "}".repeat(N)).into_boxed_str());
    let out = run_deep(move || main_of(vec![file_scan(), path(N), output()]), input);
    assert_eq!(out.lines().count(), 1);
    let out = run_deep(
        move || main_of(vec![file_scan(), path(50_000), output()]),
        "{a:1}",
    );
    assert_eq!(out, "");
}

/// `values {a:{a:(...){a:this}}}` on 1, a record expression nested so
/// that its result is as deep as a reader takes.  (Compiling it checks whether each level is
/// constant, which walks the levels under it, so the leaf isn't constant:
/// a constant one is also evaluated at each level, which takes time
/// quadratic in the depth, as in Go.)
#[test]
fn deep_record_expression() {
    const N: usize = 9_999;
    let out = run_deep(
        || {
            let mut e: dag::Expr = dag::ThisExpr { chain: vec![] }.into();
            for _ in 0..N {
                let field = dag::Field {
                    name: "a".into(),
                    value: Some(e),
                };
                e = dag::RecordExpr {
                    elems: vec![field.into()],
                }
                .into();
            }
            let values = dag::ValuesOp { exprs: vec![e] };
            main_of(vec![file_scan(), values.into(), output()])
        },
        "1",
    );
    assert_eq!(out.len(), N * 4 + 2);
}

/// `values {x:this}` on optional records, whose type has two parts at each
/// level, so the record type made around them is nested more than
/// `MAX_DEPTH` deep.  A result deeper than a reader takes is an error.
#[test]
fn deep_optional_records() {
    let query = |input: String| {
        let input: &'static str = Box::leak(input.into_boxed_str());
        std::thread::Builder::new()
            .stack_size(512 << 20)
            .spawn(move || {
                let field = dag::Field {
                    name: "x".into(),
                    value: Some(dag::ThisExpr { chain: vec![] }.into()),
                };
                let e = dag::RecordExpr {
                    elems: vec![field.into()],
                };
                let values = dag::ValuesOp {
                    exprs: vec![e.into()],
                };
                let main = Arc::new(main_of(vec![file_scan(), values.into(), output()]));
                on_small_stack(move || run(&main, input))
            })
            .unwrap()
            .join()
            .unwrap()
    };
    let nest = |n: usize| format!("{}1{}", "{a?:".repeat(n), "}".repeat(n));
    let input = nest(9_998);
    let out = query(input.clone()).unwrap();
    assert!(out == format!("{{x:{input}}}\n"));
    let err = query(nest(9_999)).unwrap_err();
    assert!(err.contains("nested too deeply"), "{err}");
}

/// `pull(true)` stops a query, as Go's `Query.Pull` does: it cancels
/// it, so the query returns no more values.
#[test]
fn done_cancels() {
    let input: String = (0..1000).map(|i| format!("{i} ")).collect();
    let mut env = Environment::new();
    env.add_source("stdio:stdin", input.into_bytes());
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let main = main_of(vec![file_scan(), output()]);
    let mut q = Query::new(&rctx, Arc::new(env), &main).unwrap();
    let first: Option<Any> = q.pull(false).unwrap();
    assert!(first.is_some());
    for _ in 0..3 {
        let res = q.pull(true);
        assert!(!matches!(res, Ok(Some(_))), "pull(true) returned a vector");
    }
    assert!(rctx.err().is_err(), "the query wasn't canceled");
}

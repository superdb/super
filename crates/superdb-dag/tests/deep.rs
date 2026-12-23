//! A deep DAG must read, clone, compare, marshal and drop on a thread with
//! a 2 MB stack (the default of `std::thread::spawn` and of tokio's
//! workers).  (Marshaling takes time quadratic in the depth, as typing
//! the value does, so this stays at a thousand levels.)

use std::sync::mpsc;
use std::time::Duration;

use superdb_dag::typedefs::TypeDefs;
use superdb_dag::{BinaryExpr, Expr, Main, PrimitiveExpr, op::FilterOp};

/// `where 1 == 1 or 1 == 1 or ...` with `n` terms, nested on the left.
fn deep_main(n: usize) -> Main {
    let term = || -> Expr {
        BinaryExpr {
            op: "==".into(),
            lhs: Some(PrimitiveExpr { value: "1".into() }.into()),
            rhs: Some(PrimitiveExpr { value: "1".into() }.into()),
        }
        .into()
    };
    let mut e = term();
    for _ in 1..n {
        e = BinaryExpr {
            op: "or".into(),
            lhs: Some(e),
            rhs: Some(term()),
        }
        .into();
    }
    Main {
        types: TypeDefs(Vec::new()),
        funcs: Vec::new(),
        materialized_defs: Vec::new(),
        body: vec![FilterOp { expr: Some(e) }.into()],
        ref_commits: Vec::new(),
    }
}

fn on_small_stack(f: impl FnOnce() + Send + 'static) {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            f();
            tx.send(()).unwrap();
        })
        .unwrap();
    rx.recv_timeout(Duration::from_secs(300))
        .expect("took too long");
}

#[test]
fn deep_dags_read_on_a_small_stack() {
    let bsup = std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(|| deep_main(1000).to_bsup().unwrap())
        .unwrap()
        .join()
        .unwrap();
    on_small_stack(move || {
        let main = Main::from_bsup(&bsup).unwrap();
        let copy = main.clone();
        assert!(copy == main);
        assert_eq!(main.to_bsup().unwrap(), bsup);
    });
}

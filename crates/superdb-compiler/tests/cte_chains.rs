//! A chain of CTEs, each selecting from the one before, compiles in time
//! and space linear in its length: the CTEs share the bodies before them,
//! as in Go, rather than each copying them all.  (Copied, 9000 CTEs took
//! gigabytes.)  This is its own test binary, so that if it fails, the
//! compile it abandons dies with it.

use std::sync::mpsc;
use std::time::Duration;

use superdb_compiler::{compiler, parser};

#[test]
fn cte_chains_compile_quickly() {
    const N: usize = 9000;
    let mut text = "with t0 as (select 1 as a)".to_string();
    for i in 1..=N {
        text += &format!(", t{i} as (select * from t{})", i - 1);
    }
    text += &format!(" select * from t{N}");
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let ast = parser::parse_text(&text).expect("parses");
            let env = compiler::Environment {
                dynamic: true,
                ..Default::default()
            };
            let main = compiler::analyze(&ast, &env, false).expect("compiles");
            tx.send(main.to_value().is_ok()).unwrap();
        })
        .unwrap();
    // It takes well under a second in a debug build.
    let ok = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("compiling took too long");
    assert!(ok, "the DAG doesn't marshal");
}

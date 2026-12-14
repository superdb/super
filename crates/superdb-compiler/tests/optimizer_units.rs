//! Optimizer cases that the DAG corpus can't reach: Go panics on them, or
//! they need a database.

use superdb::Context;
use superdb_compiler::{compiler, parser};
use superdb_dag::Main;

fn env() -> compiler::Environment {
    compiler::Environment {
        dynamic: true,
        ..Default::default()
    }
}

fn analyze(query: &str) -> Main {
    let ast = parser::parse_text(query).unwrap();
    compiler::analyze(&ast, &env(), false).unwrap()
}

fn sup(main: &Main) -> String {
    superdb::sup::format_value(&main.to_value().unwrap())
}

/// Returns `main` with each occurrence of `from` in its SUP replaced by
/// `to`.
fn edit(main: &Main, from: &str, to: &str) -> Main {
    let text = sup(main);
    assert!(text.contains(from), "{from:?} not in {text}");
    let v = superdb::sup::parse_value(&Context::new(), &text.replace(from, to)).unwrap();
    Main::from_value(&v).unwrap()
}

/// A record field whose value calls put, which changes a table, survives
/// though nothing downstream needs it.  (Calling put needs a database,
/// so this renames a call to upper.)
#[test]
fn dead_field_that_puts_survives() {
    let main = analyze("from 'x.json' | values {a:upper(s), b:1} | values b");
    let mut main = edit(&main, "tag:\"upper\"", "tag:\"put\"");
    compiler::optimize(&mut main, &env(), 1).unwrap();
    assert!(sup(&main).contains("tag:\"put\""), "{}", sup(&main));

    let mut main = analyze("from 'x.json' | values {a:upper(s), b:1} | values b");
    compiler::optimize(&mut main, &env(), 1).unwrap();
    assert!(!sup(&main).contains("tag:\"upper\""), "{}", sup(&main));
}

/// An equality after a join that refers to this and right on one side isn't moved
/// into the join's condition (where Go panics).
#[test]
fn join_filter_on_this_stays_a_filter() {
    let query = "from 'a.json' | join (from 'b.json') on left.x=right.y | where left.a==coalesce(right.b, this)";
    let mut main = analyze(query);
    compiler::optimize(&mut main, &env(), 1).unwrap();
    let text = sup(&main);
    let filter = text.find("kind:\"FilterOp\"").expect("no filter");
    let join = text.find("JoinOp\"").expect("no join");
    assert!(filter > join, "the filter moved before the join: {text}");
}

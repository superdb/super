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

/// The kinds of the ops in the paths of `main`'s scatters, or `None` if it
/// has no scatter.
fn scattered_kinds(main: &Main) -> Option<Vec<&'static str>> {
    let mut kinds = None;
    for op in &main.body {
        if let superdb_dag::Op::ScatterOp(s) = op {
            let k: &mut Vec<_> = kinds.get_or_insert_with(Vec::new);
            k.extend(s.paths.iter().flatten().map(|op| op.kind()));
        }
    }
    kinds
}

/// The operators whose output depends on the order or the whole of their
/// input end the parallel section, so they run once, after the paths are
/// combined.  Go runs skip in each path (see port/DIVERGENCES.md).
#[test]
fn order_sensitive_ops_end_the_parallel_section() {
    let parallelized = |query: &str| {
        let mut main = analyze(query);
        compiler::optimize(&mut main, &env(), 4).unwrap();
        let kinds = scattered_kinds(&main).unwrap_or_default();
        (kinds, sup(&main))
    };
    // Without such an operator, the put and count run in parallel.
    let (kinds, text) = parallelized("from 'x.json' | put b:=upper(s) | count()");
    assert!(kinds.contains(&"PutOp"), "{text}");
    for (op, kind) in [
        ("skip 3", "SkipOp"),
        ("head 3", "HeadOp"),
        ("tail 3", "TailOp"),
        ("uniq", "UniqOp"),
        ("distinct this", "DistinctOp"),
    ] {
        let query = format!("from 'x.json' | put b:=upper(s) | {op} | count()");
        let (kinds, text) = parallelized(&query);
        assert!(text.contains(kind), "{op}: {text}");
        assert!(!kinds.contains(&kind), "{op} is scattered: {text}");
    }
}

/// A file scan is parallelized only if the order of its values can't
/// change the query's results.  Go parallelizes them all (see
/// port/DIVERGENCES.md).
#[test]
fn ordered_file_scans_are_not_parallelized() {
    for (query, scattered) in [
        ("from 'x.json' | sum(a) by k", true),
        ("from 'x.json' | sort a | count()", true),
        ("from 'x.json' | sort a", false),
        ("from 'x.json' | top 3 a", false),
        ("from 'x.json' | any(a) by k", false),
        ("from 'x.json' | collect(a) by k", false),
    ] {
        let mut main = analyze(query);
        compiler::optimize(&mut main, &env(), 4).unwrap();
        assert_eq!(scattered_kinds(&main).is_some(), scattered, "{query}");
    }
}

//! Tests of exec that don't need Go (tests/go_exec.rs compares with Go):
//! the order of the compaction scanner's values, scripts without a
//! database, and cancellation of a script.

use std::sync::Arc;

use superdb::Value;
use superdb_compiler::optimizer::sortkey::SortKey;
use superdb_compiler::parser::parse_text;
use superdb_dag::Which;
use superdb_runtime::context::Context;
use superdb_runtime::vio::{Puller, VecPuller};
use superdb_vector::{Any, from_values, to_values, unlabel};

use super::{Engine, Environment, QueryCompiler};
use crate::commits::View;
use crate::compiler::{ChildContext, Compiler};
use crate::storage::{MockEngine, Uri};
use crate::{Root, Table};

fn lake() -> Arc<Root> {
    let engine: Arc<dyn crate::storage::Engine> = Arc::new(MockEngine::new());
    Arc::new(Root::create(engine, Uri::parse("/lake").unwrap()).unwrap())
}

fn rctx() -> Arc<Context> {
    Context::new(superdb::Context::new())
}

fn load(rctx: &Arc<Context>, table: &Table, vals: &[&str]) {
    let vals: Vec<Value> = vals
        .iter()
        .map(|s| superdb::sup::parse_value(&rctx.sctx, s).unwrap())
        .collect();
    let mut p = VecPuller::new(from_values(&rctx.sctx, &vals).into_iter().collect());
    table
        .open_branch_by_name("main")
        .unwrap()
        .load(rctx, &mut p, "", "", "")
        .unwrap();
}

fn values(p: &mut dyn Puller) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(vec) = p.pull(false).unwrap() {
        if matches!(vec, Any::Control(_)) {
            continue;
        }
        if let (Some(vec), _) = unlabel(&vec) {
            out.extend(
                to_values(vec)
                    .unwrap()
                    .iter()
                    .map(superdb::sup::format_value),
            );
        }
    }
    out
}

/// The scanner merges overlapping objects in sort order, taking equal
/// keys from the object that comes first in the table's order, and reads
/// objects that don't overlap one after another.
#[test]
fn object_scanner_merges_in_sort_order() {
    let root = lake();
    let rctx = rctx();
    for (name, order, want) in [
        (
            "asc",
            Which::Asc,
            "{x:1,o:1} {x:2,o:1} {x:2,o:2} {x:3,o:2} {x:4,o:1} {x:5,o:2} {x:10,o:3} {x:11,o:3}",
        ),
        (
            "desc",
            Which::Desc,
            "{x:11,o:3} {x:10,o:3} {x:5,o:2} {x:4,o:1} {x:3,o:2} {x:2,o:2} {x:2,o:1} {x:1,o:1}",
        ),
    ] {
        let keys = vec![SortKey::new(order, vec!["x".into()])];
        let table = root.create_table(name, keys, 0, 0, None, false).unwrap();
        load(&rctx, &table, &["{x:1,o:1}", "{x:2,o:1}", "{x:4,o:1}"]);
        load(&rctx, &table, &["{x:3,o:2}", "{x:2,o:2}", "{x:5,o:2}"]);
        load(&rctx, &table, &["{x:10,o:3}", "{x:11,o:3}"]);
        let table = root.open_table(table.id()).unwrap();
        let commit = table.lookup_branch_by_name("main").unwrap().commit;
        let objects = table.snapshot(commit).unwrap().select_all();
        assert_eq!(objects.len(), 3);
        let comp = QueryCompiler::new(Environment::new(Engine::Remote, Some(root.clone())));
        let mut s = comp
            .new_object_scanner(&rctx, table.id(), &objects)
            .unwrap();
        assert_eq!(values(&mut *s).join(" "), want, "{name}");
    }
    // Without a sort key, objects in the order given.
    let table = root
        .create_table("none", vec![], 0, 0, None, false)
        .unwrap();
    load(&rctx, &table, &["3", "1"]);
    load(&rctx, &table, &["2"]);
    let table = root.open_table(table.id()).unwrap();
    let commit = table.lookup_branch_by_name("main").unwrap().commit;
    let objects = table.snapshot(commit).unwrap().select_all();
    let comp = QueryCompiler::new(Environment::new(Engine::Remote, Some(root.clone())));
    let mut s = comp
        .new_object_scanner(&rctx, table.id(), &objects)
        .unwrap();
    let mut got = values(&mut *s);
    got.sort();
    assert_eq!(got, ["1", "2", "3"]);
}

/// The scanner merges overlapping objects as a stream: it holds a frame
/// of each object at a time, not the objects' values.
#[test]
fn object_scanner_memory_is_bounded() {
    const OBJECTS: usize = 4;
    const PER_OBJECT: usize = 3000;
    let root = lake();
    let rctx = rctx();
    for (name, order) in [("asc", Which::Asc), ("desc", Which::Desc)] {
        let keys = vec![SortKey::new(order, vec!["x".into()])];
        let table = root.create_table(name, keys, 0, 0, None, false).unwrap();
        // Each object holds every OBJECTS-th key, so all of them overlap.
        for k in 0..OBJECTS {
            let vals: Vec<String> = (0..PER_OBJECT)
                .map(|i| format!("{{x:{},o:{k}}}", i * OBJECTS + k))
                .collect();
            let vals: Vec<&str> = vals.iter().map(String::as_str).collect();
            load(&rctx, &table, &vals);
        }
        let table = root.open_table(table.id()).unwrap();
        let commit = table.lookup_branch_by_name("main").unwrap().commit;
        let objects = table.snapshot(commit).unwrap().select_all();
        assert_eq!(objects.len(), OBJECTS, "{name}");
        let mut s = super::scanner::ObjectScanner::new(&rctx, table, &objects);
        let got = values(&mut s);
        let mut want: Vec<String> = (0..OBJECTS * PER_OBJECT)
            .map(|x| format!("{{x:{x},o:{}}}", x % OBJECTS))
            .collect();
        if order == Which::Desc {
            want.reverse();
        }
        assert_eq!(got, want, "{name}");
        let bound = OBJECTS * super::scanner::REFILL + super::scanner::BATCH_VALUES;
        assert!(
            s.peak_buffered() <= bound,
            "{name}: peak {} > {bound}",
            s.peak_buffered()
        );
    }
}

/// A script's query statement runs in a context of its own: the script
/// goes on after it, and stopping the script cancels the script's context
/// but not its caller's.
#[test]
fn script_contexts() {
    let comp = QueryCompiler::new(Environment::new(Engine::Local, None));
    let ast = parse_text("values 1; values 2").unwrap();
    let caller = rctx();
    let qctx = ChildContext::new(&caller);
    let mut q = comp.new_query(qctx.ctx(), &ast, 0).unwrap();
    // The first statement's value, then its status record.
    let first = values_until_status(&mut *q);
    assert_eq!(first, ["1"]);
    q.pull(true).unwrap();
    assert!(qctx.ctx().err().is_err());
    assert!(caller.err().is_ok());
    assert!(q.pull(false).unwrap().is_none());
}

/// Values up to and including the first status record, which is left out.
fn values_until_status(p: &mut dyn Puller) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(vec) = p.pull(false).unwrap() {
        if let (Some(vec), "main") = unlabel(&vec) {
            for v in to_values(vec).unwrap() {
                if v.field("kind").is_some() {
                    return out;
                }
                out.push(superdb::sup::format_value(&v));
            }
        }
    }
    out
}

/// End-of-channel markers of a statement's outputs are held back to the
/// end of the script, after "main"'s status records.
#[test]
fn script_holds_back_ends_of_channels() {
    let comp = QueryCompiler::new(Environment::new(Engine::Local, None));
    let ast = parse_text("values 1 | output other; values 2").unwrap();
    let rctx = rctx();
    let mut q = comp.new_query(&rctx, &ast, 0).unwrap();
    let mut events = Vec::new();
    while let Some(vec) = q.pull(false).unwrap() {
        if let Any::Labeled(l) = &vec {
            events.push(match &l.any {
                None => format!("end {}", l.label),
                Some(v) => format!("{} {}", l.label, v.len()),
            });
        }
    }
    assert_eq!(
        events,
        [
            "other 1",
            "main 1",
            "main 1",
            "main 1",
            "end other",
            "end main"
        ]
    );
}

/// Local files can't be read by a query against a database (Go's remote
/// storage engine), but can be by a plain query.
#[test]
fn remote_engine_refuses_local_files() {
    let dir = std::env::temp_dir().join(format!("superdb-exec-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("x.sup");
    std::fs::write(&file, "{a:1}").unwrap();
    let query = format!("from '{}'", file.display());
    let ast = parse_text(&query).unwrap();
    let rctx = rctx();
    let local = QueryCompiler::new(Environment::new(Engine::Local, None));
    let mut q = local.new_query(&rctx, &ast, 0).unwrap();
    assert_eq!(values(&mut *q), ["{a:1}"]);
    let remote = QueryCompiler::new(Environment::new(Engine::Remote, None));
    let rctx = self::rctx();
    let mut q = remote.new_query(&rctx, &ast, 0).unwrap();
    let mut err = None;
    while err.is_none() {
        match q.pull(false) {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(e) => err = Some(e.message().to_string()),
        }
    }
    assert_eq!(
        err.unwrap(),
        format!("{}: scheme \"file\" not allowed", file.display())
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

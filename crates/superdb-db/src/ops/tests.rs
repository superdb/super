//! Tests of the database operators that Go's `super db` can't show: which
//! frames a lookup reads (Go's `runtime/op/lookup_test.go`).

use std::sync::Arc;

use superdb::Value;
use superdb_compiler::optimizer::sortkey::SortKey;
use superdb_dag::Which;
use superdb_runtime::context::Context;
use superdb_runtime::vio::VecPuller;
use superdb_testutil::cputime::thread_cpu_time;
use superdb_vector::from_values;

use super::lookup::Lookup;
use crate::commits::View;
use crate::storage::{Engine, FileSystem, Uri};
use crate::{Root, Table};

/// Loads the rows `{k:<key>,content:<msg>}` into `table` as one commit.
fn load_rows(table: &Table, rows: &[(String, String)]) {
    let rctx = Context::new(superdb::Context::new());
    let vals: Vec<Value> = rows
        .iter()
        .map(|(k, msg)| {
            superdb::sup::parse_value(&rctx.sctx, &format!("{{k:{k:?},content:{msg:?}}}")).unwrap()
        })
        .collect();
    let mut p = VecPuller::new(from_values(&rctx.sctx, &vals).into_iter().collect());
    table
        .open_branch_by_name("main")
        .unwrap()
        .load(&rctx, &mut p, "", "", "")
        .unwrap();
}

fn key(n: usize) -> String {
    format!("k{n:05}")
}

#[test]
fn lookup_reads_only_candidate_frames() {
    let dir = tempfile::tempdir().unwrap();
    let engine: Arc<dyn Engine> = Arc::new(FileSystem::new());
    let root = Root::create(engine, Uri::parse(dir.path().to_str().unwrap()).unwrap()).unwrap();
    let keys = vec![SortKey::new(Which::Asc, vec!["k".to_string()])];
    let table = root
        .create_table("msgs", keys, 0, 100, None, false)
        .unwrap();
    // Three commits of 1000 rows each, whose keys interleave, so each
    // object spans the same key range in 10 frames of 100 rows.
    for c in 0..3 {
        let rows: Vec<(String, String)> = (0..1000)
            .map(|i| 3 * i + c)
            .map(|n| (key(n), format!("message {n}")))
            .collect();
        load_rows(&table, &rows);
    }
    let rctx = Context::new(superdb::Context::new());
    let new_lookup = || {
        let commit = table.lookup_branch_by_name("main").unwrap().commit;
        Lookup::new(&rctx, table.clone(), commit, vec!["k".to_string()])
    };
    let lookup = new_lookup();
    let get = |lookup: &Lookup, keys: &[String]| -> Vec<Option<String>> {
        let keys: Vec<Value> = keys.iter().map(|k| Value::String(k.clone())).collect();
        lookup
            .get(&keys)
            .unwrap()
            .into_iter()
            .map(|r| r.map(|v| superdb::sup::format_value(&v)))
            .collect()
    };

    // A key is found by reading at most one candidate frame from each of
    // the three objects whose key range holds it.
    let rows = get(&lookup, &[key(7)]);
    assert_eq!(
        rows[0].as_deref(),
        Some(r#"{k:"k00007",content:"message 7"}"#)
    );
    assert!(lookup.frames_read() <= 3, "{}", lookup.frames_read());
    let read = lookup.frames_read();

    // A resolved key and a key outside every object's key range read
    // nothing more.
    let rows = get(&lookup, &[key(7), "zzz".to_string()]);
    assert!(rows[0].is_some());
    assert_eq!(rows[1], None);
    assert_eq!(lookup.frames_read(), read);

    // A key in range that isn't in the table is resolved once.
    assert_eq!(get(&lookup, &["k00007x".to_string()]), [None]);
    let read = lookup.frames_read();
    get(&lookup, &["k00007x".to_string()]);
    assert_eq!(lookup.frames_read(), read);

    // Looking up every key reads each of the 30 frames exactly once.
    let all: Vec<String> = (0..3000).map(key).collect();
    for (n, row) in get(&lookup, &all).iter().enumerate() {
        assert!(row.is_some(), "{}", key(n));
    }
    assert_eq!(lookup.frames_read(), 30);

    // The row of the most recently written object wins.
    load_rows(&table, &[(key(7), "new".to_string())]);
    let lookup = new_lookup();
    assert_eq!(
        get(&lookup, &[key(7)])[0].as_deref(),
        Some(r#"{k:"k00007",content:"new"}"#)
    );
}

/// A partition of more objects than a process may have threads or open
/// files (as compaction or a lister of overlapping objects gives the
/// scanner): the merge runs on one thread and holds few objects open.
#[test]
fn scan_of_many_overlapping_objects() {
    let mock = crate::storage::MockEngine::new();
    let engine: Arc<dyn Engine> = Arc::new(mock.clone());
    let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
    let keys = vec![SortKey::new(Which::Asc, vec!["x".to_string()])];
    let table = root.create_table("t", keys, 1, 1, None, false).unwrap();
    // Unsorted input, a value at a time, makes an object of each value,
    // five to a key.
    let n = 5000;
    let rctx = Context::new(superdb::Context::new());
    let vecs: Vec<_> = (0..n)
        .map(|i| {
            let x = (i * 7919) % 1000;
            let v = superdb::sup::parse_value(&rctx.sctx, &format!("{{x:{x},i:{i}}}")).unwrap();
            from_values(&rctx.sctx, &[v]).unwrap()
        })
        .collect();
    table
        .open_branch_by_name("main")
        .unwrap()
        .load(&rctx, &mut VecPuller::new(vecs), "", "", "")
        .unwrap();
    let tip = table.lookup_branch_by_name("main").unwrap().commit;
    let mut objects = crate::commits::to_objects(&table.snapshot(tip).unwrap().select_all());
    crate::data::lister_order(&mut objects, Some(Which::Asc));
    assert_eq!(objects.len(), n);
    let mut scan =
        super::scanner::new_objects_scanner(&rctx, &table, &objects, &Default::default(), None)
            .unwrap();
    let mut got = Vec::new();
    while let Some(vec) = scan.pull(false).unwrap() {
        got.extend(superdb_vector::to_values(&vec).unwrap());
    }
    assert_eq!(got.len(), n);
    let xs: Vec<i64> = got
        .iter()
        .map(|v| match v.field("x") {
            Some(Value::Int64(x)) => *x,
            v => panic!("{v:?}"),
        })
        .collect();
    assert!(xs.windows(2).all(|w| w[0] <= w[1]));
    // The objects of one key at most, plus those of the next.
    let open = mock.max_open_readers();
    assert!(open <= 10, "{open} objects open at once");
}

/// Merging a big object with small ones spread across its range costs
/// little more than merging it with one small object before its range
/// (where nothing is left to open): deciding when to open the small ones
/// costs nothing per value.  (Comparing decoded values per row made the
/// first 30 times the second; opening the small objects and splitting
/// vectors around them makes it about twice.)  The merge runs on the
/// caller's thread, so its CPU time is compared, which other tests running
/// at the same time don't add to.
#[test]
fn merge_cost_is_not_per_value() {
    let engine: Arc<dyn Engine> = Arc::new(crate::storage::MockEngine::new());
    let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
    let keys = vec![SortKey::new(Which::Asc, vec!["k".to_string()])];
    let table = root
        .create_table("t", keys, 100_000_000, 20_000, None, false)
        .unwrap();
    let load = |vals: &[String]| {
        let rctx = Context::new(superdb::Context::new());
        let vals: Vec<Value> = vals
            .iter()
            .map(|s| superdb::sup::parse_value(&rctx.sctx, s).unwrap())
            .collect();
        let mut p = VecPuller::new(from_values(&rctx.sctx, &vals).into_iter().collect());
        table
            .open_branch_by_name("main")
            .unwrap()
            .load(&rctx, &mut p, "", "", "")
            .unwrap();
    };
    let n = 200_000;
    load(
        &(0..n)
            .map(|i| format!("{{k:{}}}", 2 * i))
            .collect::<Vec<_>>(),
    );
    load(&["{k:-1}".to_string()]);
    for i in 1..=20 {
        load(&[format!("{{k:{}}}", 2 * n * i / 20 - 1)]);
    }
    let tip = table.lookup_branch_by_name("main").unwrap().commit;
    let mut objects = crate::commits::to_objects(&table.snapshot(tip).unwrap().select_all());
    crate::data::lister_order(&mut objects, Some(Which::Asc));
    let first: Vec<_> = objects
        .iter()
        .filter(|o| o.count == n as u64 || o.min == Value::Int64(-1))
        .cloned()
        .collect();
    assert_eq!(first.len(), 2);
    let scan = |objects: &[crate::data::Object]| {
        let rctx = Context::new(superdb::Context::new());
        (0..3)
            .map(|_| {
                let start = thread_cpu_time();
                let mut s = super::scanner::new_objects_scanner(
                    &rctx,
                    &table,
                    objects,
                    &Default::default(),
                    None,
                )
                .unwrap();
                let mut count = 0;
                while let Some(vec) = s.pull(false).unwrap() {
                    count += vec.len();
                }
                assert_eq!(
                    count as usize,
                    objects.iter().map(|o| o.count as usize).sum::<usize>()
                );
                thread_cpu_time() - start
            })
            .min()
            .unwrap()
    };
    let before = scan(&first);
    let spread = scan(&objects);
    assert!(
        spread < before * 10,
        "with objects to open: {spread:?}; with none: {before:?}"
    );
}

#[test]
fn lookup_finds_keys_the_zone_maps_dont_bound() {
    // A key of super(all) ("zzz"::any) has no bounds in a frame's zone
    // map, which then bounds only the frame's other keys, all less than
    // "zzz".  The frames of its super frame are read anyway, as the
    // super frame's fused type says the bounds don't cover every key.
    let dir = tempfile::tempdir().unwrap();
    let engine: Arc<dyn Engine> = Arc::new(FileSystem::new());
    let root = Root::create(engine, Uri::parse(dir.path().to_str().unwrap()).unwrap()).unwrap();
    let keys = vec![SortKey::new(Which::Asc, vec!["k".to_string()])];
    let table = root
        .create_table("msgs", keys, 0, 100, None, false)
        .unwrap();
    let rctx = Context::new(superdb::Context::new());
    let mut text: String = (0..1000)
        .map(|n| format!("{{k:{:?},content:\"message {n}\"}}\n", key(n)))
        .collect();
    text += "{k:\"zzz\"::any,content:\"any\"}\n";
    let vals: Vec<Value> = text
        .lines()
        .map(|l| superdb::sup::parse_value(&rctx.sctx, l).unwrap())
        .collect();
    let mut p = VecPuller::new(from_values(&rctx.sctx, &vals).into_iter().collect());
    table
        .open_branch_by_name("main")
        .unwrap()
        .load(&rctx, &mut p, "", "", "")
        .unwrap();
    let commit = table.lookup_branch_by_name("main").unwrap().commit;
    let lookup = Lookup::new(&rctx, table.clone(), commit, vec!["k".to_string()]);
    let get = |k: &str| {
        let key = superdb::sup::parse_value(&rctx.sctx, k).unwrap();
        lookup.get(&[key]).unwrap()[0]
            .as_ref()
            .map(superdb::sup::format_value)
    };
    assert_eq!(
        get("\"zzz\"").as_deref(),
        Some(r#"{k:"zzz",content:"any"}"#)
    );
    assert_eq!(
        get("\"k00500\"").as_deref(),
        Some(r#"{k:"k00500",content:"message 500"}"#)
    );
    assert_eq!(get("\"zzzz\""), None);
}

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

#[test]
fn looking_up_few_rows_is_cheap() {
    let mock = crate::storage::MockEngine::new();
    let engine: Arc<dyn Engine> = Arc::new(mock.clone());
    let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
    let rctx = Context::new(superdb::Context::new());
    let new_table = |name: &str| {
        let keys = vec![SortKey::new(Which::Asc, vec!["k".to_string()])];
        root.create_table(name, keys, 0, 100, None, false).unwrap()
    };
    let new_lookup = |table: &Table| {
        let commit = table.lookup_branch_by_name("main").unwrap().commit;
        Lookup::new(&rctx, table.clone(), commit, vec!["k".to_string()])
    };
    let vals =
        |keys: &[usize]| -> Vec<Value> { keys.iter().map(|k| Value::String(key(*k))).collect() };
    let is_cheap = |lookup: &Lookup, keys: &[usize], refs: u64| {
        let read = lookup.frames_read();
        let cheap = lookup.is_cheap(&vals(keys), refs).unwrap();
        assert_eq!(lookup.frames_read(), read);
        cheap
    };
    // A table with little data may have two of its frames of 100 rows read,
    // and two refs cost as much as a row.
    let small = new_table("small");
    assert!(is_cheap(&new_lookup(&small), &[1], 1));
    let rows: Vec<_> = (0..4000).map(|n| (key(n), String::new())).collect();
    load_rows(&small, &rows);
    let lookup = new_lookup(&small);
    assert!(is_cheap(&lookup, &[], 401));
    assert!(!is_cheap(&lookup, &[], 402));
    assert!(is_cheap(&lookup, &[350, 50], 1));
    assert!(!is_cheap(&lookup, &[350, 50], 2));
    assert!(!is_cheap(&lookup, &[350, 50, 250], 1));
    assert!(is_cheap(&lookup, &[50, 51, 52, 53, 54, 55, 56], 201));
    assert!(!is_cheap(&lookup, &[50, 51, 52, 53, 54, 55, 56], 202));
    // A key without bounds in zone maps counts only where it may be.
    let mut with_null = vals(&[50]);
    with_null.push(Value::Null);
    assert!(lookup.is_cheap(&with_null, 1).unwrap());
    // The rows that were read count from then on.
    lookup.get(&vals(&[350, 50])).unwrap();
    assert!(is_cheap(&lookup, &[50, 51, 351], 1));
    assert!(!is_cheap(&lookup, &[50, 51, 351], 2));
    assert!(!is_cheap(&lookup, &[450], 1));

    // One with more data may have more read.
    let big = new_table("big");
    let mut x: u64 = 1;
    let rows: Vec<_> = (0..1000)
        .map(|n| {
            let text = (0..16)
                .map(|_| {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                    format!("{x:016x}")
                })
                .collect();
            (key(n), text)
        })
        .collect();
    load_rows(&big, &rows);
    let commit = big.lookup_branch_by_name("main").unwrap().commit;
    let objects = crate::commits::to_objects(&big.snapshot(commit).unwrap().select_all());
    assert_eq!(objects.len(), 1);
    let limit = objects[0].size as u64 / 200;
    assert!((1000..2000).contains(&limit), "{limit}");
    let lookup = new_lookup(&big);
    assert!(is_cheap(&lookup, &[], 2 * limit + 1));
    assert!(!is_cheap(&lookup, &[], 2 * limit + 2));
    assert!(is_cheap(&lookup, &[50, 150, 250, 350, 450], 5));
    let all: Vec<usize> = (0..1000).step_by(50).collect();
    // All of the rows and this many refs cost more than the limit.
    let refs = 2 * (limit - 1000) + 2;
    assert!(is_cheap(&lookup, &all, refs - 1));
    assert!(!is_cheap(&lookup, &all, refs));

    // So may one that has little data only because it compresses well.
    // Each row's text is its own, so a frame's isn't a constant.
    let compressed = new_table("compressed");
    let text = "0123456789".repeat(300);
    let texts: Vec<_> = (0..1000).map(|n| (key(n), format!("{n}{text}"))).collect();
    load_rows(&compressed, &texts);
    let commit = compressed.lookup_branch_by_name("main").unwrap().commit;
    let snap = compressed.snapshot(commit).unwrap().select_all();
    let stored: i64 = crate::commits::to_objects(&snap)
        .iter()
        .map(|o| o.size)
        .sum();
    assert!(stored < 200 * 200, "{stored}");
    let lookup = new_lookup(&compressed);
    // The limit is about 1000 * 3006 / 1250 = 2404 rows.
    assert!(is_cheap(&lookup, &[], 4600));
    assert!(!is_cheap(&lookup, &[], 5100));
    let all: Vec<usize> = (0..1000).step_by(50).collect();
    assert!(is_cheap(&lookup, &all, 20));
    assert!(!is_cheap(&lookup, &all, 3100));

    // A lookup reads all of an object that has no zone maps.
    let mut data = superdb::bsup::Writer::new(Vec::new());
    for (k, text) in &rows {
        let row = format!("{{k:{k:?},content:{text:?}}}");
        data.write_value(&superdb::sup::parse_value(&rctx.sctx, &row).unwrap())
            .unwrap();
    }
    let data = data.finish().unwrap();
    let uri = objects[0].uri(big.data_path());
    let engine: Arc<dyn Engine> = Arc::new(mock);
    let mut out = engine.put(&uri).unwrap();
    std::io::Write::write_all(&mut out, &data).unwrap();
    out.close().unwrap();
    let lookup = new_lookup(&big);
    assert!(!is_cheap(&lookup, &[50], refs));
    assert!(lookup.get(&vals(&[50])).unwrap()[0].is_some());
}

/// Looking up keys together finds what looking up each one does.
#[test]
fn lookup_of_many_keys() {
    let dir = tempfile::tempdir().unwrap();
    let engine: Arc<dyn Engine> = Arc::new(FileSystem::new());
    let root = Root::create(engine, Uri::parse(dir.path().to_str().unwrap()).unwrap()).unwrap();
    let rctx = Context::new(superdb::Context::new());
    // Keys of one type and of several, in no order and with gaps.
    let key_of: [fn(i64) -> String; 7] = [
        |n| format!("{n}"),
        |n| {
            format!(
                "\"{}{n}\"",
                ['\u{e9}', 'z', '\u{10000}', 'a'][n as usize / 2 % 4]
            )
        },
        |n| format!("0x{:04x}", (n * 37) as u16),
        |n| format!("{n}::int32"),
        |n| format!("{n}.5"),
        |n| format!("10.{}.{}.0/24", (n + 1000) / 256, (n + 1000) % 256),
        |n| {
            if n % 4 == 0 {
                format!("{n}")
            } else {
                format!("\"{n}\"")
            }
        },
    ];
    for (t, key_of) in key_of.iter().enumerate() {
        let keys = vec![SortKey::new(Which::Asc, vec!["k".to_string()])];
        let table = root
            .create_table(&format!("t{t}"), keys, 0, 7, None, false)
            .unwrap();
        let parse = |s: &str| superdb::sup::parse_value(&rctx.sctx, s).unwrap();
        let rows: Vec<Value> = (-150..150)
            .map(|n| parse(&format!("{{k:{},n:{n}}}", key_of(n * 2))))
            .collect();
        let mut p = VecPuller::new(from_values(&rctx.sctx, &rows).into_iter().collect());
        let branch = table.open_branch_by_name("main").unwrap();
        branch.load(&rctx, &mut p, "", "", "").unwrap();
        let commit = table.lookup_branch_by_name("main").unwrap().commit;
        let lookup = || Lookup::new(&rctx, table.clone(), commit, vec!["k".to_string()]);
        let keys: Vec<Value> = (0..90)
            .map(|n| parse(&key_of(n * 7919 % 641 - 320)))
            .collect();
        let each: Vec<_> = keys
            .iter()
            .map(|k| lookup().get(std::slice::from_ref(k)).unwrap().remove(0))
            .collect();
        assert!(each.iter().any(Option::is_some), "{t}");
        let one = lookup();
        for (k, keys) in keys.chunks(9).enumerate() {
            assert_eq!(one.get(keys).unwrap(), each[k * 9..][..keys.len()], "{t}");
        }
    }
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

/// Every row is found by its key, whatever the types of the other keys in
/// its frame and object, which may have bounds when its own doesn't.
#[test]
fn lookup_finds_keys_of_every_type() {
    let keys = [
        "false",
        "true",
        "-7",
        "5",
        "300::uint16",
        "-1.5",
        "NaN",
        "2s",
        "2024-01-01T00:00:00Z",
        "\"\"",
        "\"m\"",
        "0x",
        "0xff01",
        "10.0.0.1",
        "::1",
        "10.1.0.0/16",
        "11.0.0.0/8",
        "00000000-0000-0000-0000-000000000001",
        "<int64>",
        "<{a:int64}>",
        "<string>",
        "\"a\"::enum(a,b)",
        "\"b\"::enum(a,b)",
        "null",
        "3::port",
        "\"n\"::name",
        "false::flag",
        "<int8>::typ",
        "7::(int64|string)",
        "true::(bool|string)",
        "8::any",
        "true::any",
        "some(9)",
        "some(true)",
        "{a:-1}",
        "{a:1}",
        "{a:2,b:\"x\"}",
        "{a:true}",
        "{a:-1.5}",
        "{a:9.5}",
        "{a:\"zz\"}",
        "{a:\"b\"}",
        "[-1]",
        "[1,2]",
        "set[-1]",
        "map{\"a\":1}",
        "map{\"a\":-1}",
        "{p:\"b\",q:\"s\"::any}",
        "{p:\"p\",q:1::any}",
        "{p:\"bbb\",q:2::any}",
        "{p:\"c\",q:{r:-1::any}}::any",
        "{p:\"n\",q:3::any}::big",
        "{p:\"o\",q:\"t\"::any}::big",
        "[1::any,\"x\"::any]",
        "[\"y\"::any]",
        "set[-1::any]",
        "map{\"a\":\"z\"::any}",
        "map{-3::any:1}",
        "some({p:-1::any})",
    ];
    let types = "type port=uint16\ntype name=string\ntype flag=bool\ntype typ=type\n\
        type big={p:string,q:any}\n";
    let mut missed = Vec::new();
    let mut check = |keys: &[&str], frame_cap: u64| {
        let engine: Arc<dyn Engine> = Arc::new(crate::storage::MockEngine::new());
        let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
        let rctx = Context::new(superdb::Context::new());
        let text: String = keys.iter().map(|k| format!("{{k:{k}}}\n")).collect();
        let vals: Vec<Value> =
            superdb::sup::Reader::new(&rctx.sctx, (types.to_string() + &text).as_bytes())
                .map(|v| v.unwrap())
                .collect();
        let table = root
            .create_table(
                "t",
                vec![SortKey::new(Which::Asc, vec!["k".to_string()])],
                0,
                frame_cap,
                None,
                false,
            )
            .unwrap();
        let mut p = VecPuller::new(from_values(&rctx.sctx, &vals).into_iter().collect());
        table
            .open_branch_by_name("main")
            .unwrap()
            .load(&rctx, &mut p, "", "", "")
            .unwrap();
        let commit = table.lookup_branch_by_name("main").unwrap().commit;
        for (k, v) in keys.iter().zip(&vals) {
            let lookup = Lookup::new(&rctx, table.clone(), commit, vec!["k".to_string()]);
            let key = v.field("k").unwrap();
            let row = lookup.get(std::slice::from_ref(key)).unwrap().remove(0);
            let found =
                row.is_some_and(|r| lookup.key_id(r.field("k").unwrap()) == lookup.key_id(key));
            if !found {
                missed.push(format!("{k} of {keys:?} in frames of {frame_cap}"));
            }
        }
    };
    for (i, a) in keys.iter().enumerate() {
        for (j, b) in keys.iter().enumerate().skip(i + 1) {
            check(&[a, b], 100);
            check(&[a, b, keys[(i + j) % keys.len()]], 2);
        }
    }
    check(&keys, 1);
    check(&keys, 3);
    check(&keys, 100);
    assert!(
        missed.is_empty(),
        "{} missed:\n{}",
        missed.len(),
        missed.join("\n")
    );
}

/// A small random source, so a failure repeats.
struct Rand(u64);

/// The named types of the keys that [`Rand::key`] makes.
const KEY_TYPES: &str =
    "type big={p:string,q:any} type uni=int64|string type num=int64 type col=enum(a,b)";

impl Rand {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }

    /// The SUP text of a random key, nested up to `depth` more levels.
    fn key(&mut self, depth: u64) -> String {
        let n = self.below(600) as i64 - 300;
        let s = ["", "a", "b", "bbb", "\u{e9}"][self.below(5) as usize];
        let text = match self.below(if depth == 0 { 10 } else { 17 }) {
            0 | 1 => format!("{n}"),
            2 => format!("{s:?}"),
            3 => format!("{n}.5"),
            4 => format!("{}", n < 0),
            5 => format!("{n}::(int64|string)"),
            6 => format!("some({s:?})"),
            7 => ["null", "<int64>", "<any>"][self.below(3) as usize].to_string(),
            8 => ["\"a\"::enum(a,b)", "\"b\"::enum(a,b)", "\"b\"::col"][self.below(3) as usize]
                .to_string(),
            9 => [
                format!("{n}::num"),
                format!("{n}::uni"),
                format!("{s:?}::uni"),
            ][self.below(3) as usize]
                .clone(),
            10 | 11 => format!("{{p:{},q:{}}}", self.key(depth - 1), self.key(depth - 1)),
            12 => format!("{{p:{}}}", self.key(depth - 1)),
            13 => format!("[{},{}]", self.key(depth - 1), self.key(depth - 1)),
            14 => format!("set[{}]", self.key(depth - 1)),
            15 => format!("map{{{} : {}}}", self.key(depth - 1), self.key(depth - 1)),
            _ => format!("{{p:{s:?},q:{}::any}}::big", self.key(0)),
        };
        match self.below(3) {
            0 => format!("{text}::any"),
            _ => text,
        }
    }
}

/// `v` as a value of a named type over any.  (The SUP reader drops the name.)
fn name_any(sctx: &superdb::Context, v: Value) -> Value {
    let v = match v {
        v @ Value::Super(..) => v,
        v => {
            let typ = v.typ(sctx);
            Value::Super(superdb::Type::ALL, Box::new(v), typ)
        }
    };
    let any = v.typ(sctx);
    match sctx.lookup_type_named("foo", &any).unwrap() {
        superdb::Type::Named(foo) => Value::Named(foo, Box::new(v)),
        typ => panic!("{typ} isn't named"),
    }
}

impl Rand {
    /// Gives some of the values in the key `v` a named type over any.
    fn name_anys(&mut self, sctx: &superdb::Context, v: &Value) -> Value {
        let v = match v {
            Value::Record(fields) => Value::Record(
                fields
                    .iter()
                    .map(|(name, v)| (name.clone(), self.name_anys(sctx, v)))
                    .collect(),
            ),
            v => v.clone(),
        };
        if self.below(5) > 0 {
            return v;
        }
        name_any(sctx, v)
    }

    /// Rows of the keys whose SUP text is `keys`, some with values in them that
    /// [`Rand::name_anys`] changed.
    fn rows(&mut self, sctx: &superdb::Context, keys: &[String]) -> Vec<Value> {
        let rows: String = keys.iter().map(|k| format!("{{k:{k}}}\n")).collect();
        superdb::sup::Reader::new(sctx, rows.as_bytes())
            .map(|v| v.unwrap_or_else(|e| panic!("{e}: {rows}")))
            .map(|v| {
                let key = self.name_anys(sctx, v.field("k").unwrap());
                Value::record([("k", key)])
            })
            .collect()
    }
}

/// Rows are found by random keys of every kind, nested or not, which the writer
/// sorts by the values in their super values, looked up alone, together, without
/// the key's named type and with ones that it doesn't have.  Each table also has a
/// row with no key.
#[test]
fn lookup_finds_nested_keys() {
    let mut rand = Rand(1);
    let mut missed = Vec::new();
    for t in 0..400 {
        let engine: Arc<dyn Engine> = Arc::new(crate::storage::MockEngine::new());
        let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
        let rctx = Context::new(superdb::Context::new());
        let depth = 1 + rand.below(3);
        let texts: Vec<String> = (0..2 + rand.below(12)).map(|_| rand.key(depth)).collect();
        superdb::sup::parse_value(&rctx.sctx, &format!("{KEY_TYPES} 1")).unwrap();
        let mut vals = rand.rows(&rctx.sctx, &texts);
        vals.push(Value::record([("x", Value::Int64(1))]));
        let order = [Which::Asc, Which::Desc][t % 2];
        let keys = vec![SortKey::new(order, vec!["k".to_string()])];
        let table = root
            .create_table("t", keys, 1 + rand.below(6), 2, None, false)
            .unwrap();
        for vals in vals.rchunks(5) {
            let mut p = VecPuller::new(from_values(&rctx.sctx, vals).into_iter().collect());
            let main = table.open_branch_by_name("main").unwrap();
            main.load(&rctx, &mut p, "", "", "").unwrap();
        }
        let commit = table.lookup_branch_by_name("main").unwrap().commit;
        let keys: Vec<Value> = vals.iter().filter_map(|v| v.field("k").cloned()).collect();
        let bares: Vec<Value> = keys
            .iter()
            .map(|k| match k {
                // The writer sorts 1::foo, where foo is any, after every int, so
                // only a key of type foo finds it.
                Value::Named(_, v) if !matches!(**v, Value::Super(..)) => (**v).clone(),
                k => k.clone(),
            })
            .collect();
        let named: Vec<Value> = keys
            .iter()
            .map(|k| {
                // Values of a named type of a super type sort by their
                // encodings.
                if matches!(k, Value::Super(..)) {
                    return k.clone();
                }
                let typ = k.typ(&rctx.sctx);
                let name = format!("t{}", typ.type_id());
                match rctx.sctx.lookup_type_named(&name, &typ).unwrap() {
                    superdb::Type::Named(typ) => Value::Named(typ, Box::new(k.clone())),
                    typ => panic!("{typ} isn't named"),
                }
            })
            .collect();
        let get = |keys: &[Value]| {
            let lookup = Lookup::new(&rctx, table.clone(), commit, vec!["k".to_string()]);
            let ids = keys.iter().map(|k| lookup.key_id(k));
            let rows = lookup.get(keys).unwrap();
            rows.iter()
                .zip(ids)
                .map(|(r, id)| {
                    r.as_ref()
                        .is_some_and(|r| lookup.key_id(r.field("k").unwrap()) == id)
                })
                .collect::<Vec<bool>>()
        };
        let anys: Vec<Value> = keys
            .iter()
            .map(|k| match k {
                Value::Named(_, v) if matches!(**v, Value::Super(..)) => k.clone(),
                k => name_any(&rctx.sctx, k.clone()),
            })
            .collect();
        let together = get(&keys);
        for (i, key) in keys.iter().enumerate() {
            let alone = get(&keys[i..=i])[0];
            let bare = get(&bares[i..=i])[0];
            let named = get(&named[i..=i])[0];
            let any = get(&anys[i..=i])[0];
            if !(alone && bare && named && any && together[i]) {
                missed.push(format!("{key:?} of {keys:?}"));
            }
        }
    }
    assert!(
        missed.is_empty(),
        "{} missed:\n{}",
        missed.len(),
        missed[..missed.len().min(10)].join("\n")
    );
}

/// Keys looked up together have the objects searched that comparing each of
/// them with each object finds.
#[test]
fn keys_together_are_looked_for_where_each_is() {
    let mut rand = Rand(2);
    let (mut searched, mut skipped) = (0, 0);
    for t in 0..300 {
        let engine: Arc<dyn Engine> = Arc::new(crate::storage::MockEngine::new());
        let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
        let rctx = Context::new(superdb::Context::new());
        let order = [Which::Asc, Which::Desc][t % 2];
        let sort_keys = vec![SortKey::new(order, vec!["k".to_string()])];
        let table = root
            .create_table("t", sort_keys, 0, 2, None, false)
            .unwrap();
        superdb::sup::parse_value(&rctx.sctx, &format!("{KEY_TYPES} 1")).unwrap();
        let mut keys = |n: u64| -> Vec<Value> {
            let mut one = |_| match rand.below(12) {
                0 => "null".to_string(),
                1 => ["<int64>", "<{a:string}>", "<any>"][rand.below(3) as usize].to_string(),
                2 => format!("{:?}::enum(a,b,c)", ["a", "b", "c"][rand.below(3) as usize]),
                // Integers that are equal as floats.
                3 => format!("{{p:{}}}", (1u64 << 53) + rand.below(4)),
                4 => format!("[{}.]", 1u64 << 53),
                5 => format!("[{}]", (1u64 << 53) + rand.below(4)),
                n => rand.key(n % 3),
            };
            let texts: Vec<String> = (0..n).map(&mut one).collect();
            rand.rows(&rctx.sctx, &texts)
        };
        // An object of one or two keys is often apart from the others, and one of
        // many overlaps them.
        for n in [1, 1, 2, 2, 8] {
            let rows = keys(n);
            let mut p = VecPuller::new(from_values(&rctx.sctx, &rows).into_iter().collect());
            let main = table.open_branch_by_name("main").unwrap();
            main.load(&rctx, &mut p, "", "", "").unwrap();
        }
        let commit = table.lookup_branch_by_name("main").unwrap().commit;
        let lookup = Lookup::new(&rctx, table.clone(), commit, vec!["k".to_string()]);
        for n in [1, 2, 4] {
            let rows = keys(n);
            let keys: Vec<&Value> = rows.iter().map(|r| r.field("k").unwrap()).collect();
            let together = lookup.objects_for(keys.iter().copied());
            let mut each = vec![false; together.len()];
            for key in &keys {
                for (e, one) in each.iter_mut().zip(lookup.objects_for([*key])) {
                    *e |= one;
                }
            }
            assert_eq!(together, each, "{keys:?}");
            searched += each.iter().filter(|e| **e).count();
            skipped += each.iter().filter(|e| !**e).count();
        }
    }
    assert!(
        searched > 500 && skipped > 500,
        "{searched} searched, {skipped} skipped"
    );
}

/// A key without bounds in zone maps has every frame read only of the objects
/// whose range it's in.
#[test]
fn keys_out_of_an_objects_range_read_no_frames() {
    let engine: Arc<dyn Engine> = Arc::new(crate::storage::MockEngine::new());
    let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
    let rctx = Context::new(superdb::Context::new());
    let keys = vec![SortKey::new(Which::Asc, vec!["k".to_string()])];
    let table = root.create_table("t", keys, 0, 10, None, false).unwrap();
    let parse = |s: &str| superdb::sup::parse_value(&rctx.sctx, s).unwrap();
    // An object of 10 frames of ints and one of 2 frames of records.
    let ints = (0..100).map(|n| format!("{{k:{n}}}"));
    let records = (0..20).map(|n| format!("{{k:{{a:{n}}}}}"));
    for rows in [ints.collect::<Vec<_>>(), records.collect()] {
        let vals: Vec<Value> = rows.iter().map(|r| parse(r)).collect();
        let mut p = VecPuller::new(from_values(&rctx.sctx, &vals).into_iter().collect());
        let main = table.open_branch_by_name("main").unwrap();
        main.load(&rctx, &mut p, "", "", "").unwrap();
    }
    let commit = table.lookup_branch_by_name("main").unwrap().commit;
    for (keys, found, frames) in [
        (&["5"][..], 1, 1),
        (&["5", "null"], 1, 1),
        (&["5", "true", "<int64>", "none::int64", "{b:1}"], 1, 1),
        (&["5", "95", "{a:7}"], 3, 4),
        (&["null"], 0, 0),
    ] {
        let lookup = Lookup::new(&rctx, table.clone(), commit, vec!["k".to_string()]);
        let vals: Vec<Value> = keys.iter().map(|k| parse(k)).collect();
        let rows = lookup.get(&vals).unwrap();
        assert_eq!(rows.iter().flatten().count(), found, "{keys:?}");
        assert_eq!(lookup.frames_read(), frames, "{keys:?}");
    }
}

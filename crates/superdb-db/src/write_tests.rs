//! Tests of the lake's write path.  Go's only `db` unit test is
//! `TestSortComparator` (db/sortkey_test.go), ported here; the rest check
//! what crates/super/tests/go_write.rs can't reach: cancellation, a
//! failing pre-commit hook, the sorted writer's cuts, and concurrent
//! commits.

use std::sync::Arc;

use superdb::{Context as Sctx, Value};
use superdb_compiler::optimizer::sortkey::{SortKey, SortKeys};
use superdb_dag::{Uuid, Which};
use superdb_runtime::context::Context;
use superdb_runtime::vio::VecPuller;
use superdb_vector::from_values;

use crate::commits::View;
use crate::extent::ValueCompare;
use crate::storage::{Engine, MockEngine, Uri};
use crate::writer::{Writer, compare_values};
use crate::{ErrorKind, Root, Table};

fn lake() -> (MockEngine, Root) {
    let mock = MockEngine::new();
    let engine: Arc<dyn Engine> = Arc::new(mock.clone());
    let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
    (mock, root)
}

fn parse(sctx: &Sctx, s: &str) -> Value {
    superdb::sup::parse_value(sctx, s).unwrap()
}

pub(crate) fn puller(rctx: &Context, vals: &[&str]) -> VecPuller {
    let vals: Vec<Value> = vals.iter().map(|s| parse(&rctx.sctx, s)).collect();
    VecPuller::new(from_values(&rctx.sctx, &vals).into_iter().collect())
}

pub(crate) fn key(order: Which, path: &[&str]) -> SortKeys {
    vec![SortKey::new(
        order,
        path.iter().map(|s| s.to_string()).collect(),
    )]
}

/// The value at `path` in `v`, missing if it has none, as Go's row-based
/// `DottedExpr` with which tables were written gives it (a field of null
/// is null).
fn deref(v: &Value, path: &[&str]) -> Value {
    let mut v = v;
    for f in path {
        if *v.under() == Value::Null {
            return Value::Null;
        }
        match v.under().field(f) {
            Some(x) => v = x,
            None => return Value::Missing,
        }
    }
    v.clone()
}

/// Go's TestSortComparator: a table's sort order, including for values
/// without the sort key, is the order of the comparator Go's lister and
/// spans use (Go's row-based comparator, with which tables were written
/// before), so older objects merge correctly.
#[test]
fn sort_comparator() {
    let rctx = Context::new(Sctx::new());
    let vals: Vec<Value> = [
        "{a:1}",
        "{b:2}",
        "{a:null}",
        r#"{a:"x"}"#,
        "{a:some(3)}",
        "{a:none::int64}",
        "{a:{c:1}}",
        "{a:[1]}",
        "1",
        r#""s""#,
        "{a:2}",
        "{a:1.5}",
        "{a:{c:2},b:1}",
    ]
    .iter()
    .map(|s| parse(&rctx.sctx, s))
    .collect();
    for path in [&["a"][..], &["a", "c"][..]] {
        for order in [Which::Asc, Which::Desc] {
            let keys = key(order, path);
            let sam = ValueCompare::nulls_max(order);
            for a in &vals {
                for b in &vals {
                    let want = sam.compare(&deref(a, path), &deref(b, path));
                    let got = compare_values(&rctx, &keys, a, b);
                    assert_eq!(
                        want,
                        got,
                        "{} vs {} path {path:?} order {order:?}",
                        superdb::sup::format_value(a),
                        superdb::sup::format_value(b)
                    );
                }
            }
        }
    }
}

pub(crate) fn create(root: &Root, keys: SortKeys, object_cap: u64) -> Table {
    root.create_table("t", keys, object_cap, 2, None, false)
        .unwrap()
}

/// The values of the data objects of the branch's tip, by object.
pub(crate) fn objects(table: &Table) -> Vec<(u64, Value, Value)> {
    let tip = table.lookup_branch_by_name("main").unwrap().commit;
    let mut objects = crate::commits::to_objects(&table.snapshot(tip).unwrap().select_all());
    crate::data::sort_objects(&mut objects, table.order());
    objects
        .into_iter()
        .map(|o| (o.count, o.min, o.max))
        .collect()
}

#[test]
fn sorted_writer_cuts_between_keys() {
    let (_, root) = lake();
    let table = create(&root, key(Which::Asc, &["x"]), 3);
    let rctx = Context::new(Sctx::new());
    let mut w = Writer::new_sorted(&rctx, &table);
    // Sorted input in pieces, with runs of equal keys longer than the cap
    // and across pushes.
    for piece in [
        &["{x:1}", "{x:1}"][..],
        &["{x:1}", "{x:1}", "{x:2}"],
        &["{x:3}", "{x:3}", "{x:3}", "{x:4}", "{x:5}"],
        &["{x:5}", "{x:6}"],
    ] {
        let mut p = puller(&rctx, piece);
        superdb_runtime::vio::copy(&mut w, &mut p).unwrap();
    }
    w.close().unwrap();
    let got: Vec<(u64, Value, Value)> = w
        .objects()
        .iter()
        .map(|o| (o.count, o.min.clone(), o.max.clone()))
        .collect();
    let i = Value::Int64;
    assert_eq!(
        got,
        vec![
            (4, i(1), i(1)),
            (4, i(2), i(3)),
            (3, i(4), i(5)),
            (1, i(6), i(6))
        ]
    );
}

#[test]
fn writer_cuts_at_object_cap_and_orders_desc() {
    let (_, root) = lake();
    let table = create(&root, key(Which::Desc, &["x"]), 3);
    let rctx = Context::new(Sctx::new());
    let branch = table.open_branch_by_name("main").unwrap();
    let vals = [
        "{x:1}", "{x:5}", "{x:3}", "{x:null}", "{x:2}", "{y:1}", "{x:4}",
    ];
    for chunk in vals.chunks(2) {
        branch
            .load(&rctx, &mut puller(&rctx, chunk), "", "", "")
            .unwrap();
    }
    let i = Value::Int64;
    // Each load is an object (min, max); nulls (and missing keys) are
    // greatest, so first in descending order.
    assert_eq!(
        objects(&table),
        vec![
            (2, i(3), Value::Null),
            (2, i(2), Value::Null),
            (2, i(1), i(5)),
            (1, i(4), i(4)),
        ]
    );
    // One load of all of them is cut after the push that reaches the cap.
    let (_, root) = lake();
    let table = create(&root, key(Which::Desc, &["x"]), 3);
    let branch = table.open_branch_by_name("main").unwrap();
    let mut w = Writer::new(&rctx, &table);
    for chunk in vals.chunks(2) {
        superdb_runtime::vio::copy(&mut w, &mut puller(&rctx, chunk)).unwrap();
    }
    w.close().unwrap();
    let counts: Vec<u64> = w.objects().iter().map(|o| o.count).collect();
    assert_eq!(counts, vec![4, 3]);
    assert_eq!(w.stats().records_written, 7);
    assert_eq!(w.stats().objects_written, 2);
    drop(branch);
}

#[test]
fn canceled_load_leaves_nothing() {
    let (mock, root) = lake();
    let table = create(&root, key(Which::Asc, &["x"]), 2);
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    rctx.cancel();
    let before = mock.keys();
    let e = branch
        .load(
            &rctx,
            &mut puller(&rctx, &["{x:1}", "{x:2}", "{x:3}"]),
            "",
            "",
            "",
        )
        .unwrap_err();
    assert_eq!(e.to_string(), "context canceled");
    assert_eq!(mock.keys(), before);
    assert_eq!(
        table.lookup_branch_by_name("main").unwrap().commit,
        Uuid::default()
    );
}

#[test]
fn failed_pre_commit_commits_nothing() {
    let (_, root) = lake();
    let table = create(&root, key(Which::Asc, &["x"]), 10);
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    let mut hook = || Err(crate::Error::other("no"));
    let e = branch
        .load_with_pre_commit(
            &rctx,
            &mut puller(&rctx, &["{x:1}"]),
            "",
            "",
            "",
            Some(&mut hook),
        )
        .unwrap_err();
    assert_eq!(e.to_string(), "no");
    assert_eq!(
        table.lookup_branch_by_name("main").unwrap().commit,
        Uuid::default()
    );
    let mut called = 0;
    let mut hook = || {
        called += 1;
        Ok(())
    };
    branch
        .load_with_pre_commit(
            &rctx,
            &mut puller(&rctx, &["{x:1}"]),
            "",
            "",
            "",
            Some(&mut hook),
        )
        .unwrap();
    assert_eq!(called, 1);
    assert_eq!(objects(&table).len(), 1);
}

#[test]
fn concurrent_commits_all_land() {
    let dir = tempfile::tempdir().unwrap();
    let engine: Arc<dyn Engine> = Arc::new(crate::storage::FileSystem::new());
    let uri = Uri::parse(dir.path().to_str().unwrap()).unwrap();
    let root = Root::create(engine.clone(), uri.clone()).unwrap();
    create(&root, key(Which::Asc, &["x"]), 10);
    let (writers, loads) = (4, 5);
    std::thread::scope(|s| {
        for w in 0..writers {
            let (engine, uri) = (engine.clone(), uri.clone());
            s.spawn(move || {
                // Each writer has its own Root, as separate processes do.
                let root = Root::open(engine, uri).unwrap();
                let table = root.open_table(root.table_id("t").unwrap()).unwrap();
                let branch = table.open_branch_by_name("main").unwrap();
                for k in 0..loads {
                    let rctx = Context::new(Sctx::new());
                    let v = format!("{{x:{k},w:{w}}}");
                    branch
                        .load(&rctx, &mut puller(&rctx, &[&v]), "", "", "")
                        .unwrap();
                }
            });
        }
    });
    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
    assert_eq!(objects(&table).len(), writers * loads);
    let tip = table.lookup_branch_by_name("main").unwrap().commit;
    assert_eq!(table.commits().path(tip).unwrap().len(), writers * loads);
}

/// 16 writers, each with its own Root as separate processes have, load
/// 10 times each into one branch.  With 100 tries a load allows (Go
/// allows 10), every load lands in practice; a writer that keeps losing
/// could still use up its tries in principle.
#[test]
fn many_writers_on_one_branch() {
    let dir = tempfile::tempdir().unwrap();
    let engine: Arc<dyn Engine> = Arc::new(crate::storage::FileSystem::new());
    let uri = Uri::parse(dir.path().to_str().unwrap()).unwrap();
    let root = Root::create(engine.clone(), uri.clone()).unwrap();
    create(&root, key(Which::Asc, &["x"]), 10);
    let (writers, loads) = (16, 10);
    let barrier = std::sync::Barrier::new(writers);
    std::thread::scope(|s| {
        for w in 0..writers {
            let (engine, uri, barrier) = (engine.clone(), uri.clone(), &barrier);
            s.spawn(move || {
                let root = Root::open(engine, uri).unwrap();
                let table = root.open_table(root.table_id("t").unwrap()).unwrap();
                let branch = table.open_branch_by_name("main").unwrap();
                barrier.wait();
                for k in 0..loads {
                    let rctx = Context::new(Sctx::new());
                    let v = format!("{{x:{k},w:{w}}}");
                    branch
                        .load(&rctx, &mut puller(&rctx, &[&v]), "", "", "")
                        .unwrap();
                }
            });
        }
    });
    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
    assert_eq!(objects(&table).len(), writers * loads);
    let tip = table.lookup_branch_by_name("main").unwrap().commit;
    assert_eq!(table.commits().path(tip).unwrap().len(), writers * loads);
}

/// An engine on which, each time a writer is about to commit to a
/// branch, another writer's load lands first, so the writer loses every
/// try; `each` runs after each of those loads with their count.
fn starving(mock: &MockEngine, each: impl Fn(usize) + Send + Sync + 'static) -> Arc<dyn Engine> {
    let other = mock.clone();
    let n = std::sync::atomic::AtomicUsize::new(0);
    Arc::new(crate::storage::faulty::Faulty::new(
        Arc::new(mock.clone()),
        move |e, uri, data| {
            let u = uri.to_string();
            if !(u.contains("/branches/") && u.ends_with(".bsup") && !u.contains("snap")) {
                return None;
            }
            let root = Root::open(Arc::new(other.clone()), Uri::parse("/lake").unwrap()).unwrap();
            let table = root.open_table(root.table_id("t").unwrap()).unwrap();
            let branch = table.open_branch_by_name("main").unwrap();
            let rctx = Context::new(Sctx::new());
            branch
                .load(&rctx, &mut puller(&rctx, &["{x:0}"]), "", "", "")
                .unwrap();
            each(n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1);
            Some(e.put_if_not_exists(uri, data))
        },
    ))
}

/// A writer that loses the branch on every try stops after 100 tries
/// with Go's error, and leaves no commit object behind.
#[test]
fn starved_commit_hits_the_limit() {
    let mock = MockEngine::new();
    let root = Root::create(Arc::new(mock.clone()), Uri::parse("/lake").unwrap()).unwrap();
    create(&root, key(Which::Asc, &["x"]), 10);
    let root = Root::open(starving(&mock, |_| {}), Uri::parse("/lake").unwrap()).unwrap();
    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    let e = branch
        .load(&rctx, &mut puller(&rctx, &["{x:1}"]), "", "", "")
        .unwrap_err();
    assert_eq!(
        e.to_string(),
        "branch \"main\": exceeded max update attempts (100) to branch tip: commit failed"
    );
    let root = Root::open(Arc::new(mock), Uri::parse("/lake").unwrap()).unwrap();
    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
    let tip = table.lookup_branch_by_name("main").unwrap().commit;
    let path = table.commits().path(tip).unwrap();
    assert_eq!(path.len(), 100);
    assert_eq!(objects(&table).len(), 100);
}

/// A cancel (Ctrl-C) stops a load that keeps losing the branch, at its
/// next try.
#[test]
fn cancel_stops_a_retrying_load() {
    let mock = MockEngine::new();
    let root = Root::create(Arc::new(mock.clone()), Uri::parse("/lake").unwrap()).unwrap();
    create(&root, key(Which::Asc, &["x"]), 10);
    let rctx = Context::new(Sctx::new());
    let cancel = rctx.clone();
    let root = Root::open(
        starving(&mock, move |n| {
            if n == 5 {
                cancel.cancel();
            }
        }),
        Uri::parse("/lake").unwrap(),
    )
    .unwrap();
    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
    let branch = table.open_branch_by_name("main").unwrap();
    let e = branch
        .load(&rctx, &mut puller(&rctx, &["{x:1}"]), "", "", "")
        .unwrap_err();
    assert_eq!(e.to_string(), "context canceled");
    let root = Root::open(Arc::new(mock), Uri::parse("/lake").unwrap()).unwrap();
    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
    assert_eq!(objects(&table).len(), 5);
}

/// A cancel stops a branch move that the journal store is retrying (an
/// entry a dead writer left empty takes the position each time), rather
/// than after the store's 10 tries.
#[test]
fn cancel_stops_journal_retries() {
    let mock = MockEngine::new();
    let root = Root::create(Arc::new(mock.clone()), Uri::parse("/lake").unwrap()).unwrap();
    create(&root, key(Which::Asc, &["x"]), 10);
    let rctx = Context::new(Sctx::new());
    let cancel = rctx.clone();
    let tries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = tries.clone();
    let engine: Arc<dyn Engine> = Arc::new(crate::storage::faulty::Faulty::new(
        Arc::new(mock.clone()),
        move |e, uri, _| {
            uri.to_string().ends_with("/branches/2.bsup").then(|| {
                let _ = e.put_if_not_exists(uri, b"");
                if counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == 3 {
                    cancel.cancel();
                }
                Err(crate::storage::faulty::exists(uri))
            })
        },
    ));
    let root = Root::open(engine, Uri::parse("/lake").unwrap()).unwrap();
    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
    let branch = table.open_branch_by_name("main").unwrap();
    let e = branch
        .load(&rctx, &mut puller(&rctx, &["{x:1}"]), "", "", "")
        .unwrap_err();
    assert_eq!(e.to_string(), "context canceled");
    assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 3);
}

#[test]
fn empty_branch_writes() {
    let (_, root) = lake();
    let table = create(&root, SortKeys::new(), 10);
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    let id = Uuid([1; 16]);
    // Deleting from, and reverting on, a branch with no commits.
    assert_eq!(
        branch.delete(&rctx, &[id], "", "").unwrap_err().to_string(),
        format!("{id}: commit object not found")
    );
    assert_eq!(
        branch.revert(&rctx, id, "", "").unwrap_err().to_string(),
        format!("commit not found: {id}")
    );
    assert_eq!(
        root.create_table("t", SortKeys::new(), 0, 0, None, false)
            .err()
            .unwrap()
            .kind(),
        ErrorKind::TableExists
    );
}

/// The number of data object files in the lake.
fn data_files(mock: &MockEngine) -> usize {
    mock.keys().iter().filter(|k| k.contains("/data/")).count()
}

/// The values of data object `o`.
fn read_object(table: &Table, o: &crate::data::Object) -> Vec<Value> {
    let mut b = Vec::new();
    std::io::Read::read_to_end(&mut table.open_object(o).unwrap(), &mut b).unwrap();
    let mut r = superdb::bsup::Reader::new(&b[..]);
    let mut vals = Vec::new();
    while let Some(v) = r.next_value().unwrap() {
        vals.push(v);
    }
    vals
}

/// The values of the branch's tip.
pub(crate) fn values(table: &Table, branch: &str) -> Vec<String> {
    let tip = table.lookup_branch_by_name(branch).unwrap().commit;
    let mut objects = crate::commits::to_objects(&table.snapshot(tip).unwrap().select_all());
    crate::data::sort_objects(&mut objects, table.order());
    objects
        .iter()
        .flat_map(|o| read_object(table, o))
        .map(|v| superdb::sup::format_value(&v))
        .collect()
}

/// A query's results, which cancel the query's context on pull(true), as
/// the runtime's queries do.
struct Results {
    puller: VecPuller,
    deleted: Vec<Uuid>,
    ctx: Arc<Context>,
}

impl superdb_runtime::vio::Puller for Results {
    fn pull(&mut self, done: bool) -> superdb_runtime::Result<Option<superdb_vector::Any>> {
        if done {
            self.ctx.cancel();
        }
        self.puller.pull(done)
    }
}

impl crate::compiler::Query for Results {
    fn progress(&self) -> crate::database::Progress {
        Default::default()
    }
}

impl crate::compiler::DeleteQuery for Results {
    fn deletion_set(&self) -> Vec<Uuid> {
        self.deleted.clone()
    }
}

/// A stand-in for the query compiler: a delete query deletes the values
/// with a field `del`, whatever its filter; an object scanner pulls the
/// objects' values in object order; a query pulls nothing.
struct TestCompiler {
    root: Arc<Root>,
    /// Called as each delete query is made.
    on_delete: std::sync::Mutex<Box<dyn FnMut() + Send>>,
}

impl TestCompiler {
    fn new(root: &Arc<Root>) -> TestCompiler {
        TestCompiler {
            root: root.clone(),
            on_delete: std::sync::Mutex::new(Box::new(|| {})),
        }
    }
}

fn vec_puller(rctx: &Context, vals: &[Value]) -> VecPuller {
    VecPuller::new(from_values(&rctx.sctx, vals).into_iter().collect())
}

impl crate::compiler::Compiler for TestCompiler {
    fn new_query(
        &self,
        rctx: &Arc<Context>,
        _: &superdb_compiler::parser::AST,
        _: usize,
    ) -> crate::Result<Box<dyn crate::compiler::Query>> {
        Ok(Box::new(Results {
            puller: VecPuller::new(vec![]),
            deleted: vec![],
            ctx: rctx.clone(),
        }))
    }

    fn new_delete_query(
        &self,
        rctx: &Arc<Context>,
        _: &superdb_compiler::parser::AST,
        head: &crate::dbid::Committish,
    ) -> crate::Result<Box<dyn crate::compiler::DeleteQuery>> {
        (self.on_delete.lock().unwrap())();
        let table = self.root.open_table(crate::dbid::parse_id(&head.table)?)?;
        let commit = crate::dbid::parse_id(&head.branch)?;
        let objects = crate::commits::to_objects(&table.snapshot(commit)?.select_all());
        let (mut keep, mut deleted) = (Vec::new(), Vec::new());
        for o in &objects {
            let vals = read_object(&table, o);
            if vals.iter().any(|v| v.field("del").is_some()) {
                deleted.push(o.id);
                keep.extend(vals.into_iter().filter(|v| v.field("del").is_none()));
            }
        }
        Ok(Box::new(Results {
            puller: vec_puller(rctx, &keep),
            deleted,
            ctx: rctx.clone(),
        }))
    }

    fn new_object_scanner(
        &self,
        rctx: &Arc<Context>,
        table: Uuid,
        objects: &[crate::commits::DataObject],
    ) -> crate::Result<superdb_runtime::vio::BoxPuller> {
        let table = self.root.open_table(table)?;
        let mut objects = crate::commits::to_objects(objects);
        crate::data::sort_objects(&mut objects, table.order());
        let vals: Vec<Value> = objects
            .iter()
            .flat_map(|o| read_object(&table, o))
            .collect();
        Ok(Box::new(vec_puller(rctx, &vals)))
    }
}

fn ast() -> superdb_compiler::parser::AST {
    superdb_compiler::parser::parse_files(&superdb_compiler::srcfiles::plain("del")).unwrap()
}

fn shared_lake() -> (MockEngine, Arc<Root>) {
    let (mock, root) = lake();
    (mock, Arc::new(root))
}

/// The runtime's queries cancel their context on pull(true), so the
/// delete query runs in a context of its own: the writer and the commit
/// in the caller's must survive it.
#[test]
fn delete_where_query_cancels_only_itself() {
    let (mock, root) = shared_lake();
    let table = create(&root, key(Which::Asc, &["x"]), 10);
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    branch
        .load(
            &rctx,
            &mut puller(&rctx, &["{x:1,del:true}", "{x:2}"]),
            "",
            "",
            "",
        )
        .unwrap();
    let c = TestCompiler::new(&root);
    let branch = table.open_branch_by_name("main").unwrap();
    branch.delete_where(&rctx, &c, &ast(), "", "", "").unwrap();
    assert!(rctx.err().is_ok());
    assert_eq!(values(&table, "main"), ["{x:2}"]);
    // The new object and the replaced one, which vacuum removes.
    assert_eq!(data_files(&mock), 2);
}

/// A consumer's pull(true) on query results cancels the query, not the
/// caller's context (Go's CompileQueryForDB makes a context per query).
#[test]
fn query_results_cancel_only_the_query() {
    use crate::database::Database;
    let (_, root) = shared_lake();
    let db = crate::api::Local::from_root(root, &|r| Arc::new(TestCompiler::new(r)));
    let ctx = Context::new(Sctx::new());
    let mut r = db
        .query(&ctx, &superdb_compiler::srcfiles::plain("values 1"))
        .unwrap();
    let _ = r.pull(true);
    assert!(ctx.err().is_ok());
}

/// Each retry of a delete-where writes its objects anew; those of the
/// earlier attempts are removed (Go leaves them, port/DIVERGENCES.md).
#[test]
fn delete_where_retries_leave_no_orphans() {
    let (mock, root) = shared_lake();
    let table = create(&root, key(Which::Asc, &["x"]), 10);
    let rctx = Context::new(Sctx::new());
    table
        .open_branch_by_name("main")
        .unwrap()
        .load(
            &rctx,
            &mut puller(&rctx, &["{x:1,del:true}", "{x:2}"]),
            "",
            "",
            "",
        )
        .unwrap();
    let c = TestCompiler::new(&root);
    // Move the tip under the first three attempts.
    let (racer, mut n) = (root.clone(), 0);
    *c.on_delete.lock().unwrap() = Box::new(move || {
        if n < 3 {
            n += 1;
            let rctx = Context::new(Sctx::new());
            let t = racer.open_table(racer.table_id("t").unwrap()).unwrap();
            let v = format!("{{x:{}}}", 10 + n);
            t.open_branch_by_name("main")
                .unwrap()
                .load(&rctx, &mut puller(&rctx, &[&v]), "", "", "")
                .unwrap();
        }
    });
    let id = table
        .open_branch_by_name("main")
        .unwrap()
        .delete_where(&rctx, &c, &ast(), "", "", "")
        .unwrap();
    let commit = table.commits().get(id).unwrap();
    let crate::commits::Action::Commit(cm) = &commit.actions[0] else {
        panic!("no commit action")
    };
    assert_eq!(cm.retries, 3);
    assert_eq!(
        values(&table, "main"),
        ["{x:2}", "{x:11}", "{x:12}", "{x:13}"]
    );
    // Main's objects plus the replaced one, which vacuum removes.
    assert_eq!(data_files(&mock), 5);
}

/// The objects a load writes before it fails are removed (Go leaves
/// them, port/DIVERGENCES.md).
#[test]
fn failed_loads_leave_no_files() {
    let (mock, root) = shared_lake();
    let typ = superdb::sup::parse_type(&Sctx::new(), "{x:int64}").unwrap();
    let table = root
        .create_table("t", key(Which::Asc, &["x"]), 1, 2, Some(&typ), false)
        .unwrap();
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    // One vector per value, so the writer cuts an object (object cap 1)
    // before the failure.
    let vecs = |vals: &[&str]| {
        let vecs: Vec<_> = vals
            .iter()
            .map(|s| from_values(&rctx.sctx, &[parse(&rctx.sctx, s)]).unwrap())
            .collect();
        VecPuller::new(vecs)
    };
    // A value that can't be cast to the table's type.
    let e = branch
        .load(
            &rctx,
            &mut vecs(&["{x:1}", "{x:2}", "{x:\"a\"}"]),
            "",
            "",
            "",
        )
        .unwrap_err();
    assert!(e.to_string().contains("cannot be cast"), "{e}");
    assert_eq!(data_files(&mock), 0);
    // A failing pre-commit hook.
    let mut hook = || Err(crate::Error::other("no"));
    branch
        .load_with_pre_commit(
            &rctx,
            &mut vecs(&["{x:1}", "{x:2}"]),
            "",
            "",
            "",
            Some(&mut hook),
        )
        .unwrap_err();
    assert_eq!(data_files(&mock), 0);
    // A cancellation midway.
    struct CancelAfter(VecPuller, Arc<Context>, usize);
    impl superdb_runtime::vio::Puller for CancelAfter {
        fn pull(&mut self, done: bool) -> superdb_runtime::Result<Option<superdb_vector::Any>> {
            if self.2 == 0 {
                self.1.cancel();
            }
            self.2 = self.2.saturating_sub(1);
            self.0.pull(done)
        }
    }
    let mut r = CancelAfter(vecs(&["{x:1}", "{x:2}", "{x:3}"]), rctx.clone(), 2);
    let e = branch.load(&rctx, &mut r, "", "", "").unwrap_err();
    assert_eq!(e.to_string(), "context canceled");
    assert_eq!(data_files(&mock), 0);
}

/// The objects of a compaction whose commit fails are removed.
#[test]
fn failed_compact_leaves_no_files() {
    let (mock, root) = shared_lake();
    let table = create(&root, key(Which::Asc, &["x"]), 10);
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    for v in ["{x:1}", "{x:2}"] {
        branch
            .load(&rctx, &mut puller(&rctx, &[v]), "", "", "")
            .unwrap();
    }
    let ids: Vec<Uuid> = objects_of(&table).iter().map(|o| o.id).collect();
    mock.fail_when(|op, uri| {
        (op == crate::storage::Op::Put && uri.to_string().contains("/commits/"))
            .then(|| crate::Error::other("no commits"))
    });
    let c = TestCompiler::new(&root);
    let branch = table.open_branch_by_name("main").unwrap();
    branch.compact(&rctx, &c, &ids, "", "", "").unwrap_err();
    assert_eq!(data_files(&mock), 2);
}

fn objects_of(table: &Table) -> Vec<crate::data::Object> {
    let tip = table.lookup_branch_by_name("main").unwrap().commit;
    let mut objects = crate::commits::to_objects(&table.snapshot(tip).unwrap().select_all());
    crate::data::sort_objects(&mut objects, table.order());
    objects
}

fn message(table: &Table, commit: Uuid) -> String {
    let o = table.commits().get(commit).unwrap();
    let crate::commits::Action::Commit(c) = &o.actions[0] else {
        panic!("no commit action")
    };
    c.message.clone()
}

/// Go's compact ignores a repeated object ID.
#[test]
fn compact_ignores_repeated_ids() {
    let (_, root) = shared_lake();
    let table = create(&root, key(Which::Asc, &["x"]), 10);
    let rctx = Context::new(Sctx::new());
    for v in ["{x:1}", "{x:2}"] {
        table
            .open_branch_by_name("main")
            .unwrap()
            .load(&rctx, &mut puller(&rctx, &[v]), "", "", "")
            .unwrap();
    }
    let ids: Vec<Uuid> = objects_of(&table).iter().map(|o| o.id).collect();
    let c = TestCompiler::new(&root);
    let compact = |ids: &[Uuid]| {
        table
            .open_branch_by_name("main")
            .unwrap()
            .compact(&rctx, &c, ids, "", "", "")
            .unwrap()
    };
    compact(&[ids[0], ids[0], ids[1]]);
    assert_eq!(objects(&table).len(), 1);
    assert_eq!(values(&table, "main"), ["{x:1}", "{x:2}"]);
    let id = objects_of(&table)[0].id;
    let commit = compact(&[id, id]);
    assert!(message(&table, commit).starts_with("compacted 1 object\n"));
    assert_eq!(values(&table, "main"), ["{x:1}", "{x:2}"]);
}

/// Deleting an object twice in one command deletes it once, and the
/// commit message says so.
#[test]
fn delete_repeated_id_once() {
    let (_, root) = shared_lake();
    let table = create(&root, key(Which::Asc, &["x"]), 10);
    let rctx = Context::new(Sctx::new());
    let branch = table.open_branch_by_name("main").unwrap();
    branch
        .load(&rctx, &mut puller(&rctx, &["{x:1}"]), "", "", "")
        .unwrap();
    let id = objects_of(&table)[0].id;
    let commit = table
        .open_branch_by_name("main")
        .unwrap()
        .delete(&rctx, &[id, id], "", "")
        .unwrap();
    let m = message(&table, commit);
    assert!(m.starts_with("deleted 1 data object\n\n"), "{m}");
    assert_eq!(m.matches(&id.to_string()).count(), 1, "{m}");
}

/// Vacuum keeps the objects another branch's tip holds (Go deletes them,
/// port/DIVERGENCES.md).
#[test]
fn vacuum_keeps_objects_of_other_branches() {
    let (_, root) = shared_lake();
    let table = create(&root, key(Which::Asc, &["x"]), 10);
    let rctx = Context::new(Sctx::new());
    table
        .open_branch_by_name("main")
        .unwrap()
        .load(&rctx, &mut puller(&rctx, &["{x:1}"]), "", "", "")
        .unwrap();
    let tip = table.lookup_branch_by_name("main").unwrap().commit;
    root.create_branch(table.id(), "child", tip).unwrap();
    let id = objects_of(&table)[0].id;
    let tip = table
        .open_branch_by_name("main")
        .unwrap()
        .delete(&rctx, &[id], "", "")
        .unwrap();
    assert_eq!(table.vacuum(tip, true).unwrap(), Vec::<Uuid>::new());
    assert_eq!(table.vacuum(tip, false).unwrap(), Vec::<Uuid>::new());
    assert_eq!(values(&table, "child"), ["{x:1}"]);
    // Once the child lets go of it, vacuum deletes it.
    root.remove_branch(table.id(), "child").unwrap();
    assert_eq!(table.vacuum(tip, false).unwrap(), vec![id]);
}

/// A lake whose every put-if-not-exists lands but reports
/// [`ErrorKind::Exists`], as the S3 client's retry of a put whose response
/// was lost does: the lake, its table and loads are made once each.
#[test]
fn lost_put_responses() {
    let mock = MockEngine::new();
    let engine: Arc<dyn Engine> = Arc::new(crate::storage::faulty::Faulty::losing(
        Arc::new(mock.clone()),
        |_| true,
    ));
    let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
    let table = create(&root, key(Which::Asc, &["x"]), 10);
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    for v in ["{x:1}", "{x:2}"] {
        branch
            .load(&rctx, &mut puller(&rctx, &[v]), "", "", "")
            .unwrap();
    }
    assert_eq!(values(&table, "main"), ["{x:1}", "{x:2}"]);
    let tip = table.lookup_branch_by_name("main").unwrap().commit;
    assert_eq!(table.commits().path(tip).unwrap().len(), 2);
}

/// A load whose branch entry lands but whose write's outcome is unknown
/// (the read back fails) checks the branch: its tip is the load's commit,
/// so the load succeeded, and its commit object stays.
#[test]
fn uncertain_branch_move() {
    let mock = MockEngine::new();
    let entry = |u: &Uri| u.to_string().ends_with("/branches/2.bsup");
    let engine: Arc<dyn Engine> = Arc::new(
        crate::storage::faulty::Faulty::losing(Arc::new(mock.clone()), entry)
            .failing_gets(crate::storage::faulty::fail_reads(1, entry)),
    );
    let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
    let table = create(&root, key(Which::Asc, &["x"]), 10);
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    let commit = branch
        .load(&rctx, &mut puller(&rctx, &["{x:1}"]), "", "", "")
        .unwrap();
    assert_eq!(table.lookup_branch_by_name("main").unwrap().commit, commit);
    assert_eq!(values(&table, "main"), ["{x:1}"]);
}

/// A table create whose tables-journal entry lands but whose outcome is
/// unknown (the read back fails) finds the table in the journal: the
/// create succeeds and its storage stays.
#[test]
fn uncertain_table_create() {
    let mock = MockEngine::new();
    let tables_entry = |u: &Uri| u.to_string().ends_with("/tables/1.bsup");
    let engine: Arc<dyn Engine> = Arc::new(
        crate::storage::faulty::Faulty::losing(Arc::new(mock.clone()), tables_entry)
            .failing_gets(crate::storage::faulty::fail_reads(1, tables_entry)),
    );
    let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
    let table = create(&root, key(Which::Asc, &["x"]), 10);
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    branch
        .load(&rctx, &mut puller(&rctx, &["{x:1}"]), "", "", "")
        .unwrap();
    let root = Root::open(Arc::new(mock), Uri::parse("/lake").unwrap()).unwrap();
    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
    assert_eq!(values(&table, "main"), ["{x:1}"]);
}

/// A load whose branch entry lands, whose read back fails and whose check
/// of the branch fails too, can't tell: it fails, but removes nothing, so
/// the branch, which has the commit, still reads it.
#[test]
fn uncertain_branch_move_keeps_data() {
    let mock = MockEngine::new();
    let entry = |u: &Uri| u.to_string().ends_with("/branches/2.bsup");
    let engine: Arc<dyn Engine> = Arc::new(
        crate::storage::faulty::Faulty::losing(Arc::new(mock.clone()), entry)
            .failing_gets(crate::storage::faulty::fail_reads(2, entry)),
    );
    let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
    let table = create(&root, key(Which::Asc, &["x"]), 10);
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    let e = branch
        .load(&rctx, &mut puller(&rctx, &["{x:1}"]), "", "", "")
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Uncertain, "{e}");
    let root = Root::open(Arc::new(mock), Uri::parse("/lake").unwrap()).unwrap();
    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
    assert_eq!(values(&table, "main"), ["{x:1}"]);
}

/// A load whose branch entry lands and whose read back fails, while
/// another writer moves the branch past its commit, finds its commit in
/// the branch's history: it succeeded, and both commits' data stays.
#[test]
fn uncertain_branch_move_past() {
    let mock = MockEngine::new();
    let entry = |u: &Uri| u.to_string().ends_with("/branches/2.bsup");
    let other = mock.clone();
    let engine: Arc<dyn Engine> = Arc::new(
        crate::storage::faulty::Faulty::new(Arc::new(mock.clone()), move |e, uri, data| {
            entry(uri).then(|| {
                e.put_if_not_exists(uri, data)?;
                // Another process loads on top of the landed commit.
                let root =
                    Root::open(Arc::new(other.clone()), Uri::parse("/lake").unwrap()).unwrap();
                let table = root.open_table(root.table_id("t").unwrap()).unwrap();
                let branch = table.open_branch_by_name("main").unwrap();
                let rctx = Context::new(Sctx::new());
                branch
                    .load(&rctx, &mut puller(&rctx, &["{x:2}"]), "", "", "")
                    .unwrap();
                Err(crate::storage::faulty::exists(uri))
            })
        })
        .failing_gets(crate::storage::faulty::fail_reads(1, entry)),
    );
    let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
    let table = create(&root, key(Which::Asc, &["x"]), 10);
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    branch
        .load(&rctx, &mut puller(&rctx, &["{x:1}"]), "", "", "")
        .unwrap();
    let root = Root::open(Arc::new(mock), Uri::parse("/lake").unwrap()).unwrap();
    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
    assert_eq!(values(&table, "main"), ["{x:1}", "{x:2}"]);
}

/// A load whose branch entry lands though its response is lost, after
/// which another process loads on top and moves the branches journal's
/// tail past both entries, can't tell from the journal that its entry was
/// its own (the read back finds it gone below the tail), so it retries;
/// the branch's history then shows its commit, which it keeps: the load
/// succeeded, once.
#[test]
fn lost_response_then_tail_move() {
    let mock = MockEngine::new();
    let other = mock.clone();
    let once = std::sync::atomic::AtomicBool::new(true);
    let engine: Arc<dyn Engine> = Arc::new(crate::storage::faulty::Faulty::new(
        Arc::new(mock.clone()),
        move |e, uri, data| {
            (uri.to_string().ends_with("/branches/2.bsup")
                && once.swap(false, std::sync::atomic::Ordering::SeqCst))
            .then(|| {
                e.put_if_not_exists(uri, data)?;
                let root =
                    Root::open(Arc::new(other.clone()), Uri::parse("/lake").unwrap()).unwrap();
                let table = root.open_table(root.table_id("t").unwrap()).unwrap();
                let branch = table.open_branch_by_name("main").unwrap();
                let rctx = Context::new(Sctx::new());
                branch
                    .load(&rctx, &mut puller(&rctx, &["{x:2}"]), "", "", "")
                    .unwrap();
                table.branches().truncate_history(3).unwrap();
                Err(crate::storage::faulty::exists(uri))
            })
        },
    ));
    let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
    let table = create(&root, key(Which::Asc, &["x"]), 10);
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    branch
        .load(&rctx, &mut puller(&rctx, &["{x:1}"]), "", "", "")
        .unwrap();
    let root = Root::open(Arc::new(mock), Uri::parse("/lake").unwrap()).unwrap();
    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
    assert_eq!(values(&table, "main"), ["{x:1}", "{x:2}"]);
}

/// The check of an uncertain branch move reads only the commits made
/// since the load's parent, not the branch's whole history (one request
/// per commit on S3).
#[test]
fn uncertain_branch_move_reads_new_commits_only() {
    let mock = MockEngine::new();
    {
        let root = Root::create(Arc::new(mock.clone()), Uri::parse("/lake").unwrap()).unwrap();
        let table = create(&root, key(Which::Asc, &["x"]), 10);
        let branch = table.open_branch_by_name("main").unwrap();
        let rctx = Context::new(Sctx::new());
        for i in 0..20 {
            branch
                .load(
                    &rctx,
                    &mut puller(&rctx, &[&format!("{{x:{i}}}")]),
                    "",
                    "",
                    "",
                )
                .unwrap();
        }
    }
    let entry = |u: &Uri| u.to_string().ends_with("/branches/22.bsup");
    let other = mock.clone();
    let engine: Arc<dyn Engine> = Arc::new(
        crate::storage::faulty::Faulty::new(Arc::new(mock.clone()), move |e, uri, data| {
            entry(uri).then(|| {
                e.put_if_not_exists(uri, data)?;
                let root =
                    Root::open(Arc::new(other.clone()), Uri::parse("/lake").unwrap()).unwrap();
                let table = root.open_table(root.table_id("t").unwrap()).unwrap();
                let branch = table.open_branch_by_name("main").unwrap();
                let rctx = Context::new(Sctx::new());
                branch
                    .load(&rctx, &mut puller(&rctx, &["{x:99}"]), "", "", "")
                    .unwrap();
                Err(crate::storage::faulty::exists(uri))
            })
        })
        .failing_gets(crate::storage::faulty::fail_reads(1, entry)),
    );
    let root = Root::open(engine, Uri::parse("/lake").unwrap()).unwrap();
    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    let n = mock.calls().len();
    branch
        .load(&rctx, &mut puller(&rctx, &["{x:100}"]), "", "", "")
        .unwrap();
    let commit_reads = mock.calls()[n..]
        .iter()
        .filter(|(op, u)| {
            *op == crate::storage::Op::Get && u.contains("/commits/") && !u.contains(".snap.")
        })
        .count();
    assert!(commit_reads <= 4, "{commit_reads} commit objects read");
}

/// A load whose branch entry lands though its response is lost, and is
/// folded into the base by a move of the tail, and which is then canceled
/// while its journal store retries, keeps its commit: the branch has it.
#[test]
fn cancel_after_folded_branch_move() {
    let mock = MockEngine::new();
    let other = mock.clone();
    let rctx = Context::new(Sctx::new());
    let cancel = rctx.clone();
    let once = std::sync::atomic::AtomicBool::new(true);
    let engine: Arc<dyn Engine> = Arc::new(crate::storage::faulty::Faulty::new(
        Arc::new(mock.clone()),
        move |e, uri, data| {
            (uri.to_string().ends_with("/branches/2.bsup")
                && once.swap(false, std::sync::atomic::Ordering::SeqCst))
            .then(|| {
                e.put_if_not_exists(uri, data)?;
                // Another process makes a branch and moves the branches
                // journal's tail past the load's entry.
                let root =
                    Root::open(Arc::new(other.clone()), Uri::parse("/lake").unwrap()).unwrap();
                let id = root.table_id("t").unwrap();
                let table = root.open_table(id).unwrap();
                let tip = table.lookup_branch_by_name("main").unwrap().commit;
                root.create_branch(id, "dev", tip).unwrap();
                table.branches().truncate_history(3).unwrap();
                cancel.cancel();
                Err(crate::storage::faulty::exists(uri))
            })
        },
    ));
    let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
    let table = create(&root, key(Which::Asc, &["x"]), 10);
    let branch = table.open_branch_by_name("main").unwrap();
    let _ = branch.load(&rctx, &mut puller(&rctx, &["{x:1}"]), "", "", "");
    let root = Root::open(Arc::new(mock), Uri::parse("/lake").unwrap()).unwrap();
    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
    assert_eq!(values(&table, "main"), ["{x:1}"]);
}

/// A drops t; just before A's put, B renames t to u, commits `more`
/// entries and moves the tables journal's tail to its head.  Within
/// `LAG` of the tail, A's put finds its position taken and the drop
/// fails: t's gone.  Further, the move deleted A's position, A's entry
/// lands where no reader looks, and the drop is uncertain (t's name is
/// gone either way).  Either way, u's storage stays.
#[test]
fn drop_that_never_happened_keeps_renamed_table() {
    use crate::journal::LAG;
    for (more, kind) in [
        (3, ErrorKind::TableNotFound),
        (LAG as usize + 2, ErrorKind::Uncertain),
    ] {
        let mock = MockEngine::new();
        let other = mock.clone();
        let once = std::sync::atomic::AtomicBool::new(true);
        let engine: Arc<dyn Engine> = Arc::new(crate::storage::faulty::Faulty::new(
            Arc::new(mock.clone()),
            move |_, uri, _| {
                if uri.to_string() == "/lake/tables/2.bsup"
                    && once.swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    let b =
                        Root::open(Arc::new(other.clone()), Uri::parse("/lake").unwrap()).unwrap();
                    let id = b.table_id("t").unwrap();
                    b.rename_table(id, "u").unwrap();
                    for i in 0..more {
                        let name = if i % 2 == 0 { "v" } else { "u" };
                        b.rename_table(id, name).unwrap();
                    }
                    if more % 2 == 1 {
                        b.rename_table(id, "u").unwrap();
                    }
                    let head = b.tables().journal().journal().read_head().unwrap();
                    b.tables().journal().move_tail(head).unwrap();
                }
                None
            },
        ));
        let a = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
        let id = create(&a, key(Which::Asc, &["x"]), 10).id();
        let e = a.remove_table(id).unwrap_err();
        assert_eq!(e.kind(), kind, "{e}");
        let b = Root::open(Arc::new(mock), Uri::parse("/lake").unwrap()).unwrap();
        let u = b.open_table(b.table_id("u").unwrap()).unwrap();
        assert_eq!(values(&u, "main"), Vec::<String>::new());
    }
}

/// A create whose tables entry lands, after which another writer commits
/// more than `LAG` entries and moves the tail past it (so the create
/// can't tell it committed), and whose next reads of the tables journal
/// fail, doesn't remove the table's storage: it's uncertain, and the
/// table is in the journal and opens.
#[test]
fn folded_create_with_failed_reads_keeps_storage() {
    use crate::journal::LAG;
    let mock = MockEngine::new();
    let other = mock.clone();
    let once = std::sync::atomic::AtomicBool::new(true);
    let failing = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let arm = failing.clone();
    let engine: Arc<dyn Engine> = Arc::new(
        crate::storage::faulty::Faulty::new(Arc::new(mock.clone()), move |e, uri, data| {
            (uri.to_string() == "/lake/tables/1.bsup"
                && once.swap(false, std::sync::atomic::Ordering::SeqCst))
            .then(|| {
                e.put_if_not_exists(uri, data)?;
                let b = Root::open(Arc::new(other.clone()), Uri::parse("/lake").unwrap()).unwrap();
                let x = b
                    .create_table("x", key(Which::Asc, &["x"]), 10, 2, None, false)
                    .unwrap()
                    .id();
                for i in 0..=LAG {
                    b.rename_table(x, if i % 2 == 0 { "y" } else { "x" })
                        .unwrap();
                }
                let head = b.tables().journal().journal().read_head().unwrap();
                b.tables().journal().move_tail(head).unwrap();
                arm.store(2, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
        })
        .failing_gets(move |_, uri| {
            (uri.to_string() == "/lake/tables/HEAD"
                && failing
                    .try_update(
                        std::sync::atomic::Ordering::SeqCst,
                        std::sync::atomic::Ordering::SeqCst,
                        |n| n.checked_sub(1),
                    )
                    .is_ok())
            .then(|| crate::Error::other("connection reset by peer"))
        }),
    );
    let a = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
    let Err(e) = a.create_table("t", key(Which::Asc, &["x"]), 10, 2, None, false) else {
        panic!("created");
    };
    assert_eq!(e.kind(), ErrorKind::Uncertain, "{e}");
    let b = Root::open(Arc::new(mock), Uri::parse("/lake").unwrap()).unwrap();
    let t = b.open_table(b.table_id("t").unwrap()).unwrap();
    assert_eq!(values(&t, "main"), Vec::<String>::new());
}

/// A load whose branch move fails (here, reading the branches journal
/// fails once its commit object is written) and whose check of the
/// branch's history fails too can't tell whether it committed: it's
/// uncertain and keeps its data objects (it used to remove them on the
/// move's error).
#[test]
fn unknown_history_keeps_load_objects() {
    let mock = MockEngine::new();
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let arm = failing.clone();
    let engine: Arc<dyn Engine> = Arc::new(
        crate::storage::faulty::Faulty::new(Arc::new(mock.clone()), |_, _, _| None)
            .failing_writes(move |uri| {
                if uri.to_string().contains("/commits/") {
                    arm.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                None
            })
            .failing_gets(move |_, uri| {
                (failing.load(std::sync::atomic::Ordering::SeqCst)
                    && uri.to_string().contains("/branches/"))
                .then(|| crate::Error::other("connection reset by peer"))
            }),
    );
    let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
    let table = create(&root, key(Which::Asc, &["x"]), 10);
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    let e = branch
        .load(&rctx, &mut puller(&rctx, &["{x:1}"]), "", "", "")
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Uncertain, "{e}");
    assert!(
        e.to_string()
            .ends_with("whether the commit landed can't be told (connection reset by peer): check the branch before trying again"),
        "{e}"
    );
    assert_eq!(data_files(&mock), 1);
}

/// A create that fails partway through making the table's storage (its
/// branches journal's `TAIL` write fails after `HEAD`) leaves nothing.
#[test]
fn failed_create_leaves_no_storage() {
    let mock = MockEngine::new();
    let engine: Arc<dyn Engine> = Arc::new(
        crate::storage::faulty::Faulty::new(Arc::new(mock.clone()), |_, _, _| None).failing_writes(
            |u| {
                u.to_string()
                    .ends_with("/branches/TAIL")
                    .then(|| crate::Error::other("connection reset by peer"))
            },
        ),
    );
    let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
    let Err(e) = root.create_table("t", key(Which::Asc, &["x"]), 10, 2, None, false) else {
        panic!("created");
    };
    assert_eq!(e.to_string(), "connection reset by peer");
    let left: Vec<_> = mock
        .keys()
        .into_iter()
        .filter(|k| !k.starts_with("/lake/tables/") && k != "/lake/superdb.bsup")
        .collect();
    assert_eq!(left, Vec::<String>::new());
}

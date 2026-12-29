//! Tests of the lake's read path.  Go has no unit tests for it (db/'s
//! only test is the writer's sort comparator, for P4-3b); these check what
//! the CLI, meta queries and compiler rely on.

use std::sync::Arc;

use superdb::{Context, Value};
use superdb_compiler::optimizer::sortkey::SortKey;
use superdb_dag::{CommitMetaScan, DBMetaScan, ListerScan, Op, TableScan, Uuid, Which};

use super::*;
use crate::commits::{self, View};
use crate::journal::Entry;
use crate::storage::{self, MockEngine, Op as EngineOp};
use crate::table::{BRANCHES_TAG, BranchTip};
use crate::{ErrorKind, data};

fn lake() -> (MockEngine, Arc<dyn Engine>, Uri) {
    let mock = MockEngine::new();
    let engine: Arc<dyn Engine> = Arc::new(mock.clone());
    (mock, engine, Uri::parse("/lake").unwrap())
}

/// Makes table `name` as Go's `CreateTable` lays it out: a branches
/// journal with `main` at the nil commit, then the tables entry.
fn add_table(root: &Root, name: &str, keys: SortKeys) -> tables::Config {
    let config = tables::Config::new(name, keys, 0, 0);
    let store = branches::Store::create(
        root.engine().clone(),
        config.path(root.path()).join(BRANCHES_TAG),
    )
    .unwrap();
    store
        .add(branches::Config::new("main", Uuid::default()))
        .unwrap();
    root.tables().add(config.clone()).unwrap();
    config
}

fn object(n: u8, min: i64, max: i64) -> data::Object {
    data::Object {
        id: Uuid([n; 16]),
        typ: Some(superdb::Type::INT64),
        min: Value::Int64(min),
        max: Value::Int64(max),
        count: 2,
        size: 10,
    }
}

/// Commits `objects` to `branch` of `table` and moves the branch there.
fn commit(table: &Table, branch: &str, objects: &[data::Object]) -> Uuid {
    let tip = table.lookup_branch_by_name(branch).unwrap();
    let o = commits::Object::new_adds(tip.commit, 0, "me", "msg", Value::Null, objects);
    table.commits().put(&o).unwrap();
    table
        .branches()
        .update(branches::Config::new(branch, o.commit), None)
        .unwrap();
    o.commit
}

fn sup(v: &Value) -> String {
    superdb::sup::format_value(v)
}

#[test]
fn open_and_create() {
    let (_, engine, path) = lake();
    let e = Root::open(engine.clone(), path.clone()).err().unwrap();
    assert_eq!(e.kind(), ErrorKind::DatabaseNotExist);
    assert_eq!(e.to_string(), "/lake: database does not exist");
    let root = Root::create_or_open(engine.clone(), path.clone()).unwrap();
    assert!(root.list_tables().unwrap().is_empty());
    let e = Root::create(engine.clone(), path.clone()).err().unwrap();
    assert_eq!(e.kind(), ErrorKind::DatabaseExists);
    assert_eq!(e.to_string(), "/lake: database already exists");
    Root::open(engine.clone(), path.clone()).unwrap();
    Root::create_or_open(engine, path).unwrap();
}

/// Creating a lake over one with a bad magic file fails with the magic
/// file's error and leaves the tables journal alone (Go rewrites it,
/// losing every table; port/DIVERGENCES.md).
#[test]
fn create_over_bad_magic() {
    let (_, engine, path) = lake();
    let root = Root::create(engine.clone(), path.clone()).unwrap();
    add_table(&root, "t", SortKeys::new());
    let magic_file = path.join(magic::MAGIC_FILE);
    let good = storage::get(&*engine, &magic_file).unwrap();
    let sctx = Context::new();
    let bad: Vec<Value> =
        superdb::sup::Reader::new(&sctx, "{magic:\"SUPERDB\",version:7}".as_bytes())
            .collect::<superdb::Result<_>>()
            .unwrap();
    for b in [Vec::new(), journal::to_bsup(&bad).unwrap()] {
        storage::put(&*engine, &magic_file, &b).unwrap();
        let want = Root::open(engine.clone(), path.clone()).err().unwrap();
        let e = Root::create(engine.clone(), path.clone()).err().unwrap();
        assert_eq!(e, want);
        assert_eq!(
            Root::create_or_open(engine.clone(), path.clone())
                .err()
                .unwrap(),
            want
        );
    }
    storage::put(&*engine, &magic_file, &good).unwrap();
    let names: Vec<_> = Root::open(engine, path)
        .unwrap()
        .list_tables()
        .unwrap()
        .into_iter()
        .map(|c| c.name)
        .collect();
    assert_eq!(names, ["t"]);
}

/// A bad magic file or a missing tables journal is Go's error, not "does
/// not exist".
#[test]
fn open_bad_lakes() {
    let (mock, engine, path) = lake();
    Root::create(engine.clone(), path.clone()).unwrap();
    let magic_file = path.join(magic::MAGIC_FILE);
    let good = storage::get(&*engine, &magic_file).unwrap();
    storage::put(&*engine, &magic_file, b"").unwrap();
    let e = Root::open(engine.clone(), path.clone()).err().unwrap();
    assert_eq!(e.to_string(), "corrupt database version file: no value");
    storage::put(&*engine, &magic_file, &good).unwrap();
    for k in mock.keys() {
        if k.contains("/tables/") {
            engine.delete(&Uri::parse(&k).unwrap()).unwrap();
        }
    }
    // Go's journal says so without fs.ErrNotExist.
    let e = Root::open(engine, path).err().unwrap();
    assert_eq!(e.to_string(), "/lake/tables: no such journal");
}

#[test]
fn tables_and_branches() {
    let (_, engine, path) = lake();
    let root = Root::create(engine, path).unwrap();
    let t1 = add_table(
        &root,
        "t1",
        vec![SortKey::new(Which::Desc, vec!["ts".into()])],
    );
    let t2 = add_table(&root, "t2", SortKeys::new());
    let names: Vec<_> = root
        .list_tables()
        .unwrap()
        .into_iter()
        .map(|c| c.name)
        .collect();
    assert_eq!(names, ["t1", "t2"]);

    assert_eq!(root.table_id("t1").unwrap(), t1.id);
    let e = root.table_id("nope").unwrap_err();
    assert_eq!(
        (e.kind(), e.to_string().as_str()),
        (ErrorKind::TableNotFound, "nope: table not found")
    );
    assert_eq!(
        root.table_id("").unwrap_err().to_string(),
        "no table name given"
    );
    let missing = Uuid([7; 16]);
    let e = root.open_table(missing).err().unwrap();
    assert_eq!(e.kind(), ErrorKind::TableNotFound);
    assert_eq!(e.to_string(), format!("{missing}: table not found"));

    let table = root.open_table(t1.id).unwrap();
    assert_eq!((table.name(), table.order()), ("t1", Which::Desc));
    assert_eq!(root.open_table(t2.id).unwrap().order(), Which::Asc);
    assert_eq!(table.path(), &root.path().join(&t1.id.to_string()));
    assert_eq!(table.data_path(), &table.path().join("data"));
    assert_eq!(root.commit_object(t1.id, "main").unwrap(), Uuid::default());
    let e = root.commit_object(t1.id, "dev").unwrap_err();
    assert_eq!(
        (e.kind(), e.to_string().as_str()),
        (ErrorKind::BranchNotFound, "\"dev\": branch not found")
    );
    let e = table.open_branch_by_name("dev").err().unwrap();
    assert_eq!(e.kind(), ErrorKind::BranchNotFound);
    let main = table.open_branch_by_name("main").unwrap();
    assert_eq!((main.name(), main.commit()), ("main", Uuid::default()));
    assert_eq!(main.table().id(), t1.id);
    let meta = table.main().unwrap();
    assert_eq!((meta.table.id, meta.branch.name.as_str()), (t1.id, "main"));
    // Nothing committed: no snapshot to type.
    let sctx = Context::new();
    assert_eq!(
        root.table_type(&sctx, t1.id, Uuid::default()).unwrap(),
        None
    );
}

#[test]
fn commits_and_snapshots() {
    let (_, engine, path) = lake();
    let root = Root::create(engine, path).unwrap();
    let config = add_table(&root, "t", SortKeys::new());
    let table = root.open_table(config.id).unwrap();
    let c1 = commit(&table, "main", &[object(1, 1, 2)]);
    table
        .branches()
        .add(branches::Config::new("dev", c1))
        .unwrap();
    let c2 = commit(&table, "dev", &[object(2, 3, 4)]);
    let c3 = commit(&table, "main", &[object(3, 5, 6)]);

    assert_eq!(root.commit_object(config.id, "main").unwrap(), c3);
    assert_eq!(root.commit_object(config.id, "dev").unwrap(), c2);
    let ids = |commit| {
        let mut ids: Vec<u8> = table
            .snapshot(commit)
            .unwrap()
            .select_all()
            .iter()
            .map(|o| o.id.0[0])
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(ids(c1), [1]);
    assert_eq!(ids(c2), [1, 2]);
    assert_eq!(ids(c3), [1, 3]);
    assert_eq!(ids(table.resolve_revision("dev").unwrap()), [1, 2]);
    assert_eq!(table.resolve_revision(&c1.to_string()).unwrap(), c1);
    let e = table.resolve_revision("nope").unwrap_err();
    assert_eq!(e.to_string(), "\"nope\": branch not found");

    let sctx = Context::new();
    let typ = root.table_type(&sctx, config.id, c3).unwrap().unwrap();
    assert_eq!(superdb::sup::format_type(&typ), "int64");

    let mut log = table.open_commit_log(&sctx, c2);
    let mut msgs = Vec::new();
    while let Some(v) = log.read().unwrap() {
        msgs.push(sup(&v));
    }
    assert_eq!(msgs.len(), 2);
    assert!(msgs[0].contains(&c2.to_string()), "{msgs:?}");
    let mut r = table.open_commit_log_as_bsup(Context::new(), c2).unwrap();
    let mut n = 0;
    while r.next_value().unwrap().is_some() {
        n += 1;
    }
    assert_eq!(n, 4); // a commit and an add for each of two commits

    let o = object(3, 5, 6);
    assert!(!table.object_exists(o.id).unwrap());
    let e = table.open_object(&o).err().unwrap();
    assert!(e.is_not_exist());
    assert!(
        e.to_string()
            .starts_with(&format!("{}: ", o.uri(table.data_path())))
    );
    storage::put(&**table.engine(), &o.uri(table.data_path()), b"x").unwrap();
    assert!(table.object_exists(o.id).unwrap());
    let mut r = table.open_object(&o).unwrap();
    let mut b = Vec::new();
    std::io::Read::read_to_end(&mut r, &mut b).unwrap();
    assert_eq!(b, b"x");
}

#[test]
fn meta_values() {
    let (_, engine, path) = lake();
    let root = Root::create(engine, path).unwrap();
    let config = add_table(
        &root,
        "t",
        vec![SortKey::new(Which::Asc, vec!["a".into(), "b".into()])],
    );
    let table = root.open_table(config.id).unwrap();
    let c = commit(&table, "main", &[object(1, 1, 2)]);
    let sctx = Context::new();

    let tables = root.batchify_tables(&sctx).unwrap();
    assert_eq!(tables.len(), 1);
    let s = sup(&tables[0]);
    assert!(
        s.starts_with(&format!(
            "{{ts:{},name:\"t\",id:{},sortkeys:[{{order:\"asc\",path:[\"a\",\"b\"]}}],objectcap:1048576,framecap:20000,type:0x,sql:false}}::superdb.ai/db/tables.Config@h",
            sup(&Value::Timestamp(config.ts.0)),
            config.id
        )),
        "{s}"
    );
    assert_eq!(tables::Config::decode(&tables[0]).unwrap(), config);

    let branches = root.batchify_branches(&sctx).unwrap();
    assert_eq!(branches.len(), 1);
    let s = sup(&branches[0]);
    assert!(s.contains("}}::superdb.ai/db.BranchMeta@h"), "{s}");
    let meta = BranchMeta::from_value(&branches[0]).unwrap();
    assert_eq!((meta.table, meta.branch.commit), (config.clone(), c));

    let tips = table.batchify_branch_tips(&sctx).unwrap();
    let s: Vec<String> = tips.iter().map(sup).collect();
    let want = format!("{{Name:\"main\",Commit:{c}}}::superdb.ai/db.BranchTip@h");
    assert!(s.len() == 1 && s[0].starts_with(&want), "{s:?}");
    assert_eq!(
        BranchTip::from_value(&tips[0]).unwrap(),
        BranchTip {
            name: "main".into(),
            commit: c
        }
    );
}

/// A cached table comes back with the newest config, as Go copies it.
#[test]
fn table_cache() {
    let (_, engine, path) = lake();
    let root = Root::create(engine, path).unwrap();
    let config = add_table(&root, "t", SortKeys::new());
    assert_eq!(root.open_table(config.id).unwrap().name(), "t");
    root.tables().rename(config.id, "u").unwrap();
    assert_eq!(root.open_table(config.id).unwrap().name(), "u");
    root.forget_table(config.id);
    assert_eq!(root.open_table(config.id).unwrap().name(), "u");
}

/// A table removed after the tables were listed is skipped (Go fails;
/// port/DIVERGENCES.md); a table that's still listed but can't be read is
/// an error.
#[test]
fn branches_of_removed_table() {
    let (mock, engine, path) = lake();
    let root = Root::create(engine.clone(), path).unwrap();
    let t1 = add_table(&root, "t1", SortKeys::new());
    let t2 = add_table(&root, "t2", SortKeys::new());
    let listed = root.list_tables().unwrap();
    // Cache t1, so the cached table (not opening its stores) is what
    // fails, then remove t1 as Go's RemoveTable does.
    root.open_table(t1.id).unwrap();
    root.tables().remove(&t1).unwrap();
    engine.delete_by_prefix(&t1.path(root.path())).unwrap();
    let sctx = Context::new();
    let vals = root.batchify_branches_of(&sctx, listed.clone()).unwrap();
    let names: Vec<_> = vals
        .iter()
        .map(|v| BranchMeta::from_value(v).unwrap().table.name)
        .collect();
    assert_eq!(names, ["t2"]);
    // Not cached this time.
    root.forget_table(t1.id);
    assert_eq!(root.batchify_branches_of(&sctx, listed).unwrap().len(), 1);

    let t2_branches = t2.path(root.path()).join(BRANCHES_TAG);
    mock.fail_when(move |op, uri| {
        (op == EngineOp::Get && uri.to_string().starts_with(&t2_branches.to_string()))
            .then(|| Error::other("boom"))
    });
    root.forget_table(t2.id);
    let e = root.batchify_branches(&sctx).unwrap_err();
    assert_eq!(
        e.to_string(),
        format!(
            "{}: no such journal",
            t2.path(root.path()).join(BRANCHES_TAG)
        )
    );
}

#[test]
fn sort_keys_of_scans() {
    let (_, engine, path) = lake();
    let root = Root::create(engine, path).unwrap();
    let keys = vec![SortKey::new(Which::Desc, vec!["ts".into()])];
    let id = add_table(&root, "t", keys.clone()).id;
    let commit = Uuid::default();
    let meta = |tap| {
        Op::CommitMetaScan(Box::new(CommitMetaScan {
            table: id,
            commit,
            meta: "objects".into(),
            tap,
            key_pruner: None,
        }))
    };
    assert_eq!(root.sort_keys(&meta(true)), keys);
    assert_eq!(root.sort_keys(&meta(false)), SortKeys::new());
    let lister = Op::ListerScan(Box::new(ListerScan {
        table: id,
        commit,
        key_pruner: None,
    }));
    assert_eq!(root.sort_keys(&lister), keys);
    let scan = |id| {
        Op::TableScan(Box::new(TableScan {
            id,
            commit,
            r#type: String::new(),
        }))
    };
    assert_eq!(root.sort_keys(&scan(id)), keys);
    assert_eq!(root.sort_keys(&scan(Uuid([9; 16]))), SortKeys::new());
    let db_meta = Op::DBMetaScan(Box::new(DBMetaScan {
        meta: "tables".into(),
    }));
    assert_eq!(root.sort_keys(&db_meta), SortKeys::new());
}

#[test]
fn type_constraint() {
    let (_, engine, path) = lake();
    let root = Root::create(engine, path).unwrap();
    let mut config = add_table(&root, "t", SortKeys::new());
    let mut table = root.open_table(config.id).unwrap();
    let sctx = Context::new();
    assert_eq!(table.type_constraint(&sctx).unwrap(), None);
    let named = sctx
        .lookup_type_named(
            "n",
            &sctx
                .lookup_type_record(vec![superdb::Field::new("a", superdb::Type::INT64)])
                .unwrap(),
        )
        .unwrap();
    config.typ = superdb::encode_type_value(&named).unwrap();
    table.config = config;
    let other = Context::new();
    let got = table.type_constraint(&other).unwrap().unwrap();
    assert_eq!(got, named);
    // The query's context binds n to another type.
    let clash = Context::new();
    clash
        .lookup_type_named("n", &superdb::Type::STRING)
        .unwrap();
    let e = table.type_constraint(&clash).unwrap_err();
    assert!(
        e.to_string()
            .starts_with("table \"t\": type n conflicts with a type of the same name: "),
        "{e}"
    );
}

#[test]
fn remove_table_named() {
    let (mock, engine, path) = lake();
    let root = Root::create(engine, path).unwrap();
    let new = |name| {
        root.create_table(name, SortKeys::new(), 0, 0, None, false)
            .unwrap()
            .id()
    };
    let (a, b) = (new("f/a"), new("f/b"));
    root.rename_table(a, "a").unwrap();
    // Neither the name's new table nor the ID's renamed one is removed.
    let c = new("f/a");
    for (id, name) in [(a, "f/a"), (c, "f/b"), (Uuid([7; 16]), "f/b")] {
        let e = root.remove_table_named(id, name).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TableNotFound);
    }
    root.remove_table_named(c, "f/a").unwrap();
    assert_eq!(root.table_id("a").unwrap(), a);
    assert_eq!(root.table_id("f/b").unwrap(), b);
    root.open_table(a).unwrap();
    assert!(!mock.keys().iter().any(|k| k.contains(&c.to_string())));
}

/// A table renamed as its removal commits is kept, whether or not another
/// table has taken its name.
#[test]
fn remove_table_named_loses_race() {
    for name_taken in [false, true] {
        let (mock, engine, path) = lake();
        let root = Root::create(engine.clone(), path.clone()).unwrap();
        let t = add_table(&root, "f/a", SortKeys::new()).id;
        let rival = tables::Config::new("f/a", SortKeys::new(), 0, 0);
        let other = tables::Store::open(engine, path.join(TABLES_TAG)).unwrap();
        let raced = std::sync::atomic::AtomicBool::new(false);
        let c = rival.clone();
        mock.fail_when(move |op, _| {
            if op == EngineOp::PutIfNotExists
                && !raced.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                other.rename(t, "kept").unwrap();
                if name_taken {
                    other.add(c.clone()).unwrap();
                }
            }
            None
        });
        let e = root.remove_table_named(t, "f/a").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TableNotFound);
        assert_eq!(e.to_string(), format!("f/a: table not found with ID {t}"));
        let tables: Vec<_> = root
            .list_tables()
            .unwrap()
            .into_iter()
            .map(|c| (c.name, c.id))
            .collect();
        let mut want = vec![("kept".to_string(), t)];
        if name_taken {
            want.insert(0, ("f/a".into(), rival.id));
        }
        assert_eq!(tables, want);
    }
}

#[test]
fn table_name_races() {
    let tmp = tempfile::tempdir().unwrap();
    let uri = Uri::parse(tmp.path().join("lake").to_str().unwrap()).unwrap();
    race_table_names(Arc::new(crate::storage::new_local_engine()), uri, 15);
}

/// Threads race to create and rename tables to names that conflict, some
/// sharing a [`Root`] (as in a service) and some with their own (as in
/// separate processes).  After each round no table has a folder's name,
/// every change that succeeded is there, and none that failed is.
pub(crate) fn race_table_names(engine: Arc<dyn Engine>, uri: Uri, rounds: usize) {
    const THREADS: usize = 8;
    let shared = Arc::new(Root::create(engine.clone(), uri.clone()).unwrap());
    let mut spares: Vec<Uuid> = (0..THREADS)
        .map(|t| {
            shared
                .create_table(&format!("spare{t}"), SortKeys::new(), 0, 0, None, false)
                .unwrap()
                .id()
        })
        .collect();
    let roots: Vec<Arc<Root>> = (0..THREADS)
        .map(|t| match t % 2 {
            0 => shared.clone(),
            _ => Arc::new(Root::open(engine.clone(), uri.clone()).unwrap()),
        })
        .collect();
    let mut conflicts = 0;
    for round in 0..rounds {
        let names = ["", "/x", "/x/y", "/x/y/z"].map(|s| format!("r{round}{s}"));
        let barrier = std::sync::Barrier::new(THREADS);
        let results: Vec<(usize, &String, Result<Uuid>)> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..THREADS)
                .map(|t| {
                    let (root, barrier, spare) = (&roots[t], &barrier, spares[t]);
                    let name = &names[(t + round) % names.len()];
                    s.spawn(move || {
                        barrier.wait();
                        let r = if t < THREADS / 2 {
                            root.create_table(name, SortKeys::new(), 0, 0, None, false)
                                .map(|t| t.id())
                        } else {
                            root.rename_table(spare, name).map(|()| spare)
                        };
                        (t, name, r)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let tables = Root::open(engine.clone(), uri.clone())
            .unwrap()
            .list_tables()
            .unwrap();
        let mut landed = Vec::new();
        for (t, name, r) in results {
            match r {
                Ok(id) => landed.push((t, name.clone(), id)),
                Err(e) if e.kind() == ErrorKind::FolderConflict => conflicts += 1,
                Err(e) if e.kind() == ErrorKind::TableExists => {}
                // It lost every retry.
                Err(e) => assert!(e.message().contains("unavailable after"), "{e}"),
            }
        }
        // All of a round's names conflict with each other.
        assert_eq!(landed.len(), 1, "round {round}: {landed:?}");
        let (t, name, id) = landed.remove(0);
        let have: Vec<_> = tables
            .iter()
            .filter(|c| c.name.starts_with(&format!("r{round}")))
            .filter(|c| c.name.len() == names[0].len() || c.name[names[0].len()..].starts_with('/'))
            .map(|c| (c.name.clone(), c.id))
            .collect();
        assert_eq!(have, [(name, id)], "round {round}");
        if t >= THREADS / 2 {
            spares[t] = shared
                .create_table(
                    &format!("spare{t}-{round}"),
                    SortKeys::new(),
                    0,
                    0,
                    None,
                    false,
                )
                .unwrap()
                .id();
        }
    }
    assert!(conflicts > 0);
    // Storage is by ID: a name's folders aren't directories.
    let ids: std::collections::BTreeSet<String> = shared
        .list_tables()
        .unwrap()
        .iter()
        .map(|c| c.id.to_string())
        .collect();
    let dirs: std::collections::BTreeSet<String> = engine
        .list(&uri)
        .unwrap()
        .into_iter()
        .map(|i| i.name.trim_end_matches('/').to_string())
        .filter(|n| n != TABLES_TAG && n != magic::MAGIC_FILE)
        .collect();
    assert_eq!(dirs, ids);
}

/// A rename whose table is renamed, and its old name taken by another
/// table, before it commits fails rather than replacing that table.
#[test]
fn rename_keeps_table_that_took_the_old_name() {
    let (mock, engine, path) = lake();
    let root = Root::create(engine.clone(), path.clone()).unwrap();
    let t = add_table(&root, "a", SortKeys::new()).id;
    let rival = tables::Config::new("a", SortKeys::new(), 0, 0);
    let other = tables::Store::open(engine, path.join(TABLES_TAG)).unwrap();
    let raced = std::sync::atomic::AtomicBool::new(false);
    let c = rival.clone();
    mock.fail_when(move |op, _| {
        if op == EngineOp::PutIfNotExists && !raced.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            other.rename(t, "b").unwrap();
            other.add(c.clone()).unwrap();
        }
        None
    });
    let e = root.rename_table(t, "c").unwrap_err();
    assert_eq!(e.kind(), ErrorKind::TableNotFound);
    let tables: Vec<_> = root
        .list_tables()
        .unwrap()
        .into_iter()
        .map(|c| (c.name, c.id))
        .collect();
    assert_eq!(tables, [("a".into(), rival.id), ("b".into(), t)]);
}

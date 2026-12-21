//! Tests of commit objects, snapshots, patches and the store.  Go has no
//! unit tests for `db/commits`; these check the behavior the db relies on.

use std::sync::Arc;

use superdb::{Context, Value};
use superdb_dag::{Uuid, Which};

use super::*;
use crate::data;
use crate::error::ErrorKind;
use crate::extent::Span;
use crate::storage::{Engine, MockEngine, Uri};

fn object(n: u8, min: i64, max: i64) -> data::Object {
    data::Object {
        id: Uuid([n; 16]),
        typ: None,
        min: Value::Int64(min),
        max: Value::Int64(max),
        count: (max - min + 1) as u64,
        size: 100 + n as i64,
    }
}

fn id(n: u8) -> Uuid {
    Uuid([n; 16])
}

fn ids(objects: &[DataObject]) -> Vec<u8> {
    let mut v: Vec<u8> = objects.iter().map(|o| o.id.0[0]).collect();
    v.sort();
    v
}

fn sup(v: &Value) -> String {
    superdb::sup::format_value(v)
}

#[test]
fn object_round_trip() {
    let meta = Value::record([("k", Value::String("v".into()))]);
    let mut o = Object::new_adds(id(9), 3, "me", "msg", meta, &[object(1, 1, 5)]);
    o.append_delete(id(2));
    let b = o.serialize().unwrap();
    let back = Object::decode(&b).unwrap();
    assert_eq!((back.commit, back.parent), (o.commit, id(9)));
    assert_eq!(back.actions.len(), 3);
    let c = back.commit_action().unwrap();
    assert_eq!(
        (c.retries, c.author.as_str(), c.message.as_str()),
        (3, "me", "msg")
    );
    assert_eq!(sup(&c.meta), "{k:\"v\"}");
    assert_eq!(
        back.actions[1].to_string(),
        format!("ADD {}", object(1, 1, 5))
    );
    assert_eq!(
        back.actions[2].to_string(),
        "DEL 02020202-0202-0202-0202-020202020202"
    );
    assert!(back.actions.iter().all(|a| a.commit_id() == o.commit));
    // Serializing again gives the same bytes.
    assert_eq!(back.serialize().unwrap(), b);
    // A null meta, as Go writes it.
    let o = Object::new_deletes(Uuid::default(), 0, "a", "b", &[id(1)]);
    let back = Object::decode(&o.serialize().unwrap()).unwrap();
    assert!(matches!(back.commit_action().unwrap().meta, Value::Null));
}

#[test]
fn commit_string() {
    let mut o = Object::new(id(1), "me", "hello", Value::Null, 0);
    if let Action::Commit(c) = &mut o.actions[0] {
        c.date = 1_500_000_000_123_456_789;
    }
    assert_eq!(
        o.actions[0].to_string(),
        format!(
            "COMMIT {} -> {} 2017-07-14T02:40:00Z me hello",
            o.commit,
            id(1)
        )
    );
}

#[test]
fn object_errors() {
    let o = Object {
        commit: id(1),
        parent: id(0),
        actions: Vec::new(),
    };
    let err = o.serialize().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::EmptyTransaction);
    assert_eq!(err.to_string(), "empty transaction");
    // A commit object must start with a commit action.
    let mut s = Snapshot::new();
    s.add_data_object(Arc::new(object(1, 1, 2))).unwrap();
    let err = Object::decode(&s.serialize().unwrap()).unwrap_err();
    assert_eq!(err.to_string(), "first record of object not a commit");
    // An empty file is an empty object.
    let o = Object::decode(&[]).unwrap();
    assert!(o.actions.is_empty());
}

#[test]
fn snapshot_conflicts() {
    let mut s = Snapshot::new();
    s.add_data_object(Arc::new(object(1, 1, 2))).unwrap();
    let err = s.add_data_object(Arc::new(object(1, 1, 2))).unwrap_err();
    assert_eq!(
        err.to_string(),
        "01010101-0101-0101-0101-010101010101: add of a duplicate data object: write conflict"
    );
    let err = s.delete_object(id(2)).unwrap_err();
    assert_eq!(
        err.to_string(),
        "02020202-0202-0202-0202-020202020202: delete of a non-existent data object: write conflict"
    );
    let err = s.lookup(id(2)).unwrap_err();
    assert_eq!(
        err.to_string(),
        "02020202-0202-0202-0202-020202020202: commit object not found"
    );
    s.delete_object(id(1)).unwrap();
    assert!(s.is_empty());
}

#[test]
fn snapshot_select_and_serialize() {
    let mut s = Snapshot::new();
    for o in [object(1, 1, 3), object(2, 4, 6), object(3, 7, 9)] {
        s.add_data_object(Arc::new(o)).unwrap();
    }
    let span = Span::from_order(Value::Int64(3), Value::Int64(5), Which::Asc);
    assert_eq!(ids(&s.select(Some(&span), Which::Asc)), [1, 2]);
    assert_eq!(ids(&s.select(None, Which::Asc)), [1, 2, 3]);
    let span = Span::from_order(Value::Int64(9), Value::Int64(6), Which::Desc);
    assert_eq!(ids(&s.select(Some(&span), Which::Desc)), [2, 3]);
    let back = Snapshot::decode(&s.serialize().unwrap()).unwrap();
    assert_eq!(ids(&back.select_all()), [1, 2, 3]);
    assert_eq!(sup(&back.lookup(id(2)).unwrap().min), "4");
    // Snapshot actions have nil commit IDs.
    let actions = super::object::decode_actions(&s.serialize().unwrap()).unwrap();
    assert!(actions.iter().all(|a| a.commit_id() == Uuid::default()));
    // An empty snapshot.
    let empty = Snapshot::new().serialize().unwrap();
    assert!(Snapshot::decode(&empty).unwrap().is_empty());
}

fn base() -> Arc<Snapshot> {
    let mut s = Snapshot::new();
    s.add_data_object(Arc::new(object(1, 1, 2))).unwrap();
    s.add_data_object(Arc::new(object(2, 3, 4))).unwrap();
    Arc::new(s)
}

#[test]
fn patch_actions() {
    let mut p = Patch::new(base());
    let err = p.add_data_object(Arc::new(object(1, 1, 2))).unwrap_err();
    assert_eq!(err.to_string(), "commit object already exists");
    p.add_data_object(Arc::new(object(3, 5, 6))).unwrap();
    p.add_data_object(Arc::new(object(4, 5, 6))).unwrap();
    // Deleting an added object takes it out of the patch.
    p.delete_object(id(4)).unwrap();
    p.delete_object(id(1)).unwrap();
    let err = p.delete_object(id(9)).unwrap_err();
    assert_eq!(err.to_string(), "commit object not found");
    assert_eq!(p.data_objects(), [id(3)]);
    assert_eq!(p.deleted_objects(), [id(1)]);
    // As in Go, the view keeps what the patch deletes from its base.
    assert_eq!(ids(&p.select_all()), [1, 2, 3]);
    let o = p.new_commit_object(id(7), 1, "a", "m", Value::Null);
    let kinds: Vec<String> = o
        .actions
        .iter()
        .map(|a| a.to_string()[..3].to_string())
        .collect();
    assert_eq!(kinds, ["COM", "DEL", "ADD"]);
    assert_eq!(o.parent, id(7));
}

#[test]
fn patch_revert() {
    let mut p = Patch::new(base());
    p.add_data_object(Arc::new(object(3, 5, 6))).unwrap();
    p.delete_object(id(1)).unwrap();
    // The tip still has the added object and lacks the deleted one.
    let mut tip = Snapshot::new();
    tip.add_data_object(Arc::new(object(2, 3, 4))).unwrap();
    tip.add_data_object(Arc::new(object(3, 5, 6))).unwrap();
    let o = p.revert(&tip, id(8), 0, "a", "revert").unwrap();
    let s: Vec<String> = o.actions[1..].iter().map(|a| a.to_string()).collect();
    assert_eq!(
        s,
        [format!("DEL {}", id(3)), format!("ADD {}", object(1, 1, 2))]
    );
    // Nothing to revert in a tip that already undid the patch.
    let err = p.revert(&base(), id(8), 0, "a", "revert").unwrap_err();
    assert_eq!(err.to_string(), "revert commit is empty");
}

#[test]
fn patch_diff() {
    let mut parent = Patch::new(base());
    parent.add_data_object(Arc::new(object(3, 5, 6))).unwrap();
    let parent = Arc::new(parent);
    let mut child = Patch::new(base());
    child.add_data_object(Arc::new(object(4, 7, 8))).unwrap();
    child.delete_object(id(2)).unwrap();
    let d = diff(parent.clone(), &child).unwrap();
    assert_eq!(d.data_objects(), [id(4)]);
    assert_eq!(d.deleted_objects(), [id(2)]);
    // Nothing to merge.
    let err = diff(parent.clone(), &Patch::new(base())).err().unwrap();
    assert_eq!(err.to_string(), "difference is empty");
    // The child deletes an object the parent added after the base: it's
    // not in the child's base, so the child can't have deleted it.  The
    // child deletes an object the parent deleted too: a conflict, where
    // Go merges a second delete (see port/DIVERGENCES.md).
    let mut parent = Patch::new(base());
    parent.delete_object(id(1)).unwrap();
    let mut child = Patch::new(base());
    child.delete_object(id(1)).unwrap();
    let err = diff(Arc::new(parent), &child).err().unwrap();
    assert_eq!(err.to_string(), format!("delete conflict: {}", id(1)));
    // A parent that deleted an object the child kept merges cleanly and
    // doesn't bring the object back.
    let mut parent = Patch::new(base());
    parent.delete_object(id(1)).unwrap();
    let mut child = Patch::new(base());
    child.add_data_object(Arc::new(object(5, 9, 9))).unwrap();
    let d = diff(Arc::new(parent), &child).unwrap();
    assert_eq!(d.data_objects(), [id(5)]);
    assert!(d.deleted_objects().is_empty());
}

fn store() -> (Arc<MockEngine>, Store) {
    let engine = Arc::new(MockEngine::new());
    let path = Uri::parse("/lake/t/commits").unwrap();
    let store = Store::open(engine.clone() as Arc<dyn Engine>, path);
    (engine, store)
}

/// Commits a chain on `store`: each element is (adds, deletes).
fn chain(store: &Store, commits: &[(&[data::Object], &[u8])]) -> Vec<Uuid> {
    let mut parent = Uuid::default();
    let mut out = Vec::new();
    for (adds, dels) in commits {
        let mut o = Object::new_adds(parent, 0, "a", "m", Value::Null, adds);
        for d in *dels {
            o.append_delete(id(*d));
        }
        store.put(&o).unwrap();
        parent = o.commit;
        out.push(o.commit);
    }
    out
}

#[test]
fn store_snapshots_and_paths() {
    let (engine, store) = store();
    let c = chain(
        &store,
        &[
            (&[object(1, 1, 2)], &[]),
            (&[object(2, 3, 4)], &[]),
            (&[object(3, 5, 6)], &[1]),
        ],
    );
    let snap = store.snapshot(c[2]).unwrap();
    assert_eq!(ids(&snap.select_all()), [2, 3]);
    // The snapshot was saved and reads back from its file.
    let snap_key = format!("/lake/t/commits/{}.snap.bsup", c[2]);
    assert!(engine.keys().contains(&snap_key), "{:?}", engine.keys());
    let other = Store::open(
        engine.clone() as Arc<dyn Engine>,
        Uri::parse("/lake/t/commits").unwrap(),
    );
    assert_eq!(ids(&other.snapshot(c[2]).unwrap().select_all()), [2, 3]);
    assert_eq!(*store.path(c[2]).unwrap(), [c[2], c[1], c[0]]);
    assert_eq!(store.path_range(c[2], c[1]).unwrap(), [c[2], c[1]]);
    // A cached path is cut at `to`.
    assert_eq!(store.path_range(c[2], c[1]).unwrap(), [c[2], c[1]]);
    assert_eq!(
        store.path(Uuid::default()).unwrap_err().to_string(),
        "no path for nil commit ID"
    );
    // Patches.
    let p = store.patch_of_commit(c[2]).unwrap();
    assert_eq!(
        (p.data_objects(), p.deleted_objects()),
        (vec![id(3)], &[id(1)][..])
    );
    let p = store.patch_of_commit(c[0]).unwrap();
    assert_eq!(p.data_objects(), [id(1)]);
    let base = store.snapshot(c[0]).unwrap();
    let p = store.patch_of_path(base.clone(), c[0], c[2]).unwrap();
    assert_eq!(
        (p.data_objects(), p.deleted_objects()),
        (vec![id(2), id(3)], &[id(1)][..])
    );
    let p = store.patch_of_path(base, c[0], c[0]).unwrap();
    assert!(p.data_objects().is_empty());
    // The log, from a commit back to a stop.
    let sctx = Context::new();
    let mut log = store.open_commit_log(&sctx, c[2], c[0]);
    let mut seen = Vec::new();
    while let Some(v) = log.read().unwrap() {
        assert!(sup(&v).ends_with("::Commit"), "{}", sup(&v));
        seen.push(v);
    }
    assert_eq!(seen.len(), 2);
    // Raw commit objects in commit order.
    let b = store.read_all(c[2], Uuid::default()).unwrap();
    let mut r = store
        .open_as_bsup(Context::new(), c[2], Uuid::default())
        .unwrap();
    let mut n = 0;
    while r.next_value().unwrap().is_some() {
        n += 1;
    }
    assert_eq!(n, 7);
    let first = super::object::decode_actions(&b).unwrap();
    assert_eq!(first[0].commit_id(), c[0]);
    // Vacuumable: object 1, deleted after the leaf's ancestors added it.
    let v = store.vacuumable(c[2]).unwrap();
    assert_eq!(v.iter().map(|o| o.id).collect::<Vec<_>>(), [id(1)]);
}

#[test]
fn store_bad_objects() {
    let (engine, store) = store();
    let mut s = Snapshot::new();
    s.add_data_object(Arc::new(object(1, 1, 2))).unwrap();
    let path = store.path_of(id(5));
    crate::storage::put(&*engine, &path, &s.serialize().unwrap()).unwrap();
    assert_eq!(
        store.get(id(5)).unwrap_err().to_string(),
        format!("system error: {path}: first record of object not a commit")
    );
    assert_eq!(
        store.get_bytes(id(5)).unwrap_err().to_string(),
        format!("system error: first record of commit object is not a commit action: {path}")
    );
    assert!(store.get(id(6)).unwrap_err().is_not_exist());
}

#[test]
fn store_find_nearest_and_set_base() {
    let (engine, store) = store();
    let mut parent = Uuid::default();
    let mut c = Vec::new();
    for (i, (adds, dels)) in [
        (vec![object(1, 1, 2)], vec![]),
        (vec![object(2, 3, 4)], vec![]),
        (vec![object(3, 5, 6)], vec![1u8]),
        (vec![object(4, 7, 8)], vec![]),
    ]
    .into_iter()
    .enumerate()
    {
        let mut o = Object::new_adds(parent, 0, "a", "m", Value::Null, &adds);
        for d in dels {
            o.append_delete(id(d));
        }
        if let Action::Commit(cm) = &mut o.actions[0] {
            cm.date = (i as i64 + 1) * 10;
        }
        store.put(&o).unwrap();
        parent = o.commit;
        c.push(o.commit);
    }
    assert_eq!(store.find_nearest_to_ts(c[3], 25).unwrap(), c[1]);
    assert_eq!(store.find_nearest_to_ts(c[3], 40).unwrap(), c[3]);
    // Before every commit: the walk falls off the first commit.
    assert_eq!(store.find_nearest_to_ts(c[3], 5).unwrap(), c[0]);
    store.snapshot(c[1]).unwrap();
    // Vacate before c[2]: the base is the snapshot at c[1].
    let gone = store.set_base(c[2]).unwrap();
    assert_eq!(gone, [c[1], c[0]]);
    let keys = engine.keys();
    let base_key = format!("/lake/t/commits/{}.base.bsup", c[1]);
    assert!(keys.contains(&base_key));
    for old in &gone {
        assert!(
            !keys
                .iter()
                .any(|k| k.contains(&format!("{old}.bsup"))
                    || k.contains(&format!("{old}.snap.bsup")))
        );
    }
    // A fresh store builds the tip's snapshot from the base.
    let fresh = Store::open(
        engine.clone() as Arc<dyn Engine>,
        Uri::parse("/lake/t/commits").unwrap(),
    );
    assert_eq!(ids(&fresh.snapshot(c[3]).unwrap().select_all()), [2, 3, 4]);
    assert_eq!(*fresh.path(c[3]).unwrap(), [c[3], c[2]]);
    // The nearest commit to a vacated time is the earliest one left.
    assert_eq!(fresh.find_nearest_to_ts(c[3], 15).unwrap(), c[2]);
    // The log ends at the vacated commits.
    let sctx = Context::new();
    let mut log = fresh.open_commit_log(&sctx, c[3], Uuid::default());
    let mut n = 0;
    while log.read().unwrap().is_some() {
        n += 1;
    }
    assert_eq!(n, 2);
    assert_eq!(
        fresh.set_base(c[2]).unwrap_err().to_string(),
        "cannot set base on earliest commit"
    );
    // Vacating again deletes the earlier base.
    let gone = fresh.set_base(c[3]).unwrap();
    assert_eq!(gone, [c[2]]);
    let keys = engine.keys();
    assert!(!keys.contains(&base_key));
    assert!(keys.contains(&format!("/lake/t/commits/{}.base.bsup", c[2])));
    let fresh = Store::open(
        engine as Arc<dyn Engine>,
        Uri::parse("/lake/t/commits").unwrap(),
    );
    assert_eq!(ids(&fresh.snapshot(c[3]).unwrap().select_all()), [2, 3, 4]);
}

#[test]
fn patch_of_commit_after_vacate() {
    // Go bug: the earliest commit left by a vacate patched an empty
    // base, so its deletes failed (see port/DIVERGENCES.md).
    let (engine, store) = store();
    let c = chain(
        &store,
        &[
            (&[object(1, 1, 2)], &[]),
            (&[object(2, 3, 4)], &[]),
            (&[], &[1]),
        ],
    );
    store.set_base(c[2]).unwrap();
    let fresh = Store::open(
        engine as Arc<dyn Engine>,
        Uri::parse("/lake/t/commits").unwrap(),
    );
    assert_eq!(*fresh.path(c[2]).unwrap(), [c[2]]);
    let p = fresh.patch_of_commit(c[2]).unwrap();
    assert_eq!(p.deleted_objects(), [id(1)]);
    // Reverting it adds the object back.
    let tip = fresh.snapshot(c[2]).unwrap();
    let o = p.revert(&tip, c[2], 0, "a", "revert").unwrap();
    assert_eq!(o.actions[1].to_string(), format!("ADD {}", object(1, 1, 2)));
}

#[test]
fn patch_readds_deleted_object() {
    // Go bug: a patch couldn't add back an object it deleted (as a
    // revert of a delete does), so merges over such commits failed.
    let mut p = Patch::new(base());
    p.delete_object(id(1)).unwrap();
    p.add_data_object(Arc::new(object(1, 1, 2))).unwrap();
    assert!(p.deleted_objects().is_empty());
    assert!(p.data_objects().is_empty());
    // A second delete of a deleted object fails.
    p.delete_object(id(2)).unwrap();
    let err = p.delete_object(id(2)).unwrap_err();
    assert_eq!(err.to_string(), "commit object not found");
    assert_eq!(p.deleted_objects(), [id(2)]);
    // The same through the store: delete then revert, then a load.
    let (_, store) = store();
    let c = chain(
        &store,
        &[
            (&[object(1, 1, 2)], &[]),
            (&[], &[1]),
            (&[object(1, 1, 2)], &[]),
            (&[object(3, 5, 6)], &[]),
        ],
    );
    let base = store.snapshot(c[0]).unwrap();
    let p = store.patch_of_path(base, c[0], c[3]).unwrap();
    assert_eq!(p.data_objects(), [id(3)]);
    assert!(p.deleted_objects().is_empty());
}

#[test]
fn new_deletes_dedupes() {
    // Go bug: `super db delete X X` committed two deletes of X, after
    // which the branch's snapshot couldn't be built.
    let o = Object::new_deletes(Uuid::default(), 0, "a", "m", &[id(1), id(2), id(1)]);
    let dels: Vec<String> = o.actions[1..].iter().map(|a| a.to_string()).collect();
    assert_eq!(dels, [format!("DEL {}", id(1)), format!("DEL {}", id(2))]);
}

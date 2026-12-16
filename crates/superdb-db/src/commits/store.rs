//! The store of a table's commit objects, snapshots and bases (Go:
//! `db/commits/store.go` and `reader.go`).
//!
//! A table's `commits` directory holds, for a commit ID `<id>`:
//!
//! * `<id>.bsup`: the commit object, a [`Commit`] action and then the
//!   commit's [`Add`] and [`Delete`] actions.
//! * `<id>.snap.bsup`: a snapshot at the commit, as [`Add`] actions, which
//!   saves replaying the commits before it.
//! * `<id>.base.bsup`: a snapshot at a commit whose commit object and
//!   those before it were deleted by a vacate ([`Store::set_base`]).
//!
//! [`Add`]: super::Add
//! [`Delete`]: super::Delete

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::io::Cursor;
use std::sync::{Arc, Mutex};

use superdb::marshal::TypeStyle;
use superdb::{Context, Marshaler, Value};
use superdb_dag::Uuid;

use super::actions::{Action, Commit};
use super::object::{Object, bad_commit_object, sup_error};
use super::patch::Patch;
use super::snapshot::{Snapshot, View, play_action};
use crate::data;
use crate::database::Ts;
use crate::error::{Error, Result};
use crate::storage::{self, Engine, Uri};

/// A table's commit objects and snapshots in storage (Go's `Store`), with
/// caches of commit objects, paths and snapshots.
///
/// Go's caches are ARC caches; these are LRU caches of the same sizes,
/// which nothing can tell apart.  Go logs failures to read or write a
/// snapshot file, which it then does without; so does this, silently.
pub struct Store {
    engine: Arc<dyn Engine>,
    path: Uri,
    cache: Lru<Uuid, Arc<Object>>,
    paths: Lru<Uuid, Arc<Vec<Uuid>>>,
    snapshots: Lru<Uuid, Arc<Snapshot>>,
}

impl Store {
    /// Go's `OpenStore`: the store in directory `path` of `engine`.
    pub fn open(engine: Arc<dyn Engine>, path: Uri) -> Store {
        Store {
            engine,
            path,
            cache: Lru::new(1024),
            paths: Lru::new(1024),
            snapshots: Lru::new(32),
        }
    }

    /// Go's `Get`: the commit object `commit`.
    pub fn get(&self, commit: Uuid) -> Result<Arc<Object>> {
        if let Some(o) = self.cache.get(&commit) {
            return Ok(o);
        }
        let b = storage::get(&*self.engine, &self.path_of(commit))?;
        let o = Object::decode(&b).map_err(|e| {
            if e == bad_commit_object() {
                e.wrap(format!("system error: {}", self.path_of(commit)))
            } else {
                e
            }
        })?;
        let o = Arc::new(o);
        self.cache.add(commit, o.clone());
        Ok(o)
    }

    /// Go's `pathOf`: the file of commit object `commit`.
    pub fn path_of(&self, commit: Uuid) -> Uri {
        self.path.join(&format!("{commit}.bsup"))
    }

    /// Go's `snapshotPathOf`.
    pub fn snapshot_path_of(&self, commit: Uuid) -> Uri {
        self.path.join(&format!("{commit}.snap.bsup"))
    }

    /// Go's `basePathOf`.
    pub fn base_path_of(&self, commit: Uuid) -> Uri {
        self.path.join(&format!("{commit}.base.bsup"))
    }

    /// Go's `Put`: writes commit object `o`.
    pub fn put(&self, o: &Object) -> Result<()> {
        let b = o.serialize()?;
        storage::put(&*self.engine, &self.path_of(o.commit), &b)
    }

    /// Go's `Remove`: deletes commit object `o`.  Only a commit object
    /// that no branch reaches may be removed.
    pub fn remove(&self, o: &Object) -> Result<()> {
        self.engine.delete(&self.path_of(o.commit))
    }

    /// Go's `Snapshot`: the snapshot at commit `leaf`, from the cache, its
    /// snapshot file, or else built from the commits before it (and then
    /// saved in a snapshot file).
    pub fn snapshot(&self, leaf: Uuid) -> Result<Arc<Snapshot>> {
        if let Some(snap) = self.snapshots.get(&leaf) {
            return Ok(snap);
        }
        if let Ok(snap) = self.get_snapshot(leaf) {
            let snap = Arc::new(snap);
            self.snapshots.add(leaf, snap.clone());
            return Ok(snap);
        }
        let snap = Arc::new(self.build_snapshot(leaf)?);
        // Go logs and goes on if the snapshot can't be saved.
        let _ = self.put_snapshot(leaf, &snap);
        self.snapshots.add(leaf, snap.clone());
        Ok(snap)
    }

    /// Go's `buildSnapshot`: the snapshot at `leaf`, made by playing the
    /// commits from the nearest earlier snapshot (cached, a snapshot file,
    /// or a base left by a vacate), or from the first commit.
    pub fn build_snapshot(&self, leaf: Uuid) -> Result<Snapshot> {
        let mut objects = Vec::new();
        let mut base: Option<Arc<Snapshot>> = None;
        let mut at = leaf;
        while at != Uuid::default() {
            if let Some(snap) = self.snapshots.get(&at) {
                base = Some(snap);
                break;
            }
            if let Ok(snap) = self.get_snapshot(at) {
                let snap = Arc::new(snap);
                self.snapshots.add(at, snap.clone());
                base = Some(snap);
                break;
            }
            let o = match self.get(at) {
                Ok(o) => o,
                Err(e) if e.is_not_exist() => {
                    // The commits from here back were vacated, so the
                    // snapshot here is a base.
                    let snap = self
                        .get_base(at)
                        .map_err(|e| e.wrap("system error: error fetching base"))?;
                    base = Some(Arc::new(snap));
                    break;
                }
                Err(e) => return Err(e),
            };
            at = o.parent;
            objects.push(o);
        }
        let mut snap = match base {
            Some(b) => (*b).clone(),
            None => Snapshot::new(),
        };
        for o in objects.iter().rev() {
            for action in &o.actions {
                play_action(&mut snap, action)?;
            }
        }
        Ok(snap)
    }

    fn get_snapshot(&self, commit: Uuid) -> Result<Snapshot> {
        Snapshot::decode(&storage::get(
            &*self.engine,
            &self.snapshot_path_of(commit),
        )?)
    }

    fn put_snapshot(&self, commit: Uuid, snap: &Snapshot) -> Result<()> {
        storage::put(
            &*self.engine,
            &self.snapshot_path_of(commit),
            &snap.serialize()?,
        )
    }

    fn get_base(&self, commit: Uuid) -> Result<Snapshot> {
        Snapshot::decode(&storage::get(&*self.engine, &self.base_path_of(commit))?)
    }

    fn put_base(&self, snap: &Snapshot, commit: Uuid) -> Result<()> {
        storage::put(
            &*self.engine,
            &self.base_path_of(commit),
            &snap.serialize()?,
        )
    }

    /// Go's `Path`: the commits from `leaf` back to the first, or to the
    /// earliest left by a vacate.
    pub fn path(&self, leaf: Uuid) -> Result<Arc<Vec<Uuid>>> {
        if leaf == Uuid::default() {
            return Err(Error::other("no path for nil commit ID"));
        }
        if let Some(path) = self.paths.get(&leaf) {
            return Ok(path);
        }
        let path = Arc::new(self.path_range(leaf, Uuid::default())?);
        self.paths.add(leaf, path.clone());
        Ok(path)
    }

    /// Go's `PathRange`: the commits from `from` back to `to`, both
    /// included, or back to the first if `to` isn't on the path.
    pub fn path_range(&self, from: Uuid, to: Uuid) -> Result<Vec<Uuid>> {
        let mut path = Vec::new();
        let mut at = from;
        while at != Uuid::default() {
            if let Some(cached) = self.paths.get(&at) {
                for id in cached.iter() {
                    path.push(*id);
                    if *id == to {
                        break;
                    }
                }
                break;
            }
            let o = match self.get(at) {
                Ok(o) => o,
                // Vacated: the path ends here.
                Err(e) if e.is_not_exist() && to == Uuid::default() => break,
                Err(e) => return Err(e),
            };
            path.push(at);
            if at == to {
                break;
            }
            at = o.parent;
        }
        Ok(path)
    }

    /// Go's `GetBytes`: commit object `commit` as stored, and its
    /// [`Commit`] action.
    pub fn get_bytes(&self, commit: Uuid) -> Result<(Vec<u8>, Commit)> {
        let b = storage::get(&*self.engine, &self.path_of(commit))?;
        let mut r = superdb::bsup::Reader::new(&b[..]);
        let first = match r.next_value().map_err(sup_error)? {
            Some(v) => Some(Action::from_value(&v)?),
            None => None,
        };
        match first {
            Some(Action::Commit(c)) => Ok((b, c)),
            _ => Err(Error::other(format!(
                "system error: first record of commit object is not a commit action: {}",
                self.path_of(commit)
            ))),
        }
    }

    /// Go's `ReadAll`: the commit objects from `commit` back to `stop`
    /// (not included) or the first, concatenated in commit order.
    pub fn read_all(&self, mut commit: Uuid, stop: Uuid) -> Result<Vec<u8>> {
        let mut buffers = Vec::new();
        while commit != Uuid::default() && commit != stop {
            match self.get_bytes(commit) {
                Ok((b, c)) => {
                    buffers.push(b);
                    commit = c.parent;
                }
                Err(e) if e.is_not_exist() => break,
                Err(e) => return Err(e),
            }
        }
        Ok(buffers.into_iter().rev().flatten().collect())
    }

    /// Go's `OpenAsBSUP`: a reader of the values of [`Store::read_all`].
    pub fn open_as_bsup(
        &self,
        sctx: Context,
        commit: Uuid,
        stop: Uuid,
    ) -> Result<superdb::bsup::Reader<Cursor<Vec<u8>>>> {
        let b = self.read_all(commit, stop)?;
        Ok(superdb::bsup::Reader::with_context(Cursor::new(b), sctx))
    }

    /// Go's `OpenCommitLog`: a reader of the [`Commit`] actions from
    /// `commit` back to `stop` (not included) or the first.
    pub fn open_commit_log(&self, sctx: &Context, commit: Uuid, stop: Uuid) -> LogReader<'_> {
        let mut marshaler = Marshaler::new(sctx);
        marshaler.decorate(TypeStyle::Simple);
        LogReader {
            store: self,
            marshaler,
            cursor: commit,
            stop,
        }
    }

    /// Go's `PatchOfCommit`: the patch that commit `commit` makes to the
    /// snapshot at its parent.
    ///
    /// The earliest commit left by a vacate has a parent whose snapshot is
    /// a base; Go patches an empty snapshot there, as for a branch's
    /// first commit, so the commit's deletes fail (see
    /// port/DIVERGENCES.md).
    pub fn patch_of_commit(&self, commit: Uuid) -> Result<Patch> {
        let path = self.path(commit)?;
        let object = self.get(commit)?;
        let base = match path.len() {
            0 => return Err(Error::other("system error: no error on pathless commit")),
            // The first commit of a branch patches an empty snapshot.
            1 if object.parent == Uuid::default() => Arc::new(Snapshot::new()),
            // The parent was vacated: its snapshot is a base.
            1 => self.snapshot(object.parent)?,
            _ => self.snapshot(path[1])?,
        };
        let mut patch = Patch::new(base);
        for action in &object.actions {
            play_action(&mut patch, action)?;
        }
        Ok(patch)
    }

    /// Go's `PatchOfPath`: the patch that the commits after `base_id` up
    /// to `commit` make to `base`, the snapshot at `base_id`.
    pub fn patch_of_path(&self, base: Arc<Snapshot>, base_id: Uuid, commit: Uuid) -> Result<Patch> {
        let path = self.path_range(commit, base_id)?;
        let mut patch = Patch::new(base);
        if path.len() < 2 {
            // Nothing past the base.
            return Ok(patch);
        }
        // Play the commits in order, after the base at the path's end.
        for id in path[..path.len() - 1].iter().rev() {
            let o = self.get(*id)?;
            for action in &o.actions {
                play_action(&mut patch, action)?;
            }
        }
        Ok(patch)
    }

    /// Go's `FindNearestToTs`: the latest commit back from `tail` made at
    /// or before `ts`, or the earliest commit left if they're all after
    /// it and earlier ones were vacated.
    pub fn find_nearest_to_ts(&self, tail: Uuid, ts: Ts) -> Result<Uuid> {
        let mut at = tail;
        let mut prev = Uuid::default();
        loop {
            let commit = match self.get_bytes(at) {
                Ok((_, c)) => c,
                // Vacated.
                Err(e) if e.is_not_exist() => return Ok(prev),
                Err(e) => return Err(e),
            };
            if ts >= commit.date {
                return Ok(commit.id);
            }
            prev = at;
            at = commit.parent;
        }
    }

    /// Go's `SetBase`: makes the snapshot at the parent of `commit` a
    /// base, resets the caches, and deletes the commits before `commit`
    /// (and their snapshots and any earlier base), returning their IDs.
    pub fn set_base(&self, commit: Uuid) -> Result<Vec<Uuid>> {
        let path = self.path(commit)?;
        if path.len() <= 1 {
            return Err(Error::other("cannot set base on earliest commit"));
        }
        let snap = self.build_snapshot(path[1])?;
        self.put_base(&snap, path[1])?;
        self.cache.purge();
        self.paths.purge();
        self.snapshots.purge();
        self.snapshots.add(path[1], Arc::new(snap));
        let old = path[1..].to_vec();
        self.delete_path(&old)?;
        Ok(old)
    }

    /// Go's `deletePath`: deletes the commit objects and snapshots of
    /// `path` and any base before it.  Only commits before a new base may
    /// be deleted.
    fn delete_path(&self, path: &[Uuid]) -> Result<()> {
        let delete_if_exists = |uri: &Uri| match self.engine.delete(uri) {
            Err(e) if !e.is_not_exist() => Err(e),
            _ => Ok(()),
        };
        // Delete the prior base, if any.  (Go ignores failures here.)
        if let Some(last) = path.last()
            && let Ok((_, tail)) = self.get_bytes(*last)
            && tail.parent != Uuid::default()
        {
            let _ = delete_if_exists(&self.base_path_of(tail.parent));
        }
        let mut first_err = None;
        for c in path {
            for uri in [self.path_of(*c), self.snapshot_path_of(*c)] {
                if let Err(e) = delete_if_exists(&uri) {
                    first_err.get_or_insert(e);
                }
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    /// Go's `Vacuumable`: the data objects added by the commits before
    /// `leaf` that aren't in the snapshot at `leaf`, which a vacuum may
    /// delete.  The walk stops quietly at the first commit it can't read.
    pub fn vacuumable(&self, leaf: Uuid) -> Result<Vec<data::Object>> {
        let snap = self.snapshot(leaf)?;
        let mut out = Vec::new();
        let mut at = leaf;
        while at != Uuid::default() {
            let Ok(o) = self.get(at) else {
                break;
            };
            at = o.parent;
            if o.commit == leaf {
                continue;
            }
            for action in &o.actions {
                if let Action::Add(a) = action
                    && !snap.exists(a.object.id)
                {
                    out.push(a.object.clone());
                }
            }
        }
        Ok(out)
    }
}

/// Reads a table's commit log: the [`Commit`] actions from a commit back,
/// marshaled with simple type names (Go's `LogReader`).
pub struct LogReader<'a> {
    store: &'a Store,
    marshaler: Marshaler,
    cursor: Uuid,
    stop: Uuid,
}

impl LogReader<'_> {
    /// Go's `Read`: the next commit's [`Commit`] action, or `None` at the
    /// end of the log or at a vacated commit.
    pub fn read(&mut self) -> Result<Option<Value>> {
        if self.cursor == Uuid::default() {
            return Ok(None);
        }
        let commit = match self.store.get_bytes(self.cursor) {
            Ok((_, c)) => c,
            Err(e) if e.is_not_exist() => {
                self.cursor = Uuid::default();
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        self.cursor = if commit.parent == self.stop {
            Uuid::default()
        } else {
            commit.parent
        };
        self.marshaler.marshal(&commit).map(Some).map_err(sup_error)
    }
}

/// A bounded cache that drops its least recently used entries.
struct Lru<K, V> {
    cap: usize,
    inner: Mutex<LruInner<K, V>>,
}

struct LruInner<K, V> {
    map: HashMap<K, (V, u64)>,
    order: VecDeque<(K, u64)>,
    tick: u64,
}

impl<K: Clone + Eq + Hash, V: Clone> Lru<K, V> {
    fn new(cap: usize) -> Lru<K, V> {
        Lru {
            cap,
            inner: Mutex::new(LruInner {
                map: HashMap::new(),
                order: VecDeque::new(),
                tick: 0,
            }),
        }
    }

    fn get(&self, k: &K) -> Option<V> {
        let mut inner = self.inner.lock().unwrap();
        inner.tick += 1;
        let tick = inner.tick;
        let v = {
            let (v, t) = inner.map.get_mut(k)?;
            *t = tick;
            v.clone()
        };
        inner.order.push_back((k.clone(), tick));
        inner.compact();
        Some(v)
    }

    fn add(&self, k: K, v: V) {
        let mut inner = self.inner.lock().unwrap();
        inner.tick += 1;
        let tick = inner.tick;
        inner.map.insert(k.clone(), (v, tick));
        inner.order.push_back((k, tick));
        while inner.map.len() > self.cap {
            let Some((k, t)) = inner.order.pop_front() else {
                break;
            };
            // An entry is current only if its tick is the key's latest.
            if inner.map.get(&k).is_some_and(|(_, latest)| *latest == t) {
                inner.map.remove(&k);
            }
        }
        inner.compact();
    }

    fn purge(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.map.clear();
        inner.order.clear();
    }
}

impl<K: Clone + Eq + Hash, V> LruInner<K, V> {
    /// Drops stale entries from the order queue when it has grown well
    /// past the map, so repeated gets don't grow it without bound.
    fn compact(&mut self) {
        if self.order.len() > 4 * self.map.len() + 64 {
            let map = &self.map;
            self.order
                .retain(|(k, t)| map.get(k).is_some_and(|(_, latest)| latest == t));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_evicts_least_recent() {
        let c = Lru::new(2);
        c.add(1, "a");
        c.add(2, "b");
        assert_eq!(c.get(&1), Some("a"));
        c.add(3, "c");
        assert_eq!(c.get(&2), None);
        assert_eq!(c.get(&1), Some("a"));
        assert_eq!(c.get(&3), Some("c"));
        for _ in 0..1000 {
            c.get(&1);
        }
        assert!(c.inner.lock().unwrap().order.len() < 100);
        c.purge();
        assert_eq!(c.get(&1), None);
    }
}

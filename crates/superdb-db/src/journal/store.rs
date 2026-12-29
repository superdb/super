//! A key-to-entry table kept as a journal (Go's `journal.Store`).

use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use superdb::{Marshal, Marshaler, Type, Value};

use super::codec::{self, Fields};
use super::queue::{Committed, EXT, Id, LAG, NIL, Queue};
use crate::error::{Error, ErrorKind, Result};
use crate::storage::{self, Engine, Uri, Version};

/// How many times a commit that loses a race is tried (Go's `maxRetries`).
/// The branch commit loop allows more (see `branch.rs`), but here each try
/// that finds an entry it can't commit after (one a dead writer left
/// empty) costs about five requests, so 100 would take seconds on S3
/// before failing.
pub const MAX_RETRIES: usize = 10;

/// An entry a [`Store`] keeps (Go's `journal.Entry`): a table config or a
/// branch config.  It marshals as Go's type does (named, e.g.,
/// `tables.Config`) and unmarshals with [`Entry::decode`].
pub trait Entry: Marshal + Clone + PartialEq + Send + Sync + 'static {
    /// The entry's key in its store (Go's `Key`).
    fn key(&self) -> &str;

    /// Reads an entry from its marshaled value.
    fn decode(v: &Value) -> Result<Self>;
}

/// A change to a [`Store`], which is what a journal entry holds (Go's
/// `journal.Add`, `journal.Update` and `journal.Delete`).
#[derive(Clone, Debug, PartialEq)]
pub enum Action<E> {
    /// Adds an entry.
    Add(E),
    /// Replaces the entry of the same key, which must exist.
    Update(E),
    /// Deletes the entry of a key.
    Delete(String),
}

const JOURNAL_PKG: &str = "superdb.ai/db/journal";

/// Go's `journal.Add` or `journal.Update`: `{entry:<the entry>}`, where
/// the entry is an interface and so takes its own named type.
struct Wrapped<'a, E, const UPDATE: bool>(&'a E);

impl<E: Entry, const UPDATE: bool> Marshal for Wrapped<'_, E, UPDATE> {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        // An interface's static type is null.
        m.lookup_type_record(vec![("entry", Type::NULL)])
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![("entry", m.encode_value(self.0)?)])
    }
    fn go_type() -> Option<superdb::marshal::GoType> {
        codec::go_type(if UPDATE { "Update" } else { "Add" }, JOURNAL_PKG)
    }
}

/// Go's `journal.Delete`: `{entry_key:<key>}`.
struct Deleted<'a>(&'a str);

impl Marshal for Deleted<'_> {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type_record(vec![("entry_key", Type::STRING)])
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![("entry_key", Value::String(self.0.to_string()))])
    }
    fn go_type() -> Option<superdb::marshal::GoType> {
        codec::go_type("Delete", JOURNAL_PKG)
    }
}

impl<E: Entry> Action<E> {
    /// The key the action changes.
    pub fn key(&self) -> &str {
        match self {
            Action::Add(e) | Action::Update(e) => e.key(),
            Action::Delete(k) => k,
        }
    }

    /// The action's value, as Go marshals it.
    pub fn marshal(&self, m: &Marshaler) -> Result<Value> {
        match self {
            Action::Add(e) => codec::marshal(m, &Wrapped::<E, false>(e)),
            Action::Update(e) => codec::marshal(m, &Wrapped::<E, true>(e)),
            Action::Delete(k) => codec::marshal(m, &Deleted(k)),
        }
    }

    /// Reads an action from its value, by its type's name, as Go's
    /// unmarshaler binds `journal.Add`, `journal.Update` and
    /// `journal.Delete`.
    pub fn decode(v: &Value) -> Result<Action<E>> {
        match codec::type_name(v) {
            Some((JOURNAL_PKG, "Add")) => Ok(Action::Add(E::decode(
                Fields::new(v, "journal.Add")?.get("entry")?,
            )?)),
            Some((JOURNAL_PKG, "Update")) => Ok(Action::Update(E::decode(
                Fields::new(v, "journal.Update")?.get("entry")?,
            )?)),
            Some((JOURNAL_PKG, "Delete")) => Ok(Action::Delete(
                Fields::new(v, "journal.Delete")?.string("entry_key")?,
            )),
            _ => Err(Error::other(format!("unknown type in journal store: {v}"))),
        }
    }

    /// The BSUP of a journal entry of `actions` (Go writes these with
    /// `bsupbytes` in `commit`).
    ///
    /// [`super::Queue::commit_at`] takes an entry it finds at its position
    /// holding exactly these bytes for its own.  Nearly every entry is
    /// unique: an added or updated config carries a new timestamp, table
    /// ID or commit ID.  The ones that can repeat (a delete of a key, a
    /// rename to the same name, a branch reset to the same commit) are the
    /// same change from the same table, so two writers racing to make one
    /// both succeed, where in Go the loser retries and fails ("no such
    /// key").  No nonce is added to make them unique: Go reads a journal's
    /// entries as one stream, in which `journal.Add` can't take two shapes
    /// (port/DIVERGENCES.md).
    pub fn encode_entry(actions: &[Action<E>]) -> Result<Vec<u8>> {
        let m = codec::marshaler();
        let vals = actions
            .iter()
            .map(|a| a.marshal(&m))
            .collect::<Result<Vec<_>>>()?;
        codec::to_bsup(&vals)
    }
}

/// Applies `action` to `table` (Go's `updateTable`).  Go panics on an
/// update of a missing key; here the journal is reported corrupt.
fn apply<E: Entry>(table: &mut BTreeMap<String, E>, action: Action<E>) -> Result<()> {
    match action {
        Action::Add(e) => {
            table.insert(e.key().to_string(), e);
        }
        Action::Update(e) => {
            let Some(old) = table.get_mut(e.key()) else {
                return Err(Error::other(format!(
                    "update to non-existent key in journal store: {}",
                    e.key()
                )));
            };
            *old = e;
        }
        Action::Delete(k) => {
            table.remove(&k);
        }
    }
    Ok(())
}

/// A test of the entry an update or delete replaces (Go's
/// `journal.Constraint`).
pub type Constraint<'a, E> = &'a dyn Fn(&E) -> bool;

struct State<E> {
    table: Arc<BTreeMap<String, E>>,
    /// The journal position `table` is as of.
    at: Id,
    /// When `table` was loaded, or `None` if this store has changed the
    /// journal since (for [`Store::lookup`]).
    loaded: Option<Instant>,
}

/// How many times a load starts over because a move of the tail changed
/// the entries under it.
const MAX_LOAD_RETRIES: usize = 100;

/// The table loaded and the position it's as of.
/// A loaded table, the position it's as of, and the position that was in
/// `HEAD` (see [`super::Queue::commit_after`]).
type Loaded<E> = (Arc<BTreeMap<String, E>>, Id, Id);

/// A key-to-entry table kept as a journal (Go's `journal.Store`): each
/// change is an entry of [`Action`]s, and the table is the result of
/// applying them in order.  The table and branch stores are its two
/// users.
///
/// To load faster, the store keeps `snap.bsup`, the table as of some
/// entry, which any reader rewrites when it finds more than 10 entries
/// past it, and `N.base.bsup`, the table as of entry `N`, which
/// [`Store::move_tail`] writes when it drops the entries up to `N`.
///
/// # Differences from Go
///
/// * Entries are listed by key ([`Store::all`]), not in Go's map order,
///   which varies from run to run (port/DIVERGENCES.md).
/// * A snapshot that can't be read in full, or whose following entries
///   are gone (a reader wrote it while a move of the tail dropped them),
///   is ignored, and the table rebuilt from the base and the entries.  Go
///   uses whatever part of a snapshot it read before an error, and fails
///   in the second case.
/// * A snapshot is applied from the entry after its position.  Go applies
///   the snapshot's own entry again (harmless, as every action is
///   idempotent).
/// * The snapshot and base are written whole (temporary file and rename),
///   so a reader never sees half of one; Go writes them in place
///   (superdb/super#4277).
/// * An update of a missing key, or an entry of an unknown type, is an
///   error rather than a panic, and so is an entry that can't be read in
///   [`Store::walk_entries`], where Go stops walking without an error, or
///   panics.
/// * A commit is made after the table it was checked against, which a
///   concurrent commit on the same store can't change (a Go bug), and a
///   load that a move of the tail overlaps starts over rather than
///   missing the base's entries (a Go bug).  See port/DIVERGENCES.md.
/// * Positions that overflow (a corrupt `HEAD` or snapshot) are errors.
/// * [`Store::lookup`] loads again after the store's own change.
/// * Errors writing a snapshot are ignored; Go logs them.
pub struct Store<E> {
    journal: Queue,
    state: RwLock<State<E>>,
    _entry: PhantomData<E>,
}

impl<E: Entry> Store<E> {
    /// Makes an empty store in `path` (Go's `CreateStore`).
    pub fn create(engine: Arc<dyn Engine>, path: Uri) -> Result<Store<E>> {
        Ok(Store::new(Queue::create(engine, path, NIL)?))
    }

    /// Opens the store in `path` (Go's `OpenStore`).
    pub fn open(engine: Arc<dyn Engine>, path: Uri) -> Result<Store<E>> {
        Ok(Store::new(Queue::open(engine, path)?))
    }

    fn new(journal: Queue) -> Store<E> {
        Store {
            journal,
            state: RwLock::new(State {
                table: Arc::new(BTreeMap::new()),
                at: NIL,
                loaded: None,
            }),
            _entry: PhantomData,
        }
    }

    /// The store's journal.
    pub fn journal(&self) -> &Queue {
        &self.journal
    }

    fn engine(&self) -> &dyn Engine {
        &**self.journal.engine()
    }

    fn snapshot_uri(&self) -> Uri {
        self.journal.path().join(&format!("snap.{EXT}"))
    }

    fn base_uri(&self, base: Id) -> Uri {
        self.journal.path().join(&format!("{base}.base.{EXT}"))
    }

    /// Brings the table up to the journal's head and returns it with
    /// the position it's as of (Go's `load`).  Callers act on the pair
    /// returned, not on the store's state, which other threads change.
    ///
    /// A move of the tail (by any process) can delete the base and
    /// entries a load is reading, so a load whose `TAIL` changed while it
    /// read starts over.
    fn load(&self) -> Result<Loaded<E>> {
        let mut tries = 0;
        loop {
            if let Some(loaded) = self.try_load()? {
                return Ok(loaded);
            }
            tries += 1;
            if tries >= MAX_LOAD_RETRIES {
                return Err(Error::other(format!(
                    "{}: journal tail moved during {MAX_LOAD_RETRIES} loads",
                    self.journal.path()
                )));
            }
        }
    }

    /// One try of [`Store::load`]: `None` if the tail moved while it read.
    fn try_load(&self) -> Result<Option<Loaded<E>>> {
        let probe = self.journal.probe()?;
        let head = probe.head;
        {
            let s = self.state.read().unwrap();
            if head == s.at {
                return Ok(Some((s.table.clone(), s.at, probe.file)));
            }
        }
        let replay = |table: &mut BTreeMap<String, E>, next: Id| {
            if next > head {
                return Ok(());
            }
            self.journal
                .read_values(head, next, |_, v| apply(table, Action::decode(&v)?))
        };
        let bounds = match probe.tail {
            Some(b) => b,
            None => self.journal.read_tail()?,
        };
        let (tail, base) = bounds;
        let from_snapshot = match self.get_snapshot() {
            // A snapshot at the largest position is corrupt.  One older
            // than the base (a reader wrote it while a move of the tail
            // ran) isn't used: the entries below the tail that a move
            // keeps (`LAG`) are the journal's, but a stale write can
            // leave a file further below that isn't.
            Ok(Some((at, mut table))) if at < Id::MAX && at >= base => {
                match replay(&mut table, at + 1) {
                    Ok(()) => Some((table, at)),
                    Err(_) => None,
                }
            }
            _ => None,
        };
        let (loaded, at) = match from_snapshot {
            Some((table, at)) => (Ok(table), at),
            None => (
                self.load_base(base).and_then(|mut table| {
                    replay(&mut table, tail)?;
                    Ok(table)
                }),
                tail,
            ),
        };
        // A mover may have moved the tail meanwhile, deleting the base or
        // entries read.
        if self.journal.read_tail()? != bounds {
            return Ok(None);
        }
        let table = loaded?;
        let table = Arc::new(table);
        {
            let mut s = self.state.write().unwrap();
            // Don't go back to an older table another thread loaded
            // past.
            if head >= s.at {
                s.table = table.clone();
                s.at = head;
                s.loaded = Some(Instant::now());
            }
        }
        // Write a snapshot only when it saves reading more than 10
        // entries, so that snapshots are written seldom.
        if head.saturating_sub(at) > 10 {
            let _ = self.put_snapshot(head, &table);
        }
        Ok(Some((table, head, probe.file)))
    }

    /// Reads `snap.bsup`: its position, then the table's entries (Go's
    /// `getSnapshot`).  `None` if there's no snapshot or it's empty.
    fn get_snapshot(&self) -> Result<Option<(Id, BTreeMap<String, E>)>> {
        let b = storage::get(self.engine(), &self.snapshot_uri())?;
        let vals = codec::from_bsup(&b)?;
        let Some((first, rest)) = vals.split_first() else {
            return Ok(None);
        };
        let Value::Uint64(at) = first else {
            return Err(Error::other("corrupted journal snapshot"));
        };
        Ok(Some((*at, read_table(rest)?)))
    }

    fn put_snapshot(&self, at: Id, table: &BTreeMap<String, E>) -> Result<()> {
        let mut vals = vec![Value::Uint64(at)];
        vals.extend(table_values(table)?);
        storage::put(self.engine(), &self.snapshot_uri(), &codec::to_bsup(&vals)?)
    }

    /// Reads `<base>.base.bsup`, the table as of `base`, which is empty
    /// for no base ([`NIL`]).  Go's `loadBase` takes a missing base file
    /// for an empty table; here it's an error, as a move of the tail can
    /// delete it under a reader.
    fn load_base(&self, base: Id) -> Result<BTreeMap<String, E>> {
        match storage::get(self.engine(), &self.base_uri(base)) {
            Ok(b) => read_table(&codec::from_bsup(&b)?),
            Err(e) if e.is_not_exist() && base == NIL => Ok(BTreeMap::new()),
            Err(e) => Err(e),
        }
    }

    /// Whether the table is over a second old, or this store changed the
    /// journal since loading it.
    fn stale(&self) -> bool {
        match self.state.read().unwrap().loaded {
            Some(t) => t.elapsed() > Duration::from_secs(1),
            None => true,
        }
    }

    /// The keys, in order (Go's `Keys`, which ignores its key argument).
    pub fn keys(&self) -> Result<Vec<String>> {
        Ok(self.load()?.0.keys().cloned().collect())
    }

    /// The entries, in key order (Go's `All` and `Values`, which list them
    /// in map order).
    pub fn all(&self) -> Result<Vec<E>> {
        Ok(self.load()?.0.values().cloned().collect())
    }

    /// The entry of `key` (Go's `Lookup`), failing with
    /// [`ErrorKind::NoSuchKey`].  The table is loaded again first if it's
    /// over a second old, or if the key isn't in it, or (unlike Go, where
    /// a store's own change can go unseen for a second; Go never calls
    /// `Lookup`) if this store changed the journal since loading it.
    pub fn lookup(&self, key: &str) -> Result<E> {
        let stale = self.stale();
        let table = if stale {
            self.load()?.0
        } else {
            self.state.read().unwrap().table.clone()
        };
        if let Some(e) = table.get(key) {
            return Ok(e.clone());
        }
        if !stale && let Some(e) = self.load()?.0.get(key) {
            return Ok(e.clone());
        }
        Err(no_such_key())
    }

    /// Adds `e`, failing with [`ErrorKind::KeyExists`] if its key is taken
    /// (Go's `Insert`).
    pub fn insert(&self, e: E) -> Result<()> {
        self.insert_checked(e, |_| Ok(()))
    }

    /// [`Store::insert`], if `check` accepts the table `e` is added to.
    /// The check is atomic with the change: when another writer commits
    /// first, it runs again on the new table.
    pub fn insert_checked(
        &self,
        e: E,
        check: impl Fn(&BTreeMap<String, E>) -> Result<()>,
    ) -> Result<()> {
        let key = e.key().to_string();
        self.commit(
            |t| {
                check(t)?;
                match t.contains_key(&key) {
                    true => Err(key_exists()),
                    false => Ok(()),
                }
            },
            &[Action::Add(e)],
        )
    }

    /// Runs `check` on the current table.
    pub fn check(&self, check: impl Fn(&BTreeMap<String, E>) -> Result<()>) -> Result<()> {
        check(&self.load()?.0)
    }

    /// Replaces the entry of `old_key` with `new`, under a new key (Go's
    /// `Move`), failing with [`ErrorKind::NoSuchKey`] if there's no entry
    /// for `old_key` or [`ErrorKind::KeyExists`] if the new key is taken,
    /// or if `check` fails, which is atomic with the change as in
    /// [`Store::insert_checked`].
    pub fn move_entry(
        &self,
        old_key: &str,
        new: E,
        check: impl Fn(&BTreeMap<String, E>) -> Result<()>,
    ) -> Result<()> {
        let new_key = new.key().to_string();
        self.commit(
            |t| {
                check(t)?;
                if !t.contains_key(old_key) {
                    Err(no_such_key())
                } else if t.contains_key(&new_key) {
                    Err(key_exists())
                } else {
                    Ok(())
                }
            },
            &[Action::Delete(old_key.to_string()), Action::Add(new)],
        )
    }

    /// Deletes the entry of `key` if `c` (if any) accepts it (Go's
    /// `Delete`), failing with [`ErrorKind::NoSuchKey`] or
    /// [`ErrorKind::Constraint`].
    pub fn delete(&self, key: &str, c: Option<Constraint<E>>) -> Result<()> {
        self.commit_with_constraint(key, c, Action::Delete(key.to_string()))
    }

    /// Replaces the entry of `e`'s key with `e` if `c` (if any) accepts
    /// the old one (Go's `Update`), failing with [`ErrorKind::NoSuchKey`]
    /// or [`ErrorKind::Constraint`].
    pub fn update(&self, e: E, c: Option<Constraint<E>>) -> Result<()> {
        self.update_canceling(e, c, &|| Ok(()))
    }

    /// [`Store::update`], stopping its retries with `canceled`'s error
    /// once it gives one (a context's cancellation, on Ctrl-C).
    pub fn update_canceling(
        &self,
        e: E,
        c: Option<Constraint<E>>,
        canceled: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let key = e.key().to_string();
        self.commit_canceling(
            |t| match t.get(&key) {
                None => Err(no_such_key()),
                Some(old) if c.is_some_and(|c| !c(old)) => {
                    Err(Error::new(ErrorKind::Constraint, "constraint failed"))
                }
                Some(_) => Ok(()),
            },
            &[Action::Update(e)],
            canceled,
        )
    }

    fn commit_with_constraint(
        &self,
        key: &str,
        c: Option<Constraint<E>>,
        action: Action<E>,
    ) -> Result<()> {
        self.commit(
            |t| match t.get(key) {
                None => Err(no_such_key()),
                Some(old) if c.is_some_and(|c| !c(old)) => {
                    Err(Error::new(ErrorKind::Constraint, "constraint failed"))
                }
                Some(_) => Ok(()),
            },
            &[action],
        )
    }

    /// Commits `actions` as one entry after the current table, if `check`
    /// accepts the table, retrying from a reloaded table when another
    /// writer commits first (Go's `commit`).
    fn commit(
        &self,
        check: impl Fn(&BTreeMap<String, E>) -> Result<()>,
        actions: &[Action<E>],
    ) -> Result<()> {
        self.commit_canceling(check, actions, &|| Ok(()))
    }

    /// [`Store::commit`], checking `canceled` before each try.
    fn commit_canceling(
        &self,
        check: impl Fn(&BTreeMap<String, E>) -> Result<()>,
        actions: &[Action<E>],
        canceled: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let b = Action::encode_entry(actions)?;
        for _ in 0..MAX_RETRIES {
            canceled()?;
            // Commit after the table checked, which is the one this load
            // returned: another thread can load or commit meanwhile.  (Go
            // reads the position back from the store's state, where
            // another thread's commit can have reset it to 0; see
            // port/DIVERGENCES.md.)
            let (table, at, file) = self.load()?;
            check(&table)?;
            match self.journal.commit_after(at, file, &b) {
                Ok(Committed::Landed) => {
                    // Lookups load again after a change.
                    self.state.write().unwrap().loaded = None;
                    return Ok(());
                }
                // The entry may have committed and been folded into the
                // base, or not (see `Queue::commit_after`).  If the table
                // shows the change, it did: the entries a change sets are
                // unique.  Otherwise it may have, and been changed since
                // by another writer, or not: a retry could undo the other
                // writer's change or apply this one twice, so it's
                // uncertain.
                Ok(Committed::Folded(uncertain)) => {
                    self.state.write().unwrap().loaded = None;
                    // A failed reload tells nothing: still uncertain.
                    return match self.load() {
                        Ok((table, _, _)) if applied(&table, actions) => Ok(()),
                        _ => Err(uncertain),
                    };
                }
                Err(e) if e.is_exists() => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(e),
            }
        }
        Err(Error::other(format!(
            "config journal unavailable after {MAX_RETRIES} attempts"
        )))
    }

    /// Drops the entries before `new_tail`, saving the table as of the
    /// entry before it in a base file (Go's `MoveTail`).  Moving to the
    /// current tail does nothing.  It takes the journal's tail lock, so it
    /// fails with [`ErrorKind::Exists`] while another move holds it.
    pub fn move_tail(&self, new_tail: Id) -> Result<()> {
        // The bounds are checked before the lock (to fail early, as Go)
        // and read again under it: another move may have moved the tail
        // meanwhile, and one from the old bounds would take it back (Go's
        // `MoveTail` reads them only before taking the lock, and has that
        // race).
        self.check_move(new_tail)?;
        self.journal.lock_tail()?;
        let result = self
            .journal
            .read_tail_versioned()
            .and_then(|(_, version)| {
                // `TAIL` changes only by a conditional write on this
                // version, so the bounds read after it hold for the move.
                Ok((self.check_move(new_tail)?, version))
            })
            .and_then(|(bounds, version)| match bounds {
                Some((tail, base)) => self.move_tail_locked(new_tail, tail, base, &version),
                None => Ok(()),
            });
        let _ = self.journal.unlock_tail();
        result
    }

    /// The tail and base to move from to `new_tail`, or `None` if the tail
    /// is there already.
    fn check_move(&self, new_tail: Id) -> Result<Option<(Id, Id)>> {
        let (head, tail, base) = self.journal.boundaries()?;
        if new_tail == tail {
            return Ok(None);
        }
        if new_tail > head {
            return Err(Error::other(format!(
                "new tail {new_tail} must not be greater than head {head}"
            )));
        }
        if new_tail <= tail {
            return Err(Error::other(format!(
                "new tail {new_tail} must be greater than current tail {tail}"
            )));
        }
        Ok(Some((tail, base)))
    }

    fn move_tail_locked(&self, new_tail: Id, tail: Id, base: Id, version: &Version) -> Result<()> {
        let new_base = new_tail - 1;
        // The new base's entry must exist.
        self.journal.load(new_base)?;
        // A snapshot from before the move could be older than the new
        // base, so remove it.
        match self.engine().delete(&self.snapshot_uri()) {
            Err(e) if !e.is_not_exist() => return Err(e),
            _ => {}
        }
        self.put_base(new_base, tail, base)?;
        // `TAIL` is written before anything is deleted (an error returns
        // first), and the entries go only once more than `LAG` below it
        // (`Queue::delete_entries` enforces both, reading `TAIL` itself):
        // the rule by which a writer knows its entry committed (see
        // `Queue::commit_after`).
        self.journal.move_tail(new_tail, new_base, version)?;
        // Delete the old bases and the entries that are now more than
        // `LAG` below the tail (those within `LAG` of the old tail were
        // kept by the last move).  Errors leave garbage behind but no
        // inconsistency, so they're ignored, as in Go.
        // The old base by name, then any others below the new base by a
        // listing (which can fail).
        let _ = self.engine().delete(&self.base_uri(base));
        let _ = self.delete_old_bases();
        let _ = self
            .journal
            .delete_entries((tail.saturating_sub(LAG).max(1)..new_tail).rev());
        Ok(())
    }

    /// Deletes the base files below the base in `TAIL`: the old base, and
    /// any a move that lost (its `TAIL` write failed) left behind.  None
    /// is ever read again: `TAIL` only goes forward, and a move in
    /// progress writes a base above it (or, from stale bounds, fails its
    /// `TAIL` write).  Bases at or above it may be a move's in progress.
    fn delete_old_bases(&self) -> Result<()> {
        let (_, base) = self.journal.read_tail()?;
        for info in self.engine().list(self.journal.path())? {
            let old = info
                .name
                .strip_suffix(&format!(".base.{EXT}"))
                .and_then(|n| n.parse::<Id>().ok())
                .is_some_and(|b| b < base);
            if old {
                let _ = self.engine().delete(&self.journal.path().join(&info.name));
            }
        }
        Ok(())
    }

    /// Writes the table as of `new_base`, from the base as of `old_base`
    /// and the entries from `tail` to `new_base` (Go's `putBase`).
    fn put_base(&self, new_base: Id, tail: Id, old_base: Id) -> Result<()> {
        let mut table = self.load_base(old_base)?;
        self.journal.read_values(new_base, tail, |_, v| {
            apply(&mut table, Action::decode(&v)?)
        })?;
        storage::put(
            self.engine(),
            &self.base_uri(new_base),
            &codec::to_bsup(&table_values(&table)?)?,
        )
    }

    /// Calls `f` on the entries added or updated by each journal entry,
    /// from the head back to the tail, until `f` returns true (Go's
    /// `WalkEntries`).
    pub fn walk_entries(&self, mut f: impl FnMut(Id, &[E]) -> bool) -> Result<()> {
        let (head, tail, _) = self.journal.boundaries()?;
        let mut at = head;
        while at >= tail && at != NIL {
            let mut entries = Vec::new();
            for v in codec::from_bsup(&self.journal.load(at)?)? {
                match Action::<E>::decode(&v)? {
                    Action::Add(e) | Action::Update(e) => entries.push(e),
                    Action::Delete(_) => {}
                }
            }
            if f(at, &entries) {
                break;
            }
            at -= 1;
        }
        Ok(())
    }
}

/// The table of a snapshot's or base's entries (Go's `readSnapshot`).
fn read_table<E: Entry>(vals: &[Value]) -> Result<BTreeMap<String, E>> {
    let mut table = BTreeMap::new();
    for v in vals {
        let e = E::decode(v)?;
        table.insert(e.key().to_string(), e);
    }
    Ok(table)
}

/// The values of a table's entries, as Go writes them in a snapshot or
/// base (Go's `writeTable`).
fn table_values<E: Entry>(table: &BTreeMap<String, E>) -> Result<Vec<Value>> {
    let m = codec::marshaler();
    table.values().map(|e| codec::marshal(&m, e)).collect()
}

/// Whether `table` proves `actions`, an entry's changes, were made: each
/// key holds the entry the last action on it set.  Entries are unique (a
/// new timestamp or ID), so a key that holds one got it from this change.
/// A delete proves nothing: another writer's delete or rename of the key
/// (a drop that never happened, then a rename) leaves the key gone too.
fn applied<E: Entry>(table: &BTreeMap<String, E>, actions: &[Action<E>]) -> bool {
    let mut want: BTreeMap<&str, Option<&E>> = BTreeMap::new();
    for a in actions {
        match a {
            Action::Add(e) | Action::Update(e) => want.insert(e.key(), Some(e)),
            Action::Delete(k) => want.insert(k, None),
        };
    }
    want.into_iter()
        .all(|(k, e)| e.is_some_and(|e| table.get(k) == Some(e)))
}

fn no_such_key() -> Error {
    Error::new(ErrorKind::NoSuchKey, "no such key")
}

fn key_exists() -> Error {
    Error::new(ErrorKind::KeyExists, "key already exists")
}

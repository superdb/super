//! The journal's log of entries (Go's `journal.Queue`).

use std::io::{self, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use superdb::Value;

use super::codec;
use crate::error::{Error, ErrorKind, Result};
use crate::storage::{self, Engine, Uri, Version};

/// The extension of the journal's files.
pub(crate) const EXT: &str = "bsup";

/// How many times a `HEAD` or `TAIL` that doesn't parse is read again
/// (Go's `MaxReadRetry`).
pub const MAX_READ_RETRY: u32 = 10;

/// A position in a journal: entry `N` is the file `N.bsup`.  Entries
/// start at 1, so 0 ([`NIL`]) is no entry.
pub type Id = u64;

/// No entry (Go's `journal.Nil`).
pub const NIL: Id = 0;

/// How far below the tail an entry stays before it's deleted: a move of
/// the tail deletes only the entries more than `LAG` below the new tail
/// (see [`Queue::delete_entries`]).  A writer whose exclusive put at `p`
/// succeeded then knows its entry is the only one ever at `p` while
/// `TAIL` is at most `p + LAG`, and so committed (see
/// [`Queue::commit_after`]).  For `TAIL` to pass `p + LAG` during one put,
/// `LAG + 1` other commits must land in that time (a move never takes the
/// tail past the head); 64 is far more than any run of concurrent
/// writers lands during one put, and costs at most 64 small files per
/// journal.
pub const LAG: Id = 64;

/// A journal: an append-only log of entries in one directory (Go's
/// `journal.Queue`).
///
/// * Entry `N` is the file `N.bsup`, written once with
///   [`Engine::put_if_not_exists`], so of several writers racing for a
///   position exactly one wins and the others see [`ErrorKind::Exists`]
///   and try again at the next one.
/// * `HEAD` holds the last entry's position, in decimal.  It's written
///   after the entry, so it can lag the entries (it's a hint), but a
///   writer commits after the position it read in `HEAD`, so a lagging
///   `HEAD` makes writers retry, never skip a position.
/// * `TAIL` holds `"tail base"`: the first entry still in the log, and
///   the entry whose state `base.bsup` holds (see [`super::Store`]), or
///   [`NIL`] if there is none.  Unlike `HEAD`, it's not a hint.
///
/// [`ErrorKind::Exists`]: crate::ErrorKind::Exists
#[derive(Clone)]
pub struct Queue {
    engine: Arc<dyn Engine>,
    path: Uri,
    head_path: Uri,
    tail_path: Uri,
    tail_lock_path: Uri,
    /// The last probe, shared by the queue's clones.
    probed: Arc<Mutex<Option<Probed>>>,
    /// Counts commits started and ended, and the commits in flight, so
    /// that a probe that overlapped one doesn't keep what it found (it may
    /// predate the commit's entry).
    generation: Arc<AtomicU64>,
    committing: Arc<AtomicU64>,
}

/// How [`Queue::commit_after`] ended, when it didn't fail.
#[derive(Debug)]
pub(crate) enum Committed {
    /// The entry is committed.
    Landed,
    /// The entry may have committed and since been folded into the base
    /// by a move of the tail, or may never have counted (it landed where
    /// a move had already deleted the entries).  The journal can't tell
    /// which; the caller's state may (see [`super::Store`]), and if it
    /// doesn't, this is the error to report: [`ErrorKind::Uncertain`],
    /// never to be retried, which could apply the change twice.
    ///
    /// [`ErrorKind::Uncertain`]: crate::ErrorKind::Uncertain
    Folded(Error),
}

/// What a probe found as of a `HEAD` and a `TAIL`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Probed {
    file: Id,
    tail: (Id, Id),
    head: Id,
}

/// What [`Queue::probe`] read: the journal's head, and how it was found.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Head {
    /// The position in `HEAD`.
    pub file: Id,
    /// The last entry: `file`, or past it.
    pub head: Id,
    /// `TAIL`, unless the journal has none yet.
    pub tail: Option<(Id, Id)>,
}

impl Queue {
    /// The journal in the directory `path` (Go's `journal.New`), which
    /// isn't read or made.
    pub fn new(engine: Arc<dyn Engine>, path: Uri) -> Queue {
        Queue {
            head_path: path.join("HEAD"),
            tail_path: path.join("TAIL"),
            tail_lock_path: path.join("TAIL.lock"),
            engine,
            path,
            probed: Arc::default(),
            generation: Arc::default(),
            committing: Arc::default(),
        }
    }

    /// Makes an empty journal in `path`, whose base is `base` (Go's
    /// `journal.Create`).
    pub fn create(engine: Arc<dyn Engine>, path: Uri, base: Id) -> Result<Queue> {
        let q = Queue::new(engine, path);
        q.write_head(NIL)?;
        // The tail is the first entry, which doesn't exist yet: the journal
        // is empty if and only if HEAD is 0.
        q.write_tail(1, base)?;
        Ok(q)
    }

    /// Opens the journal in `path`, failing if its `HEAD` can't be read
    /// (Go's `journal.Open`).
    pub fn open(engine: Arc<dyn Engine>, path: Uri) -> Result<Queue> {
        let q = Queue::new(engine, path);
        if q.read_head().is_err() {
            return Err(Error::other(format!("{}: no such journal", q.path)));
        }
        Ok(q)
    }

    /// The journal's directory.
    pub fn path(&self) -> &Uri {
        &self.path
    }

    /// The journal's engine.
    pub fn engine(&self) -> &Arc<dyn Engine> {
        &self.engine
    }

    /// The last entry's position (Go's `ReadHead`): the one in `HEAD`, or
    /// past it if whole entries follow it.  See [`Queue::probe`].
    pub fn read_head(&self) -> Result<Id> {
        Ok(self.probe()?.head)
    }

    /// Reads `HEAD` and `TAIL` and finds the last entry.
    ///
    /// `HEAD` lags the entries when a writer stops between writing an
    /// entry and `HEAD` (a crash, or a failed write of `HEAD`).  Go reads
    /// `HEAD` only (its `XXX` in `ReadHead` asks for this probe), so a
    /// lagging `HEAD` makes every later commit lose its position forever;
    /// see port/DIVERGENCES.md.  So the entries after it are probed for,
    /// in memory: a reader never writes `HEAD` (a late write would move it
    /// back), and the next commit writes it (see [`Queue::commit_at`]).
    ///
    /// An entry past `HEAD` counts only if it reads whole: Go's file
    /// engine writes an entry in place, so a reader can find it empty or
    /// partial while its writer is still writing.
    ///
    /// `HEAD` can also go back: a writer whose write of it is slow can land
    /// an older position after a newer one.  The entries below the tail can
    /// be gone, so the probe starts no lower than the entry before the
    /// tail, which `TAIL` (written under the tail lock, and never a hint)
    /// gives.  A load uses the `TAIL` read here rather than reading it
    /// again.
    ///
    /// The probe reads the entry after the last, so the queue keeps what
    /// it found for the `HEAD` and `TAIL` it read, and probes again only
    /// when either changes or a commit fails: while neither changes, an
    /// entry another writer wrote without writing `HEAD` stays unseen to
    /// readers (as in Go, which never sees it), and the next commit here
    /// finds it.  Each read then costs what Go's does, `HEAD` and `TAIL`.
    pub(crate) fn probe(&self) -> Result<Head> {
        let generation = self.generation.load(Ordering::SeqCst);
        let quiet = self.committing.load(Ordering::SeqCst) == 0;
        let file = read_id(&*self.engine, &self.head_path)?.0;
        let tail = self.read_tail_if_any()?;
        if let Some(tail) = tail
            && let Some(p) = *self.probed.lock().unwrap()
            && p.file == file
            && p.tail == tail
        {
            return Ok(Head {
                file,
                head: p.head,
                tail: Some(tail),
            });
        }
        let floor = tail.map_or(NIL, |(t, _)| t.saturating_sub(1));
        let mut head = file.max(floor);
        while head < Id::MAX && self.whole_entry(head + 1)? {
            head += 1;
        }
        let mut probed = self.probed.lock().unwrap();
        if quiet
            && self.committing.load(Ordering::SeqCst) == 0
            && self.generation.load(Ordering::SeqCst) == generation
        {
            *probed = tail.map(|tail| Probed { file, tail, head });
        }
        Ok(Head { file, head, tail })
    }

    /// `TAIL`, or `None` if the journal has none yet (a journal being made
    /// has `HEAD` before `TAIL`).
    fn read_tail_if_any(&self) -> Result<Option<(Id, Id)>> {
        match self.read_tail() {
            Ok(bounds) => Ok(Some(bounds)),
            Err(e) if e.is_not_exist() => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn forget_probe(&self) {
        *self.probed.lock().unwrap() = None;
    }

    /// Whether entry `id` exists and reads as a whole BSUP stream with a
    /// value.
    fn whole_entry(&self, id: Id) -> Result<bool> {
        match self.load(id) {
            Ok(b) => Ok(!b.is_empty() && codec::from_bsup(&b).is_ok_and(|v| !v.is_empty())),
            Err(e) if e.is_not_exist() => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn write_head(&self, id: Id) -> Result<()> {
        storage::put(&*self.engine, &self.head_path, id.to_string().as_bytes())
    }

    /// The tail and base in `TAIL` (Go's `ReadTail`).
    pub fn read_tail(&self) -> Result<(Id, Id)> {
        read_id(&*self.engine, &self.tail_path)
    }

    fn write_tail(&self, id: Id, base: Id) -> Result<()> {
        storage::put(
            &*self.engine,
            &self.tail_path,
            format!("{id} {base}").as_bytes(),
        )
    }

    /// The tail and base in `TAIL` and its version, for
    /// [`Queue::move_tail`].
    pub fn read_tail_versioned(&self) -> Result<((Id, Id), Version)> {
        let (b, v) = self.engine.get_versioned(&self.tail_path)?;
        let ids = parse_ids(&b).ok_or_else(|| {
            Error::other(format!(
                "can read but not parse contents of journal TAIL: {}",
                String::from_utf8_lossy(&b)
            ))
        })?;
        Ok((ids, v))
    }

    /// Moves the tail to `id` and the base to `base`, without checking
    /// them, if `TAIL` is still at `version` (Go's `MoveTail`, which
    /// writes it unconditionally).  The caller must hold the journal's
    /// tail lock: `TAIL`, unlike `HEAD`, must always agree with the
    /// entries.
    ///
    /// The write is conditional so that `TAIL` never goes back: a write
    /// whose request is delayed (a timeout, then a retry that lands, then
    /// the first request landing after later moves) would otherwise set
    /// an old tail whose base and entries later moves deleted.  A write
    /// whose outcome is unknown is tried again with the same version
    /// (only one can land).  A try that finds `TAIL` changed reads it
    /// back, whatever came before: an earlier try of this move, or the
    /// client's own retry of one request (object_store retries a
    /// conditional put on a 5xx, a 409 or a connection lost before the
    /// response, so a first request that landed shows up as a 412), may
    /// have landed.  `TAIL` holding this move's value means it did (the
    /// caller holds the lock, and `TAIL` only goes forward).  Otherwise
    /// (another writer's, without the lock) it fails with
    /// [`ErrorKind::Changed`], and the caller deletes nothing; a failed
    /// read back is [`ErrorKind::Uncertain`].
    pub fn move_tail(&self, id: Id, base: Id, version: &Version) -> Result<()> {
        let data = format!("{id} {base}");
        let mut unknown = None;
        for _ in 0..3 {
            match self
                .engine
                .replace_if(&self.tail_path, data.as_bytes(), version)
            {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == ErrorKind::Uncertain => unknown = Some(e),
                Err(e) if e.kind() == ErrorKind::Changed => {
                    return match self.read_tail() {
                        Ok(ids) if ids == (id, base) => Ok(()),
                        Ok(_) => Err(e),
                        Err(r) => Err(Error::new(
                            ErrorKind::Uncertain,
                            format!("{}: write outcome unknown: {r}", self.tail_path),
                        )),
                    };
                }
                Err(e) => return Err(e),
            }
        }
        Err(unknown.unwrap())
    }

    /// The head, tail and base (Go's `Boundaries`).
    pub fn boundaries(&self) -> Result<(Id, Id, Id)> {
        let head = self.read_head()?;
        let (tail, base) = self.read_tail()?;
        Ok((head, tail, base))
    }

    /// Commits `b` after the last entry, returning its position (Go's
    /// `Commit`).  It fails with [`ErrorKind::Exists`] if another writer
    /// took the position first.
    ///
    /// [`ErrorKind::Exists`]: crate::ErrorKind::Exists
    pub fn commit(&self, b: &[u8]) -> Result<Id> {
        let head = self.probe()?;
        self.commit_at_or_uncertain(head.head, head.file, b)?;
        Ok(head.head + 1)
    }

    /// Commits `b`, the BSUP of an entry, at the position after `at`, the
    /// entry the caller's state is as of (Go's `CommitAt`).  If another
    /// writer took that position, it fails with [`ErrorKind::Exists`], and
    /// the caller reloads and tries again.
    ///
    /// Go's S3 engine has no put-if-not-exists, so Go falls back to a plain
    /// put that can overwrite another writer's entry (Go issue #2686).
    /// Every Rust engine's put-if-not-exists is exclusive, so there's no
    /// fallback.
    ///
    /// A put whose response was lost and retried can find the entry its
    /// first try wrote: an entry holding exactly `b` is taken for this
    /// writer's own (see [`super::Action::encode_entry`] on when another
    /// writer's entry can be the same).  A failure that leaves it unknown
    /// whether the entry landed is [`ErrorKind::Uncertain`]; other errors
    /// mean it didn't.
    ///
    /// `at` can be stale: a move of the tail can have deleted the entry
    /// after it, and the put then lands where no reader looks (Go's
    /// `CommitAt` reports it committed, and the change is lost).  A move
    /// writes `TAIL` before it deletes entries, and deletes only those
    /// more than [`LAG`] below it, so `TAIL` read after the put tells:
    /// at most `LAG` past the entry, it committed (a move that passed it
    /// folded it in); further, the entry may have landed where one was
    /// deleted, or committed and been folded right after, which is
    /// [`ErrorKind::Uncertain`] here, and a [`super::Store`] tells the two
    /// apart by its state where it can.  One read more per commit.
    ///
    /// [`ErrorKind::Exists`]: crate::ErrorKind::Exists
    /// [`ErrorKind::Uncertain`]: crate::ErrorKind::Uncertain
    pub fn commit_at(&self, at: Id, b: &[u8]) -> Result<()> {
        self.commit_at_or_uncertain(at, at, b)
    }

    /// [`Queue::commit_after`], for a caller with no state to tell a
    /// folded entry by: it's [`ErrorKind::Uncertain`].
    ///
    /// [`ErrorKind::Uncertain`]: crate::ErrorKind::Uncertain
    fn commit_at_or_uncertain(&self, at: Id, file: Id, b: &[u8]) -> Result<()> {
        match self.commit_after(at, file, b)? {
            Committed::Landed => Ok(()),
            Committed::Folded(e) => Err(e),
        }
    }

    /// [`Queue::commit_at`], by a writer that read `file` in `HEAD`.
    ///
    /// Only a committer writes `HEAD`.  If `at` is past `file` (entries
    /// [`Queue::probe`] found that their writers didn't record), it first
    /// moves `HEAD` up to `at`, so a Go writer, which commits after `HEAD`,
    /// can't take those positions; then, once its entry lands, to the
    /// entry.  The commit has happened once the entry is written, so a
    /// failed write of `HEAD` is ignored.
    ///
    /// An entry the tail has passed once written, or that was taken and is
    /// gone with the tail past it, is [`Committed::Folded`]: it may have
    /// committed and been folded into the base by a move, or have landed
    /// where a move had already deleted the entries, which no reader
    /// sees.
    pub(crate) fn commit_after(&self, at: Id, file: Id, b: &[u8]) -> Result<Committed> {
        let next = at.checked_add(1).ok_or_else(|| {
            Error::other(format!(
                "{}: corrupt journal: no position after {at}",
                self.path
            ))
        })?;
        if file < at {
            let _ = self.write_head(at);
        }
        let uri = self.uri(next);
        // Whatever happens, the next read probes again, and a probe that
        // overlaps the put doesn't keep what it found.
        self.committing.fetch_add(1, Ordering::SeqCst);
        let started = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.forget_probe();
        let result = self.put_entry(next, &uri, b);
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.committing.fetch_sub(1, Ordering::SeqCst);
        // The cache this commit sets after writing `HEAD` is kept only if
        // no other commit started from its start to then (its own two
        // steps are the only ones) and none is in flight: an older
        // commit's cache would hide a newer one's entry.
        let generation = started + 1;
        let tail = match result? {
            Put::Landed(tail) => tail,
            Put::Folded => return Ok(Committed::Folded(folded(&uri))),
        };
        if self.write_head(next).is_ok()
            && let Some(tail) = tail
        {
            let mut probed = self.probed.lock().unwrap();
            if self.committing.load(Ordering::SeqCst) == 0
                && self.generation.load(Ordering::SeqCst) == generation
            {
                *probed = Some(Probed {
                    file: next,
                    tail,
                    head: next,
                });
            }
        }
        Ok(Committed::Landed)
    }

    /// Writes entry `next`: see [`Queue::commit_after`].
    fn put_entry(&self, next: Id, uri: &Uri, b: &[u8]) -> Result<Put> {
        // A position the tail has already passed is gone for good: an
        // entry put there is never read, so don't put it, and the caller
        // tries again from the journal's state.  This only spares most
        // stale puts the ambiguity below; it guarantees nothing, as the
        // tail can pass the position right after this read.  The read of
        // TAIL after the put is what keeps commits right.
        if self.below_tail(next)? {
            return Err(Error::new(
                ErrorKind::Exists,
                format!("{uri}: below the journal's tail"),
            ));
        }
        match self.engine.put_if_not_exists(uri, b) {
            // The put made the file, so `next` was free.  An entry is
            // deleted only once `TAIL` is past it by more than `LAG`
            // (`delete_entries`), and `TAIL` never goes back, so with
            // `TAIL` at most `next + LAG` now, no entry was ever at `next`
            // before this one: a move that passed `next` read this entry
            // (a move fails on a missing entry) and folded it into the
            // base.  It committed, whether or not the tail passed it.
            Ok(()) => match self.read_tail_if_any() {
                Ok(Some((tail, _))) if next.saturating_add(LAG) < tail => {
                    // Another writer's entry may have been at `next`, and
                    // deleted: this one may never have counted.  Below the
                    // tail by more than `LAG`, it's never read (readers and
                    // moves read from `TAIL`), so it's removed.
                    let _ = self.delete_entries([next]);
                    Ok(Put::Folded)
                }
                // Folded by a move: committed, but `TAIL` isn't the
                // journal's state as of this entry, so none is cached.
                Ok(Some((tail, _))) if next < tail => Ok(Put::Landed(None)),
                Ok(tail) => Ok(Put::Landed(tail)),
                Err(e) => Err(uncertain(uri, e)),
            },
            Err(e) if e.is_exists() => match storage::get(&*self.engine, uri) {
                Ok(found) if found == b => Ok(Put::Landed(None)),
                // Another entry is there.  With `TAIL`, read after it, at
                // most `LAG` past it, no entry at `next` was ever deleted,
                // so this is the first one written there: this writer's
                // didn't land.  Further, its own may have landed (a lost
                // response), been folded in and deleted, and another
                // written there since.
                Ok(_) => match self.read_tail_if_any() {
                    Ok(Some((tail, _))) if next.saturating_add(LAG) < tail => Ok(Put::Folded),
                    Ok(_) => Err(e),
                    Err(r) => Err(uncertain(uri, r)),
                },
                // Gone: a move deleted it, with the tail past it by more
                // than `LAG`.  Whether it was this writer's (a lost
                // response, then a move) or another's can't be told.
                Err(r) if r.is_not_exist() => match self.below_tail(next) {
                    Ok(true) => Ok(Put::Folded),
                    _ => Err(uncertain(uri, r)),
                },
                Err(r) => Err(uncertain(uri, r)),
            },
            Err(e) => Err(e),
        }
    }

    /// Whether `TAIL` has passed entry `id`.
    fn below_tail(&self, id: Id) -> Result<bool> {
        Ok(self.read_tail_if_any()?.is_some_and(|(tail, _)| id < tail))
    }

    /// A reader of the entries from `tail` to `head`, concatenated (Go's
    /// `NewReader`).  Each entry is a BSUP stream, so the concatenation is
    /// one.
    pub fn reader(&self, head: Id, tail: Id) -> Reader {
        Reader {
            q: self.clone(),
            cursor: tail.saturating_sub(1),
            stop: head,
            buf: Vec::new(),
            off: 0,
        }
    }

    /// The URI of entry `id`.
    pub fn uri(&self, id: Id) -> Uri {
        self.path.join(&format!("{id}.{EXT}"))
    }

    /// Reads entry `id` (Go's `Load`).
    pub fn load(&self, id: Id) -> Result<Vec<u8>> {
        storage::get(&*self.engine, &self.uri(id))
    }

    /// Deletes the entries of `ids` more than [`LAG`] below the tail,
    /// skipping the others, ignoring failed deletes (Go's movers ignore
    /// them: they leave garbage, nothing a reader reads), and returns the
    /// positions it deleted.  It's the only way an entry is deleted
    /// (Go's `DeleteCommit`, which deletes any).
    ///
    /// It reads `TAIL` itself, so it holds whatever its caller did:
    /// `TAIL` never goes back (see [`super::Store::move_tail`]), so a
    /// position below the `TAIL` read is below the tail from then on, and
    /// one deleted is more than `LAG` below a tail already written.  The
    /// commit rule of [`Queue::commit_after`] rests on that.
    pub(crate) fn delete_entries(&self, ids: impl IntoIterator<Item = Id>) -> Result<Vec<Id>> {
        let (tail, _) = self.read_tail()?;
        let below = tail.saturating_sub(LAG);
        Ok(ids
            .into_iter()
            .filter(|&id| id < below && self.engine.delete(&self.uri(id)).is_ok())
            .collect())
    }

    /// The bounds of the entries to read, from `tail` to `head`, where a
    /// `head` or `tail` of [`NIL`] means the journal's own, or `None` if
    /// the journal is empty.
    fn bounds(&self, head: Id, tail: Id) -> Result<Option<(Id, Id)>> {
        let head = match head {
            NIL => self.read_head()?,
            h => h,
        };
        if head == NIL {
            return Ok(None);
        }
        let tail = match tail {
            NIL => self.read_tail()?.0,
            t => t,
        };
        Ok(Some((head, tail)))
    }

    /// A reader of the entries from `tail` to `head` (Go's `Open`), where
    /// a `head` or `tail` of [`NIL`] means the journal's own.  An empty
    /// journal reads as nothing.
    pub fn open_reader(&self, head: Id, tail: Id) -> Result<Reader> {
        Ok(match self.bounds(head, tail)? {
            Some((head, tail)) => self.reader(head, tail),
            None => self.reader(NIL, 1),
        })
    }

    /// Calls `f` on each value of the entries from `tail` to `head`, in
    /// order (Go's `OpenAsBSUP`), where a `head` or `tail` of [`NIL`] means
    /// the journal's own.  Each entry is read as a BSUP stream of its own.
    pub fn read_values(
        &self,
        head: Id,
        tail: Id,
        mut f: impl FnMut(Id, Value) -> Result<()>,
    ) -> Result<()> {
        let Some((head, tail)) = self.bounds(head, tail)? else {
            return Ok(());
        };
        for id in tail.max(1)..=head {
            for v in codec::from_bsup(&self.load(id)?)? {
                f(id, v)?;
            }
        }
        Ok(())
    }

    /// Takes the tail lock (Go's `putTailLockFile`), failing with
    /// [`ErrorKind::Exists`] if another holds it.
    ///
    /// [`ErrorKind::Exists`]: crate::ErrorKind::Exists
    ///
    /// The lock file holds a nonce, where Go's is empty, so that a write
    /// whose response was lost and retried takes its own lock rather than
    /// failing and leaving it held forever (see [`storage::put_once`]).
    /// If that can't be told, the lock is read once more: holding the
    /// nonce, it's this caller's; gone or holding another's, it isn't (only
    /// its holder removes it).  Only if that read fails too is the outcome
    /// [`ErrorKind::Uncertain`], and the lock may be left held, as a Go
    /// mover that dies holding it leaves it.
    ///
    /// [`ErrorKind::Uncertain`]: crate::ErrorKind::Uncertain
    pub(crate) fn lock_tail(&self) -> Result<()> {
        let nonce = uuid::Uuid::now_v7().to_string();
        let e = match storage::put_once(&*self.engine, &self.tail_lock_path, nonce.as_bytes()) {
            Err(e) if e.kind() == ErrorKind::Uncertain => e,
            r => return r,
        };
        match storage::get(&*self.engine, &self.tail_lock_path) {
            Ok(b) if b == nonce.as_bytes() => Ok(()),
            Ok(_) => Err(Error::new(ErrorKind::Exists, "tail lock held")),
            Err(r) if r.is_not_exist() => Err(Error::new(ErrorKind::Exists, "tail lock held")),
            Err(_) => Err(e),
        }
    }

    /// Releases the tail lock (Go's `deleteTailLockFile`).
    pub(crate) fn unlock_tail(&self) -> Result<()> {
        self.engine.delete(&self.tail_lock_path)
    }
}

/// Reads entries from a [`Queue`] as one stream (Go's `journal.Reader`).
pub struct Reader {
    q: Queue,
    cursor: Id,
    stop: Id,
    buf: Vec<u8>,
    off: usize,
}

impl Read for Reader {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        while self.off == self.buf.len() {
            if self.cursor >= self.stop {
                return Ok(0);
            }
            self.cursor += 1;
            self.buf = self
                .q
                .load(self.cursor)
                .map_err(|e| io::Error::other(e.to_string()))?;
            self.off = 0;
        }
        let n = b.len().min(self.buf.len() - self.off);
        b[..n].copy_from_slice(&self.buf[self.off..self.off + n]);
        self.off += n;
        Ok(n)
    }
}

/// Parses a `HEAD` (`"N"`) or `TAIL` (`"N M"`) file, as Go's
/// `strconv.ParseUint` would each number: decimal digits only.
fn parse_ids(b: &[u8]) -> Option<(Id, Id)> {
    let s = std::str::from_utf8(b).ok()?;
    let num = |s: &str| {
        if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        s.parse::<u64>().ok()
    };
    // Go splits on every space and ignores anything after the second
    // field.
    let mut list = s.split(' ');
    let id = num(list.next()?)?;
    match list.next() {
        None => Some((id, NIL)),
        Some(base) => Some((id, num(base)?)),
    }
}

/// Reads a `HEAD` or `TAIL` file (Go's `readID`).  A file that doesn't
/// parse is read again after a growing, randomized delay, since a Go
/// writer truncates and rewrites it in place and a reader can catch it
/// half written; after [`MAX_READ_RETRY`] tries, or about 3 s, it fails.
/// (The Rust engines replace a file whole, so only Go's writes, or a crash
/// during one, are ever seen half written.)
fn read_id(engine: &dyn Engine, uri: &Uri) -> Result<(Id, Id)> {
    let mut retry = 0;
    let mut timeout = Duration::from_millis(1);
    loop {
        let b = storage::get(engine, uri)?;
        if let Some(ids) = parse_ids(&b) {
            return Ok(ids);
        }
        retry += 1;
        if retry > MAX_READ_RETRY || timeout > Duration::from_secs(5) {
            return Err(Error::other(format!(
                "can read but not parse contents of journal HEAD: {}",
                String::from_utf8_lossy(&b)
            )));
        }
        std::thread::sleep(timeout);
        let t = 2 * timeout.as_nanos() as u64;
        timeout = Duration::from_nanos(t + jitter(t));
    }
}

/// A number in `[0, n)` that varies from call to call, for spreading out
/// retries (Go's `rand.Intn`).
fn jitter(n: u64) -> u64 {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as u64;
    // Mix the clock's low bits so consecutive calls differ.
    nanos.wrapping_mul(0x9e37_79b9_7f4a_7c15) % n.max(1)
}

/// What [`Queue::put_entry`] found: the entry landed (with the `TAIL` read
/// after, if it was), or may have been folded.
enum Put {
    Landed(Option<(Id, Id)>),
    Folded,
}

/// The error of a commit whose entry at `uri` the tail passed before the
/// commit could tell whether it counted.
fn folded(uri: &Uri) -> Error {
    Error::new(
        ErrorKind::Uncertain,
        format!(
            "{uri}: commit outcome unknown: the journal's history was moved \
             while it was written, so the change may or may not have been \
             made; check the table before trying again"
        ),
    )
}

/// The error of a commit whose entry may or may not have landed at `uri`.
fn uncertain(uri: &Uri, e: Error) -> Error {
    Error::new(
        ErrorKind::Uncertain,
        format!("{uri}: write outcome unknown: {e}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_head_and_tail() {
        assert_eq!(parse_ids(b"0"), Some((0, 0)));
        assert_eq!(parse_ids(b"15"), Some((15, 0)));
        assert_eq!(parse_ids(b"6 5"), Some((6, 5)));
        assert_eq!(parse_ids(b"6 5 junk"), Some((6, 5)));
        assert_eq!(parse_ids(b"18446744073709551615"), Some((u64::MAX, 0)));
        for b in [
            &b""[..],
            b" ",
            b"+1",
            b"-1",
            b"1 ",
            b"1  2",
            b"1\n",
            b"x",
            b"18446744073709551616",
            b"\xff",
        ] {
            assert_eq!(parse_ids(b), None, "{:?}", String::from_utf8_lossy(b));
        }
    }
}

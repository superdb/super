//! The journal's log of entries (Go's `journal.Queue`).

use std::io::{self, Read};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use superdb::Value;

use super::codec;
use crate::error::{Error, Result};
use crate::storage::{self, Engine, Uri};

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

    /// The position in `HEAD` (Go's `ReadHead`).
    pub fn read_head(&self) -> Result<Id> {
        Ok(read_id(&*self.engine, &self.head_path)?.0)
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

    /// Moves the tail to `id` and the base to `base`, without checking
    /// them (Go's `MoveTail`).  The caller must hold the journal's tail
    /// lock: `TAIL`, unlike `HEAD`, must always agree with the entries.
    pub fn move_tail(&self, id: Id, base: Id) -> Result<()> {
        self.write_tail(id, base)
    }

    /// The head, tail and base (Go's `Boundaries`).
    pub fn boundaries(&self) -> Result<(Id, Id, Id)> {
        let head = self.read_head()?;
        let (tail, base) = self.read_tail()?;
        Ok((head, tail, base))
    }

    /// Commits `b` after the entry in `HEAD`, returning its position (Go's
    /// `Commit`).  It fails with [`ErrorKind::Exists`] if another writer
    /// took the position first.
    ///
    /// [`ErrorKind::Exists`]: crate::ErrorKind::Exists
    pub fn commit(&self, b: &[u8]) -> Result<Id> {
        let head = self.read_head()?;
        self.commit_at(head, b)?;
        Ok(head + 1)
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
    /// [`ErrorKind::Exists`]: crate::ErrorKind::Exists
    pub fn commit_at(&self, at: Id, b: &[u8]) -> Result<()> {
        let next = at.checked_add(1).ok_or_else(|| {
            Error::other(format!(
                "{}: corrupt journal: no position after {at}",
                self.path
            ))
        })?;
        self.engine.put_if_not_exists(&self.uri(next), b)?;
        self.write_head(next)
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

    /// Deletes entry `id` (Go's `DeleteCommit`).
    pub fn delete_commit(&self, id: Id) -> Result<()> {
        self.engine.delete(&self.uri(id))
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
    pub(crate) fn lock_tail(&self) -> Result<()> {
        self.engine.put_if_not_exists(&self.tail_lock_path, b"")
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

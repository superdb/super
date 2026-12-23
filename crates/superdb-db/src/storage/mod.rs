//! Storage engines: where a lake's files live (Go's `pkg/storage`).
//!
//! An [`Engine`] gets, puts, lists and deletes objects named by URIs
//! ([`Uri`], from `superdb_sio::uri`, which ports Go's `storage.URI`).
//! The database reaches storage only through this trait, so a lake can
//! live on a local file system ([`FileSystem`]), in S3 ([`S3Engine`]), or in
//! memory for tests ([`MockEngine`]).  A [`Router`] is itself an engine
//! that hands each call to the engine for the URI's scheme.
//!
//! # Differences from Go
//!
//! * **No `context.Context`.**  Engine calls are synchronous and each is
//!   bounded (one file operation, or one request for S3).  Cancellation is
//!   the caller's: it stops between calls, and abandons a write by dropping
//!   its [`Writer`] without closing it.
//! * **Writes are all or nothing.**  Go's file engine writes `Put` straight
//!   into the target file (truncating it first), so a failed or abandoned
//!   write leaves a partial file in place of the old one.  Here a
//!   [`Writer`] publishes its object only on [`Writer::close`] (the file
//!   engine writes a temporary file and renames it, as Go's `pkg/fs`
//!   `Replacer` does for config files; S3 completes a multipart upload).
//!   Dropping a writer without closing it, on an error, a panic or a
//!   graceful shutdown, leaves any old object as it was.
//! * **Put-if-not-exists is exclusive on every engine.**  Go's S3 engine
//!   doesn't support it, and its journal falls back to a plain put that
//!   can clobber another writer's entry (Go issues #2686 and #2546).  The
//!   Rust S3 engine ([`S3Engine`]) uses S3's conditional writes
//!   (`If-None-Match: *`), failing with [`ErrorKind::Exists`] as the file
//!   engine does, so callers have no fallback path (P4-PLAN.md, decision
//!   4).
//! * Go's read-only HTTP engine and its in-memory `InternalEngine` (used
//!   for inputs given inline) aren't ported: the db doesn't use them.
//!   [`Router::enable`] installs a placeholder for the HTTP schemes,
//!   which fails every call as not yet supported.

#[cfg(test)]
pub(crate) mod faulty;
mod file;
mod inputs;
mod mock;
mod replace;
mod router;
mod s3;
mod s3_http;
mod s3_proxy;
#[cfg(test)]
pub(crate) use s3::PANIC_IN_FETCH;
mod stdio;

use std::fmt;
use std::io::{self, Read, Write};
use std::sync::Arc;

pub use file::FileSystem;
pub use inputs::EngineInputs;
pub use mock::{MockEngine, Op};
pub use replace::{FileReplacer, replace_file};
pub use router::{Router, new_local_engine, new_remote_engine};
pub use s3::{S3Config, S3Engine};
pub use stdio::StdioEngine;
pub use superdb_sio::uri::Uri;

pub use crate::error::{Error, ErrorKind, Result};

/// A storage engine (Go's `storage.Engine`).
///
/// Engines are shared by the threads of a query and of the service, so
/// they are `Send + Sync` and take `&self`; each call is safe to make
/// concurrently with any other.
pub trait Engine: Send + Sync {
    /// Opens the object at `uri` for reading.  A missing object is
    /// [`ErrorKind::NotExist`].
    fn get(&self, uri: &Uri) -> Result<Box<dyn Reader>>;

    /// Reads all of the object at `uri` (see [`get`]).  An engine whose
    /// [`Engine::get`] costs a request before the first read (S3's stat)
    /// can do it in one.
    fn get_all(&self, uri: &Uri) -> Result<Vec<u8>> {
        let mut r = self.get(uri)?;
        let mut b = Vec::new();
        r.read_to_end(&mut b).map_err(io_error)?;
        Ok(b)
    }

    /// Reads all of the object at `uri`, which exists and which writers
    /// replace, such as a journal's `HEAD`.  On Windows, a file can be
    /// missing for a moment while it's replaced, so the file engine waits
    /// there for it to come back; elsewhere, this is [`Engine::get_all`].
    /// It isn't for an object that may well not exist: finding that out
    /// takes the whole wait.
    fn get_replaced(&self, uri: &Uri) -> Result<Vec<u8>> {
        self.get_all(uri)
    }

    /// Starts writing the object at `uri`, creating any directories it
    /// needs.  The object appears, replacing any old one, only when the
    /// writer is closed (see [`Writer`]).
    fn put(&self, uri: &Uri) -> Result<Box<dyn Writer>>;

    /// Writes `data` as the object at `uri` if no object is there,
    /// exclusively: of several concurrent callers for one URI, exactly one
    /// succeeds and the others fail with [`ErrorKind::Exists`].  The
    /// object appears whole (Go's file engine shows a partial one).  A
    /// failure after which the object may have been written anyway (a
    /// lost connection, a timeout, a server error) is
    /// [`ErrorKind::Uncertain`]; any other means it wasn't.  The journal
    /// commits entries with this (Go's `PutIfNotExists`).
    fn put_if_not_exists(&self, uri: &Uri, data: &[u8]) -> Result<()>;

    /// Reads all of the object at `uri` and its version, for
    /// [`Engine::replace_if`].  By default, the version is a hash of the
    /// content.
    fn get_versioned(&self, uri: &Uri) -> Result<(Vec<u8>, Version)> {
        let b = self.get_replaced(uri)?;
        let v = Version::of(&b);
        Ok((b, v))
    }

    /// Replaces the object at `uri` with `data` only if it's still at
    /// `version` (from [`Engine::get_versioned`]); if it changed or is
    /// gone, nothing is written and it fails with [`ErrorKind::Changed`].
    /// A request that's delayed and lands late can't then undo a later
    /// write.  Failures whose outcome is unknown are
    /// [`ErrorKind::Uncertain`], as for [`Engine::put_if_not_exists`].
    /// The journal writes `TAIL` with this.  By default, not supported.
    fn replace_if(&self, uri: &Uri, data: &[u8], version: &Version) -> Result<()> {
        let _ = (uri, data, version);
        Err(Error::new(
            ErrorKind::NotSupported,
            "conditional replace not supported",
        ))
    }

    /// Deletes the object at `uri`.  A missing object is
    /// [`ErrorKind::NotExist`].
    fn delete(&self, uri: &Uri) -> Result<()>;

    /// Deletes everything under `uri` (Go's `DeleteByPrefix`).  A missing
    /// prefix is not an error.  The file engine removes the file or
    /// directory tree at the path, and the S3 engine every key that starts
    /// with it, so callers pass a prefix that ends at a path element (as
    /// Go's db does: a table's directory, whose name is a fixed-length ID).
    fn delete_by_prefix(&self, uri: &Uri) -> Result<()>;

    /// Whether an object exists at `uri`.
    fn exists(&self, uri: &Uri) -> Result<bool>;

    /// The size in bytes of the object at `uri`.  A missing object is
    /// [`ErrorKind::NotExist`].
    fn size(&self, uri: &Uri) -> Result<u64>;

    /// The objects directly under `uri`, sorted by name (as Go's
    /// `os.ReadDir` sorts them).  The file engine includes directories.
    fn list(&self, uri: &Uri) -> Result<Vec<Info>>;
}

/// An object's version, for [`Engine::replace_if`]: S3's ETag, or a hash
/// of the content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version(pub String);

impl Version {
    /// The version of content `b` for engines with none of their own.
    /// Equal content has equal versions, as S3's ETag of a whole put.
    pub fn of(b: &[u8]) -> Version {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        b.hash(&mut h);
        Version(format!("{:016x}-{}", h.finish(), b.len()))
    }
}

/// The error of a conditional replace whose object changed.
pub fn changed(uri: &Uri) -> Error {
    Error::new(
        ErrorKind::Changed,
        format!("{uri}: changed since it was read"),
    )
}

/// An entry of [`Engine::list`] (Go's `storage.Info`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    /// The entry's name in its directory.
    pub name: String,
    /// The entry's size in bytes.
    pub size: u64,
}

/// An object open for reading (Go's `storage.Reader`, an `io.Reader`,
/// `io.ReaderAt` and `io.Closer`, and its optional `Sizer`).  Dropping it
/// closes it.  Read errors are in Go's words, e.g., "read /a/b: is a
/// directory".
pub trait Reader: Read + Send {
    /// Reads into `buf` from `offset`, without moving the read position,
    /// returning how many bytes were read (fewer than `buf.len()` only at
    /// the end of the object, or from an engine that reads in pieces).
    /// Go's `io.ReaderAt`; an engine that can't read at an offset (e.g.,
    /// standard input) fails with [`io::ErrorKind::Unsupported`].
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let _ = (buf, offset);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            Error::not_supported().message(),
        ))
    }

    /// The object read at offsets from any number of threads at once,
    /// if the engine's readers can be (see [`Reader::read_at`]).
    fn shared(&self) -> Option<Arc<dyn superdb::bsup::ReadAt>> {
        None
    }

    /// The object's size in bytes (Go's `storage.Size` of a reader).
    fn size(&self) -> Result<u64> {
        Err(Error::not_supported())
    }

    /// Moves the read position to `offset` (Go's `io.Seeker`, which Go's
    /// S3 reader is).  An engine whose readers can't seek fails with
    /// [`io::ErrorKind::Unsupported`].
    fn seek_to(&mut self, offset: u64) -> io::Result<()> {
        let _ = offset;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            Error::not_supported().message(),
        ))
    }
}

/// A [`Reader`] that can seek, as `std::io::Seek`, for readers of formats
/// that seek (BSUP's seekable reads, Parquet).  It needs a reader with
/// [`Reader::size`] and [`Reader::seek_to`].
pub struct SeekableReader {
    r: Box<dyn Reader>,
    pos: u64,
    size: u64,
}

impl SeekableReader {
    /// Wraps `r`, which is at its start.  A reader that doesn't know its
    /// size can't seek from the end.
    pub fn new(r: Box<dyn Reader>) -> Result<SeekableReader> {
        let size = r.size().unwrap_or(u64::MAX);
        Ok(SeekableReader { r, pos: 0, size })
    }
}

impl Read for SeekableReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.r.read(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl io::Seek for SeekableReader {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        let pos = match to {
            io::SeekFrom::Start(n) => Some(n),
            io::SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            io::SeekFrom::End(d) => self.size.checked_add_signed(d),
        };
        let Some(pos) = pos else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek to a negative position",
            ));
        };
        self.r.seek_to(pos)?;
        self.pos = pos;
        Ok(pos)
    }
}

/// An object being written (Go's `io.WriteCloser` from `Engine.Put`).
///
/// Nothing is visible under the URI until [`Writer::close`] succeeds.
/// Dropping a writer without closing it abandons the write, leaving any
/// old object in place; that is how a writer is aborted on an error, a
/// panic or a cancellation (see [`Writer::abort`]).  Write errors are in
/// Go's words, naming the object's path.
pub trait Writer: Write + Send {
    /// Finishes the write and publishes the object, replacing any old one
    /// (Go's `Close`).
    fn close(self: Box<Self>) -> Result<()>;

    /// Abandons the write, as dropping the writer does; spelled out for
    /// callers that want to say so.
    fn abort(self: Box<Self>) {}
}

/// Reads the whole object at `uri` (Go's `storage.Get`).
pub fn get(engine: &dyn Engine, uri: &Uri) -> Result<Vec<u8>> {
    engine.get_all(uri)
}

/// Writes `data` as the object at `uri`, replacing any old one (Go's
/// `storage.Put` of a reader of `data`).
pub fn put(engine: &dyn Engine, uri: &Uri, data: &[u8]) -> Result<()> {
    put_reader(engine, uri, &mut &data[..])
}

/// Writes what `r` reads as the object at `uri`, replacing any old one
/// (Go's `storage.Put`).  If reading or writing fails, the write is
/// abandoned and any old object stays.
pub fn put_reader(engine: &dyn Engine, uri: &Uri, r: &mut dyn Read) -> Result<()> {
    let mut w = engine.put(uri)?;
    io::copy(r, &mut w).map_err(io_error)?;
    w.close()
}

/// Writes `data` as the object at `uri` if no object is there, as
/// [`Engine::put_if_not_exists`] does, but takes an existing object that
/// holds exactly `data` for this call's own write.
///
/// A put whose response is lost (a dropped connection) is retried by the
/// S3 client, and the retry finds the object the first try wrote: the
/// engine then reports [`ErrorKind::Exists`] although the write happened.
/// Reading the object back tells the two apart, as long as `data` is
/// unique to the call, or another caller's write of the same `data` may
/// count as this one's.  The outcome is unknown, [`ErrorKind::Uncertain`],
/// if the read back fails or finds no object (a journal entry that
/// landed can be folded into a base and deleted before it's read back),
/// as it is when the engine says so.
pub fn put_once(engine: &dyn Engine, uri: &Uri, data: &[u8]) -> Result<()> {
    let e = match engine.put_if_not_exists(uri, data) {
        Err(e) if e.is_exists() => e,
        r => return r,
    };
    match get(engine, uri) {
        Ok(b) if b == data => Ok(()),
        Ok(_) => Err(e),
        Err(r) => Err(Error::new(
            ErrorKind::Uncertain,
            format!("{uri}: write outcome unknown: {r}"),
        )),
    }
}

/// The [`Error`] of an I/O error from a [`Reader`] or [`Writer`], whose
/// message is already in Go's words.
pub fn io_error(e: io::Error) -> Error {
    let kind = match e.kind() {
        io::ErrorKind::NotFound => ErrorKind::NotExist,
        io::ErrorKind::AlreadyExists => ErrorKind::Exists,
        io::ErrorKind::Unsupported => ErrorKind::NotSupported,
        _ => ErrorKind::Other,
    };
    Error::new(kind, e.to_string())
}

/// The scheme a [`Router`] picks an engine by (Go's `storage.Scheme`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Scheme {
    File,
    Stdio,
    Http,
    Https,
    S3,
}

impl Scheme {
    /// The scheme of `uri`: [`Scheme::File`] for a bare path.
    pub fn of(uri: &Uri) -> Scheme {
        match uri.scheme() {
            "file" => Scheme::File,
            "stdio" => Scheme::Stdio,
            "http" => Scheme::Http,
            "https" => Scheme::Https,
            _ => Scheme::S3,
        }
    }

    /// The scheme as Go writes it, e.g., "s3".
    pub fn as_str(self) -> &'static str {
        match self {
            Scheme::File => "file",
            Scheme::Stdio => "stdio",
            Scheme::Http => "http",
            Scheme::Https => "https",
            Scheme::S3 => "s3",
        }
    }
}

impl fmt::Display for Scheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

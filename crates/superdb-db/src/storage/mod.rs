//! Storage engines: where a lake's files live (Go's `pkg/storage`).
//!
//! An [`Engine`] gets, puts, lists and deletes objects named by URIs
//! ([`Uri`], from `superdb_sio::uri`, which ports Go's `storage.URI`).
//! The database reaches storage only through this trait, so a lake can
//! live on a local file system ([`FileSystem`]), in S3 (P4-11), or in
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
//!   Rust S3 engine is to use S3's conditional writes (`If-None-Match:
//!   *`), failing with [`ErrorKind::Exists`] as the file engine does, so
//!   callers have no fallback path (P4-PLAN.md, decision 4).
//! * Go's read-only HTTP engine and its in-memory `InternalEngine` (used
//!   for inputs given inline) aren't ported: the db doesn't use them.
//!   [`Router::enable`] installs a placeholder for the HTTP and S3
//!   schemes, which fails every call as not yet supported.

mod file;
mod mock;
mod replace;
mod router;
mod stdio;

use std::fmt;
use std::io::{self, Read, Write};

pub use file::FileSystem;
pub use mock::{MockEngine, Op};
pub use replace::{FileReplacer, replace_file};
pub use router::{Router, new_local_engine, new_remote_engine};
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

    /// Starts writing the object at `uri`, creating any directories it
    /// needs.  The object appears, replacing any old one, only when the
    /// writer is closed (see [`Writer`]).
    fn put(&self, uri: &Uri) -> Result<Box<dyn Writer>>;

    /// Writes `data` as the object at `uri` if no object is there,
    /// exclusively: of several concurrent callers for one URI, exactly one
    /// succeeds and the others fail with [`ErrorKind::Exists`].  (On the
    /// file engine, as in Go, a concurrent reader can see a partial
    /// object.)  The
    /// journal commits entries with this (Go's `PutIfNotExists`).
    fn put_if_not_exists(&self, uri: &Uri, data: &[u8]) -> Result<()>;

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

    /// The object's size in bytes (Go's `storage.Size` of a reader).
    fn size(&self) -> Result<u64> {
        Err(Error::not_supported())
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
    let mut r = engine.get(uri)?;
    let mut b = Vec::new();
    r.read_to_end(&mut b).map_err(io_error)?;
    Ok(b)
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

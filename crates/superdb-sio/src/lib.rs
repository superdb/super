//! Readers and writers of SuperDB's I/O formats (port of Go's `sio`
//! packages).  One module per format, plus [`anyio`], which looks up a
//! format's reader or writer by name and detects the format of an input.
//!
//! | Rust module | Go source |
//! |-------------|-----------|
//! | [`anyio`]   | `sio/anyio` |
//! | [`arrowio`] | `sio/arrowio` |
//! | [`csvio`]   | `sio/csvio`, Go's `encoding/csv` |
//! | [`jsonio`]  | `sio/jsonio` |
//! | [`lineio`]  | `sio/lineio` |
//! | [`parquetio`] | `sio/parquetio` |
//! | [`supio`]   | `sio/supio` |
//! | [`zeekio`]  | `sio/zeekio` |
//! | `flatten`   | `runtime/sam/expr/flatten.go` |
//!
//! Go's readers return `super.Value`s from `Read` and its writers are
//! `vio.Pusher`s, which take vectors.  Here readers implement [`Reader`],
//! returning `superdb::Value`s, and writers implement [`Writer`], whose
//! [`push`](Writer::push) takes vectors.  As in Go, the text writers walk
//! a pushed vector value by value ([`write_vec`], Go's `sbuf.WriteVec`)
//! and the BSUP writer encodes vectors as they are.

use std::fmt;

pub mod anyio;
pub mod arrowio;
pub mod csvio;
mod flatten;
pub mod goerr;
pub mod httpopts;
pub mod jsonio;
pub mod lineio;
pub mod parquetio;
pub mod sonic;
pub mod supio;
pub mod uri;
mod util;

/// Go's `strconv.Quote` (`%q`), for errors worded as Go's.
pub use util::go_quote;
pub mod zeekio;

/// The user's home directory, as Go's `os.UserHomeDir` finds it:
/// `%USERPROFILE%` on Windows and `$HOME` elsewhere, or `None` if it is
/// unset or empty.  (Go's AWS SDK finds `~/.aws` the same way.)
pub fn home_dir() -> Option<std::path::PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|h| !h.is_empty())
        .map(std::path::PathBuf::from)
}

use superdb::Value;

/// An error reading or writing a format.  Its message is Go's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    msg: String,
    unsupported: bool,
}

impl Error {
    /// Returns an error with message `msg`.
    pub fn new(msg: impl Into<String>) -> Error {
        Error {
            msg: msg.into(),
            unsupported: false,
        }
    }

    /// Returns an error for something Go supports that isn't ported yet,
    /// described by `what` (e.g., "parquet input").
    pub fn unsupported(what: impl Into<String>) -> Error {
        Error {
            msg: what.into(),
            unsupported: true,
        }
    }

    /// Whether the error is for something not ported yet (see
    /// [`Error::unsupported`]), whose message is what isn't.
    pub fn is_unsupported(&self) -> bool {
        self.unsupported
    }

    /// Returns the error with `prefix` and ": " before its message (as
    /// Go's `fmt.Errorf("prefix: %w", err)`).
    pub fn prefixed(self, prefix: &str) -> Error {
        Error {
            msg: format!("{prefix}: {}", self.msg),
            unsupported: self.unsupported,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.unsupported {
            return write!(f, "not yet supported by the Rust port: {}", self.msg);
        }
        f.write_str(&self.msg)
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Error {
        Error::new(err.to_string())
    }
}

impl From<superdb::Error> for Error {
    fn from(err: superdb::Error) -> Error {
        Error::new(err.to_string())
    }
}

/// A reader of values (Go's `sio.Reader`).
pub trait Reader {
    /// Returns the next value, or `None` at the end of the input.  After an
    /// error, the reader shouldn't be read again.
    fn read(&mut self) -> Result<Option<Value>, Error>;

    /// The type of the input's values, if its format knows it from the
    /// input's schema (Go's `sio.Typer`, for Parquet and Arrow), in the
    /// reader's context.
    fn schema_type(&self) -> Option<superdb::Type> {
        None
    }

    /// The names of the input's columns, if its format begins with a
    /// header (CSV and TSV), which this reads if it hasn't been read.
    fn header(&mut self) -> Result<Option<Vec<String>>, Error> {
        Ok(None)
    }
}

/// A [`Reader`] of the values of a [`VecReader`]'s vectors.
pub struct VecValues<R: VecReader> {
    reader: R,
    vals: std::collections::VecDeque<Value>,
}

impl<R: VecReader> VecValues<R> {
    /// Returns a reader of the values of `reader`'s vectors.
    pub fn new(reader: R) -> VecValues<R> {
        VecValues {
            reader,
            vals: Default::default(),
        }
    }
}

impl<R: VecReader> Reader for VecValues<R> {
    fn read(&mut self) -> Result<Option<Value>, Error> {
        while self.vals.is_empty() {
            match self.reader.read_vec()? {
                None => return Ok(None),
                Some(vec) => self.vals.extend(superdb_vector::to_values(&vec)?),
            }
        }
        Ok(self.vals.pop_front())
    }

    fn schema_type(&self) -> Option<superdb::Type> {
        self.reader.schema_type()
    }
}

impl<R: VecReader + ?Sized> VecReader for Box<R> {
    fn read_vec(&mut self) -> Result<Option<superdb_vector::Any>, Error> {
        (**self).read_vec()
    }

    fn schema_type(&self) -> Option<superdb::Type> {
        (**self).schema_type()
    }
}

/// A reader of vectors: the Parquet and Arrow readers, which, as Go's
/// Parquet reader does, build vectors from Arrow arrays rather than
/// values.
pub trait VecReader: Send {
    /// Returns the next vector, or `None` at the end of the input.
    fn read_vec(&mut self) -> Result<Option<superdb_vector::Any>, Error>;

    /// The type of the input's values, if its format knows it (Go's
    /// `sio.Typer`), in the reader's context.
    fn schema_type(&self) -> Option<superdb::Type> {
        None
    }
}

/// A writer of values (Go's `sio.WriteCloser`).
pub trait Writer {
    /// Writes a value.
    fn write(&mut self, val: &Value) -> Result<(), Error>;

    /// Writes a batch of values, as Go's writers take a vector.  It writes
    /// each value unless the writer treats a batch specially (a BSUP
    /// writer ends a column frame only between batches, as Go's does).
    fn write_batch(&mut self, vals: &[Value]) -> Result<(), Error> {
        for v in vals {
            self.write(v)?;
        }
        Ok(())
    }

    /// Writes the values of a vector (Go's `Push`).  As Go's text writers
    /// do, it writes each value in turn ([`write_vec`]); the BSUP writer
    /// encodes the vector itself.
    fn push(&mut self, vec: &superdb_vector::Any) -> Result<(), Error> {
        write_vec(self, vec)
    }

    /// Flushes what the writer buffers and ends the output (Go's
    /// `Close`).  It must be called once, after the last write.
    fn close(&mut self) -> Result<(), Error>;
}

/// Go's `sbuf.WriteVec`: writes the values of `vec` to `w` one at a time,
/// each made from its type and body (Go's `vector.ValueAt`) as it's
/// written.
pub fn write_vec<W: Writer + ?Sized>(w: &mut W, vec: &superdb_vector::Any) -> Result<(), Error> {
    let mut b = superdb_vector::scode::Builder::new();
    // The context only holds the types of type values decoded, so one
    // serves the whole vector.
    let sctx = superdb_vector::value_context(vec)?;
    for slot in 0..vec.len() {
        let (typ, body) = superdb_vector::value_at(&mut b, vec, slot);
        w.write(&Value::decode(&sctx, &typ, body)?)?;
    }
    Ok(())
}

impl<R: Reader + ?Sized> Reader for Box<R> {
    fn read(&mut self) -> Result<Option<Value>, Error> {
        (**self).read()
    }

    fn schema_type(&self) -> Option<superdb::Type> {
        (**self).schema_type()
    }

    fn header(&mut self) -> Result<Option<Vec<String>>, Error> {
        (**self).header()
    }
}

impl<W: Writer + ?Sized> Writer for Box<W> {
    fn write(&mut self, val: &Value) -> Result<(), Error> {
        (**self).write(val)
    }

    fn write_batch(&mut self, vals: &[Value]) -> Result<(), Error> {
        (**self).write_batch(vals)
    }

    fn push(&mut self, vec: &superdb_vector::Any) -> Result<(), Error> {
        (**self).push(vec)
    }

    fn close(&mut self) -> Result<(), Error> {
        (**self).close()
    }
}

thread_local! {
    /// Whether this thread is in [`catch_panic`], whose panics aren't
    /// printed by the panic hook.
    static CATCHING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f`, a call into a library (arrow-rs, parquet) that can panic on
/// corrupt input, giving its panic's message as an error.  Only calls into
/// those libraries belong here, so a panic of our own isn't taken for
/// corrupt input.  The panic hook doesn't print the panics it catches
/// unless RUST_BACKTRACE is set (on this thread; others print as before).
pub(crate) fn catch_panic<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        let verbose = std::env::var_os("RUST_BACKTRACE").is_some_and(|v| v != "0");
        std::panic::set_hook(Box::new(move |info| {
            if verbose || !CATCHING.with(|c| c.get()) {
                prev(info);
            }
        }));
    });
    let was = CATCHING.with(|c| c.replace(true));
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    CATCHING.with(|c| c.set(was));
    r.map_err(|panic| {
        if let Some(s) = panic.downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = panic.downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic".to_string()
        }
    })
}

//! Readers and writers of SuperDB's I/O formats (port of Go's `sio`
//! packages).  One module per format, plus [`anyio`], which looks up a
//! format's reader or writer by name and detects the format of an input.
//!
//! | Rust module | Go source |
//! |-------------|-----------|
//! | [`anyio`]   | `sio/anyio` |
//! | [`csvio`]   | `sio/csvio`, Go's `encoding/csv` |
//! | [`jsonio`]  | `sio/jsonio` |
//! | [`lineio`]  | `sio/lineio` |
//! | [`supio`]   | `sio/supio` |
//! | [`zeekio`]  | `sio/zeekio` |
//! | `flatten`   | `runtime/sam/expr/flatten.go` |
//!
//! Go's readers return `super.Value`s from `Read` and its writers take
//! vectors, which they turn into values.  Here readers implement
//! [`Reader`], returning `superdb::Value`s, and writers implement
//! [`Writer`], taking them.

use std::fmt;

pub mod anyio;
pub mod csvio;
mod flatten;
pub mod goerr;
pub mod jsonio;
pub mod lineio;
pub mod sonic;
pub mod supio;
pub mod uri;
mod util;

/// Go's `strconv.Quote` (`%q`), for errors worded as Go's.
pub use util::go_quote;
pub mod zeekio;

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

    /// Flushes what the writer buffers and ends the output (Go's
    /// `Close`).  It must be called once, after the last write.
    fn close(&mut self) -> Result<(), Error>;
}

impl<R: Reader + ?Sized> Reader for Box<R> {
    fn read(&mut self) -> Result<Option<Value>, Error> {
        (**self).read()
    }
}

impl<W: Writer + ?Sized> Writer for Box<W> {
    fn write(&mut self, val: &Value) -> Result<(), Error> {
        (**self).write(val)
    }

    fn write_batch(&mut self, vals: &[Value]) -> Result<(), Error> {
        (**self).write_batch(vals)
    }

    fn close(&mut self) -> Result<(), Error> {
        (**self).close()
    }
}

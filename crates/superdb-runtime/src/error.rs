//! The runtime's error type.
//!
//! Go's runtime returns `error` values whose text is what users (and the
//! ztests) see, so an [`Error`] is its message.

use std::fmt;

/// An error from building or running a query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error(String);

/// The runtime's result type.
pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// Returns an error with message `msg`.
    pub fn new(msg: impl Into<String>) -> Error {
        Error(msg.into())
    }

    /// Returns the error with `prefix` and ": " in front of its message
    /// (Go's `fmt.Errorf("%s: %w", prefix, err)`).
    pub fn prefixed(self, prefix: &str) -> Error {
        Error(format!("{prefix}: {}", self.0))
    }

    /// Returns the error's message.
    pub fn message(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<superdb::Error> for Error {
    fn from(err: superdb::Error) -> Error {
        Error(err.to_string())
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Error {
        Error(err.to_string())
    }
}

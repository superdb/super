//! The database's error type.
//!
//! Go's database code returns `error` values whose text is what users and
//! the ztests see, and it tells some apart with `errors.Is` against
//! sentinel errors (`fs.ErrNotExist`, `storage.ErrNotSupported`,
//! `os.IsExist` for a lost put-if-not-exists race, and later
//! `tables.ErrExists` and friends), often after wrapping them with
//! `fmt.Errorf("%s: %w", ...)`.  An [`Error`] is its message plus an
//! [`ErrorKind`] that stands in for the sentinel, so wrapping keeps the
//! kind as `%w` does.  Later units add kinds as they need them (the
//! service maps kinds to HTTP status codes, as Go's `srverr` does).

use std::fmt;

/// What kind of failure an [`Error`] is, for callers that act on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The object doesn't exist (Go's `fs.ErrNotExist`).
    NotExist,
    /// The object already exists, so a put-if-not-exists lost (Go's
    /// `os.IsExist`).  The journal retries at the next position on this.
    Exists,
    /// The engine doesn't support the call (Go's
    /// `storage.ErrNotSupported`).
    NotSupported,
    /// A commit has no actions (Go's `commits.ErrEmptyTransaction`).
    EmptyTransaction,
    /// A journal store's key is already taken (Go's
    /// `journal.ErrKeyExists`).
    KeyExists,
    /// A journal store has no such key (Go's `journal.ErrNoSuchKey`).
    NoSuchKey,
    /// A journal store's entry failed the caller's constraint (Go's
    /// `journal.ErrConstraint`).
    Constraint,
    /// A table of that name exists (Go's `tables.ErrExists`).
    TableExists,
    /// No such table (Go's `tables.ErrNotFound`).
    TableNotFound,
    /// A table can't have the name (see
    /// [`crate::tables::validate_name`]).
    InvalidTableName,
    /// A table and a folder would share a name.  This is never
    /// [`ErrorKind::TableExists`], so CREATE TABLE IF NOT EXISTS fails
    /// when a folder has the name.
    FolderConflict,
    /// A branch of that name exists (Go's `branches.ErrExists`).
    BranchExists,
    /// No such branch (Go's `branches.ErrNotFound`).
    BranchNotFound,
    /// No such commit or data object (Go's `commits.ErrNotFound`, "commit
    /// object not found"), which the service reports as 404.
    CommitNotFound,
    /// No lake at the path (Go's `db.ErrNotExist`).
    DatabaseNotExist,
    /// A lake is already at the path (Go's `db.ErrExist`).
    DatabaseExists,
    /// A write whose outcome is unknown: it may or may not have happened
    /// (see [`crate::storage::put_once`]).
    Uncertain,
    /// A conditional replace found the object changed (or gone) since
    /// the version it was given (HTTP's 412 Precondition Failed).
    Changed,
    /// Any other failure.
    Other,
}

/// An error from the database or its storage: a kind and Go's message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    kind: ErrorKind,
    msg: String,
}

/// The database's result type.
pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// Returns an error of `kind` with message `msg`.
    pub fn new(kind: ErrorKind, msg: impl Into<String>) -> Error {
        Error {
            kind,
            msg: msg.into(),
        }
    }

    /// Returns an error of kind [`ErrorKind::Other`].
    pub fn other(msg: impl Into<String>) -> Error {
        Error::new(ErrorKind::Other, msg)
    }

    /// Go's `fs.ErrNotExist`, "file does not exist", which Go's file
    /// engine returns for any missing file (dropping the path).
    pub fn not_exist() -> Error {
        Error::new(ErrorKind::NotExist, "file does not exist")
    }

    /// Go's `storage.ErrNotSupported`.
    pub fn not_supported() -> Error {
        Error::new(
            ErrorKind::NotSupported,
            "method call on storage engine not supported",
        )
    }

    /// The error's kind.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The error's message.
    pub fn message(&self) -> &str {
        &self.msg
    }

    /// Whether the error is (or wraps) Go's `fs.ErrNotExist`.
    pub fn is_not_exist(&self) -> bool {
        self.kind == ErrorKind::NotExist
    }

    /// Whether the error is a lost put-if-not-exists (Go's `os.IsExist`).
    pub fn is_exists(&self) -> bool {
        self.kind == ErrorKind::Exists
    }

    /// Returns the error with `prefix` and ": " in front of its message,
    /// keeping its kind (Go's `fmt.Errorf("%s: %w", prefix, err)`).
    pub fn wrap(self, prefix: impl fmt::Display) -> Error {
        Error {
            kind: self.kind,
            msg: format!("{prefix}: {}", self.msg),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for Error {}

impl From<superdb_runtime::error::Error> for Error {
    fn from(e: superdb_runtime::error::Error) -> Error {
        Error::other(e.message())
    }
}

impl From<Error> for superdb_runtime::error::Error {
    fn from(e: Error) -> superdb_runtime::error::Error {
        superdb_runtime::error::Error::new(e.msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_keeps_kind() {
        let e = Error::not_exist().wrap("t/main");
        assert_eq!(e.to_string(), "t/main: file does not exist");
        assert!(e.is_not_exist());
        assert_eq!(
            Error::not_supported().to_string(),
            "method call on storage engine not supported"
        );
    }
}

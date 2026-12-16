//! The client's errors.

use std::fmt;

use superdb_compiler::srcfiles::ErrorList;

use crate::api;
use crate::auth0;

/// An error from the client: a response with an error status, one of
/// Go's sentinel errors, an Auth0 error, a query's compilation errors, or
/// any other failure (a connection, a malformed response).
#[derive(Clone, Debug)]
pub enum Error {
    /// A response with a status outside 2xx (Go's `ErrorResponse`).
    Response(ErrorResponse),
    /// Go's `ErrTableNotFound`.
    TableNotFound,
    /// Go's `ErrTableExists`.
    TableExists,
    /// Go's `ErrBranchNotFound`.
    BranchNotFound,
    /// Go's `ErrBranchExists`.
    BranchExists,
    /// An error from Auth0 (Go's `auth0.APIError`).
    Auth0(auth0::ApiError),
    /// The errors of a query that didn't compile, placed in its source
    /// files.
    Compile(ErrorList),
    /// Any other error, by its message.
    Other(String),
}

/// A response with an error status (Go's `ErrorResponse`).
#[derive(Clone, Debug)]
pub struct ErrorResponse {
    /// The HTTP status code.
    pub status: u16,
    /// The error in the response's body.
    pub err: ResponseError,
}

/// The error in a response's body: the service's JSON error, or the body
/// as text when it isn't JSON.
#[derive(Clone, Debug)]
pub enum ResponseError {
    Api(api::Error),
    Text(String),
}

impl fmt::Display for ResponseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResponseError::Api(e) => write!(f, "{e}"),
            ResponseError::Text(s) => f.write_str(s),
        }
    }
}

impl Error {
    /// The HTTP status of an error response, if this is one.
    pub fn status(&self) -> Option<u16> {
        match self {
            Error::Response(r) => Some(r.status),
            _ => None,
        }
    }

    /// Whether this is an error response with `status` (Go's
    /// `errIsStatus`).
    pub fn is_status(&self, status: u16) -> bool {
        self.status() == Some(status)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Response(r) => write!(f, "status code {}: {}", r.status, r.err),
            Error::TableNotFound => f.write_str("table not found"),
            Error::TableExists => f.write_str("table exists"),
            Error::BranchNotFound => f.write_str("branch not found"),
            Error::BranchExists => f.write_str("branch exists"),
            Error::Auth0(e) => write!(f, "{e}"),
            Error::Compile(list) => write!(f, "{list}"),
            Error::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for Error {}

impl From<Error> for superdb_db::Error {
    /// The database's error of the same message, whose kind is
    /// [`NotExist`](superdb_db::ErrorKind::NotExist) for what doesn't
    /// exist and [`Exists`](superdb_db::ErrorKind::Exists) for what
    /// already does.
    fn from(e: Error) -> superdb_db::Error {
        use superdb_db::ErrorKind;
        let kind = match &e {
            Error::TableNotFound | Error::BranchNotFound => ErrorKind::NotExist,
            Error::TableExists | Error::BranchExists => ErrorKind::Exists,
            Error::Response(r) if r.status == 404 => ErrorKind::NotExist,
            Error::Response(r) if r.status == 409 => ErrorKind::Exists,
            _ => ErrorKind::Other,
        };
        superdb_db::Error::new(kind, e.to_string())
    }
}

impl From<Error> for superdb_runtime::error::Error {
    fn from(e: Error) -> superdb_runtime::error::Error {
        superdb_runtime::error::Error::new(e.to_string())
    }
}

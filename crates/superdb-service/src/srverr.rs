//! Errors with a kind that says how to report them (Go's
//! `service/srverr`), and the JSON error responses made from them (Go's
//! `errorResponse` in `service/request.go`).

use std::fmt;

use superdb_client::api;
use superdb_compiler::srcfiles::ErrorList;
use superdb_db::ErrorKind;

/// A class of error (Go's `srverr.Kind`), which the service turns into
/// an HTTP status code.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Other,
    Conflict,
    Exists,
    Forbidden,
    Invalid,
    NoCredentials,
    NotFound,
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Kind::Conflict => "conflict with pending operation",
            Kind::Exists => "item already exists",
            Kind::Invalid => "invalid operation",
            Kind::Forbidden => "forbidden",
            Kind::NoCredentials => "missing authentication credentials",
            Kind::NotFound => "item does not exist",
            Kind::Other => "other error",
        })
    }
}

impl Kind {
    /// The HTTP status of an error of this kind (Go's `errorResponse`).
    pub fn status(self) -> u16 {
        match self {
            Kind::Invalid | Kind::Exists => 400,
            Kind::NotFound => 404,
            Kind::Conflict => 409,
            Kind::NoCredentials => 401,
            Kind::Forbidden => 403,
            Kind::Other => 500,
        }
    }
}

/// An error and its kind (Go's `srverr.Error`), with what Go finds by
/// unwrapping the error it wraps: the database's error kind (Go's
/// sentinel errors, such as `tables.ErrNotFound`) and a query's
/// compilation errors (a `srcfiles.ErrorList`).
#[derive(Clone, Debug, Default)]
pub struct Error {
    pub kind: Kind,
    /// The wrapped error's message, if there is one (Go's `Err`).
    pub err: Option<String>,
    /// The database's kind of the wrapped error, if any.
    pub db_kind: Option<ErrorKind>,
    /// The compilation errors the wrapped error is, if any.
    pub compile: Option<ErrorList>,
}

impl Error {
    /// An error of `kind` wrapping the message `msg` (Go's
    /// `srverr.ErrInvalid("...")` and friends).
    pub fn new(kind: Kind, msg: impl Into<String>) -> Error {
        Error {
            kind,
            err: Some(msg.into()),
            ..Default::default()
        }
    }

    /// An error of `kind` with no message (e.g., Go's
    /// `srverr.ErrNoCredentials()`).
    pub fn bare(kind: Kind) -> Error {
        Error {
            kind,
            ..Default::default()
        }
    }

    /// Go's `srverr.ErrInvalid(...)`.
    pub fn invalid(msg: impl Into<String>) -> Error {
        Error::new(Kind::Invalid, msg)
    }

    /// An error of kind [`Kind::Other`] (an error that isn't a srverr
    /// error in Go).
    pub fn other(msg: impl Into<String>) -> Error {
        Error::new(Kind::Other, msg)
    }

    /// Returns the error with kind `kind`, keeping what it wraps (Go's
    /// `srverr.ErrInvalid(err)`).
    pub fn with_kind(mut self, kind: Kind) -> Error {
        self.kind = kind;
        self
    }

    /// Go's `Message`: the wrapped error's message, or the kind's.
    pub fn message(&self) -> String {
        match &self.err {
            Some(m) => m.clone(),
            None if self.kind != Kind::Other => self.kind.to_string(),
            None => "no error".into(),
        }
    }

    /// The JSON body and status of the response to this error (Go's
    /// `errorResponse`).
    pub fn response(&self) -> (u16, api::Error) {
        let mut kind = self.kind;
        match self.db_kind {
            Some(ErrorKind::BranchExists | ErrorKind::TableExists) => kind = Kind::Conflict,
            // A folder conflict isn't a `Conflict`, since the client takes
            // a 409 when it creates a table for one that exists.
            Some(ErrorKind::InvalidTableName | ErrorKind::FolderConflict) => kind = Kind::Invalid,
            Some(
                ErrorKind::BranchNotFound
                | ErrorKind::CommitNotFound
                | ErrorKind::TableNotFound
                | ErrorKind::NotExist,
            ) => kind = Kind::NotFound,
            _ => {}
        }
        let compilation_errors = self
            .compile
            .as_ref()
            .map(|list| {
                list.0
                    .iter()
                    .map(|e| api::CompilationError {
                        msg: e.msg.clone(),
                        pos: e.pos,
                        end: e.end,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let body = api::Error {
            typ: "Error".into(),
            kind: kind.to_string(),
            message: self.message(),
            compilation_errors,
        };
        (kind.status(), body)
    }
}

/// Go's `Error()`: the kind, then the wrapped error.
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut b = String::new();
        if self.kind != Kind::Other {
            b.push_str(&self.kind.to_string());
        }
        if let Some(e) = &self.err {
            if !b.is_empty() {
                b.push_str(": ");
            }
            b.push_str(e);
        }
        if b.is_empty() {
            b.push_str("no error");
        }
        f.write_str(&b)
    }
}

impl std::error::Error for Error {}

impl From<superdb_db::Error> for Error {
    fn from(e: superdb_db::Error) -> Error {
        Error {
            kind: Kind::Other,
            err: Some(e.message().to_string()),
            db_kind: Some(e.kind()),
            compile: None,
        }
    }
}

impl From<ErrorList> for Error {
    fn from(list: ErrorList) -> Error {
        Error {
            kind: Kind::Other,
            err: Some(list.to_string()),
            db_kind: None,
            compile: Some(list),
        }
    }
}

impl From<superdb_runtime::error::Error> for Error {
    fn from(e: superdb_runtime::error::Error) -> Error {
        Error::other(e.message())
    }
}

impl From<superdb_sio::Error> for Error {
    fn from(e: superdb_sio::Error) -> Error {
        Error::other(e.to_string())
    }
}

/// Encodes `v` as Go's `json.Encoder` does: with `<`, `>` and `&` (and
/// U+2028 and U+2029) escaped, and a newline at the end.
pub fn go_json<T: serde::Serialize + ?Sized>(v: &T) -> Vec<u8> {
    let s = serde_json::to_string(v).expect("JSON encoding can't fail");
    let mut out = String::with_capacity(s.len() + 1);
    for c in s.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out.push('\n');
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Go's srverr/error_test.go.
    #[test]
    fn error_strings() {
        assert_eq!(Error::bare(Kind::Other).to_string(), "no error");
        assert_eq!(
            Error::bare(Kind::NoCredentials).to_string(),
            "missing authentication credentials"
        );
        assert_eq!(
            Error::new(Kind::Invalid, "bad").to_string(),
            "invalid operation: bad"
        );
        assert_eq!(Error::other("x").to_string(), "x");
        assert_eq!(
            Error::bare(Kind::NoCredentials).message(),
            "missing authentication credentials"
        );
        assert_eq!(Error::new(Kind::Invalid, "bad").message(), "bad");
    }

    #[test]
    fn statuses() {
        let e: Error =
            superdb_db::Error::new(ErrorKind::TableNotFound, "t: table not found").into();
        let (status, body) = e.with_kind(Kind::Invalid).response();
        assert_eq!(status, 404);
        assert_eq!(body.kind, "item does not exist");
        let e: Error = superdb_db::Error::new(ErrorKind::TableExists, "x").into();
        assert_eq!(e.response().0, 409);
        assert_eq!(Error::invalid("x").response().0, 400);
        assert_eq!(Error::bare(Kind::NoCredentials).response().0, 401);
        assert_eq!(Error::other("x").response().0, 500);
    }

    #[test]
    fn json_like_go() {
        assert_eq!(
            go_json(&serde_json::json!({"a": "<&>"})),
            b"{\"a\":\"\\u003c\\u0026\\u003e\"}\n"
        );
    }
}

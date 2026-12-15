//! SuperDB's database: the lake on storage, and the operations on it.
//!
//! This crate is the port of Go's `db` packages and the storage layer
//! under them (P4 in PORT.md; the plan is port/P4-PLAN.md):
//!
//! * [`storage`]: Go's `pkg/storage` (the [`storage::Engine`] trait and
//!   its file, standard I/O and mock engines, and the router that picks
//!   one by URI scheme) and the atomic file replace from `pkg/fs`.  The S3
//!   engine comes in P4-11.
//! * [`database`]: Go's `runtime.Database`, the interface through which
//!   the CLI reaches a database, local or remote.
//! * Later units add the journal, the table and branch stores, commits,
//!   data objects and `Root` (Go's `db/journal`, `db/tables`,
//!   `db/branches`, `db/commits`, `db/data`, `db` and `dbid`).
//!
//! The crate is synchronous: no async runtime, so it fits the runtime's
//! threads and stays usable as a plain library.  Async code lives only in
//! the service (`superdb-service`) and inside the S3 engine.

pub mod database;
pub mod error;
pub mod storage;

pub use error::{Error, ErrorKind, Result};

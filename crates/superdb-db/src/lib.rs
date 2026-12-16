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
//! * [`journal`]: Go's `db/journal`, the append-only logs of metadata
//!   entries, and the key-to-entry store kept in one.
//! * [`tables`] and [`branches`]: Go's `db/tables` and `db/branches`, the
//!   stores of table and branch configs.
//! * [`magic`]: the lake's `superdb.bsup` (from Go's `db/root.go`).
//! * [`dbid`]: Go's `dbid`, IDs and `table@branch` names in text.
//! * [`commits`], [`data`] and [`extent`]: commit objects, snapshots,
//!   patches and their store; data objects and partitions; and spans of
//!   sort keys (Go's `db/commits`, `db/data` and
//!   `runtime/sam/expr/extent`).
//! * A later unit adds `Root` (Go's `db`).
//!
//! The crate is synchronous: no async runtime, so it fits the runtime's
//! threads and stays usable as a plain library.  Async code lives only in
//! the service (`superdb-service`) and inside the S3 engine.

pub mod branches;
pub mod commits;
pub mod data;
pub mod database;
pub mod dbid;
pub mod error;
pub mod extent;
pub mod journal;
pub mod magic;
pub mod storage;
pub mod tables;

pub use error::{Error, ErrorKind, Result};

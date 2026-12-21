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
//! * [`root`], [`table`] and [`branch`]: Go's `db.Root`, `db.Table` and
//!   `db.Branch`, a lake opened on its stores, its tables, and their
//!   branches, and the writes to them: tables and branches made and
//!   removed, loads, deletes, merges, reverts, compactions, vacates and
//!   vacuums.  `Root` implements the compiler's `Catalog`, its lookups
//!   in an attached database.
//! * [`writer`] and [`cast`]: Go's `db/writer.go`, which sorts values and
//!   writes them as data objects, and `db/cast.go`, which casts loaded
//!   values to a table's type.
//! * [`compiler`]: Go's `runtime.Compiler`, through which deletes by a
//!   filter, compactions and queries reach the query compiler above this
//!   crate.
//! * [`api`]: Go's `db/api`, a local lake as a [`database::Database`].
//! * [`exec`]: the attached-database parts of Go's `runtime/exec`
//!   (scripts of SQL statements, INSERT, table stats) and the query
//!   compiler that implements [`compiler::Compiler`] (Go's
//!   `compiler.NewCompilerForDB`).
//!
//! The crate is synchronous: no async runtime, so it fits the runtime's
//! threads and stays usable as a plain library.  Async code lives only in
//! the service (`superdb-service`) and inside the S3 engine.

pub mod api;
pub mod branch;
pub mod branches;
pub mod cast;
mod catalog;
pub mod commits;
pub mod compiler;
pub mod data;
pub mod database;
pub mod dbid;
pub mod error;
pub mod exec;
pub mod extent;
pub mod journal;
mod lru;
pub mod magic;
pub mod ops;
pub mod root;
pub mod storage;
pub mod table;
pub mod tables;
pub mod writer;

pub use branch::Branch;
pub use error::{Error, ErrorKind, Result};
pub use root::{BranchMeta, Root};
pub use table::{BranchTip, Table};

#[cfg(test)]
mod s3_tests;
#[cfg(test)]
mod write_tests;

//! The hook through which rungen builds the operators and functions that
//! read or write an attached database.
//!
//! Go's rungen builds them itself from its `db.Root` (`lookupTable`,
//! `derefLookup` and the database cases of `compileVamLeaf`).  Here the
//! database is `superdb_db::Root`, which this crate can't name
//! (superdb-db depends on it), so the database implements [`Database`]
//! and rungen hands it the DAG's database operators: the lister, slicer,
//! table scanners, meta scans, deleter and load, and calls of `get`,
//! `put` and `deref`.  A query without a database fails to build them
//! with Go's error.

use std::sync::Arc;

use superdb_dag as dag;

use crate::context::Context;
use crate::error::{Error, Result};
use crate::expr::BoxEval;
use crate::expr::deref::Resolve;
use crate::vio::BoxPuller;

use super::Builder;

/// An attached database (the part of Go's `db.Root` that rungen uses),
/// set in the runtime's [`Environment`](crate::exec::Environment).
pub trait Database: Send + Sync {
    /// Returns the builder of the database operators of a query running
    /// in `rctx`.  The query's operators and functions share it, e.g., so
    /// that its calls of `get` and `put` share their caches (Go keeps
    /// those in `rungen.Builder`).  `ref_commits` is the DAG's (see
    /// [`dag::Main`]).
    fn new_builder(
        &self,
        rctx: &Arc<Context>,
        ref_commits: &[(dag::Uuid, dag::Uuid)],
    ) -> Arc<dyn DbBuilder>;
}

/// Builds the database operators and functions of one query.
pub trait DbBuilder: Send + Sync {
    /// Builds `op`, a database operator (see [`is_db_op`]), with `parent`
    /// as its parent, if it has one.  `b` compiles the operator's
    /// expressions.
    fn compile_op(
        &self,
        b: &mut Builder,
        op: &dag::Op,
        parent: Option<BoxPuller>,
    ) -> Result<BoxPuller>;

    /// Finds the rows of refs for the query's calls of `deref`.
    fn resolve(&self) -> Arc<dyn Resolve>;

    /// Builds a call of `get`, `put` or `deref`.
    fn compile_call(&self, b: &mut Builder, call: &dag::CallExpr) -> Result<BoxEval>;

    /// For a robot scan (Go's `Robot.open` with `TableID` and
    /// `openTable`): the scan of the main branch of the table `name`
    /// names or identifies, or `None` if there's no such table.
    fn open_table(&self, name: &str) -> Option<Result<BoxPuller>> {
        let _ = name;
        None
    }
}

/// Whether rungen hands `op` to the database.
pub(super) fn is_db_op(op: &dag::Op) -> bool {
    use dag::Op;
    matches!(
        op,
        Op::ListerScan(_)
            | Op::SlicerOp(_)
            | Op::SeqScan(_)
            | Op::TableScan(_)
            | Op::DeleterScan(_)
            | Op::CommitMetaScan(_)
            | Op::DBMetaScan(_)
            | Op::TableMetaScan(_)
            | Op::LoadOp(_)
    )
}

/// Go's error for a database operation in a query without a database
/// (`lookupTable`'s).
pub fn no_database() -> Error {
    Error::new("internal error: database operation requires database operating context")
}

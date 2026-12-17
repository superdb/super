//! The query compiler as the database's writes and its local [`Database`]
//! use it (Go's `runtime.Compiler` in `runtime/compiler.go`).
//!
//! Go's `db` package calls the compiler through this interface to run a
//! delete-where (a query that splits the objects a filter matches) and a
//! compaction (a merge of objects in sort order), and `db/api` calls it to
//! run queries.  [`crate::exec::QueryCompiler`] implements it with
//! superdb-compiler and superdb-runtime (Go's `compiler.NewCompilerForDB`
//! is [`crate::exec::new_compiler_for_db`]); tests may plug in stand-ins.
//!
//! [`Database`]: crate::database::Database

use std::sync::Arc;

use superdb_compiler::parser::AST;
use superdb_dag::Uuid;
use superdb_runtime::context::Context;
use superdb_runtime::vio::{BoxPuller, Puller};

use crate::commits::DataObject;
use crate::database::Progress;
use crate::dbid::Committish;
use crate::error::Result;

/// A running query (Go's `runtime.Query`): a puller of its results that
/// says how much it has scanned.
pub trait Query: Puller {
    /// Go's `Meter.Progress`.
    fn progress(&self) -> Progress;
}

/// A running delete-where query (Go's `runtime.DeleteQuery`): it pulls the
/// values to keep from the objects that its filter matches.
pub trait DeleteQuery: Query {
    /// Go's `DeletionSet`: the IDs of the objects the filter matched,
    /// which the values pulled replace.  It's complete once the query has
    /// been pulled to its end.
    fn deletion_set(&self) -> Vec<Uuid>;
}

/// Compiles and runs queries against a lake (Go's `runtime.Compiler`).
pub trait Compiler: Send + Sync {
    /// Go's `NewQuery`: compiles `ast` and starts it in `rctx`.
    /// `parallelism` is Go's (0 for the default).
    fn new_query(
        &self,
        rctx: &Arc<Context>,
        ast: &AST,
        parallelism: usize,
    ) -> Result<Box<dyn Query>>;

    /// Go's `NewDeleteQuery`: compiles `ast`, a single filter, as a
    /// delete-where on the commit `head.branch` (a commit ID) of table
    /// `head.table` (an ID, which delete-where passes so that a rename
    /// can't break it, or a name).
    ///
    /// Go converts its AST in place, which breaks a retry of the commit
    /// (see port/DIVERGENCES.md); here the AST is borrowed, so convert a
    /// copy.
    fn new_delete_query(
        &self,
        rctx: &Arc<Context>,
        ast: &AST,
        head: &Committish,
    ) -> Result<Box<dyn DeleteQuery>>;

    /// Go's `NewObjectScanner`: a puller of the values of `objects` of
    /// table `table`, merged in the table's sort order.
    fn new_object_scanner(
        &self,
        rctx: &Arc<Context>,
        table: Uuid,
        objects: &[DataObject],
    ) -> Result<BoxPuller>;
}

/// A context for one query, as Go's `runtime.NewContext(ctx, sctx)` makes
/// from its caller's context: it shares the caller's types, the caller's
/// cancellation reaches it, but canceling it (as a query's `pull(true)`
/// does) leaves the caller's context alone.  Dropping it cancels it.
pub struct ChildContext {
    ctx: Arc<Context>,
}

impl ChildContext {
    pub fn new(parent: &Arc<Context>) -> ChildContext {
        let ctx = Context::new(parent.sctx.clone());
        if parent.err().is_err() {
            ctx.cancel();
            return ChildContext { ctx };
        }
        let (parent, child) = (parent.clone(), ctx.clone());
        // Waits for either context to be canceled; the drop of this
        // ChildContext ends the wait.
        std::thread::spawn(move || {
            crossbeam_channel::select! {
                recv(parent.done()) -> _ => child.cancel(),
                recv(child.done()) -> _ => {}
            }
        });
        ChildContext { ctx }
    }

    pub fn ctx(&self) -> &Arc<Context> {
        &self.ctx
    }
}

impl Drop for ChildContext {
    fn drop(&mut self) {
        self.ctx.cancel();
    }
}

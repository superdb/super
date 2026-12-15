//! The interface to a database, local or remote (Go's
//! `runtime/database.go`).
//!
//! Go's `runtime.Database` is how commands (`super db ...`) reach a
//! database: `db/api` implements it on a local lake and `api/client` on a
//! connection to a service, so each command runs the same code against
//! both.  Unlike `db.Root`, which the compiler uses to plan queries
//! against a local lake, a `Database` runs whole queries and operations.
//!
//! The trait lives here rather than in `superdb-runtime`, as Go's does in
//! `runtime`, because it names the compiler's query sources and sort keys,
//! and `superdb-runtime` can't depend on `superdb-compiler` (the compiler
//! will need the runtime to evaluate constants).  The local implementation
//! (P4-3b) is in this crate and the remote one (P4-9) in `superdb-client`.
//!
//! # Cancellation
//!
//! Go passes a `context.Context` to each method.  Here each takes the
//! runtime's [`Context`], which carries the cancellation (Go's
//! `context.Context`) and, for queries and loads, the type context of the
//! values (Go's separate `sctx`).  Cancel it to stop a call: a write in
//! progress is then abandoned, leaving the lake as it was before the call
//! (storage writers publish nothing unless closed; see
//! [`crate::storage::Writer`]), and the call fails with "context
//! canceled".  That is how `super db` and the service shut down
//! gracefully on SIGINT or SIGTERM.

use std::sync::Arc;

use superdb_compiler::optimizer::sortkey::SortKeys;
use superdb_compiler::srcfiles::Input;
use superdb_dag::Uuid;
use superdb_runtime::context::Context;
use superdb_runtime::vio::Puller;

use crate::error::Result;

/// A time in nanoseconds since the Unix epoch (Go's `nano.Ts`).
pub type Ts = i64;

/// The author, message and metadata of a commit (Go's
/// `api.CommitMessage`).  The client's API types reuse it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitMessage {
    pub author: String,
    pub body: String,
    pub meta: String,
}

/// How much a query has scanned (Go's `vio.Progress`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub bytes_scanned: i64,
    pub values_scanned: i64,
    pub frames_scanned: i64,
    pub frames_skipped_search_filter: i64,
    pub frames_skipped_meta_filter: i64,
    pub frames_skipped_data_filter: i64,
    pub values_skipped_data_filter: i64,
    pub meta_bytes_loaded: i64,
    pub data_bytes_loaded: i64,
    pub type_bytes_loaded: i64,
}

/// A running query's results (Go's `vio.ScanCloser`): pull vectors until
/// the end of the stream, then close it.
pub trait QueryResults: Puller {
    /// How much the query has scanned so far (Go's `Meter.Progress`).
    fn progress(&self) -> Progress;

    /// Stops the query if it is still running and releases it (Go's
    /// `Close`).
    fn close(self: Box<Self>) -> Result<()>;
}

/// A database, local or remote (Go's `runtime.Database`).
///
/// Tables and commits are named by ID ([`Uuid`]); [`Database::table_id`]
/// and [`Database::commit_object`] look IDs up by name.  Each method that
/// changes a branch returns the ID of the commit it made.
pub trait Database: Send + Sync {
    /// Runs `query`, whose results have types in `ctx.sctx`.
    fn query(&self, ctx: &Arc<Context>, query: &[Input]) -> Result<Box<dyn QueryResults>> {
        self.query_with_args(ctx, query, None)
    }

    /// Runs `query` as [`Database::query`] does, with `args`, if given,
    /// declared as the constant `args`, an array of strings (Go's
    /// `QueryWithArgs`).
    fn query_with_args(
        &self,
        ctx: &Arc<Context>,
        query: &[Input],
        args: Option<&[String]>,
    ) -> Result<Box<dyn QueryResults>>;

    /// The ID of the table named `name`.
    fn table_id(&self, ctx: &Arc<Context>, name: &str) -> Result<Uuid>;

    /// The ID of the commit at the head of branch `branch` of the table.
    fn commit_object(&self, ctx: &Arc<Context>, table: Uuid, branch: &str) -> Result<Uuid>;

    /// Creates a table and returns its ID.  `typ` is the type of a SQL
    /// table's values, and `sql` says whether it is one.
    #[allow(clippy::too_many_arguments)]
    fn create_table(
        &self,
        ctx: &Arc<Context>,
        name: &str,
        sort_keys: &SortKeys,
        object_cap: u64,
        frame_cap: u64,
        typ: Option<&superdb::Type>,
        sql: bool,
    ) -> Result<Uuid>;

    /// Drops a table and its data.
    fn remove_table(&self, ctx: &Arc<Context>, table: Uuid) -> Result<()>;

    /// Renames a table.
    fn rename_table(&self, ctx: &Arc<Context>, table: Uuid, name: &str) -> Result<()>;

    /// Creates branch `name` of the table at the commit `parent`.
    fn create_branch(
        &self,
        ctx: &Arc<Context>,
        table: Uuid,
        name: &str,
        parent: Uuid,
    ) -> Result<()>;

    /// Deletes a branch (not its commits).
    fn remove_branch(&self, ctx: &Arc<Context>, table: Uuid, branch: &str) -> Result<()>;

    /// Merges branch `child` into branch `parent`.
    fn merge_branch(
        &self,
        ctx: &Arc<Context>,
        table: Uuid,
        child: &str,
        parent: &str,
        message: &CommitMessage,
    ) -> Result<Uuid>;

    /// Replaces the data objects `objects` with objects that hold the same
    /// values, compacted.
    fn compact(
        &self,
        ctx: &Arc<Context>,
        table: Uuid,
        branch: &str,
        objects: &[Uuid],
        message: &CommitMessage,
    ) -> Result<Uuid>;

    /// Loads the values `input` pulls (with types in `ctx.sctx`) into the
    /// branch.
    fn load(
        &self,
        ctx: &Arc<Context>,
        table: Uuid,
        branch: &str,
        input: &mut dyn Puller,
        message: &CommitMessage,
    ) -> Result<Uuid>;

    /// Deletes the data objects `objects` from the branch (Go's `tags`).
    fn delete(
        &self,
        ctx: &Arc<Context>,
        table: Uuid,
        branch: &str,
        objects: &[Uuid],
        message: &CommitMessage,
    ) -> Result<Uuid>;

    /// Deletes the values that the filter `src` matches from the branch.
    fn delete_where(
        &self,
        ctx: &Arc<Context>,
        table: Uuid,
        branch: &str,
        src: &str,
        message: &CommitMessage,
    ) -> Result<Uuid>;

    /// Undoes the commit `commit` on the branch with a new commit.
    fn revert(
        &self,
        ctx: &Arc<Context>,
        table: Uuid,
        branch: &str,
        commit: Uuid,
        message: &CommitMessage,
    ) -> Result<Uuid>;

    /// Removes the history of the table before `time`, returning the IDs of
    /// the commits removed (or, with `dryrun`, that would be).
    fn vacate(&self, ctx: &Arc<Context>, table: &str, time: Ts, dryrun: bool) -> Result<Vec<Uuid>>;

    /// Deletes the data objects that no commit at or before `revision`
    /// references, returning their IDs (or, with `dryrun`, the IDs of those
    /// that would be).
    fn vacuum(
        &self,
        ctx: &Arc<Context>,
        table: &str,
        revision: &str,
        dryrun: bool,
    ) -> Result<Vec<Uuid>>;
}

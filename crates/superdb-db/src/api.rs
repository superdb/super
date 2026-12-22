//! A local lake as a [`Database`] (Go's `db/api`: `local.go`, and the
//! lookups in `api.go`, which work on any [`Database`]).

use std::sync::Arc;

use superdb::Value;
use superdb_compiler::optimizer::sortkey::SortKeys;
use superdb_compiler::parser::parse_files;
use superdb_compiler::srcfiles::{Input, plain};
use superdb_dag::Uuid;
use superdb_runtime::context::Context;
use superdb_runtime::vio::Puller;
use superdb_vector::{Any, to_values};

use crate::branch::Branch;
use crate::commits::Commit;
use crate::commits::sup_error;
use crate::compiler::{ChildContext, Compiler, Query};
use crate::database::{CommitMessage, Database, Progress, QueryResults, Ts};
use crate::dbid::parse_id;
use crate::error::{Error, Result};
use crate::root::{BranchMeta, Root};
use crate::storage::{Uri, new_local_engine};
use crate::table::Table;
use crate::tables;

/// Go's `IsRemote`: whether `u` names a service rather than a lake.
pub fn is_remote(u: &str) -> bool {
    u.starts_with("http://") || u.starts_with("https://")
}

/// A lake on local storage as a [`Database`] (Go's `local`), running
/// queries with a [`Compiler`] for the lake.
pub struct Local {
    root: Arc<Root>,
    compiler: Arc<dyn Compiler>,
}

/// Makes the compiler of a lake: [`crate::exec::new_compiler_for_db`]
/// (Go's `compiler.NewCompilerForDB`) or a test's stand-in.
pub type NewCompiler<'a> = &'a dyn Fn(&Arc<Root>) -> Arc<dyn Compiler>;

/// Go's `OpenDirect`: opens the lake at `path`.
pub fn open_direct(path: &str) -> Result<Root> {
    let uri = Uri::parse(path).map_err(|e| Error::other(e.to_string()))?;
    Root::open(Arc::new(new_local_engine()), uri)
}

/// Go's `OpenLocalDB`: the lake at `path` as a [`Database`].
pub fn open_local_db(path: &str, new_compiler: NewCompiler) -> Result<Local> {
    Ok(Local::from_root(Arc::new(open_direct(path)?), new_compiler))
}

/// Go's `CreateLocalDB`: makes a lake at `path` and returns it as a
/// [`Database`].
pub fn create_local_db(path: &str, new_compiler: NewCompiler) -> Result<Local> {
    let uri = Uri::parse(path).map_err(|e| Error::other(e.to_string()))?;
    let root = Root::create(Arc::new(new_local_engine()), uri)?;
    Ok(Local::from_root(Arc::new(root), new_compiler))
}

impl Local {
    /// Go's `FromRoot`.
    pub fn from_root(root: Arc<Root>, new_compiler: NewCompiler) -> Local {
        let compiler = new_compiler(&root);
        Local { root, compiler }
    }

    /// Go's `Root`: the lake.
    pub fn root(&self) -> &Arc<Root> {
        &self.root
    }

    /// The lake's compiler.
    pub fn compiler(&self) -> &Arc<dyn Compiler> {
        &self.compiler
    }

    /// Go's `lookupBranch`.
    fn lookup_branch(&self, table: Uuid, branch: &str) -> Result<(Table, Branch)> {
        let t = self.root.open_table(table)?;
        let b = t.open_branch_by_name(branch)?;
        Ok((t, b))
    }

    fn open_table_named(&self, ctx: &Arc<Context>, name: &str) -> Result<Table> {
        let id = self.table_id(ctx, name)?;
        self.root.open_table(id)
    }
}

/// A query's results as [`QueryResults`] (Go's `nopCloser`: closing does
/// nothing).
struct Results {
    query: Box<dyn Query>,
    /// The query's context, canceled when the results are dropped.
    _ctx: ChildContext,
}

impl Puller for Results {
    fn pull(&mut self, done: bool) -> superdb_runtime::Result<Option<Any>> {
        self.query.pull(done)
    }
}

impl QueryResults for Results {
    fn progress(&self) -> Progress {
        self.query.progress()
    }
    fn close(self: Box<Self>) -> Result<()> {
        Ok(())
    }
}

fn parse(inputs: &[Input]) -> Result<superdb_compiler::parser::AST> {
    parse_files(inputs).map_err(|e| Error::other(e.to_string()))
}

impl Database for Local {
    fn query_with_args(
        &self,
        ctx: &Arc<Context>,
        query: &[Input],
        args: Option<&[String]>,
    ) -> Result<Box<dyn QueryResults>> {
        let mut ast = parse(query)?;
        if let Some(args) = args {
            ast.bind_args(args);
        }
        // Go's CompileQueryForDB makes a context for the query, so its
        // pull(true) doesn't cancel the caller's.
        let qctx = ChildContext::new(ctx);
        let q = self.compiler.new_query(qctx.ctx(), &ast, 0)?;
        Ok(Box::new(Results {
            query: q,
            _ctx: qctx,
        }))
    }

    fn table_id(&self, _ctx: &Arc<Context>, name: &str) -> Result<Uuid> {
        if name.is_empty() {
            return Err(Error::other("no table name provided"));
        }
        if let Ok(id) = parse_id(name)
            && self.root.open_table(id).is_ok()
        {
            return Ok(id);
        }
        self.root.table_id(name)
    }

    fn commit_object(&self, _ctx: &Arc<Context>, table: Uuid, branch: &str) -> Result<Uuid> {
        self.root.commit_object(table, branch)
    }

    fn create_table(
        &self,
        _ctx: &Arc<Context>,
        name: &str,
        sort_keys: &SortKeys,
        object_cap: u64,
        frame_cap: u64,
        typ: Option<&superdb::Type>,
        sql: bool,
    ) -> Result<Uuid> {
        if name.is_empty() {
            return Err(Error::other("no table name provided"));
        }
        let t = self
            .root
            .create_table(name, sort_keys.clone(), object_cap, frame_cap, typ, sql)?;
        Ok(t.id())
    }

    fn remove_table(&self, _ctx: &Arc<Context>, table: Uuid) -> Result<()> {
        self.root.remove_table(table)
    }

    fn rename_table(&self, _ctx: &Arc<Context>, table: Uuid, name: &str) -> Result<()> {
        if name.is_empty() {
            return Err(Error::other("no table provided"));
        }
        self.root.rename_table(table, name)
    }

    fn create_branch(
        &self,
        _ctx: &Arc<Context>,
        table: Uuid,
        name: &str,
        parent: Uuid,
    ) -> Result<()> {
        self.root.create_branch(table, name, parent).map(|_| ())
    }

    fn remove_branch(&self, _ctx: &Arc<Context>, table: Uuid, branch: &str) -> Result<()> {
        self.root.remove_branch(table, branch)
    }

    fn merge_branch(
        &self,
        ctx: &Arc<Context>,
        table: Uuid,
        child: &str,
        parent: &str,
        message: &CommitMessage,
    ) -> Result<Uuid> {
        self.root
            .merge_branch(ctx, table, child, parent, &message.author, &message.body)
    }

    fn compact(
        &self,
        ctx: &Arc<Context>,
        table: Uuid,
        branch: &str,
        objects: &[Uuid],
        message: &CommitMessage,
    ) -> Result<Uuid> {
        let (_, b) = self.lookup_branch(table, branch)?;
        b.compact(
            ctx,
            &*self.compiler,
            objects,
            &message.author,
            &message.body,
            &message.meta,
        )
    }

    fn load(
        &self,
        ctx: &Arc<Context>,
        table: Uuid,
        branch: &str,
        input: &mut dyn Puller,
        message: &CommitMessage,
    ) -> Result<Uuid> {
        let (_, b) = self.lookup_branch(table, branch)?;
        b.load(ctx, input, &message.author, &message.body, &message.meta)
    }

    fn delete(
        &self,
        ctx: &Arc<Context>,
        table: Uuid,
        branch: &str,
        objects: &[Uuid],
        message: &CommitMessage,
    ) -> Result<Uuid> {
        let (_, b) = self.lookup_branch(table, branch)?;
        b.delete(ctx, objects, &message.author, &message.body)
    }

    fn delete_where(
        &self,
        ctx: &Arc<Context>,
        table: Uuid,
        branch: &str,
        src: &str,
        message: &CommitMessage,
    ) -> Result<Uuid> {
        let ast = parse(&plain(src))?;
        let (_, b) = self.lookup_branch(table, branch)?;
        b.delete_where(
            ctx,
            &*self.compiler,
            &ast,
            &message.author,
            &message.body,
            &message.meta,
        )
    }

    fn revert(
        &self,
        ctx: &Arc<Context>,
        table: Uuid,
        branch: &str,
        commit: Uuid,
        message: &CommitMessage,
    ) -> Result<Uuid> {
        self.root
            .revert(ctx, table, branch, commit, &message.author, &message.body)
    }

    fn vacate(&self, ctx: &Arc<Context>, table: &str, time: Ts, dryrun: bool) -> Result<Vec<Uuid>> {
        self.open_table_named(ctx, table)?.vacate(time, dryrun)
    }

    fn vacuum(
        &self,
        ctx: &Arc<Context>,
        table: &str,
        revision: &str,
        dryrun: bool,
    ) -> Result<Vec<Uuid>> {
        let t = self.open_table_named(ctx, table)?;
        let commit = t.resolve_revision(revision)?;
        t.vacuum(commit, dryrun)
    }
}

/// Runs `query` on `db` and returns its values.
fn query_values(db: &dyn Database, query: &str) -> Result<Vec<Value>> {
    let ctx = Context::new(superdb::Context::new());
    let mut q = db.query(&ctx, &plain(query))?;
    let mut vals = Vec::new();
    let r = (|| -> Result<()> {
        while let Some(vec) = q.pull(false)? {
            if matches!(vec, Any::Control(_)) {
                continue;
            }
            let (Some(vec), _) = superdb_vector::unlabel(&vec) else {
                continue;
            };
            vals.extend(to_values(vec).map_err(sup_error)?);
        }
        Ok(())
    })();
    // Go's deferred Pull(true) and Close.
    let _ = q.pull(true);
    let closed = q.close();
    r?;
    closed?;
    Ok(vals)
}

/// Go's `LookupTableByName`: the config of the table named `name`.
pub fn lookup_table_by_name(db: &dyn Database, name: &str) -> Result<tables::Config> {
    let vals = query_values(db, &format!("from :tables | name == '{name}'"))?;
    match vals.as_slice() {
        [] => Err(Error::other(format!(
            "{}: table not found",
            superdb_sio::go_quote(name.as_bytes())
        ))),
        [v] => <tables::Config as crate::journal::Entry>::decode(v),
        _ => Err(Error::other(format!(
            "internal error: multiple tables found with same name: {name}"
        ))),
    }
}

/// Go's `GetTables`: the configs of the lake's tables.
pub fn get_tables(db: &dyn Database) -> Result<Vec<tables::Config>> {
    query_values(db, "from :tables")?
        .iter()
        .map(<tables::Config as crate::journal::Entry>::decode)
        .collect()
}

/// Go's `LookupTableByID`: the config of table `id`.
pub fn lookup_table_by_id(db: &dyn Database, id: Uuid) -> Result<tables::Config> {
    let vals = query_values(db, &format!("from :tables | id == {id}"))?;
    match vals.as_slice() {
        [] => Err(Error::other(format!("{id}: table not found"))),
        [v] => <tables::Config as crate::journal::Entry>::decode(v),
        // Go's message says "tabled".
        _ => Err(Error::other(format!(
            "internal error: multiple tabled found with same id: {id}"
        ))),
    }
}

/// Go's `LookupBranchByName`: branch `branch` of the table named `table`.
pub fn lookup_branch_by_name(db: &dyn Database, table: &str, branch: &str) -> Result<BranchMeta> {
    let vals = query_values(
        db,
        &format!("from :branches | table.name == '{table}' branch.name == '{branch}'"),
    )?;
    let name = format!("{table}/{branch}");
    match vals.as_slice() {
        [] => Err(Error::other(format!(
            "{}: branch not found",
            superdb_sio::go_quote(name.as_bytes())
        ))),
        [v] => BranchMeta::from_value(v),
        _ => Err(Error::other(format!(
            "internal error: multiple branches found with same name: {name}"
        ))),
    }
}

/// Go's `LookupBranchByID`: the branch whose ID is `id`.  Branches have
/// no IDs, so (as in Go) this finds none.
pub fn lookup_branch_by_id(db: &dyn Database, id: Uuid) -> Result<BranchMeta> {
    let vals = query_values(db, &format!("from :branches | branch.id == {id}"))?;
    match vals.as_slice() {
        [] => Err(Error::other(format!("{id}: branch not found"))),
        [v] => BranchMeta::from_value(v),
        _ => Err(Error::other(format!(
            "internal error: multiple branches found with same id: {id}"
        ))),
    }
}

/// Go's `GetCommit`: the commit `revision` (a commit ID or a branch name)
/// of the table named `table`.
pub fn get_commit(db: &dyn Database, table: &str, revision: &str) -> Result<Commit> {
    let ctx = Context::new(superdb::Context::new());
    let table_id = db.table_id(&ctx, table)?;
    let commit = match parse_id(revision) {
        Ok(id) => id,
        Err(_) => db.commit_object(&ctx, table_id, revision)?,
    };
    let vals = query_values(
        db,
        &format!("from \"{table_id}\":log | where id == {commit}"),
    )?;
    match vals.as_slice() {
        [] => Err(Error::other(format!("{commit}: commit not found"))),
        [v] => Commit::from_value(v),
        _ => Err(Error::other(format!(
            "internal error: multiple commits found with same id: {commit}"
        ))),
    }
}

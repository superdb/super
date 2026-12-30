//! A local lake as a [`Database`] (Go's `db/api`: `local.go`, and the
//! lookups in `api.go`, which work on any [`Database`]).

use std::sync::Arc;

use superdb::Value;
use superdb_compiler::optimizer::sortkey::SortKeys;
use superdb_compiler::parser::{SharedResolver, link, parse_files};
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
use crate::error::{Error, ErrorKind, Result};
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
    resolver: Option<SharedResolver>,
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
        Local {
            root,
            compiler,
            resolver: None,
        }
    }

    /// Sets the resolver for the packages that queries import, without which
    /// a query that imports a package fails.
    pub fn set_resolver(&mut self, r: SharedResolver) {
        self.resolver = Some(r);
    }

    /// Go's `Root`: the lake.
    pub fn root(&self) -> &Arc<Root> {
        &self.root
    }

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
        if let Some(r) = &self.resolver {
            link(&mut ast, &**r).map_err(|e| Error::other(e.to_string()))?;
        }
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

    fn remove_table_named(&self, _ctx: &Arc<Context>, table: Uuid, name: &str) -> Result<()> {
        self.root.remove_table_named(table, name)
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

fn query_values(db: &dyn Database, query: &str) -> Result<Vec<Value>> {
    query_values_with_args(db, query, None)
}

/// [`query_values`] with the constant `args` (see
/// [`Database::query_with_args`]).
fn query_values_with_args(
    db: &dyn Database,
    query: &str,
    args: Option<&[String]>,
) -> Result<Vec<Value>> {
    let ctx = Context::new(superdb::Context::new());
    let mut q = db.query_with_args(&ctx, &plain(query), args)?;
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
    let vals = query_values_with_args(
        db,
        "from :tables | name == args[0]",
        Some(&[name.to_string()]),
    )?;
    match vals.as_slice() {
        [] => Err(Error::new(
            ErrorKind::TableNotFound,
            format!(
                "{}: table not found",
                superdb_sio::go_quote(name.as_bytes())
            ),
        )),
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

/// What a name given to `super db ls` or `super db drop` refers to.
#[derive(Clone, Debug, PartialEq)]
pub enum TableOrFolder {
    Table(Uuid),
    /// The tables in the folder and the folders beneath it, by name.
    Folder(Vec<tables::Config>),
}

/// Go's `LookupTableOrFolder`: the table or folder `name`, which is a
/// table's ID or name or, if it isn't or it ends with `/`, a folder's name.
pub fn lookup_table_or_folder(db: &dyn Database, name: &str) -> Result<TableOrFolder> {
    table_or_folder(get_tables(db)?, name)
}

fn table_or_folder(configs: Vec<tables::Config>, name: &str) -> Result<TableOrFolder> {
    let not_found = |msg: String| Err(Error::new(ErrorKind::TableNotFound, msg));
    let (folder, only_folder) = match name.strip_suffix('/') {
        Some(folder) => (folder, true),
        None => (name, false),
    };
    // Like `Database::table_id`, this prefers the table with an ID to one
    // that has the ID for a name.
    let id = parse_id(folder).ok();
    let table = configs
        .iter()
        .find(|c| Some(c.id) == id)
        .or_else(|| configs.iter().find(|c| c.name == folder))
        .map(|c| c.id);
    if let Some(table) = table
        && !only_folder
    {
        return Ok(TableOrFolder::Table(table));
    }
    let mut inside: Vec<_> = configs
        .into_iter()
        .filter(|c| tables::is_in_folder(&c.name, folder))
        .collect();
    if !inside.is_empty() {
        inside.sort_by(|a, b| a.name.cmp(&b.name));
        return Ok(TableOrFolder::Folder(inside));
    }
    if !only_folder {
        return not_found(format!("{name}: table not found"));
    }
    if table.is_some() {
        return not_found(format!("{name}: folder not found ({folder} is a table)"));
    }
    not_found(format!("{name}: folder not found"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_and_folders() {
        let config = |name: &str| tables::Config::new(name, vec![], 0, 0);
        let mut configs: Vec<_> = ["n/z", "n2", "n/a/b", "n/a-", "m/n/x", "z/", "/r"]
            .map(config)
            .to_vec();
        let n2 = configs[1].id;
        // A table named with another's ID.
        configs.push(config(&n2.to_string()));
        let lookup = |name: &str| match table_or_folder(configs.clone(), name) {
            Ok(TableOrFolder::Table(id)) => Ok(vec![id.to_string()]),
            Ok(TableOrFolder::Folder(list)) => Ok(list.into_iter().map(|c| c.name).collect()),
            Err(e) => {
                assert_eq!(e.kind(), ErrorKind::TableNotFound);
                Err(e.to_string())
            }
        };
        for folder in ["n", "n/"] {
            assert_eq!(lookup(folder).unwrap(), ["n/a-", "n/a/b", "n/z"]);
        }
        assert_eq!(lookup("n/a").unwrap(), ["n/a/b"]);
        assert_eq!(lookup("n2").unwrap(), [n2.to_string()]);
        assert_eq!(lookup(&n2.to_string()).unwrap(), [n2.to_string()]);
        for (name, want) in [
            ("x", "x: table not found"),
            ("x/", "x/: folder not found"),
            ("n2/", "n2/: folder not found (n2 is a table)"),
            ("n/z/", "n/z/: folder not found (n/z is a table)"),
            // Go lists n/ for this.
            ("n//", "n//: folder not found"),
            // The tables "z/" and "/r", which can't be made now, are in
            // no folder.
            ("z", "z: table not found"),
            ("z/", "z/: folder not found"),
            ("/", "/: folder not found"),
            ("", ": table not found"),
        ] {
            assert_eq!(lookup(name).unwrap_err(), want);
        }
    }
}

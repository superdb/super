//! The lake's root: its magic file, its tables journal, and the tables in
//! it (Go's `db.Root` in `db/root.go`).
//!
//! The vector cache Go keeps here comes with the table scan (P4-4a).

use std::sync::Arc;

use superdb::{Context, Marshal, Marshaler, Type, Value};
use superdb_compiler::optimizer::sortkey::SortKeys;
use superdb_dag::{Op, Uuid};

use crate::error::{Error, ErrorKind, Result};
use crate::journal;
use crate::lru::Lru;
use crate::magic::{self, TABLES_TAG};
use crate::storage::{Engine, Uri};
use crate::table::{self, Table, package_marshaler};
use crate::{branches, tables};
use superdb_runtime::context::Context as RuntimeContext;

/// The Go package of `db.BranchMeta` and `db.BranchTip`.
pub(crate) const DB_PKG: &str = "github.com/superdb/super/db";

/// A lake: the path to its root and the store of its table configs (Go's
/// `Root`), with a cache of opened tables.
pub struct Root {
    engine: Arc<dyn Engine>,
    path: Uri,
    tables: tables::Store,
    table_cache: Lru<Uuid, Table>,
}

/// A table and one of its branches (Go's `BranchMeta`), which marshals as
/// `db.BranchMeta`, as `from :branches` lists them.
#[derive(Clone, Debug, PartialEq)]
pub struct BranchMeta {
    pub table: tables::Config,
    pub branch: branches::Config,
}

impl Marshal for BranchMeta {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type_record(vec![
            ("table", m.lookup_type::<tables::Config>()?),
            ("branch", m.lookup_type::<branches::Config>()?),
        ])
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![
            ("table", m.encode_value(&self.table)?),
            ("branch", m.encode_value(&self.branch)?),
        ])
    }
    fn go_type() -> Option<superdb::marshal::GoType> {
        journal::go_type("BranchMeta", DB_PKG)
    }
}

fn not_exist(path: &Uri) -> Error {
    Error::new(
        ErrorKind::DatabaseNotExist,
        format!("{path}: database does not exist"),
    )
}

impl Root {
    /// Go's `Open`: opens the lake at `path`, failing with
    /// [`ErrorKind::DatabaseNotExist`] if its magic file is missing, and
    /// with Go's errors if the magic file is bad or the tables journal is
    /// missing ("<lake>/tables: no such journal").
    pub fn open(engine: Arc<dyn Engine>, path: Uri) -> Result<Root> {
        let tables = Root::load_config(&engine, &path).map_err(|e| {
            if e.is_not_exist() {
                not_exist(&path)
            } else {
                e
            }
        })?;
        Ok(Root::new(engine, path, tables))
    }

    /// Go's `Create`: makes an empty lake at `path`, failing with
    /// [`ErrorKind::DatabaseExists`] if it has a magic file, and with the
    /// magic file's error if that file is there but bad.
    ///
    /// Go takes any failure to open the lake for "no lake" and creates
    /// the tables journal, which resets an existing one, before writing
    /// the magic file fails; so a bad magic file loses every table
    /// (port/DIVERGENCES.md).  Only a missing magic file goes on here.
    pub fn create(engine: Arc<dyn Engine>, path: Uri) -> Result<Root> {
        match magic::read_magic(&*engine, &path) {
            Ok(_) => {
                return Err(Error::new(
                    ErrorKind::DatabaseExists,
                    format!("{path}: database already exists"),
                ));
            }
            Err(e) if !e.is_not_exist() => return Err(e),
            Err(_) => {}
        }
        let tables = tables::Store::create(engine.clone(), path.join(TABLES_TAG))?;
        magic::write_magic(&*engine, &path)?;
        Ok(Root::new(engine, path, tables))
    }

    /// Go's `CreateOrOpen`.
    pub fn create_or_open(engine: Arc<dyn Engine>, path: Uri) -> Result<Root> {
        match Root::open(engine.clone(), path.clone()) {
            Err(e) if e.kind() == ErrorKind::DatabaseNotExist => Root::create(engine, path),
            r => r,
        }
    }

    fn new(engine: Arc<dyn Engine>, path: Uri, tables: tables::Store) -> Root {
        Root {
            engine,
            path,
            tables,
            table_cache: Lru::new(1024),
        }
    }

    /// Go's `loadConfig`: checks the magic file and opens the tables
    /// journal.
    fn load_config(engine: &Arc<dyn Engine>, path: &Uri) -> Result<tables::Store> {
        magic::read_magic(&**engine, path)?;
        tables::Store::open(engine.clone(), path.join(TABLES_TAG))
    }

    /// The lake's storage engine.
    pub fn engine(&self) -> &Arc<dyn Engine> {
        &self.engine
    }

    /// The lake's root.
    pub fn path(&self) -> &Uri {
        &self.path
    }

    /// The store of the lake's table configs.
    pub fn tables(&self) -> &tables::Store {
        &self.tables
    }

    /// Go's `ListTables`: every table's config, by name.
    pub fn list_tables(&self) -> Result<Vec<tables::Config>> {
        self.tables.all()
    }

    /// Go's `TableID`: the ID of the table named `name`, failing with
    /// [`ErrorKind::TableNotFound`].
    pub fn table_id(&self, name: &str) -> Result<Uuid> {
        if name.is_empty() {
            return Err(Error::other("no table name given"));
        }
        match self.tables.lookup_by_name(name) {
            Some(config) => Ok(config.id),
            None => Err(Error::new(
                ErrorKind::TableNotFound,
                format!("{name}: table not found"),
            )),
        }
    }

    /// Go's `CommitObject`: the commit at the tip of branch `branch` of
    /// table `table_id`.
    pub fn commit_object(&self, table_id: Uuid, branch: &str) -> Result<Uuid> {
        let table = self.open_table(table_id)?;
        Ok(table.lookup_branch_by_name(branch)?.commit)
    }

    /// Go's `TableType`: the fused type of table `table_id`'s data objects
    /// at `commit` (see [`Table::typ`]).
    pub fn table_type(&self, sctx: &Context, table_id: Uuid, commit: Uuid) -> Result<Option<Type>> {
        self.open_table(table_id)?.typ(sctx, commit)
    }

    /// Go's `SortKeys`: the sort keys of the table a scan reads, or none
    /// for other ops, a tap-less commit meta scan, or a missing table.
    pub fn sort_keys(&self, op: &Op) -> SortKeys {
        let id = match op {
            Op::CommitMetaScan(o) if o.tap => o.table,
            Op::ListerScan(o) => o.table,
            Op::SeqScan(o) => o.table,
            Op::TableScan(o) => o.id,
            _ => return SortKeys::new(),
        };
        self.tables
            .lookup_by_id(id)
            .map(|c| c.sort_keys)
            .unwrap_or_default()
    }

    /// Go's `OpenTable`: the table with ID `id`, failing with
    /// [`ErrorKind::TableNotFound`].
    pub fn open_table(&self, id: Uuid) -> Result<Table> {
        let config = self.tables.lookup_by_id(id)?;
        self.open_table_config(config)
    }

    /// Go's `openTable`: the table of `config`, from the cache (with
    /// `config`, which may be newer than the cached table's) or opened.
    pub fn open_table_config(&self, config: tables::Config) -> Result<Table> {
        if let Some(mut table) = self.table_cache.get(&config.id) {
            table.config = config;
            return Ok(table);
        }
        let table = Table::open(self.engine.clone(), &self.path, config)?;
        self.table_cache.add(table.id(), table.clone());
        Ok(table)
    }

    /// Drops table `id` from the cache, as Go's `RemoveTable` does.
    pub fn forget_table(&self, id: Uuid) {
        self.table_cache.remove(&id);
    }

    /// Go's `CreateTable`: makes table `name` and returns it.  An
    /// `object_cap` or `frame_cap` of 0 is the default.  If `typ` is
    /// given, the values loaded into the table are cast to it, SQL-style if
    /// `sql` and SuperSQL-style otherwise.
    pub fn create_table(
        &self,
        name: &str,
        sort_keys: SortKeys,
        object_cap: u64,
        frame_cap: u64,
        typ: Option<&Type>,
        sql: bool,
    ) -> Result<Table> {
        tables::validate_name(name)?;
        // The add below checks again, atomically; this avoids making
        // storage for a table that can't be added.
        self.tables.check_new(name)?;
        let mut config = tables::Config::new(name, sort_keys, object_cap, frame_cap);
        if let Some(typ) = typ {
            config.typ =
                superdb::encode_type_value(typ).map_err(|e| Error::other(e.to_string()))?;
            config.sql = sql;
        }
        let undo = |e: Error| {
            let _ = table::remove_table(&self.engine, &self.path, &config);
            e
        };
        // Nothing refers to the new table's ID until its tables entry
        // lands, so storage it made before a failure here is removed,
        // whatever the failure (Go leaves it).
        table::create_table(&self.engine, &self.path, &config).map_err(undo)?;
        let t = self.open_table_config(config.clone()).map_err(undo)?;
        match self.tables.add(config.clone()) {
            Ok(()) => Ok(t),
            // The entry may have landed though the add failed: if it's
            // uncertain, or rarely when it's taken (see `Queue::commit_at`
            // on a lost response, then a move of the tail).  If the
            // tables journal has this table (its ID is new), it was
            // created; else, if uncertain, its storage stays.
            Err(e) => {
                self.forget_table(config.id);
                match self.tables.find_by_id(config.id) {
                    Ok(Some(_)) => Ok(t),
                    // Its storage is removed only if the add definitely
                    // failed and the journal definitely hasn't the table.
                    Ok(None) if e.kind() != ErrorKind::Uncertain => Err(undo(e)),
                    Ok(None) => Err(e),
                    Err(_) if e.kind() == ErrorKind::Uncertain => Err(e),
                    Err(l) => Err(Error::new(
                        ErrorKind::Uncertain,
                        format!(
                            "{e}; and whether the table was created can't be told ({l}): check before trying again"
                        ),
                    )),
                }
            }
        }
    }

    /// Go's `RemoveTable`: removes table `id` from the tables journal and
    /// deletes its storage.
    pub fn remove_table(&self, id: Uuid) -> Result<()> {
        let config = self.tables.lookup_by_id(id)?;
        self.tables.remove(&config)?;
        self.remove_storage(&config)
    }

    /// Removes table `id` as [`Root::remove_table`] does, but only if its
    /// name is `name` when the removal commits, failing with
    /// [`ErrorKind::TableNotFound`] if it isn't.
    pub fn remove_table_named(&self, id: Uuid, name: &str) -> Result<()> {
        let not_found = || {
            Error::new(
                ErrorKind::TableNotFound,
                format!("{name}: table not found with ID {id}"),
            )
        };
        let config = self
            .tables
            .find_by_id(id)?
            .filter(|c| c.name == name)
            .ok_or_else(not_found)?;
        self.tables.remove(&config).map_err(|e| match e.kind() {
            ErrorKind::Constraint | ErrorKind::TableNotFound => not_found(),
            _ => e,
        })?;
        self.remove_storage(&config)
    }

    /// Deletes the storage of the table of `config`, whose removal from
    /// the tables journal has committed.
    fn remove_storage(&self, config: &tables::Config) -> Result<()> {
        // Other processes may have the table cached; with no entry in the
        // tables journal it's unreachable for them.
        self.forget_table(config.id);
        // Its storage goes only if the journal definitely hasn't the table
        // (by ID: a rename keeps it) once the drop has committed.
        match self.tables.find_by_id(config.id) {
            Ok(None) => table::remove_table(&self.engine, &self.path, config),
            Ok(Some(_)) => Err(Error::new(
                ErrorKind::Uncertain,
                format!(
                    "{}: table still exists after its drop: its storage is kept",
                    config.name
                ),
            )),
            Err(e) => Err(Error::new(
                ErrorKind::Uncertain,
                format!(
                    "{}: dropped, but whether it's gone can't be told ({e}): its storage is kept",
                    config.name
                ),
            )),
        }
    }

    /// Go's `RenameTable`.
    pub fn rename_table(&self, id: Uuid, new_name: &str) -> Result<()> {
        tables::validate_name(new_name)?;
        self.tables.rename(id, new_name)
    }

    /// Go's `CreateBranch`: adds branch `name` at commit `parent` to table
    /// `table_id`.
    pub fn create_branch(
        &self,
        table_id: Uuid,
        name: &str,
        parent: Uuid,
    ) -> Result<branches::Config> {
        let config = self.tables.lookup_by_id(table_id)?;
        table::create_branch(&self.engine, &self.path, &config, name, parent)
    }

    /// Go's `RemoveBranch`.
    pub fn remove_branch(&self, table_id: Uuid, name: &str) -> Result<()> {
        self.open_table(table_id)?.remove_branch(name)
    }

    /// Go's `MergeBranch`: merges branch `child` of table `table_id` into
    /// branch `parent`, returning the merge's commit on `parent`.
    pub fn merge_branch(
        &self,
        rctx: &Arc<RuntimeContext>,
        table_id: Uuid,
        child: &str,
        parent: &str,
        author: &str,
        message: &str,
    ) -> Result<Uuid> {
        let table = self.open_table(table_id)?;
        let child = table.open_branch_by_name(child)?;
        let parent = table.open_branch_by_name(parent)?;
        child.merge_into(rctx, &parent, author, message)
    }

    /// Go's `Revert`: undoes commit `commit` with a commit on branch
    /// `branch` of table `table_id`.
    pub fn revert(
        &self,
        rctx: &Arc<RuntimeContext>,
        table_id: Uuid,
        branch: &str,
        commit: Uuid,
        author: &str,
        message: &str,
    ) -> Result<Uuid> {
        let table = self.open_table(table_id)?;
        table
            .open_branch_by_name(branch)?
            .revert(rctx, commit, author, message)
    }

    /// Go's `BatchifyTables`: a `tables.Config` value for each table, in
    /// `sctx`, as `from :tables` lists them.
    ///
    /// Go also takes a filter, which every caller passes as nil; it's
    /// left out.
    pub fn batchify_tables(&self, sctx: &Context) -> Result<Vec<Value>> {
        let m = package_marshaler(sctx);
        self.list_tables()?
            .iter()
            .map(|c| journal::marshal(&m, c))
            .collect()
    }

    /// Go's `BatchifyBranches`: a `db.BranchMeta` value for each branch of
    /// each table, in `sctx`, as `from :branches` lists them.
    pub fn batchify_branches(&self, sctx: &Context) -> Result<Vec<Value>> {
        self.batchify_branches_of(sctx, self.list_tables()?)
    }

    /// The branches of the tables of `configs`, skipping any table that
    /// has been removed since `configs` was listed.
    ///
    /// Go means to skip such a table but checks for `tables.ErrNotFound`,
    /// which opening a removed table's stores or reading its branches
    /// never returns, so Go fails instead (port/DIVERGENCES.md).  This
    /// checks the tables journal when a table can't be read.
    fn batchify_branches_of(
        &self,
        sctx: &Context,
        configs: Vec<tables::Config>,
    ) -> Result<Vec<Value>> {
        let m = package_marshaler(sctx);
        let mut vals = Vec::new();
        for config in configs {
            let id = config.id;
            let mut branches = Vec::new();
            let r = self
                .open_table_config(config)
                .and_then(|t| t.batchify_branches(&m, &mut branches));
            match r {
                Ok(()) => vals.append(&mut branches),
                Err(_) if self.table_removed(id) => self.forget_table(id),
                Err(e) => return Err(e),
            }
        }
        Ok(vals)
    }

    /// Whether table `id` is gone from a readable tables journal.
    fn table_removed(&self, id: Uuid) -> bool {
        self.tables
            .all()
            .is_ok_and(|list| list.iter().all(|c| c.id != id))
    }
}

#[cfg(test)]
pub(crate) mod tests;

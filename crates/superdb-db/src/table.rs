//! A table of the lake: its branches, commits and data objects (Go's
//! `db.Table` in `db/table.go`).
//!
//! A table's directory, `<root>/<table-id>`, holds the journal of its
//! branch configs (`branches/`), its commit objects and snapshots
//! (`commits/`), and its data objects (`data/`).
//!
//! This is the read side.  P4-3b adds the write path (creating and
//! removing tables and branches, vacate and vacuum) as more methods on
//! [`Table`] and free functions here, using [`Table::branches`] and
//! [`Table::commits`].

use std::io::Cursor;
use std::sync::Arc;

use superdb::marshal::TypeStyle;
use superdb::{Context, Marshal, Marshaler, Type, Value};
use superdb_dag::{Uuid, Which};
use superdb_sio::go_quote;

use crate::branch::Branch;
use crate::commits::{self, LogReader, Snapshot, View};
use crate::error::{Error, Result};
use crate::journal::{self, Entry, Fields};
use crate::root::BranchMeta;
use crate::storage::{Engine, Reader, Uri};
use crate::{branches, data, dbid, tables};

/// The directory of a table's data objects (Go's `DataTag`).
pub const DATA_TAG: &str = "data";

/// The directory of a table's branches journal (Go's `BranchesTag`).
pub const BRANCHES_TAG: &str = "branches";

/// The directory of a table's commit objects (Go's `CommitsTag`).
pub const COMMITS_TAG: &str = "commits";

/// The directory of the data objects of the table in `table_path` (Go's
/// `DataPath`).
pub fn data_path(table_path: &Uri) -> Uri {
    table_path.join(DATA_TAG)
}

/// A table opened on its stores (Go's `Table`).
///
/// Cloning is cheap: the stores (and their caches) are shared, so a
/// clone with a newer config is how [`Root`](crate::root::Root) hands out
/// cached tables, as Go copies its cached `*Table`.
#[derive(Clone)]
pub struct Table {
    /// The table's config as of when it was opened.
    pub config: tables::Config,
    engine: Arc<dyn Engine>,
    path: Uri,
    data_path: Uri,
    branches: Arc<branches::Store>,
    commits: Arc<commits::Store>,
}

impl Table {
    /// Go's `OpenTable`: opens the table of `config` in the lake at
    /// `root`.
    pub fn open(engine: Arc<dyn Engine>, root: &Uri, config: tables::Config) -> Result<Table> {
        let path = config.path(root);
        let branches = branches::Store::open(engine.clone(), path.join(BRANCHES_TAG))?;
        let commits = commits::Store::open(engine.clone(), path.join(COMMITS_TAG));
        Ok(Table {
            config,
            data_path: data_path(&path),
            path,
            engine,
            branches: Arc::new(branches),
            commits: Arc::new(commits),
        })
    }

    /// The table's name.
    pub fn name(&self) -> &str {
        &self.config.name
    }

    /// The table's ID.
    pub fn id(&self) -> Uuid {
        self.config.id
    }

    /// The table's directory (Go's `Path`).
    pub fn path(&self) -> &Uri {
        &self.path
    }

    /// The directory of the table's data objects (Go's `DataPath`).
    pub fn data_path(&self) -> &Uri {
        &self.data_path
    }

    /// The table's storage engine (Go's `Storage`).
    pub fn engine(&self) -> &Arc<dyn Engine> {
        &self.engine
    }

    /// The store of the table's branch configs.
    pub fn branches(&self) -> &branches::Store {
        &self.branches
    }

    /// The store of the table's commit objects and snapshots.
    pub fn commits(&self) -> &commits::Store {
        &self.commits
    }

    /// The order of the table's primary sort key, or ascending if it has
    /// none (the lister's `tableOrder` in Go's `runtime/op`).
    pub fn order(&self) -> Which {
        self.config
            .sort_keys
            .first()
            .map(|k| k.order)
            .unwrap_or(Which::Asc)
    }

    /// Go's `TypeConstraint`: the table's type in `sctx`, or `None` if the
    /// table has no type.
    pub fn type_constraint(&self, sctx: &Context) -> Result<Option<Type>> {
        if self.config.typ.is_empty() {
            return Ok(None);
        }
        sctx.lookup_by_value(&self.config.typ)
            .map(Some)
            .map_err(|e| {
                // A persisted named type can conflict with a type of the same
                // name in the query.
                let text = Context::new()
                    .lookup_by_value(&self.config.typ)
                    .map(|t| format!("{} ", superdb::sup::format_type(&t)))
                    .unwrap_or_default();
                Error::other(format!(
                    "table {}: type {text}conflicts with a type of the same name: {e}",
                    go_quote(self.config.name.as_bytes())
                ))
            })
    }

    /// Go's `Snapshot`: the table's data objects at `commit`.
    pub fn snapshot(&self, commit: Uuid) -> Result<Arc<Snapshot>> {
        self.commits.snapshot(commit)
    }

    /// Go's `Type`: the fused type of the data objects at `commit`, in
    /// `sctx`, or `None` if it can't be known statically (the nil commit,
    /// no objects, or an object without a type).
    pub fn typ(&self, sctx: &Context, commit: Uuid) -> Result<Option<Type>> {
        if commit == Uuid::default() {
            return Ok(None);
        }
        let objects = self.snapshot(commit)?.select_all();
        let objects: Vec<&data::Object> = objects.iter().map(|o| &**o).collect();
        data::fused_type(sctx, &objects)
    }

    /// Go's `OpenCommitLog`: the commits from `commit` back to the first,
    /// as `Commit` values.
    pub fn open_commit_log(&self, sctx: &Context, commit: Uuid) -> LogReader<'_> {
        self.commits.open_commit_log(sctx, commit, Uuid::default())
    }

    /// Go's `OpenCommitLogAsBSUP`: the actions of the commits from
    /// `commit` back to the first.
    pub fn open_commit_log_as_bsup(
        &self,
        sctx: Context,
        commit: Uuid,
    ) -> Result<superdb::bsup::Reader<Cursor<Vec<u8>>>> {
        self.commits.open_as_bsup(sctx, commit, Uuid::default())
    }

    /// Go's `ListBranches`: the table's branches, by name.
    pub fn list_branches(&self) -> Result<Vec<branches::Config>> {
        self.branches.all()
    }

    /// Go's `LookupBranchByName`, failing with
    /// [`ErrorKind::BranchNotFound`](crate::ErrorKind::BranchNotFound).
    pub fn lookup_branch_by_name(&self, name: &str) -> Result<branches::Config> {
        self.branches.lookup_by_name(name)
    }

    /// Go's `OpenBranchByName`.
    pub fn open_branch_by_name(&self, name: &str) -> Result<Branch> {
        let config = self.lookup_branch_by_name(name)?;
        Ok(Branch::open(config, self.clone()))
    }

    /// Go's `ResolveRevision`: the commit `revision` names, which is a
    /// commit ID or else a branch name.
    pub fn resolve_revision(&self, revision: &str) -> Result<Uuid> {
        match dbid::parse_id(revision) {
            Ok(id) => Ok(id),
            Err(_) => Ok(self.lookup_branch_by_name(revision)?.commit),
        }
    }

    /// Go's `BatchifyBranches`: appends a [`BranchMeta`] value for each
    /// branch, marshaled by `m`, to `vals`.
    ///
    /// Go also takes a filter, which every caller passes as nil; it's
    /// left out.
    pub fn batchify_branches(&self, m: &Marshaler, vals: &mut Vec<Value>) -> Result<()> {
        for branch in self.list_branches()? {
            let meta = BranchMeta {
                table: self.config.clone(),
                branch,
            };
            vals.push(journal::marshal(m, &meta)?);
        }
        Ok(())
    }

    /// Go's `BatchifyBranchTips`: a [`BranchTip`] value for each branch,
    /// in `sctx`, as `from <table>:log` lists them first.
    pub fn batchify_branch_tips(&self, sctx: &Context) -> Result<Vec<Value>> {
        let m = package_marshaler(sctx);
        self.list_branches()?
            .into_iter()
            .map(|b| {
                let tip = BranchTip {
                    name: b.name,
                    commit: b.commit,
                };
                journal::marshal(&m, &tip)
            })
            .collect()
    }

    /// Go's `ObjectExists`: whether data object `id` is in storage.
    pub fn object_exists(&self, id: Uuid) -> Result<bool> {
        self.engine.exists(&data::uri(&self.data_path, id))
    }

    /// Go's `Main`: the table's main branch.
    pub fn main(&self) -> Result<BranchMeta> {
        let branch = self.open_branch_by_name("main")?;
        Ok(BranchMeta {
            table: self.config.clone(),
            branch: branch.config,
        })
    }

    /// Go's `OpenObject`: a reader of the BSUP data of `object`.
    pub fn open_object(&self, object: &data::Object) -> Result<Box<dyn Reader>> {
        let uri = object.uri(&self.data_path);
        self.engine.get(&uri).map_err(|e| e.wrap(&uri))
    }
}

/// A marshaler into `sctx` that names types as Go's `StylePackage` does
/// (`tables.Config`, `db.BranchMeta`), as the meta queries marshal.
pub fn package_marshaler(sctx: &Context) -> Marshaler {
    let mut m = Marshaler::new(sctx);
    m.decorate(TypeStyle::Package);
    m
}

/// A branch's name and commit (Go's `BranchTip`), which marshals as
/// `db.BranchTip` with Go's field names, `Name` and `Commit`.
#[derive(Clone, Debug, PartialEq)]
pub struct BranchTip {
    pub name: String,
    pub commit: Uuid,
}

impl Marshal for BranchTip {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type_record(vec![("Name", Type::STRING), ("Commit", Type::UUID)])
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![
            ("Name", Value::String(self.name.clone())),
            ("Commit", Value::Uuid(self.commit.0)),
        ])
    }
    fn go_type() -> Option<superdb::marshal::GoType> {
        journal::go_type("BranchTip", crate::root::DB_PKG)
    }
}

impl BranchTip {
    /// Reads a `db.BranchTip` value as Go's unmarshaler does.
    pub fn from_value(v: &Value) -> Result<BranchTip> {
        let f = Fields::new(v, "db.BranchTip")?;
        Ok(BranchTip {
            name: f.string("Name")?,
            commit: f.uuid("Commit")?,
        })
    }
}

impl BranchMeta {
    /// Reads a `db.BranchMeta` value (as `from :branches` gives them) as
    /// Go's unmarshaler does.
    pub fn from_value(v: &Value) -> Result<BranchMeta> {
        let f = Fields::new(v, "db.BranchMeta")?;
        Ok(BranchMeta {
            table: tables::Config::decode(f.get("table")?)?,
            branch: branches::Config::decode(f.get("branch")?)?,
        })
    }
}

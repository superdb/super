//! The runtime's database operators (Go's `runtime/op` database operators
//! and the database half of `compiler/rungen`: `lookupTable`,
//! `derefLookup`, `compileVamGet`, `compileVamPut`, `compileVamDeref` and
//! the database cases of `compileVamLeaf`).
//!
//! rungen hands the operators of a DAG that read or write the attached
//! database to [`RootDatabase`], the runtime's
//! [`superdb_runtime::rungen::Database`] for a [`Root`] (the runtime can't
//! name `Root`: this crate depends on it).  They live here because they
//! need the lake: tables, snapshots, the writer and commits.
//!
//! * [`lister`]: the lister, its key pruner, and the slicer.
//! * [`scanner`]: the table scanner, which reads data objects with the
//!   BSUP vector reader (projection and data filter applied as the
//!   objects are loaded) and merges a partition's objects on the table's
//!   sort key.
//! * [`meta`]: the meta scans (`:tables`, `:branches`, `:objects`,
//!   `:partitions`, `:log`, `:rawlog`).
//! * [`deleter`]: delete-where's deleter, and the load operator.
//! * [`lookup`] and [`put`]: `get`, `put` and `deref`, with the query's
//!   caches of rows by primary key.

mod deleter;
mod lister;
mod lookup;
mod merge;
mod meta;
mod put;
mod scanner;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use superdb_dag::{self as dag, Uuid};
use superdb_runtime::bsupio::Pushdown;
use superdb_runtime::context::Context;
use superdb_runtime::error::{Error as RtError, Result as RtResult};
use superdb_runtime::expr::BoxEval;
use superdb_runtime::rungen::{Builder, Database, DbBuilder};
use superdb_runtime::vio::BoxPuller;

use crate::commits::DataObject;
use crate::error::{Error, Result};
use crate::root::Root;
use crate::table::Table;

pub(crate) use lister::{Lister, Slicer};
pub(crate) use scanner::TableScanner;

use deleter::{Deleter, Load};
use lister::Pruner;
use lookup::{Get, Lookup};
use put::{Put, Putter};
use superdb_runtime::expr::deref::{Deref, Resolve};
use superdb_runtime::expr::resolve::ResolveRefs;

/// A lake as the runtime's attached database.
pub struct RootDatabase(pub Arc<Root>);

impl Database for RootDatabase {
    fn new_builder(&self, rctx: &Arc<Context>, ref_commits: &[(Uuid, Uuid)]) -> Arc<dyn DbBuilder> {
        Arc::new(QueryOps(Arc::new(Shared {
            root: self.0.clone(),
            rctx: rctx.clone(),
            ref_commits: ref_commits.iter().copied().collect(),
            tables: Mutex::default(),
            state: Mutex::default(),
        })))
    }
}

/// The database operators of one query (the database half of Go's
/// `rungen.Builder`).
struct QueryOps(Arc<Shared>);

struct Shared {
    root: Arc<Root>,
    rctx: Arc<Context>,
    /// By table ID (see `dag::Main`).
    ref_commits: HashMap<Uuid, Uuid>,
    /// The tables opened so far, by ID.  Opening one reads the tables
    /// journal, and a parallel scan has an operator for each thread.
    tables: Mutex<HashMap<Uuid, Table>>,
    state: Mutex<State>,
}

/// The query's lookups and putters (Go's `lookups` and `putters`), shared
/// by all of its calls of `get`, `put` and `deref`.
#[derive(Default)]
struct State {
    /// By `<table>@<ref>@<commit>`.
    lookups: HashMap<String, Arc<Lookup>>,
    /// By `<table>@<branch>`.
    putters: HashMap<String, Arc<Putter>>,
}

/// The table, ref and commit of a call of `get` or `put` (Go's
/// `tableArgs`).
struct TableArgs {
    table: Table,
    r#ref: String,
    commit: Uuid,
    key_path: Vec<String>,
}

impl Shared {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Go's `Robot.openTable`: a scan of the main branch of table `id`,
    /// with no pushdown.
    fn open_table(&self, id: Uuid) -> RtResult<BoxPuller> {
        let table = self.root.open_table(id)?;
        let commit = self.root.commit_object(id, "main")?;
        let lister = Lister::new(&self.rctx, &table, commit, None)?;
        Ok(Box::new(TableScanner::new(
            &self.rctx,
            Box::new(lister),
            table,
            Pushdown::default(),
        )))
    }

    /// Go's `lookupTable`, which opens the table each time.
    fn lookup_table(&self, id: Uuid) -> Result<Table> {
        let mut tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(table) = tables.get(&id) {
            return Ok(table.clone());
        }
        let table = self.root.open_table(id)?;
        tables.insert(id, table.clone());
        Ok(table)
    }

    /// Go's `lookup`: the query's lookup of `tbl`, made if needed.  A
    /// lookup is shared by all of a query's calls of get and put on the
    /// same table, ref and commit so they share its cache, and a putter
    /// puts its rows into the lookups of its table and branch.
    fn lookup(&self, st: &mut State, tbl: &TableArgs) -> Arc<Lookup> {
        let id = format!("{}@{}@{}", tbl.table.id(), tbl.r#ref, tbl.commit);
        if let Some(l) = st.lookups.get(&id) {
            return l.clone();
        }
        let l = Arc::new(Lookup::new(
            &self.rctx,
            tbl.table.clone(),
            tbl.commit,
            tbl.key_path.clone(),
        ));
        st.lookups.insert(id, l.clone());
        if let Some(p) = st.putters.get(&format!("{}@{}", tbl.table.id(), tbl.r#ref)) {
            p.add_lookup(l.clone());
        }
        l
    }

    /// Go's `derefLookup`: the lookup `deref` uses for table `id`, at the
    /// table's commit in `ref_commits`, if it has one.  Otherwise, it's the
    /// query's lookup of the table's main branch, made with the head of
    /// main when first needed if the query has none.  Since a putter puts
    /// its rows into the lookups of its branch, a ref that put returns
    /// derefs to its row in the same query.
    fn deref_lookup(&self, id: Uuid) -> Result<Arc<Lookup>> {
        let mut st = self.state();
        let pinned = self.ref_commits.get(&id);
        let prefix = match pinned {
            Some(commit) => format!("{id}@main@{commit}"),
            None => format!("{id}@main@"),
        };
        // Go takes whichever its map gives first; take the first by key.
        let mut found: Vec<(&String, &Arc<Lookup>)> = st
            .lookups
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .collect();
        found.sort_by_key(|(k, _)| *k);
        if let Some((_, l)) = found.first() {
            return Ok((*l).clone());
        }
        let table = self.lookup_table(id)?;
        let Some(key) = table.config.sort_keys.first() else {
            return Err(Error::other(format!(
                "table {} has no primary key",
                go_quote(table.name())
            )));
        };
        let key_path = key.path.clone();
        let commit = match pinned {
            Some(commit) => *commit,
            None => self.root.commit_object(id, "main")?,
        };
        Ok(self.lookup(
            &mut st,
            &TableArgs {
                table,
                r#ref: "main".into(),
                commit,
                key_path,
            },
        ))
    }
}

impl Resolve for Shared {
    fn get(&self, table: Uuid, keys: &[superdb::Value]) -> RtResult<Vec<Option<superdb::Value>>> {
        Ok(self.deref_lookup(table)?.get(keys)?)
    }

    fn is_cheap(&self, table: Uuid, keys: &[superdb::Value], refs: u64) -> RtResult<bool> {
        Ok(self.deref_lookup(table)?.is_cheap(keys, refs)?)
    }
}

impl QueryOps {
    /// Go's `compileTableArgs`.
    fn table_args(&self, b: &mut Builder, f: &str, call: &dag::CallExpr) -> RtResult<TableArgs> {
        let vals = b.table_arg_strings(f, call)?;
        let table_id = parse_uuid(&vals[0])?;
        let commit = parse_uuid(&vals[2])?;
        let table = self.0.lookup_table(table_id)?;
        let Some(key) = table.config.sort_keys.first() else {
            return Err(RtError::new(format!(
                "{f}: table {} has no primary key (create it with a sort key)",
                go_quote(table.name())
            )));
        };
        let key_path = key.path.clone();
        Ok(TableArgs {
            table,
            r#ref: vals[1].clone(),
            commit,
            key_path,
        })
    }

    fn compile_get(&self, b: &mut Builder, call: &dag::CallExpr) -> RtResult<BoxEval> {
        let tbl = self.table_args(b, "get", call)?;
        let key = b.compile_expr(&call.args[3])?;
        let lookup = self.0.lookup(&mut self.0.state(), &tbl);
        Ok(Box::new(Get::new(b.rctx(), lookup, key)))
    }

    fn compile_put(&self, b: &mut Builder, call: &dag::CallExpr) -> RtResult<BoxEval> {
        let tbl = self.table_args(b, "put", call)?;
        let row = b.compile_expr(&call.args[3])?;
        let mut st = self.0.state();
        let id = format!("{}@{}", tbl.table.id(), tbl.r#ref);
        let putter = match st.putters.get(&id) {
            Some(p) => p.clone(),
            None => {
                // The putter checks for keys with the lookup of its
                // branch, which it puts its rows into, as it does any
                // other lookup of the branch (see lookup).
                let putter = Putter::new(
                    b.rctx(),
                    tbl.table.clone(),
                    &tbl.r#ref,
                    tbl.key_path.clone(),
                );
                st.putters.insert(id.clone(), putter.clone());
                let mut lookups: Vec<(&String, &Arc<Lookup>)> = st
                    .lookups
                    .iter()
                    .filter(|(k, _)| k.starts_with(&format!("{id}@")))
                    .collect();
                lookups.sort_by_key(|(k, _)| *k);
                for (_, l) in lookups {
                    putter.add_lookup(l.clone());
                }
                let check = self.0.lookup(&mut st, &tbl);
                putter.set_check(check);
                putter
            }
        };
        Ok(Box::new(Put::new(b.rctx(), putter, row)))
    }

    fn compile_deref(&self, b: &mut Builder, call: &dag::CallExpr) -> RtResult<BoxEval> {
        let [arg] = call.args.as_slice() else {
            return Err(RtError::new("internal error: deref requires one argument"));
        };
        let arg = b.compile_expr(arg)?;
        Ok(Box::new(Deref::new(b.rctx(), self.0.clone(), arg)))
    }

    /// Go's `compileVamResolve`: resolve(val), which resolves the refs in
    /// val as deref does (see `deref_lookup`).
    fn compile_resolve(&self, b: &mut Builder, call: &dag::CallExpr) -> RtResult<BoxEval> {
        let [arg] = call.args.as_slice() else {
            return Err(RtError::new(
                "internal error: resolve requires one argument",
            ));
        };
        let arg = b.compile_expr(arg)?;
        Ok(Box::new(ResolveRefs::new(b.rctx(), self.0.clone(), arg)))
    }

    /// Compiles a key pruner, if there is one.
    fn pruner(b: &mut Builder, e: &Option<dag::Expr>) -> RtResult<Option<Pruner>> {
        Ok(match e {
            Some(e) => Some(Pruner::new(b.compile_expr(e)?)),
            None => None,
        })
    }
}

impl DbBuilder for QueryOps {
    fn compile_op(
        &self,
        b: &mut Builder,
        op: &dag::Op,
        parent: Option<BoxPuller>,
    ) -> RtResult<BoxPuller> {
        use dag::Op;
        let rctx = b.rctx().clone();
        let root = &self.0.root;
        Ok(match op {
            Op::ListerScan(o) => {
                if parent.is_some() {
                    return Err(RtError::new(
                        "internal error: data source cannot have a parent operator",
                    ));
                }
                let table = self.0.lookup_table(o.table)?;
                let pruner = Self::pruner(b, &o.key_pruner)?;
                Box::new(Lister::new(&rctx, &table, o.commit, pruner)?)
            }
            Op::SlicerOp(_) => Box::new(Slicer::new(&rctx, need(parent)?)),
            Op::SeqScan(o) => {
                let table = self.0.lookup_table(o.table)?;
                // Go compiles the key pruner too, but its scanners ignore
                // it.
                Self::pruner(b, &o.key_pruner)?;
                let pushdown = b.compile_pushdown(&o.pushdown)?;
                Box::new(TableScanner::new(&rctx, need(parent)?, table, pushdown))
            }
            Op::TableScan(o) => {
                if parent.is_some() {
                    return Err(RtError::new(
                        "internal error: table scan cannot have a parent operator",
                    ));
                }
                // The optimizer converts a table scan to a lister, slicer
                // and sequence scan, but this runs unoptimized scans too.
                let table = self.0.lookup_table(o.id)?;
                let lister = Lister::new(&rctx, &table, o.commit, None)?;
                let slicer = Slicer::new(&rctx, Box::new(lister));
                Box::new(TableScanner::new(
                    &rctx,
                    Box::new(slicer),
                    table,
                    Pushdown {
                        progress: b.progress().clone(),
                        ..Pushdown::default()
                    },
                ))
            }
            Op::DeleterScan(o) => {
                let table = self.0.lookup_table(o.table)?;
                Self::pruner(b, &o.key_pruner)?;
                let keep = match &o.r#where {
                    Some(e) => Some(Arc::new(Mutex::new(
                        b.compile_expr(&invert_for_delete_where(e))?,
                    ))),
                    None => None,
                };
                Box::new(Deleter::new(
                    &rctx,
                    parent,
                    table,
                    keep,
                    b.progress().clone(),
                    b.deletes().clone(),
                ))
            }
            Op::CommitMetaScan(o) => {
                let pruner = match o.tap {
                    true => Self::pruner(b, &o.key_pruner)?,
                    false => None,
                };
                meta::commit_meta_scanner(&rctx, root, o.table, o.commit, &o.meta, pruner)?
            }
            Op::DBMetaScan(o) => meta::db_meta_scanner(&rctx, root, &o.meta)?,
            Op::TableMetaScan(o) => meta::table_meta_scanner(&rctx, root, o.id, &o.meta)?,
            Op::LoadOp(o) => Box::new(Load::new(
                &rctx,
                root.clone(),
                need(parent)?,
                o.table,
                &o.branch,
                &o.author,
                &o.message,
                &o.meta,
            )),
            o => {
                return Err(RtError::new(format!(
                    "internal error: not a database operator: {}",
                    o.kind()
                )));
            }
        })
    }

    fn open_table(&self, name: &str) -> Option<RtResult<BoxPuller>> {
        let root = &self.0.root;
        // Go's Environment.TableID: an ID of a table, else a name.
        let id = crate::dbid::parse_id(name)
            .ok()
            .filter(|id| root.open_table(*id).is_ok())
            .or_else(|| root.table_id(name).ok())?;
        Some(self.0.open_table(id))
    }

    fn resolve(&self) -> Arc<dyn Resolve> {
        self.0.clone()
    }

    fn compile_call(&self, b: &mut Builder, call: &dag::CallExpr) -> RtResult<BoxEval> {
        match call.tag.as_str() {
            "get" => self.compile_get(b, call),
            "put" => self.compile_put(b, call),
            "deref" => self.compile_deref(b, call),
            "resolve" => self.compile_resolve(b, call),
            f => Err(RtError::new(format!(
                "internal error: not a database function: {f}"
            ))),
        }
    }
}

/// Go's `invertForDeleteWhere`: the values a delete-where keeps, those for
/// which its filter isn't true: `!where or (where is null or
/// is_error(where))`.
fn invert_for_delete_where(e: &dag::Expr) -> dag::Expr {
    let or = |lhs: dag::Expr, rhs: dag::Expr| -> dag::Expr {
        dag::BinaryExpr {
            op: "or".into(),
            lhs: Some(lhs),
            rhs: Some(rhs),
        }
        .into()
    };
    let not: dag::Expr = dag::UnaryExpr {
        op: "!".into(),
        operand: Some(e.clone()),
    }
    .into();
    let is_null: dag::Expr = dag::IsNullExpr {
        expr: Some(e.clone()),
    }
    .into();
    let is_error: dag::Expr = dag::CallExpr {
        tag: "is_error".into(),
        args: vec![e.clone()],
    }
    .into();
    or(not, or(is_null, is_error))
}

/// Go's `NewObjectScanner`: the values of `objects` of `table` in the
/// table's order, through a lister, a slicer and a table scanner, for a
/// compaction.
pub fn new_object_scanner(rctx: &Arc<Context>, table: Table, objects: &[DataObject]) -> BoxPuller {
    let objects = crate::commits::to_objects(objects);
    let lister = Lister::from_objects(rctx, &table, objects, None);
    let slicer = Slicer::new(rctx, Box::new(lister));
    Box::new(TableScanner::new(
        rctx,
        Box::new(slicer),
        table,
        Pushdown::default(),
    ))
}

/// The parent of an operator that must have one.
fn need(parent: Option<BoxPuller>) -> RtResult<BoxPuller> {
    parent.ok_or_else(|| RtError::new("internal error: operator has no parent"))
}

/// Go's `uuid.Parse`.
fn parse_uuid(s: &str) -> RtResult<Uuid> {
    uuid::Uuid::parse_str(s)
        .map(|u| Uuid(*u.as_bytes()))
        .map_err(|e| RtError::new(e.to_string()))
}

/// Go's `%q`.
fn go_quote(s: &str) -> String {
    superdb_sio::go_quote(s.as_bytes())
}

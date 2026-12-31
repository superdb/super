//! Joins the semantic pass and the optimizer.
//!
//! Go: `compiler/package.go` (`Analyze`, `Optimize`) and the parts of
//! `runtime/exec.Environment` that the compiler reads.

use std::sync::Arc;

use superdb_dag as dag;
use superdb_dag::Uuid;

use crate::filetype::{Budget, FileType};
use crate::optimizer::sortkey::{self, SortKeys};
use crate::parser::AST;
use crate::srcfiles::ErrorList;
use crate::{optimizer, semantic};

/// Types the inputs of a query (Go's `exec.Environment.FileType`, which
/// the `super` command provides by reading inputs with superdb-sio).
pub trait FileTyper {
    /// Returns the fused type of the input at `path` read as `format`
    /// (with CSV delimiter `delim`, if not empty), with its types in
    /// `sctx`, or why it isn't known.  `sql` is given if SQL names the
    /// input, which is then typed if it's a CSV file or a JSON file whose
    /// type can be found within the budget (see [`crate::filetype`]).
    fn file_type(
        &self,
        sctx: &superdb::Context,
        path: &str,
        format: &str,
        delim: &str,
        sql: Option<&mut Budget>,
    ) -> Result<FileType, String>;

    /// The path of a BSUP file, which doesn't exist, that the command
    /// `super -o` can convert the input at `path` to with no options, as
    /// the query reads it.  None if that's not known to work.
    fn bsup_path(&self, _path: &str) -> Option<String> {
        None
    }

    /// Whether the values of the JSON file at `path`, whose types are too
    /// complex to fuse, are records of a known type with `-json.maps`.
    fn typed_with_json_maps(&self, _path: &str, _format: &str, _delim: &str) -> bool {
        false
    }
}

#[derive(Clone)]
pub struct FileTyperRef(pub std::rc::Rc<dyn FileTyper>);

impl std::fmt::Debug for FileTyperRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FileTyper")
    }
}

/// A table as the compiler sees it: the parts of Go's `db.Table` that the
/// compiler reads.
#[derive(Clone, Debug, PartialEq)]
pub struct TableInfo {
    pub id: Uuid,
    pub name: String,
    pub sort_keys: SortKeys,
}

/// The lookups the compiler makes in an attached database: the methods of
/// Go's `db.Root` that `exec.Environment`, the optimizer and `describe`
/// call.  superdb-db implements it on its `Root`; a remote database could
/// serve the same lookups.  Errors are Go's messages.
///
/// Go passes each lookup the query's `context.Context`.  These methods
/// take none, since the compiler doesn't depend on the runtime's
/// `Context`: an [`Environment`] is made for one query, so a catalog that
/// can block (a remote one) should hold the query's context and check it
/// for cancellation.
pub trait Catalog: Send + Sync {
    /// Go's `Root.TableID`: the ID of the table named `name`.
    fn table_id(&self, name: &str) -> Result<Uuid, String>;
    /// Go's `Root.OpenTable`: the table with ID `id`.
    fn table(&self, id: Uuid) -> Result<TableInfo, String>;
    /// Go's `Root.CommitObject`: the commit at the tip of branch `branch`
    /// of table `table`.
    fn commit_object(&self, table: Uuid, branch: &str) -> Result<Uuid, String>;
    /// Go's `Root.TableType`: the fused type of table `table`'s data
    /// objects at `commit`, with its types in `sctx`, or `None` if it
    /// can't be determined statically.
    fn table_type(
        &self,
        sctx: &superdb::Context,
        table: Uuid,
        commit: Uuid,
    ) -> Result<Option<superdb::Type>, String>;
    /// Go's `Root.ListTables`: the names of the tables, in any order.
    fn list_tables(&self) -> Result<Vec<String>, String>;
}

/// A shared [`Catalog`]: the attached database.
#[derive(Clone)]
pub struct CatalogRef(pub Arc<dyn Catalog>);

impl std::fmt::Debug for CatalogRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Catalog")
    }
}

/// Go's error when a database operation has no database.
pub(crate) const NO_DATABASE: &str =
    "internal error: database operation requires database operating context";

/// The parts of Go's `exec.Environment` that the compiler reads.  A
/// database is attached if `db` is set (Go's `IsAttached`).  Files are
/// typed by `file_typer`, unless `dynamic` is set; without one (as in the
/// compiler's tests), every input is dynamically typed, as with Go's
/// `-dynamic`.
#[derive(Clone, Debug, Default)]
pub struct Environment {
    /// The attached database (Go's `db`).
    pub db: Option<CatalogRef>,
    /// Types inputs (Go's `FileType`).
    pub file_typer: Option<FileTyperRef>,
    /// The format of a file whose format isn't given otherwise.
    pub default_format: String,
    pub dynamic: bool,
    pub fuse_input: bool,
    /// Go's `ReaderOpts.Format`.
    pub reader_format: String,
    pub static_: bool,
    /// The runtime's environment, through which a type query declaration
    /// reads data at compile time (Go's `exec.Environment`, which is one
    /// environment for both).  Without one, it reads local files.
    pub runtime: Option<RuntimeEnvRef>,
}

/// A shared runtime environment (see [`Environment::runtime`]).
#[derive(Clone)]
pub struct RuntimeEnvRef(pub Arc<superdb_runtime::exec::Environment>);

impl std::fmt::Debug for RuntimeEnvRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RuntimeEnv")
    }
}

impl Environment {
    /// Go's `IsAttached`: whether a database is attached.
    pub fn is_attached(&self) -> bool {
        self.db.is_some()
    }

    fn db(&self) -> Result<&dyn Catalog, String> {
        match &self.db {
            Some(db) => Ok(db.0.as_ref()),
            None => Err(NO_DATABASE.into()),
        }
    }

    /// Go's `TableID`: `name` as a table ID if it parses as one and names
    /// a table, or else the ID of the table named `name`.
    pub fn table_id(&self, name: &str) -> Result<Uuid, String> {
        let db = self.db()?;
        if let Some(id) = Uuid::parse_id(name)
            && db.table(id).is_ok()
        {
            return Ok(id);
        }
        db.table_id(name)
    }

    /// Go's `OpenTable` on the attached database.
    pub fn table(&self, id: Uuid) -> Result<TableInfo, String> {
        self.db()?.table(id)
    }

    /// Go's `CommitObject`: the nil UUID if no database is attached.
    pub fn commit_object(&self, table: Uuid, branch: &str) -> Result<Uuid, String> {
        match &self.db {
            Some(db) => db.0.commit_object(table, branch),
            None => Ok(Uuid::default()),
        }
    }

    /// Go's `TableType`: `None` if no database is attached or the type
    /// can't be determined statically.
    pub fn table_type(
        &self,
        sctx: &superdb::Context,
        table: Uuid,
        commit: Uuid,
    ) -> Result<Option<superdb::Type>, String> {
        match &self.db {
            Some(db) => db.0.table_type(sctx, table, commit),
            None => Ok(None),
        }
    }

    /// Go's `TableKey`: the path of the primary sort key of table `id`, or
    /// `None` if it has none, isn't found, or no database is attached.
    pub fn table_key(&self, id: Uuid) -> Option<Vec<String>> {
        let table = self.db.as_ref()?.0.table(id).ok()?;
        sortkey::primary(&table.sort_keys).map(|k| k.path.clone())
    }

    /// Go's `ListTables` on the attached database, by name.
    pub fn list_tables(&self) -> Result<Vec<String>, String> {
        self.db()?.list_tables()
    }
}

/// Go's `compiler.Analyze`.
pub fn analyze(ast: &AST, env: &Environment, ext_input: bool) -> Result<dag::Main, ErrorList> {
    semantic::analyze(ast, env, ext_input)
}

/// Go's `compiler.Optimize`.
pub fn optimize(main: &mut dag::Main, env: &Environment, parallel: usize) -> Result<(), String> {
    let mut o = optimizer::Optimizer::new(env);
    o.optimize(main)?;
    if parallel > 1 {
        o.parallelize(main, parallel)?;
    }
    Ok(())
}

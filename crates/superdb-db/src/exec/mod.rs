//! Running queries against an attached database (the attached-database
//! parts of Go's `runtime/exec`, and Go's `compiler.NewCompilerForDB`).
//!
//! Go's `exec` package holds both the environment a plain query reads its
//! inputs from and the attached database's parts: the lake behind the
//! compiler's lookups, the SQL statements of a script (`Script`: CREATE
//! TABLE, DROP TABLE, INSERT and queries), INSERT's column shaping and
//! the table stats the service reports.  Here the plain parts are
//! `superdb_runtime::exec` (P3) and the attached parts are this module,
//! because they need the compiler, the runtime and the lake together, and
//! only this crate sees all three (the runtime can't depend on the
//! compiler or on this crate).
//!
//! * [`Environment`]: Go's `exec.Environment`: the attached lake (a
//!   [`Root`], which is the compiler's `Catalog`), the options of the
//!   readers of inputs, and whether local files may be read.
//! * [`QueryCompiler`]: Go's `compiler` type, which implements
//!   [`Compiler`] for the database's writes (delete-where, compaction) and
//!   for `Local`'s queries.  [`new_compiler_for_db`] is Go's
//!   `NewCompilerForDB`, the [`crate::api::NewCompiler`] of a local lake.
//! * [`Script`]: Go's `exec.Script`.
//! * [`stats`]: Go's `GetTableStats` and `GetBranchStats`.
//!
//! # The runtime's database operators
//!
//! A query that scans a table (or a meta scan, a deleter, a load) needs
//! the runtime's database operators (P4-4a in port/P4-PLAN.md), which
//! rungen builds from the lake (see [`crate::ops`]).
//! [`Environment::runtime_env`] is where the lake is handed to the
//! runtime.  The object scanner of a compaction
//! ([`Compiler::new_object_scanner`]) is Go's: a lister, a slicer and a
//! table scanner over the objects.

mod insert;
mod script;
pub mod stats;

use std::sync::Arc;

use superdb_compiler::compiler::{self as comp, CatalogRef, FileTyperRef};
use superdb_compiler::optimizer::Optimizer;
use superdb_compiler::parser::AST;
use superdb_dag::{Main, Op, Uuid};
use superdb_runtime::context::Context;
use superdb_runtime::exec as rexec;
use superdb_runtime::vio::{BoxPuller, Puller};
use superdb_sio::anyio::ReaderOpts;
use superdb_vector::Any;

use crate::commits::DataObject;
use crate::compiler::{Compiler, DeleteQuery, Query};
use crate::database::Progress;
use crate::dbid::Committish;
use crate::error::{Error, Result};
use crate::root::Root;

pub use script::Script;

/// The parallelism the optimizer is given when a caller asks for the
/// default, and the number of deleters of a delete-where: the number of
/// CPUs, as Go's `GOMAXPROCS`.
pub fn default_parallelism() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// Where a query may read files from (Go's choice of storage engine for an
/// environment).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    /// Local files, standard input and remote URLs (Go's
    /// `NewLocalEngine`).
    Local,
    /// Only remote URLs (Go's `NewRemoteEngine`), so that a query sent to
    /// a database can't read the files of the process running it.
    Remote,
}

/// Makes the [`comp::FileTyper`] of a query (the typer holds an `Rc`, so
/// it's made per query rather than shared).
pub type NewFileTyper = Arc<dyn Fn() -> FileTyperRef + Send + Sync>;

/// The environment queries run in (Go's `exec.Environment`): the attached
/// database, if any, and how inputs are read.
#[derive(Clone)]
pub struct Environment {
    engine: Engine,
    db: Option<Arc<Root>>,
    /// Inputs held in memory, by path (Go's in-memory storage sources).
    sources: Vec<(String, Vec<u8>)>,
    /// Go's `DefaultFormat`.
    pub default_format: String,
    /// Go's `Dynamic`: inputs aren't typed when compiled.
    pub dynamic: bool,
    /// Go's `FuseInput`, set from `SUPER_FUSEINPUT` by [`Environment::new`].
    pub fuse_input: bool,
    /// Go's `IgnoreOpenErrors`.
    pub ignore_open_errors: bool,
    /// Go's `ReaderOpts`.
    pub reader_opts: ReaderOpts,
    /// Go's `Static`.
    pub static_: bool,
    /// Read standard input as a stream (see the runtime's environment).
    pub stream_stdin: bool,
    /// Types inputs for the compiler (Go's `FileType`); without one,
    /// inputs are dynamically typed.
    pub file_typer: Option<NewFileTyper>,
    /// Inputs that the file typer reads into memory, which the runtime
    /// reads in their place (see the runtime's `Environment::buffers`).
    pub buffers: Option<rexec::Buffers>,
}

impl Environment {
    /// Go's `NewEnvironment`: an environment reading files as `engine`
    /// allows, with the database `db` attached, if given.
    pub fn new(engine: Engine, db: Option<Arc<Root>>) -> Environment {
        Environment {
            engine,
            db,
            sources: Vec::new(),
            default_format: String::new(),
            dynamic: false,
            fuse_input: std::env::var_os("SUPER_FUSEINPUT").is_some_and(|v| !v.is_empty()),
            ignore_open_errors: false,
            // Go's queries read BSUP files with as many concurrent
            // readers as the compiler's parallelism (table scans read each
            // object on one thread; see `object_reader`).
            reader_opts: ReaderOpts {
                concurrent_readers: superdb_sio::anyio::default_concurrent_readers(),
                ..ReaderOpts::default()
            },
            static_: false,
            stream_stdin: false,
            file_typer: None,
            buffers: None,
        }
    }

    /// Go's `IsAttached`.
    pub fn is_attached(&self) -> bool {
        self.db.is_some()
    }

    /// Go's `DB`: the attached database.
    pub fn db(&self) -> Option<&Arc<Root>> {
        self.db.as_ref()
    }

    /// Makes `path` read `bytes` (see the runtime's
    /// `Environment::add_source`).
    pub fn add_source(&mut self, path: &str, bytes: Vec<u8>) {
        self.sources.push((path.to_string(), bytes));
    }

    /// The compiler's view of this environment, for one query.
    pub fn compiler_env(&self) -> comp::Environment {
        comp::Environment {
            db: self
                .db
                .as_ref()
                .map(|r| CatalogRef(r.clone() as Arc<dyn comp::Catalog>)),
            file_typer: if self.dynamic {
                None
            } else {
                self.file_typer.as_ref().map(|f| f())
            },
            default_format: self.default_format.clone(),
            dynamic: self.dynamic,
            fuse_input: self.fuse_input,
            reader_format: self.reader_opts.format.clone(),
            static_: self.static_,
            runtime: Some(comp::RuntimeEnvRef(Arc::new(self.runtime_env()))),
        }
    }

    /// The runtime's environment for one query: its inputs and the
    /// attached lake.
    pub fn runtime_env(&self) -> rexec::Environment {
        let mut env = rexec::Environment::new();
        for (path, bytes) in &self.sources {
            env.add_source(path, bytes.clone());
        }
        env.reader_opts = self.reader_opts.clone();
        env.ignore_open_errors = self.ignore_open_errors;
        env.stream_stdin = self.stream_stdin;
        env.buffers = self.buffers.clone();
        env.remote_only = self.engine == Engine::Remote;
        env.remote = Some(crate::storage::EngineInputs::remote());
        env.db = self.db.as_ref().map(|r| {
            Arc::new(crate::ops::RootDatabase(r.clone()))
                as Arc<dyn superdb_runtime::rungen::Database>
        });
        env
    }
}

/// Go's `NewCompilerForDB`: the compiler of queries against `root`, which
/// may read remote inputs but not local files (see [`Engine::Remote`]).
/// It's the [`crate::api::NewCompiler`] of a local lake.
pub fn new_compiler_for_db(root: &Arc<Root>) -> Arc<dyn Compiler> {
    Arc::new(QueryCompiler::new(Environment::new(
        Engine::Remote,
        Some(root.clone()),
    )))
}

/// The query compiler and runtime (Go's `compiler`): it compiles queries
/// with superdb-compiler and runs them on superdb-runtime, in an
/// [`Environment`].
#[derive(Clone)]
pub struct QueryCompiler {
    env: Arc<Environment>,
}

impl QueryCompiler {
    /// Go's `NewCompilerWithEnv`.
    pub fn new(env: Environment) -> QueryCompiler {
        QueryCompiler { env: Arc::new(env) }
    }

    /// The environment.
    pub fn env(&self) -> &Environment {
        &self.env
    }

    /// The runtime's environment for one query (see
    /// [`Environment::runtime_env`]).
    fn runtime_env(&self) -> rexec::Environment {
        self.env.runtime_env()
    }

    /// Go's `CompileWithAST`: compiles `ast` (not a script) with the
    /// optimizer and starts it in `rctx`.
    pub fn compile(
        &self,
        rctx: &Arc<Context>,
        ast: &AST,
        parallelism: usize,
    ) -> Result<RunningQuery> {
        let env = self.env.compiler_env();
        let mut main = comp::analyze(ast, &env, false).map_err(compile_error)?;
        comp::optimize(&mut main, &env, parallelism).map_err(Error::other)?;
        self.build(rctx, &main)
    }

    /// Go's `Build` and `NewQuery`: starts `main` in `rctx`.
    pub fn build(&self, rctx: &Arc<Context>, main: &Main) -> Result<RunningQuery> {
        let q = rexec::Query::new(rctx, Arc::new(self.runtime_env()), main)?;
        Ok(RunningQuery {
            rctx: rctx.clone(),
            deletes: q.deletes().clone(),
            query: q,
        })
    }
}

/// Go's `InvalidDeleteWhereQuery`.
const INVALID_DELETE_WHERE: &str = "invalid delete where query: must be a single filter operation";

/// A compile error (a `srcfiles::ErrorList`) as the database's error.
fn compile_error(e: superdb_compiler::srcfiles::ErrorList) -> Error {
    Error::other(e.to_string())
}

impl Compiler for QueryCompiler {
    fn new_query(
        &self,
        rctx: &Arc<Context>,
        ast: &AST,
        parallelism: usize,
    ) -> Result<Box<dyn Query>> {
        if ast.script().is_some() {
            return Ok(Box::new(Script::new(rctx, self.clone(), ast)));
        }
        let parallelism = if parallelism == 0 {
            default_parallelism()
        } else {
            parallelism
        };
        Ok(Box::new(self.compile(rctx, ast, parallelism)?))
    }

    fn new_delete_query(
        &self,
        rctx: &Arc<Context>,
        ast: &AST,
        head: &Committish,
    ) -> Result<Box<dyn DeleteQuery>> {
        // Go converts the caller's AST in place, so a retried commit sees
        // a second delete op and fails (port/DIVERGENCES.md); convert a
        // copy.
        let mut ast = ast.clone();
        ast.convert_to_delete_where(&head.table, &head.branch)
            .map_err(Error::other)?;
        if ast.parsed().len() != 2 {
            return Err(Error::other(INVALID_DELETE_WHERE));
        }
        let env = self.env.compiler_env();
        let mut main = comp::analyze(&ast, &env, false).map_err(compile_error)?;
        if !matches!(main.body.get(1), Some(Op::FilterOp(_))) {
            return Err(Error::other(INVALID_DELETE_WHERE));
        }
        Optimizer::new(&env)
            .optimize_deleter(&mut main, default_parallelism())
            .map_err(Error::other)?;
        Ok(Box::new(self.build(rctx, &main)?))
    }

    fn new_object_scanner(
        &self,
        rctx: &Arc<Context>,
        table: Uuid,
        objects: &[DataObject],
    ) -> Result<BoxPuller> {
        let Some(root) = &self.env.db else {
            return Err(Error::other(comp_no_database()));
        };
        let table = root.open_table(table)?;
        Ok(crate::ops::new_object_scanner(rctx, table, objects))
    }
}

/// Go's error for a database operation without a database.
fn comp_no_database() -> &'static str {
    "internal error: database operation requires database operating context"
}

/// A query running on the runtime (Go's `exec.Query` and
/// `exec.DeleteQuery`).  Pulling it with `done` cancels its context, as
/// Go's does, so a query should run in a context of its own (see
/// [`crate::compiler::ChildContext`]).
pub struct RunningQuery {
    rctx: Arc<Context>,
    query: rexec::Query,
    deletes: Arc<rexec::Deletes>,
}

impl Puller for RunningQuery {
    fn pull(&mut self, done: bool) -> superdb_runtime::Result<Option<Any>> {
        if done {
            self.rctx.cancel();
        }
        self.query.pull(done)
    }
}

impl Query for RunningQuery {
    /// Go's `Meter.Progress`.
    fn progress(&self) -> Progress {
        self.query.progress()
    }
}

impl DeleteQuery for RunningQuery {
    fn deletion_set(&self) -> Vec<Uuid> {
        self.deletes.ids()
    }
}

#[cfg(test)]
mod tests;

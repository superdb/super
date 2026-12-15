//! Joins the semantic pass and the optimizer.
//!
//! Go: `compiler/package.go` (`Analyze`, `Optimize`) and the parts of
//! `runtime/exec.Environment` that the compiler reads.

use superdb_dag as dag;

use crate::parser::AST;
use crate::srcfiles::ErrorList;
use crate::{optimizer, semantic};

/// Types the inputs of a query (Go's `exec.Environment.FileType`, which
/// the `super` command provides by reading inputs with superdb-sio).
pub trait FileTyper {
    /// Returns the fused type of the input at `path` read as `format`
    /// (with CSV delimiter `delim`, if not empty), with its types in
    /// `sctx`, or `None` if the input is dynamically typed.
    fn file_type(
        &self,
        sctx: &superdb::Context,
        path: &str,
        format: &str,
        delim: &str,
    ) -> Result<Option<superdb::Type>, String>;
}

/// A shared [`FileTyper`].
#[derive(Clone)]
pub struct FileTyperRef(pub std::rc::Rc<dyn FileTyper>);

impl std::fmt::Debug for FileTyperRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FileTyper")
    }
}

/// The parts of Go's `exec.Environment` that the compiler reads.  No
/// database is attached (Go's `IsAttached` is false).  Files are typed by
/// `file_typer`, unless `dynamic` is set; without one (as in the compiler's
/// tests), every input is dynamically typed, as with Go's `-dynamic`.
#[derive(Clone, Debug, Default)]
pub struct Environment {
    /// Types inputs (Go's `FileType`).
    pub file_typer: Option<FileTyperRef>,
    /// The format of a file whose format isn't given otherwise.
    pub default_format: String,
    pub dynamic: bool,
    pub fuse_input: bool,
    /// Go's `ReaderOpts.Format`.
    pub reader_format: String,
    pub static_: bool,
}

impl Environment {
    /// Go's `IsAttached`: whether a database is attached.
    pub fn is_attached(&self) -> bool {
        false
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

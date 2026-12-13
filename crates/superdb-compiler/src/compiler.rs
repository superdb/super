//! Joins the semantic pass and the optimizer.
//!
//! Go: `compiler/package.go` (`Analyze`, `Optimize`) and the parts of
//! `runtime/exec.Environment` that the compiler reads.

use superdb_dag as dag;

use crate::parser::AST;
use crate::srcfiles::ErrorList;
use crate::{optimizer, semantic};

/// The parts of Go's `exec.Environment` that the compiler reads.  No
/// database is attached (Go's `IsAttached` is false), and files aren't
/// read to type them: Go's `FileType` returns no type when `dynamic` is
/// set, which is all this port supports yet.
#[derive(Clone, Debug, Default)]
pub struct Environment {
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

/// Go's `compiler.Optimize`.  Parallelizing (`parallel > 1`) isn't ported.
pub fn optimize(main: &mut dag::Main, env: &Environment, parallel: usize) -> Result<(), String> {
    optimizer::Optimizer::new(env).optimize(main)?;
    if parallel > 1 {
        return Err("parallelizing isn't ported".into());
    }
    Ok(())
}

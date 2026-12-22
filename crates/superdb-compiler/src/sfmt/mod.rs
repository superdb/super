//! Formatting queries as text (`super compile -C`).
//!
//! Go: `compiler/sfmt`.  [`ast`] formats a parsed query (Go's `sfmt.AST`)
//! and [`dag()`] a compiled one (Go's `sfmt.DAG`).

mod dag;

pub use crate::semantic::sfmt::{ast, ast_expr};
pub use dag::{dag, dag_expr, dag_seq};

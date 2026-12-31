//! The SuperSQL compiler.
//!
//! Go: `compiler`.  Ported so far: the AST ([`ast`]), the parser
//! ([`parser`]), the source files it reports errors in ([`srcfiles`]), the
//! semantic pass ([`semantic`]), the optimizer ([`optimizer`]), the glue
//! that runs them ([`compiler`], whose `Catalog` is the attached
//! database), and `describe` ([`describe`]).

pub mod ast;
pub mod compiler;
pub mod describe;
pub mod filetype;
pub mod optimizer;
pub mod parser;
pub mod semantic;
pub mod sfmt;
pub mod srcfiles;

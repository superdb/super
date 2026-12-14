//! The SuperSQL compiler.
//!
//! Go: `compiler`.  Ported so far: the AST ([`ast`]), the parser
//! ([`parser`]), the source files it reports errors in ([`srcfiles`]), the
//! semantic pass ([`semantic`]) and the glue that runs it ([`compiler`]).
//! The optimizer ([`optimizer`]) is next.

pub mod ast;
pub mod compiler;
pub mod goregexp;
pub mod optimizer;
pub mod parser;
pub mod semantic;
pub mod srcfiles;

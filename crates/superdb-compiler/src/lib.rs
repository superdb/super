//! The SuperSQL compiler.
//!
//! Go: `compiler`.  Ported so far: the AST ([`ast`]), the parser
//! ([`parser`]) and the source files it reports errors in ([`srcfiles`]).
//! The semantic pass and optimizer will follow.

pub mod ast;
pub mod parser;
pub mod srcfiles;

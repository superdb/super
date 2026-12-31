//! Declarations.
//!
//! Go: `compiler/ast/decl.go`.

use super::{Expr, ID, LambdaExpr, Loc, Seq, Type};

node_enum! {
    pub enum Decl {
        ConstDecl,
        FuncDecl,
        OpDecl,
        PragmaDecl,
        QueryDecl,
        TypeDecl,
        TypeQueryDecl,
        ImportDecl,
    }
}

node! {
    kind struct ConstDecl {
        pub name: ID,
        pub expr: Expr,
        pub loc: Loc,
    }
}

node! {
    kind struct FuncDecl {
        pub name: ID,
        pub lambda: LambdaExpr,
        pub loc: Loc,
    }
}

node! {
    kind struct OpDecl {
        pub name: ID,
        pub params: Vec<ID>,
        pub body: Seq,
        pub loc: Loc,
    }
}

node! {
    kind struct PragmaDecl {
        pub name: ID,
        pub expr: Option<Expr>,
        pub loc: Loc,
    }
}

node! {
    kind struct QueryDecl {
        pub name: ID,
        pub materialized: bool,
        pub body: Seq,
        pub loc: Loc,
    }
}

node! {
    kind struct TypeDecl {
        pub name: ID,
        #[serde(rename = "type")]
        pub typ: Type,
        pub loc: Loc,
    }
}

node! {
    /// Binds a type name to the type value computed by a query, e.g.,
    /// `type T = (from file | aggregate fuse(this))`.
    kind struct TypeQueryDecl {
        pub name: ID,
        pub body: Seq,
        pub loc: Loc,
    }
}

node! {
    /// Imports a package, whose members a query refers to as
    /// `alias.member`, where the alias defaults to the package's name.  The
    /// package is named by `name` with an optional `version` constraint
    /// (e.g., "1" or "1.2") or located by `path`, a directory relative to
    /// the importing file.
    kind struct ImportDecl {
        pub name: String,
        pub version: String,
        pub path: String,
        pub alias: Option<ID>,
        pub loc: Loc,
    }
}

//! Script statements.
//!
//! Go: `compiler/ast/stmt.go`.

use super::{Decl, ID, Loc, SQLOrderBy, Seq, Text, Type};

node! {
    /// A sequence of statements that are run one after the other, each to
    /// completion, where the declarations in `decls` are in scope for every
    /// statement.  A query comprising a single query statement is not a
    /// `Script` but the `Seq` (or `ScopeOp`) of the query itself.
    ///
    /// `Script` is an [`Op`](super::Op) so that it may appear as the sole
    /// element of the top-level `Seq` of a parsed program.
    kind struct Script {
        pub decls: Vec<Decl>,
        pub stmts: Vec<Stmt>,
        pub loc: Loc,
    }
}

node_enum! {
    /// A statement of a [`Script`].
    pub enum Stmt {
        QueryStmt,
        CreateTableStmt,
        DropTableStmt,
        InsertStmt,
    }
}

node! {
    /// A query run as a statement of a script.
    kind struct QueryStmt {
        pub body: Seq,
        pub loc: Loc,
    }
}

node! {
    /// Creates a database table.  The type of the table, if any, is given
    /// either by `columns` (a SQL schema converted to a record type) or by
    /// `typ` (any SuperSQL type for a super table, i.e., `CREATE SUPER
    /// TABLE`) but not both.  A table without a type accepts any value while
    /// values loaded into a table with a type are cast to it.
    kind struct CreateTableStmt {
        pub name: Text,
        pub if_not_exists: bool,
        pub columns: Vec<ColumnDef>,
        #[serde(rename = "type")]
        pub typ: Option<Type>,
        pub order_by: Option<SQLOrderBy>,
        pub loc: Loc,
    }
}

node! {
    /// Drops a database table.
    kind struct DropTableStmt {
        pub name: Text,
        pub if_exists: bool,
        pub loc: Loc,
    }
}

node! {
    /// Inserts the results of the query in `body` into the table `table`.
    /// If `columns` is non-empty or `body` is a SQL query, the result
    /// columns are assigned positionally to the table's columns.
    kind struct InsertStmt {
        pub table: Text,
        pub columns: Vec<ID>,
        pub body: Seq,
        pub loc: Loc,
    }
}

node! {
    /// A column of a SQL table schema.
    struct ColumnDef {
        pub name: ID,
        #[serde(rename = "type")]
        pub typ: Type,
        pub not_null: bool,
        pub loc: Loc,
    }
}

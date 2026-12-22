//! SQL queries.
//!
//! Go: `compiler/ast/sql.go`.

use serde::Deserialize;

use super::{Expr, FromItem, ID, Loc, Marshal, Seq, SortExpr};

node_enum! {
    pub enum SQLQueryBody {
        SQLQuery,
        SQLSelect,
        SQLUnion,
        SQLValues,
    }
}

// SQL query structure, all of which implement SQLQueryBody

node! {
    kind struct SQLQuery {
        pub with: Option<SQLWith>,
        pub body: SQLQueryBody,
        pub order_by: Option<SQLOrderBy>,
        pub limit: Option<SQLLimitOffset>,
        pub loc: Loc,
    }
}

node! {
    kind struct SQLSelect {
        pub distinct: bool,
        pub selection: SQLSelection,
        pub from: Option<SQLTableExpr>,
        #[serde(rename = "where")]
        pub where_: Option<Expr>,
        pub group_by: Vec<Expr>,
        pub having: Option<Expr>,
        pub loc: Loc,
    }
}

node! {
    kind struct SQLUnion {
        pub distinct: bool,
        pub left: SQLQueryBody,
        pub right: SQLQueryBody,
        pub loc: Loc,
    }
}

node! {
    kind struct SQLValues {
        pub exprs: Vec<Expr>,
        pub loc: Loc,
    }
}

// Structure used by instances of SQLQueryBody

node! {
    struct SQLCTE {
        pub name: TableAlias,
        pub materialized: bool,
        pub body: SQLQueryBody,
        pub loc: Loc,
    }
}

node! {
    struct SQLLimitOffset {
        pub limit: Option<Expr>,
        pub offset: Option<Expr>,
        pub loc: Loc,
    }
}

node! {
    struct SQLOrderBy {
        pub exprs: Vec<SortExpr>,
        pub loc: Loc,
    }
}

node! {
    struct SQLSelection {
        pub args: Vec<SQLAsExpr>,
        pub loc: Loc,
    }
}

node! {
    struct SQLWith {
        pub recursive: bool,
        pub ctes: Vec<SQLCTE>,
        pub loc: Loc,
    }
}

/// A table expression that can be aliased with an AS clause.
///
/// Its Go implementations are `FromItem`, which has no `kind` field, and
/// `SQLPipe`, so it can't be read as an internally tagged enum: a value
/// with `kind` "SQLPipe" is a `SQLPipe` and any other value is a
/// `FromItem`.
#[derive(Clone, Deserialize)]
#[serde(from = "SQLTableInputDe")]
pub enum SQLTableInput {
    FromItem(std::sync::Arc<FromItem>),
    SQLPipe(std::sync::Arc<SQLPipe>),
}

stack_safe!(SQLTableInput { FromItem, SQLPipe });

#[derive(Deserialize)]
#[serde(untagged)]
enum SQLTableInputDe {
    SQLPipe(SQLPipeTagged),
    FromItem(FromItem),
}

/// An internally tagged enum whose only variant is `SQLPipe`, so it reads
/// only a value whose `kind` is "SQLPipe".
#[derive(Deserialize)]
#[serde(tag = "kind")]
enum SQLPipeTagged {
    SQLPipe(SQLPipe),
}

impl From<SQLTableInputDe> for SQLTableInput {
    fn from(x: SQLTableInputDe) -> Self {
        match x {
            SQLTableInputDe::SQLPipe(SQLPipeTagged::SQLPipe(p)) => {
                SQLTableInput::SQLPipe(std::sync::Arc::new(p))
            }
            SQLTableInputDe::FromItem(f) => SQLTableInput::FromItem(std::sync::Arc::new(f)),
        }
    }
}

impl Marshal for SQLTableInput {
    fn marshal(&self) -> superdb::Value {
        super::deep::grow(|| match self {
            SQLTableInput::FromItem(x) => x.marshal(),
            SQLTableInput::SQLPipe(x) => x.marshal(),
        })
    }
    fn static_type() -> superdb::Type {
        superdb::Type::NULL
    }
}

impl From<FromItem> for SQLTableInput {
    fn from(x: FromItem) -> Self {
        SQLTableInput::FromItem(std::sync::Arc::new(x))
    }
}

impl From<SQLPipe> for SQLTableInput {
    fn from(x: SQLPipe) -> Self {
        SQLTableInput::SQLPipe(std::sync::Arc::new(x))
    }
}

node_enum! {
    pub enum SQLTableExpr {
        SQLCrossJoin,
        SQLFromItem,
        SQLJoin,
    }
}

// SQL table expression structure, all of which implement SQLTableExpr

node! {
    kind struct SQLCrossJoin {
        pub left: SQLTableExpr,
        pub right: SQLTableExpr,
        pub loc: Loc,
    }
}

node! {
    kind struct SQLFromItem {
        pub input: SQLTableInput,
        pub ordinality: Option<Ordinality>,
        pub alias: Option<TableAlias>,
        pub loc: Loc,
    }
}

node! {
    /// Sources data from the two branches of FromElems where any parent
    /// feeds the froms with meta data that can be used in the from-entity
    /// expression.  This differs from a pipeline join where the left input
    /// data comes from the parent.
    kind struct SQLJoin {
        pub style: String,
        pub left: SQLTableExpr,
        pub right: SQLTableExpr,
        pub cond: JoinCond,
        pub loc: Loc,
    }
}

node! {
    /// Turns a [`Seq`] into a SQL table input.  This allows us to put pipe
    /// queries inside of SQL.
    kind struct SQLPipe {
        pub body: Seq,
        pub loc: Loc,
    }
}

node! {
    struct Ordinality {
        pub loc: Loc,
    }
}

node! {
    struct TableAlias {
        pub name: String,
        pub columns: Vec<ID>,
        pub loc: Loc,
    }
}

node_enum! {
    pub enum JoinCond {
        JoinOnCond,
        JoinUsingCond,
    }
}

node! {
    kind struct JoinOnCond {
        pub expr: Expr,
        pub loc: Loc,
    }
}

node! {
    kind struct JoinUsingCond {
        pub fields: Vec<ID>,
        pub loc: Loc,
    }
}

node! {
    kind struct SQLAsExpr {
        pub label: Option<ID>,
        pub expr: Expr,
        pub loc: Loc,
    }
}

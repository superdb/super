//! DAG expressions.
//!
//! Go: `compiler/dag/expr.go`.  Go's `Expr`, `RecordElem`, and `VectorElem`
//! interfaces are the enums [`Expr`], [`RecordElem`], and [`VectorElem`].
//! Go's helpers (`NewBinaryExpr`, `IsConst`, ...) aren't ported yet.

use crate::field::Chain;
use crate::marshal::{go_interface, go_struct};
use crate::op::{FuncDef, MaterializedDef, Seq};
use crate::order::{Nulls, Which};
use crate::typedefs::TypeDefs;

go_struct! {
    /// A compiled expression: Go's counterpart of [`Main`](crate::Main)
    /// for a single expression.
    pub struct MainExpr {
        pub types: TypeDefs => "types",
        pub funcs: Vec<FuncDef> => "funcs",
        pub materialized_defs: Vec<MaterializedDef> => "materialized_defs",
        pub expr: Option<Expr> => "expr",
    }
}

go_interface! {
    /// A DAG expression (Go's `Expr` interface).
    pub enum Expr {
        AggExpr,
        ArrayExpr,
        BadExpr,
        BinaryExpr,
        CallExpr,
        CondExpr,
        DotExpr,
        IndexExpr,
        IsNullExpr,
        TypeAssertExpr,
        MatchExpr,
        MapCallExpr,
        MapExpr,
        PrimitiveExpr,
        RecordExpr,
        RegexpMatchExpr,
        RegexpSearchExpr,
        SearchExpr,
        SetExpr,
        SliceExpr,
        StringMatchExpr,
        SubqueryExpr,
        ThisExpr,
        TypeExpr,
        UnaryExpr,
    }
}

go_interface! {
    /// An element of a [`RecordExpr`] (Go's `RecordElem` interface).
    pub enum RecordElem {
        Field,
        Spread,
    }
}

go_interface! {
    /// An element of an [`ArrayExpr`] or [`SetExpr`] (Go's `VectorElem`
    /// interface).
    pub enum VectorElem {
        Spread,
        VectorValue,
    }
}

// Exprs

go_struct! {
    /// An aggregate function call.
    pub struct AggExpr [kind] {
        pub name: String => "name",
        pub distinct: bool => "distinct",
        pub expr: Option<Expr> => "expr",
        /// Constant parameters, e.g., q in quantile(x, q).
        pub params: Vec<Expr> => "params",
        pub filter: Option<Expr> => "filter",
    }
}

go_struct! {
    pub struct ArrayExpr [kind] {
        pub elems: Vec<VectorElem> => "elems",
    }
}

go_struct! {
    /// A placeholder for an expression containing semantic errors.
    pub struct BadExpr [kind] {}
}

go_struct! {
    pub struct BinaryExpr [kind] {
        pub op: String => "op",
        pub lhs: Option<Expr> => "lhs",
        pub rhs: Option<Expr> => "rhs",
    }
}

go_struct! {
    /// A call of the built-in function or [`FuncDef`] that `tag` names.
    pub struct CallExpr [kind] {
        pub tag: String => "tag",
        pub args: Vec<Expr> => "args",
    }
}

go_struct! {
    pub struct CondExpr [kind] {
        pub cond: Option<Expr> => "cond",
        pub then: Option<Expr> => "then",
        pub r#else: Option<Expr> => "else",
    }
}

go_struct! {
    pub struct DotExpr [kind] {
        pub lhs: Option<Expr> => "lhs",
        pub rhs: String => "rhs",
        pub noneish: bool => "noneish",
        pub nullish: bool => "nullish",
    }
}

go_struct! {
    pub struct IndexExpr [kind] {
        pub expr: Option<Expr> => "expr",
        pub index: Option<Expr> => "index",
        pub base1: bool => "base1",
    }
}

go_struct! {
    pub struct IsNullExpr [kind] {
        pub expr: Option<Expr> => "expr",
    }
}

go_struct! {
    pub struct TypeAssertExpr [kind] {
        pub expr: Option<Expr> => "expr",
        pub r#type: Option<Expr> => "type",
    }
}

go_struct! {
    /// A match expression.  Each case's result is evaluated on the case's
    /// input and `else` is evaluated on `else_input`.
    pub struct MatchExpr [kind] {
        pub expr: Option<Expr> => "expr",
        pub cases: Vec<MatchCase> => "cases",
        pub r#else: Option<Expr> => "else",
        pub else_input: Option<Expr> => "else_input",
    }
}

go_struct! {
    pub struct MapCallExpr [kind] {
        pub expr: Option<Expr> => "expr",
        pub lambda: Option<CallExpr> => "lambda",
    }
}

go_struct! {
    pub struct MapExpr [kind] {
        pub entries: Vec<Entry> => "entries",
    }
}

go_struct! {
    /// A literal in SUP.
    pub struct PrimitiveExpr [kind] {
        pub value: String => "value",
    }
}

go_struct! {
    pub struct RecordExpr [kind] {
        pub elems: Vec<RecordElem> => "elems",
    }
}

go_struct! {
    pub struct RegexpMatchExpr [kind] {
        pub pattern: String => "pattern",
        pub expr: Option<Expr> => "expr",
    }
}

go_struct! {
    pub struct RegexpSearchExpr [kind] {
        pub pattern: String => "pattern",
        pub expr: Option<Expr> => "expr",
    }
}

go_struct! {
    pub struct SearchExpr [kind] {
        pub text: String => "text",
        pub value: String => "value",
        pub expr: Option<Expr> => "expr",
    }
}

go_struct! {
    pub struct SetExpr [kind] {
        pub elems: Vec<VectorElem> => "elems",
    }
}

go_struct! {
    pub struct SliceExpr [kind] {
        pub expr: Option<Expr> => "expr",
        pub from: Option<Expr> => "from",
        pub to: Option<Expr> => "to",
        pub base1: bool => "base1",
    }
}

go_struct! {
    /// A sort key (not an [`Expr`]).
    pub struct SortExpr {
        pub key: Option<Expr> => "key",
        pub order: Which => "order",
        pub nulls: Nulls => "nulls",
    }
}

go_struct! {
    /// True for strings that equal `literal` or have it as a prefix, as a
    /// suffix, or anywhere, as `op` ("equal", "prefix", "suffix", or
    /// "contains") says, and false for values that aren't strings.  The
    /// optimizer creates it from a simple [`RegexpMatchExpr`].
    pub struct StringMatchExpr [kind] {
        pub op: String => "op",
        pub literal: String => "literal",
        pub expr: Option<Expr> => "expr",
    }
}

go_struct! {
    pub struct SubqueryExpr [kind] {
        pub materialized: bool => "materialized",
        /// True for a subquery in a SQL expression, whose value is null
        /// when the subquery produces no values.  Otherwise, the value is
        /// none.
        pub sql: bool => "sql",
        pub body: Seq => "body",
    }
}

go_struct! {
    pub struct ThisExpr [kind] {
        pub chain: Chain => "chain",
    }
}

go_struct! {
    /// A type, by its ID in [`Main::types`](crate::Main) or a primitive
    /// type's ID.
    pub struct TypeExpr [kind] {
        pub id: i64 => "id",
    }
}

go_struct! {
    pub struct UnaryExpr [kind] {
        pub op: String => "op",
        pub operand: Option<Expr> => "operand",
    }
}

go_struct! {
    /// A case of a [`MatchExpr`].
    pub struct MatchCase {
        pub r#type: Option<Expr> => "type",
        pub input: Option<Expr> => "input",
        pub expr: Option<Expr> => "expr",
    }
}

// Various Expr fields.

go_struct! {
    /// An entry of a [`MapExpr`].
    pub struct Entry {
        pub key: Option<Expr> => "key",
        pub value: Option<Expr> => "value",
    }
}

go_struct! {
    /// A field of a [`RecordExpr`].
    pub struct Field [kind] {
        pub name: String => "name",
        pub value: Option<Expr> => "value",
    }
}

go_struct! {
    /// `...expr` in a record, array, or set expression.
    pub struct Spread [kind] {
        pub expr: Option<Expr> => "expr",
    }
}

go_struct! {
    /// An element of an [`ArrayExpr`] or [`SetExpr`].
    pub struct VectorValue [kind] {
        pub expr: Option<Expr> => "expr",
    }
}

/// Go's `function.IsVolatile`: whether a call to the function `name` might
/// return different results for the same arguments (e.g., now) or change
/// state (e.g., put), so the compiler must not move, drop, duplicate, or
/// evaluate the call at compile time, and the runtime must keep the number
/// and order of calls.  It covers every call tag, including get, put, deref,
/// and resolve, which rungen compiles itself, but not user-defined
/// functions.  A new built-in that's volatile must be added here.
pub fn is_volatile(name: &str) -> bool {
    matches!(name, "deref" | "get" | "now" | "put" | "resolve" | "uuid")
}

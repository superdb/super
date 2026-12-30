//! Expressions.
//!
//! Go: `compiler/ast/expr.go`.

use super::{Assignment, Loc, Primitive, SQLAsExpr, Seq, Text, Type, TypeValue, Value};

node_enum! {
    pub enum Expr {
        AggFuncExpr,
        ArrayExpr,
        BetweenExpr,
        BinaryExpr,
        CallExpr,
        CaseExpr,
        CastExpr,
        CondExpr,
        DoubleQuoteExpr,
        ExistsExpr,
        ExtractExpr,
        FStringExpr,
        FuncNameExpr,
        GlobExpr,
        IDExpr,
        IndexExpr,
        IsNullExpr,
        TypeAssertExpr,
        MatchExpr,
        LambdaExpr,
        MapExpr,
        Primitive,
        RecordExpr,
        RegexpExpr,
        SearchTermExpr,
        SetExpr,
        SliceExpr,
        StarExpr,
        SQLAsExpr,
        SQLTimeExpr,
        TupleExpr,
        TypeValue,
        UnaryExpr,
        SubqueryExpr,
        SubstringExpr,
    }
}

node! {
    kind struct AggFuncExpr {
        pub name: String,
        pub distinct: bool,
        pub expr: Option<Expr>,
        /// Constant parameters, e.g., `q` in `quantile(x, q)`.
        pub params: Vec<Expr>,
        pub filter: Option<Expr>,
        pub loc: Loc,
    }
}

node! {
    kind struct ArrayExpr {
        pub elems: Vec<ArrayElem>,
        pub loc: Loc,
    }
}

node! {
    kind struct BetweenExpr {
        pub not: bool,
        pub expr: Expr,
        pub lower: Expr,
        pub upper: Expr,
        pub loc: Loc,
    }
}

node! {
    /// Any expression of the form "lhs op rhs" including arithmetic (`+`,
    /// `-`, `*`, `/`), logical operators (`and`, `or`), comparisons (`=`,
    /// `!=`, `<`, `<=`, `>`, `>=`), and a dot expression (`.`) (on records).
    kind struct BinaryExpr {
        pub op: String,
        pub lhs: Expr,
        pub rhs: Expr,
        pub loc: Loc,
    }
}

node! {
    /// A call, which represents different things depending on its context.
    /// As an operator (when wrapped in an `ExprOp`), it is either an
    /// aggregate function (without grouping keys, filter, or distinct/all
    /// keywords), or an implied where-operator that is boolean valued.
    /// This is determined by the semantic analysis rather than the syntax
    /// based on the specific functions and aggregators that are defined at
    /// compile time.  In expression context, a function call has the
    /// standard semantics where it takes one or more arguments and returns
    /// a result.
    kind struct CallExpr {
        pub func: Expr,
        pub args: Vec<Expr>,
        /// Whether the call has the method syntax,
        /// `args[0].func(args[1..])`, which also calls a package's function
        /// (i.e., `package.func(...)`).
        #[serde(default, skip_serializing_if = "is_default")]
        pub method: bool,
        pub loc: Loc,
    }
}

node! {
    kind struct CaseExpr {
        pub expr: Option<Expr>,
        pub whens: Vec<When>,
        #[serde(rename = "else")]
        pub else_: Option<Expr>,
        pub loc: Loc,
    }
}

node! {
    kind struct CastExpr {
        pub expr: Expr,
        #[serde(rename = "type")]
        pub typ: Type,
        pub loc: Loc,
    }
}

node! {
    kind struct CondExpr {
        pub cond: Expr,
        pub then: Expr,
        #[serde(rename = "else")]
        pub else_: Expr,
        pub loc: Loc,
    }
}

node! {
    /// A double-quoted string, which is specialized from the other
    /// primitive types because it can be interpreted either as a string
    /// value or an identifier based on SQL vs. pipe context.  The semantic
    /// pass needs to know the string was originally double quoted to
    /// perform this analysis.
    kind struct DoubleQuoteExpr {
        pub text: String,
        pub loc: Loc,
    }
}

node! {
    kind struct ExistsExpr {
        pub body: Seq,
        pub loc: Loc,
    }
}

node! {
    kind struct ExtractExpr {
        pub part: Expr,
        pub expr: Expr,
        pub loc: Loc,
    }
}

node! {
    kind struct FuncNameExpr {
        /// The package of the function `name` or, if none, empty.
        #[serde(default, skip_serializing_if = "is_default")]
        pub package: String,
        pub name: String,
        pub loc: Loc,
    }
}

node! {
    kind struct FStringExpr {
        pub elems: Vec<FStringElem>,
        pub loc: Loc,
    }
}

node! {
    kind struct GlobExpr {
        pub pattern: String,
        pub loc: Loc,
    }
}

node! {
    /// An identifier.  (Go embeds `ID`, which has the location.)
    kind struct IDExpr {
        pub id: ID,
    }
}

node! {
    kind struct IndexExpr {
        pub expr: Expr,
        pub index: Expr,
        pub loc: Loc,
    }
}

node! {
    kind struct IsNullExpr {
        pub expr: Expr,
        pub not: bool,
        pub loc: Loc,
    }
}

node! {
    /// Selects the first of its cases whose type is the type of `expr` (as
    /// for a type assertion) and is the value of that case's expression or
    /// else the value of `else_`.  A `MatchExpr` is
    /// `match [name:=]expr [with assignments] case ...`.  `name` is `None`
    /// if not given.
    kind struct MatchExpr {
        pub name: Option<Expr>,
        pub expr: Expr,
        pub with: Vec<Assignment>,
        pub cases: Vec<MatchCase>,
        #[serde(rename = "else")]
        pub else_: Option<Expr>,
        pub loc: Loc,
    }
}

node! {
    /// A type assertion, `expr.(type)`, whose value is the value of `expr`
    /// when it has the asserted type and none otherwise.
    kind struct TypeAssertExpr {
        pub expr: Expr,
        #[serde(rename = "type")]
        pub typ: Type,
        pub loc: Loc,
    }
}

node! {
    kind struct LambdaExpr {
        pub params: Vec<ID>,
        pub expr: Expr,
        pub loc: Loc,
    }
}

node! {
    kind struct MapExpr {
        pub entries: Vec<MapEntry>,
        pub loc: Loc,
    }
}

node! {
    kind struct RecordExpr {
        pub elems: Vec<RecordElem>,
        pub loc: Loc,
    }
}

node! {
    kind struct RegexpExpr {
        pub pattern: String,
        pub loc: Loc,
    }
}

node! {
    kind struct SearchTermExpr {
        pub text: String,
        pub value: Value,
        pub loc: Loc,
    }
}

node! {
    kind struct SetExpr {
        pub elems: Vec<ArrayElem>,
        pub loc: Loc,
    }
}

node! {
    kind struct SliceExpr {
        pub expr: Expr,
        pub from: Option<Expr>,
        pub to: Option<Expr>,
        pub loc: Loc,
    }
}

node! {
    kind struct StarExpr {
        pub table: String,
        pub loc: Loc,
    }
}

node! {
    kind struct SQLTimeExpr {
        #[serde(rename = "type")]
        pub typ: String,
        pub value: Primitive,
        pub loc: Loc,
    }
}

node! {
    kind struct SubqueryExpr {
        pub materialized: bool,
        pub body: Seq,
        pub array: bool,
        pub loc: Loc,
    }
}

node! {
    kind struct SubstringExpr {
        pub expr: Expr,
        pub from: Option<Expr>,
        #[serde(rename = "for")]
        pub for_: Option<Expr>,
        pub loc: Loc,
    }
}

node! {
    kind struct TupleExpr {
        pub elems: Vec<Expr>,
        pub loc: Loc,
    }
}

node! {
    kind struct UnaryExpr {
        pub op: String,
        pub operand: Expr,
        pub loc: Loc,
    }
}

// Support structures embedded in Expr nodes

node! {
    struct ID {
        pub name: String,
        pub loc: Loc,
    }
}

node! {
    struct MapEntry {
        pub key: Expr,
        pub value: Expr,
        pub loc: Loc,
    }
}

node! {
    struct MatchCase {
        #[serde(rename = "type")]
        pub typ: Type,
        pub expr: Expr,
        pub loc: Loc,
    }
}

node! {
    /// A `WHEN cond THEN then` clause of a [`CaseExpr`].  (Go's JSON names
    /// for its fields are `expr` and `else`.)
    struct When {
        #[serde(rename = "expr")]
        pub cond: Expr,
        #[serde(rename = "else")]
        pub then: Expr,
        pub loc: Loc,
    }
}

node_enum! {
    pub enum ArrayElem {
        ExprElem,
        SpreadElem,
    }
}

node_enum! {
    pub enum RecordElem {
        ExprElem,
        FieldElem,
        SpreadElem,
    }
}

node! {
    kind struct FieldElem {
        pub name: Text,
        pub value: Expr,
        pub opt: bool,
        pub loc: Loc,
    }
}

node! {
    kind struct SpreadElem {
        pub expr: Expr,
        pub loc: Loc,
    }
}

node! {
    kind struct ExprElem {
        pub expr: Expr,
        pub opt: bool,
        pub loc: Loc,
    }
}

node_enum! {
    pub enum FStringElem {
        FStringTextElem,
        FStringExprElem,
    }
}

node! {
    kind struct FStringTextElem {
        pub text: String,
        pub loc: Loc,
    }
}

node! {
    kind struct FStringExprElem {
        pub expr: Expr,
        pub loc: Loc,
    }
}

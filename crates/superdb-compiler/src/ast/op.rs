//! Operators.
//!
//! Go: `compiler/ast/op.go`.

use super::{
    Decl, Expr, FStringExpr, GlobExpr, ID, JoinCond, Loc, RecordExpr, RegexpExpr, SQLQueryBody,
    Script,
};

node_enum! {
    /// An operator: a node in the flowgraph that takes values in, operates
    /// upon them, and produces values as output.
    pub enum Op {
        AggregateOp,
        AssertOp,
        AssignmentOp,
        CallOp,
        CountOp,
        CutOp,
        DebugOp,
        Delete,
        DistinctOp,
        DropOp,
        ExprOp,
        FileScan,
        ForkOp,
        FromOp,
        FuseOp,
        HeadOp,
        InferOp,
        JoinOp,
        LoadOp,
        MergeOp,
        OutputOp,
        PassOp,
        PutOp,
        RenameOp,
        ScopeOp,
        Script,
        SearchOp,
        ShapesOp,
        SkipOp,
        SortOp,
        SQLOp,
        SwitchOp,
        TailOp,
        TopOp,
        UniqOp,
        UnnestOp,
        ValuesOp,
        WhereOp,
    }
}

/// A sequence of operators that receive a stream of values from their
/// parent into the first operator, where each subsequent operator processes
/// the output values of the previous operator.
pub type Seq = Vec<Op>;

node! {
    kind struct AggregateOp {
        pub limit: i64,
        pub keys: Assignments,
        pub aggs: Assignments,
        pub loc: Loc,
    }
}

node! {
    kind struct AssertOp {
        pub expr: Expr,
        pub text: String,
        pub loc: Loc,
    }
}

node! {
    /// A list of assignments whose parent operator is unknown: it could be
    /// an aggregate or put operator.  This will be determined in the
    /// semantic phase.
    kind struct AssignmentOp {
        pub assignments: Assignments,
        pub loc: Loc,
    }
}

node! {
    kind struct CallOp {
        #[serde(default, skip_serializing_if = "is_default")]
        pub package: Option<ID>,
        pub name: ID,
        pub args: Vec<Expr>,
        pub loc: Loc,
    }
}

node! {
    kind struct CountOp {
        pub expr: Option<RecordExpr>,
        pub loc: Loc,
    }
}

node! {
    kind struct CutOp {
        pub args: Assignments,
        pub loc: Loc,
    }
}

node! {
    kind struct DebugOp {
        pub expr: Option<Expr>,
        pub filter: Option<Expr>,
        pub loc: Loc,
    }
}

node! {
    kind struct DistinctOp {
        pub expr: Expr,
        pub loc: Loc,
    }
}

node! {
    kind struct DropOp {
        pub args: Vec<Expr>,
        pub loc: Loc,
    }
}

node! {
    kind struct FromOp {
        pub item: FromItem,
        pub loc: Loc,
    }
}

node! {
    kind struct FuseOp {
        pub complete: bool,
        pub loc: Loc,
    }
}

node! {
    /// An expression that appears as an operator and requires semantic
    /// analysis to determine if it is a filter, a values op, or an
    /// aggregation.
    kind struct ExprOp {
        pub expr: Expr,
        pub loc: Loc,
    }
}

node! {
    /// A set of operators that each get a copy of the input from its parent.
    kind struct ForkOp {
        pub paths: Vec<Seq>,
        pub loc: Loc,
    }
}

node! {
    kind struct HeadOp {
        pub count: Option<Expr>,
        pub loc: Loc,
    }
}

node! {
    kind struct InferOp {
        pub limit: Option<Expr>,
        pub loc: Loc,
    }
}

node! {
    kind struct JoinOp {
        pub style: String,
        pub right_input: Seq,
        pub alias: Option<JoinAlias>,
        pub cond: Option<JoinCond>,
        pub loc: Loc,
    }
}

node! {
    kind struct LoadOp {
        pub table: Text,
        pub args: Vec<OpArg>,
        pub loc: Loc,
    }
}

node! {
    kind struct MergeOp {
        pub exprs: Vec<SortExpr>,
        pub loc: Loc,
    }
}

node! {
    kind struct OutputOp {
        pub name: ID,
        pub loc: Loc,
    }
}

node! {
    kind struct PassOp {
        pub loc: Loc,
    }
}

node! {
    kind struct PutOp {
        pub args: Assignments,
        pub loc: Loc,
    }
}

node! {
    kind struct RenameOp {
        pub args: Assignments,
        pub loc: Loc,
    }
}

node! {
    kind struct ScopeOp {
        pub decls: Vec<Decl>,
        pub body: Seq,
        pub loc: Loc,
    }
}

node! {
    kind struct SearchOp {
        pub expr: Expr,
        pub loc: Loc,
    }
}

node! {
    kind struct ShapesOp {
        pub expr: Option<Expr>,
        pub loc: Loc,
    }
}

node! {
    kind struct SkipOp {
        pub count: Expr,
        pub loc: Loc,
    }
}

node! {
    /// Turns a [`SQLQueryBody`] into an operator.  This allows us to put SQL
    /// inside of pipes.
    kind struct SQLOp {
        pub body: SQLQueryBody,
        pub loc: Loc,
    }
}

node! {
    kind struct SortOp {
        pub exprs: Vec<SortExpr>,
        pub reverse: bool,
        pub loc: Loc,
    }
}

node! {
    kind struct SwitchOp {
        pub expr: Option<Expr>,
        pub cases: Vec<Case>,
        pub loc: Loc,
    }
}

node! {
    kind struct TailOp {
        pub count: Option<Expr>,
        pub loc: Loc,
    }
}

node! {
    kind struct TopOp {
        pub limit: Option<Expr>,
        #[serde(rename = "expr")]
        pub exprs: Vec<SortExpr>,
        pub reverse: bool,
        pub loc: Loc,
    }
}

node! {
    kind struct UniqOp {
        pub cflag: bool,
        pub loc: Loc,
    }
}

node! {
    /// `unnest [name:=]expr [with assignments] [into (body)]`.  `name` is
    /// `None` if not given.
    kind struct UnnestOp {
        pub name: Option<Expr>,
        pub expr: Expr,
        pub with: Vec<Assignment>,
        pub body: Seq,
        pub loc: Loc,
    }
}

node! {
    kind struct ValuesOp {
        pub exprs: Vec<Expr>,
        pub loc: Loc,
    }
}

node! {
    kind struct WhereOp {
        pub expr: Expr,
        pub loc: Loc,
    }
}

node! {
    kind struct DBMeta {
        pub meta: Text,
        pub loc: Loc,
    }
}

node! {
    kind struct Delete {
        pub table: String,
        pub branch: String,
        /// A dummy field, not needed except to implement Go's `Node`.
        pub loc: Loc,
    }
}

node! {
    kind struct FileScan {
        pub paths: Vec<String>,
        pub loc: Loc,
    }
}

node! {
    /// Text and its location.  (Go's JSON name for `text` is `value`.)
    kind struct Text {
        #[serde(rename = "value")]
        pub text: String,
        pub loc: Loc,
    }
}

node_enum! {
    pub enum FromSource {
        GlobExpr,
        RegexpExpr,
        FromEval,
        DBMeta,
        Text,
    }
}

node! {
    kind struct FromEval {
        pub expr: FStringExpr,
        pub loc: Loc,
    }
}

node! {
    struct FromItem {
        pub source: FromSource,
        pub args: Vec<OpArg>,
        pub loc: Loc,
    }
}

node! {
    kind struct ArgExpr {
        pub key: String,
        pub value: Expr,
        pub loc: Loc,
    }
}

node! {
    kind struct ArgText {
        pub key: String,
        pub value: Text,
        pub loc: Loc,
    }
}

node_enum! {
    pub enum OpArg {
        ArgExpr,
        ArgText,
    }
}

node! {
    /// The `as {left,right}` alias of a [`JoinOp`].  (Go's field names have
    /// no JSON tags, so they are capitalized.)
    struct JoinAlias {
        #[serde(rename = "Left")]
        pub left: ID,
        #[serde(rename = "Right")]
        pub right: ID,
        pub loc: Loc,
    }
}

node! {
    struct SortExpr {
        pub expr: Expr,
        pub order: Option<ID>,
        pub nulls: Option<ID>,
        pub loc: Loc,
    }
}

node! {
    /// A case of a [`SwitchOp`].  `expr` is `None` for the default case.
    struct Case {
        pub expr: Option<Expr>,
        pub path: Seq,
    }
}

node! {
    struct Assignment {
        pub lhs: Option<Expr>,
        pub rhs: Expr,
        pub loc: Loc,
    }
}

pub type Assignments = Vec<Assignment>;

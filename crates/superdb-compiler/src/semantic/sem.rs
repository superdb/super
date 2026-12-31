//! The semantic pass's internal tree, between the AST and the DAG.
//!
//! Go: `compiler/semantic/sem` (`expr.go`, `op.go`).  Each node keeps the
//! location of the AST node it came from for error reporting.  Go embeds
//! the AST node itself (`ast.Node`); only its position and end are ever
//! used, so here a node holds them as a [`Node`].  Go's nil node (which
//! is never used to report an error) is [`Node::NONE`].
//!
//! Go's `Expr` and `Op` interfaces are the enums [`Expr`] and [`Op`].  A
//! Go interface field that may be nil is an `Option`.  Go shares nodes by
//! pointer and copies them with `CopyExpr`/`CopySeq`; here nodes are
//! values, cloned where Go copies or shares them.

use std::collections::BTreeMap;

use superdb::{Context, Type, Value};
use superdb_dag::{Chain, ChainElem, Nulls, Uuid, Which};

use crate::ast::Loc;
use crate::filetype::Untyped;

/// The location of the AST node a sem node came from (Go's `ast.Node`).
pub type Node = Loc;

/// Go's nil `ast.Node`.
pub const NONE: Node = Loc {
    first: -1,
    last: -1,
};

/// Implements `Clone`, `PartialEq` and `Debug` for an enum of the IR so
/// that they run with stack to spare (see [`super::grow`]): derived ones
/// recurse once per level of a tree, and a tree as deep as the parser
/// allows overflows a thread's stack that way.
macro_rules! stack_safe {
    ($name:ident { $($v:ident),* }) => {
        impl Clone for $name {
            fn clone(&self) -> Self {
                super::grow(|| match self {
                    $($name::$v(x) => $name::$v(x.clone()),)*
                })
            }
        }
        impl PartialEq for $name {
            fn eq(&self, other: &Self) -> bool {
                super::grow(|| match (self, other) {
                    $(($name::$v(a), $name::$v(b)) => a == b,)*
                    #[allow(unreachable_patterns)]
                    _ => false,
                })
            }
        }
        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                super::grow(|| match self {
                    $($name::$v(x) => f.debug_tuple(stringify!($v)).field(x).finish(),)*
                })
            }
        }
        impl Drop for $name {
            fn drop(&mut self) {
                if super::stack_low() {
                    let v = std::mem::replace(self, $name::placeholder());
                    stacker::grow(super::STACK_SEGMENT, move || drop(v));
                }
            }
        }
    };
}

pub enum Expr {
    AggFunc(AggFunc),
    AggRef(AggRef),
    Array(ArrayExpr),
    Bad(BadExpr),
    Binary(BinaryExpr),
    Call(CallExpr),
    Cond(CondExpr),
    Dot(DotExpr),
    Index(IndexExpr),
    IsNull(IsNullExpr),
    TypeAssert(TypeAssertExpr),
    Match(MatchExpr),
    MapCall(MapCallExpr),
    Map(MapExpr),
    Primitive(PrimitiveExpr),
    Record(RecordExpr),
    RegexpMatch(RegexpMatchExpr),
    RegexpSearch(RegexpSearchExpr),
    SearchTerm(SearchTermExpr),
    SemiJoin(SemiJoinExpr),
    Set(SetExpr),
    Slice(SliceExpr),
    Subquery(SubqueryExpr),
    This(ThisExpr),
    Type(TypeExpr),
    Unary(UnaryExpr),
    FuncRef(FuncRef),
}

stack_safe!(Expr {
    AggFunc,
    AggRef,
    Array,
    Bad,
    Binary,
    Call,
    Cond,
    Dot,
    Index,
    IsNull,
    TypeAssert,
    Match,
    MapCall,
    Map,
    Primitive,
    Record,
    RegexpMatch,
    RegexpSearch,
    SearchTerm,
    SemiJoin,
    Set,
    Slice,
    Subquery,
    This,
    Type,
    Unary,
    FuncRef
});

impl Expr {
    /// A cheap value that `Drop` leaves in place of one it moves to a new
    /// stack.
    fn placeholder() -> Self {
        Expr::bad()
    }
}

pub type BExpr = Box<Expr>;

#[derive(Clone, Debug, PartialEq)]
pub struct AggFunc {
    pub node: Node,
    pub name: String,
    pub distinct: bool,
    pub expr: Option<BExpr>,
    pub params: Vec<Expr>,
    pub filter: Option<BExpr>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AggRef {
    pub node: Node,
    pub index: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ArrayExpr {
    pub node: Node,
    pub elems: Vec<ArrayElem>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BadExpr {
    pub node: Node,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BinaryExpr {
    pub node: Node,
    pub op: String,
    pub lhs: BExpr,
    pub rhs: BExpr,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CallExpr {
    pub node: Node,
    pub tag: String,
    pub args: Vec<Expr>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CondExpr {
    pub node: Node,
    pub cond: BExpr,
    pub then: BExpr,
    pub else_: Option<BExpr>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DotExpr {
    pub node: Node,
    pub lhs: BExpr,
    pub rhs: String,
    pub noneish: bool,
    pub nullish: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct IndexExpr {
    pub node: Node,
    pub expr: BExpr,
    pub index: BExpr,
    pub base1: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct IsNullExpr {
    pub node: Node,
    pub expr: BExpr,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TypeAssertExpr {
    pub node: Node,
    pub expr: BExpr,
    pub typ: BExpr,
}

/// A match expression.  Each case's result is evaluated on the case's
/// input and `else_` is evaluated on `else_input`.
#[derive(Clone, Debug, PartialEq)]
pub struct MatchExpr {
    pub node: Node,
    pub expr: BExpr,
    pub cases: Vec<MatchCase>,
    pub else_: Option<BExpr>,
    pub else_input: Option<BExpr>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MatchCase {
    pub typ: Expr,
    pub input: Expr,
    pub expr: Expr,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MapCallExpr {
    pub node: Node,
    pub expr: BExpr,
    pub lambda: CallExpr,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MapExpr {
    pub node: Node,
    pub entries: Vec<Entry>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub key: Expr,
    pub value: Expr,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PrimitiveExpr {
    pub node: Node,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RecordExpr {
    pub node: Node,
    pub elems: Vec<RecordElem>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RegexpMatchExpr {
    pub node: Node,
    /// The operator as errors show it: `~` or `LIKE`.
    pub op: &'static str,
    pub pattern: String,
    pub expr: BExpr,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RegexpSearchExpr {
    pub node: Node,
    pub pattern: String,
    pub expr: BExpr,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SearchTermExpr {
    pub node: Node,
    pub text: String,
    pub value: String,
    pub expr: BExpr,
}

/// A test of the row of `ref_`, a ref to `table`, in a filter: `pred`, or
/// the equivalent semi-join `join` (see [`super::Translator::semi_join`]).
/// The DAG has both unless the query writes rows into `table`, when it has
/// only `pred`: deref sees those rows and the semi-join's scan of the table
/// doesn't.  That's known only when the whole query is translated.
#[derive(Clone, Debug, PartialEq)]
pub struct SemiJoinExpr {
    pub node: Node,
    pub table: Uuid,
    pub ref_: BExpr,
    pub join: BExpr,
    pub pred: BExpr,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SetExpr {
    pub node: Node,
    pub elems: Vec<ArrayElem>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SliceExpr {
    pub node: Node,
    pub expr: BExpr,
    pub from: Option<BExpr>,
    pub to: Option<BExpr>,
    pub base1: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SubqueryExpr {
    pub node: Node,
    pub array: bool,
    pub materialized: bool,
    /// True for a subquery in a SQL expression.
    pub sql: bool,
    pub body: Seq,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ThisExpr {
    pub node: Node,
    pub chain: Chain,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TypeExpr {
    pub node: Node,
    pub id: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UnaryExpr {
    pub node: Node,
    pub op: String,
    pub operand: BExpr,
}

/// A function reference as a value (Go's `sem.FuncRef`), which the
/// resolver unfurls into a function variant.
#[derive(Clone, Debug, PartialEq)]
pub struct FuncRef {
    pub node: Node,
    pub id: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ArrayElem {
    Expr(ExprElem),
    Spread(SpreadElem),
}

#[derive(Clone, Debug, PartialEq)]
pub enum RecordElem {
    Field(FieldElem),
    Spread(SpreadElem),
}

#[derive(Clone, Debug, PartialEq)]
pub struct FieldElem {
    pub node: Node,
    pub name: String,
    pub value: Expr,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SpreadElem {
    pub node: Node,
    pub expr: Expr,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExprElem {
    pub node: Node,
    pub expr: Expr,
}

impl Expr {
    /// The node's location (Go's embedded `ast.Node`).
    pub fn node(&self) -> Node {
        match self {
            Expr::AggFunc(e) => e.node,
            Expr::AggRef(e) => e.node,
            Expr::Array(e) => e.node,
            Expr::Bad(e) => e.node,
            Expr::Binary(e) => e.node,
            Expr::Call(e) => e.node,
            Expr::Cond(e) => e.node,
            Expr::Dot(e) => e.node,
            Expr::Index(e) => e.node,
            Expr::IsNull(e) => e.node,
            Expr::TypeAssert(e) => e.node,
            Expr::Match(e) => e.node,
            Expr::MapCall(e) => e.node,
            Expr::Map(e) => e.node,
            Expr::Primitive(e) => e.node,
            Expr::Record(e) => e.node,
            Expr::RegexpMatch(e) => e.node,
            Expr::RegexpSearch(e) => e.node,
            Expr::SearchTerm(e) => e.node,
            Expr::SemiJoin(e) => e.node,
            Expr::Set(e) => e.node,
            Expr::Slice(e) => e.node,
            Expr::Subquery(e) => e.node,
            Expr::This(e) => e.node,
            Expr::Type(e) => e.node,
            Expr::Unary(e) => e.node,
            Expr::FuncRef(e) => e.node,
        }
    }

    pub fn bad() -> Expr {
        Expr::Bad(BadExpr { node: NONE })
    }

    pub fn is_bad(&self) -> bool {
        matches!(self, Expr::Bad(_))
    }

    pub fn as_this(&self) -> Option<&ThisExpr> {
        match self {
            Expr::This(t) => Some(t),
            _ => None,
        }
    }
}

impl ArrayElem {
    pub fn node(&self) -> Node {
        match self {
            ArrayElem::Expr(e) => e.node,
            ArrayElem::Spread(e) => e.node,
        }
    }
}

impl RecordElem {
    pub fn node(&self) -> Node {
        match self {
            RecordElem::Field(e) => e.node,
            RecordElem::Spread(e) => e.node,
        }
    }
}

pub fn bx(e: Expr) -> BExpr {
    Box::new(e)
}

// Go's pkg/field helpers for chains.

pub fn new_chain<S: AsRef<str>>(ids: &[S]) -> Chain {
    ids.iter()
        .map(|id| ChainElem {
            id: id.as_ref().to_string(),
            noneish: false,
            nullish: false,
        })
        .collect()
}

pub fn new_chain_nullish<S: AsRef<str>>(ids: &[S]) -> Chain {
    ids.iter()
        .map(|id| ChainElem {
            id: id.as_ref().to_string(),
            noneish: false,
            nullish: true,
        })
        .collect()
}

/// Go's `Chain.Append`: the new element is nullish if the last one is.
pub fn chain_append(c: &mut Chain, id: &str, noneish: bool) {
    let nullish = c.last().is_some_and(|e| e.nullish);
    c.push(ChainElem {
        id: id.to_string(),
        noneish,
        nullish,
    });
}

pub fn chain_append_nullish(c: &mut Chain, id: &str) {
    c.push(ChainElem {
        id: id.to_string(),
        noneish: false,
        nullish: true,
    });
}

/// Go's `Chain.Path`.
pub fn chain_path(c: &Chain) -> Vec<String> {
    c.iter().map(|e| e.id.clone()).collect()
}

/// Go's `field.Path.String`.
pub fn path_string<S: AsRef<str>>(p: &[S]) -> String {
    if p.is_empty() {
        return "this".into();
    }
    p.iter().map(|s| s.as_ref()).collect::<Vec<_>>().join(".")
}

pub fn new_this(n: Node, chain: Chain) -> Expr {
    Expr::This(ThisExpr { node: n, chain })
}

pub fn new_binary(n: Node, op: &str, lhs: Expr, rhs: Expr) -> Expr {
    Expr::Binary(BinaryExpr {
        node: n,
        op: op.into(),
        lhs: bx(lhs),
        rhs: bx(rhs),
    })
}

pub fn new_unary(n: Node, op: &str, operand: Expr) -> Expr {
    Expr::Unary(UnaryExpr {
        node: n,
        op: op.into(),
        operand: bx(operand),
    })
}

pub fn new_call(n: Node, tag: &str, args: Vec<Expr>) -> Expr {
    Expr::Call(CallExpr {
        node: n,
        tag: tag.into(),
        args,
    })
}

pub fn new_structured_error(n: Node, message: &str, on: Expr) -> Expr {
    let rec = Expr::Record(RecordExpr {
        node: n,
        elems: vec![
            RecordElem::Field(FieldElem {
                node: NONE,
                name: "message".into(),
                value: new_literal(n, &Value::String(message.into()), &Type::STRING, None),
            }),
            RecordElem::Field(FieldElem {
                node: NONE,
                name: "on".into(),
                value: on,
            }),
        ],
    });
    new_call(n, "error", vec![rec])
}

pub fn new_string_error(n: Node, message: &str) -> Expr {
    new_call(
        n,
        "error",
        vec![new_literal(
            n,
            &Value::String(message.into()),
            &Type::STRING,
            None,
        )],
    )
}

/// Go's `NewLiteral`: an expression for the value `val` of type `typ`.
/// Named types (and the types of type values) are entered into `defs`.
pub fn new_literal(n: Node, val: &Value, typ: &Type, defs: Option<&Context>) -> Expr {
    super::literal::value_to_expr(n, typ, val, defs)
}

/// Go's `NewCast`.
pub fn new_cast(n: Node, e: Expr, typ: &Type, defs: Option<&Context>) -> Expr {
    let tv = new_literal(n, &Value::Type(typ.clone()), &Type::TYPE, defs);
    new_call(n, "cast", vec![e, tv])
}

pub fn new_values(n: Node, exprs: Vec<Expr>) -> Op {
    Op::Values(ValuesOp { node: n, exprs })
}

pub fn new_filter(n: Node, e: Expr) -> Op {
    Op::Filter(FilterOp { node: n, expr: e })
}

#[allow(clippy::large_enum_variant)]
pub enum Op {
    CommitMetaScan(CommitMetaScan),
    DBMetaScan(DBMetaScan),
    DeleteScan(DeleteScan),
    FileScan(FileScan),
    HTTPScan(HTTPScan),
    NullScan(NullScan),
    RobotScan(RobotScan),
    TableMetaScan(TableMetaScan),
    TableScan(TableScan),
    Aggregate(AggregateOp),
    Bad(BadOp),
    Count(CountOp),
    Cut(CutOp),
    Debug(DebugOp),
    Distinct(DistinctOp),
    Drop(DropOp),
    Filter(FilterOp),
    Fork(ForkOp),
    Fuse(FuseOp),
    Head(HeadOp),
    Infer(InferOp),
    Join(JoinOp),
    Load(LoadOp),
    MaterializedScan(MaterializedScan),
    Merge(MergeOp),
    Output(OutputOp),
    Pass(PassOp),
    Put(PutOp),
    Rename(RenameOp),
    Skip(SkipOp),
    Sort(SortOp),
    Switch(SwitchOp),
    Tail(TailOp),
    Top(TopOp),
    Uniq(UniqOp),
    Unnest(UnnestOp),
    Values(ValuesOp),
    /// Stands for the ops of a shared seq, spliced in its place.  Go shares
    /// a CTE's body by pointer among its references (and the CTEs built on
    /// it); copying it instead makes a chain of CTEs quadratic.  Walkers
    /// see the spliced ops through [`flat`].
    Shared(SharedOp),
}

/// A seq shared by reference (see [`Op::Shared`]).
#[derive(Clone, Debug, PartialEq)]
pub struct SharedOp {
    pub seq: std::rc::Rc<Seq>,
}

/// The ops of seq, with the ops of each shared op spliced in its place.
/// Shared ops nest as deep as a chain of CTEs, so this doesn't recurse.
pub fn flat(seq: &[Op]) -> Vec<&Op> {
    let mut out = Vec::with_capacity(seq.len());
    let mut stack = vec![seq.iter()];
    while let Some(it) = stack.last_mut() {
        match it.next() {
            None => {
                stack.pop();
            }
            Some(Op::Shared(s)) => stack.push(s.seq.iter()),
            Some(op) => out.push(op),
        }
    }
    out
}

/// The first op of seq as [`flat`] gives it.
pub fn first_op(seq: &[Op]) -> Option<&Op> {
    let mut op = seq.first()?;
    while let Op::Shared(s) = op {
        op = s.seq.first()?;
    }
    Some(op)
}

/// The last op of seq as [`flat`] gives it.
pub fn last_op(seq: &[Op]) -> Option<&Op> {
    let mut op = seq.last()?;
    while let Op::Shared(s) = op {
        op = s.seq.last()?;
    }
    Some(op)
}

impl Op {
    /// A cheap value that `Drop` leaves in place of one it moves to a new
    /// stack.
    fn placeholder() -> Self {
        Op::Pass(PassOp { node: NONE })
    }
}

stack_safe!(Op {
    CommitMetaScan,
    DBMetaScan,
    DeleteScan,
    FileScan,
    HTTPScan,
    NullScan,
    RobotScan,
    TableMetaScan,
    TableScan,
    Aggregate,
    Bad,
    Count,
    Cut,
    Debug,
    Distinct,
    Drop,
    Filter,
    Fork,
    Fuse,
    Head,
    Infer,
    Join,
    Load,
    MaterializedScan,
    Merge,
    Output,
    Pass,
    Put,
    Rename,
    Skip,
    Sort,
    Switch,
    Tail,
    Top,
    Uniq,
    Unnest,
    Values,
    Shared
});

pub type Seq = Vec<Op>;

#[derive(Clone, Debug, PartialEq)]
pub struct CommitMetaScan {
    pub node: Node,
    pub table: Uuid,
    pub commit: Uuid,
    pub meta: String,
    pub tap: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DBMetaScan {
    pub node: Node,
    pub meta: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeleteScan {
    pub node: Node,
    pub id: Uuid,
    pub commit: Uuid,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FileScan {
    pub node: Node,
    pub typ: Option<Type>,
    pub paths: Vec<String>,
    pub formats: Vec<String>,
    pub delim: String,
    /// Why the type isn't known, if it isn't.
    pub untyped: Option<Untyped>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HTTPScan {
    pub node: Node,
    pub typ: Option<Type>,
    pub url: String,
    pub format: String,
    pub delim: String,
    pub method: String,
    pub headers: Option<BTreeMap<String, Vec<String>>>,
    pub body: String,
    /// Why the type isn't known, if it isn't.
    pub untyped: Option<Untyped>,
}

impl HTTPScan {
    /// Go's `IsPlainGet`.
    pub fn is_plain_get(&self) -> bool {
        (self.method.is_empty() || self.method.eq_ignore_ascii_case("GET"))
            && self.headers.is_none()
            && self.body.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct NullScan {
    pub node: Node,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RobotScan {
    pub node: Node,
    pub expr: Expr,
    pub format: String,
    pub delim: String,
    pub method: Option<Expr>,
    pub headers: Option<Expr>,
    pub body: Option<Expr>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableMetaScan {
    pub node: Node,
    pub id: Uuid,
    pub meta: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableScan {
    pub node: Node,
    pub id: Uuid,
    pub commit: Uuid,
    pub typ: Option<Type>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AggregateOp {
    pub node: Node,
    pub limit: i64,
    pub keys: Vec<Assignment>,
    pub aggs: Vec<Assignment>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BadOp {
    pub node: Node,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CountOp {
    pub node: Node,
    pub alias: String,
    pub expr: Option<Expr>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CutOp {
    pub node: Node,
    pub args: Vec<Assignment>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DebugOp {
    pub node: Node,
    pub expr: Expr,
    pub filter: Option<Expr>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DistinctOp {
    pub node: Node,
    pub expr: Expr,
    pub tuple: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DropOp {
    pub node: Node,
    pub args: Vec<Expr>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FilterOp {
    pub node: Node,
    pub expr: Expr,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ForkOp {
    pub node: Node,
    pub paths: Vec<Seq>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FuseOp {
    pub node: Node,
    pub complete: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HeadOp {
    pub node: Node,
    pub count: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InferOp {
    pub node: Node,
    pub limit: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct JoinOp {
    pub node: Node,
    pub style: String,
    pub left_alias: String,
    pub right_alias: String,
    pub cond: Option<Expr>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LoadOp {
    pub node: Node,
    pub table: Uuid,
    pub branch: String,
    pub author: String,
    pub message: String,
    pub meta: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MaterializedScan {
    pub node: Node,
    pub tag: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MergeOp {
    pub node: Node,
    pub exprs: Vec<SortExpr>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OutputOp {
    pub node: Node,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PassOp {
    pub node: Node,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PutOp {
    pub node: Node,
    pub args: Vec<Assignment>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RenameOp {
    pub node: Node,
    pub args: Vec<Assignment>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SkipOp {
    pub node: Node,
    pub count: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SortOp {
    pub node: Node,
    pub exprs: Vec<SortExpr>,
    pub reverse: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SwitchOp {
    pub node: Node,
    pub expr: Option<Expr>,
    pub cases: Vec<Case>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TailOp {
    pub node: Node,
    pub count: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TopOp {
    pub node: Node,
    pub limit: i64,
    pub exprs: Vec<SortExpr>,
    pub reverse: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UniqOp {
    pub node: Node,
    pub cflag: bool,
}

/// Unnests `expr`.  If `field` isn't empty, `expr` is a record whose field
/// named `field` is unnested and whose other fields are copied to each
/// unnested value.
#[derive(Clone, Debug, PartialEq)]
pub struct UnnestOp {
    pub node: Node,
    pub expr: Expr,
    pub field: String,
    /// `None` is Go's nil body (no body given).
    pub body: Option<Seq>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ValuesOp {
    pub node: Node,
    pub exprs: Vec<Expr>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Assignment {
    pub node: Node,
    pub lhs: Expr,
    pub rhs: Expr,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Case {
    pub expr: Option<Expr>,
    pub path: Seq,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SortExpr {
    pub node: Node,
    pub expr: Expr,
    pub order: Which,
    pub nulls: Nulls,
}

impl Op {
    pub fn node(&self) -> Node {
        match self {
            Op::CommitMetaScan(o) => o.node,
            Op::DBMetaScan(o) => o.node,
            Op::DeleteScan(o) => o.node,
            Op::FileScan(o) => o.node,
            Op::HTTPScan(o) => o.node,
            Op::NullScan(o) => o.node,
            Op::RobotScan(o) => o.node,
            Op::TableMetaScan(o) => o.node,
            Op::TableScan(o) => o.node,
            Op::Aggregate(o) => o.node,
            Op::Bad(o) => o.node,
            Op::Count(o) => o.node,
            Op::Cut(o) => o.node,
            Op::Debug(o) => o.node,
            Op::Distinct(o) => o.node,
            Op::Drop(o) => o.node,
            Op::Filter(o) => o.node,
            Op::Fork(o) => o.node,
            Op::Fuse(o) => o.node,
            Op::Head(o) => o.node,
            Op::Infer(o) => o.node,
            Op::Join(o) => o.node,
            Op::Load(o) => o.node,
            Op::MaterializedScan(o) => o.node,
            Op::Merge(o) => o.node,
            Op::Output(o) => o.node,
            Op::Pass(o) => o.node,
            Op::Put(o) => o.node,
            Op::Rename(o) => o.node,
            Op::Skip(o) => o.node,
            Op::Sort(o) => o.node,
            Op::Switch(o) => o.node,
            Op::Tail(o) => o.node,
            Op::Top(o) => o.node,
            Op::Uniq(o) => o.node,
            Op::Unnest(o) => o.node,
            Op::Values(o) => o.node,
            Op::Shared(_) => NONE,
        }
    }

    pub fn bad() -> Op {
        Op::Bad(BadOp { node: NONE })
    }
}

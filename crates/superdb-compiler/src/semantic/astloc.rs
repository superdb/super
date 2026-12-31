//! Go's `ast.Node` (`Pos` and `End`) for the Rust AST, whose nodes carry a
//! [`Loc`] but have no common method for it.

use crate::ast::{self, Loc};

/// Something with a source location: an AST node (Go's `ast.Node`) or a
/// location itself.
pub trait Located {
    fn loc(&self) -> Loc;
}

impl Located for Loc {
    fn loc(&self) -> Loc {
        *self
    }
}

impl<T: Located + ?Sized> Located for &T {
    fn loc(&self) -> Loc {
        (**self).loc()
    }
}

impl<T: Located> Located for std::sync::Arc<T> {
    fn loc(&self) -> Loc {
        (**self).loc()
    }
}

macro_rules! located_structs {
    ($($name:ident),* $(,)?) => {
        $(impl Located for ast::$name {
            fn loc(&self) -> Loc {
                self.loc
            }
        })*
    };
}

located_structs!(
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
    ID,
    MapEntry,
    MatchCase,
    When,
    FieldElem,
    SpreadElem,
    ExprElem,
    FStringTextElem,
    FStringExprElem,
    ConstDecl,
    FuncDecl,
    OpDecl,
    PragmaDecl,
    QueryDecl,
    TypeDecl,
    TypeQueryDecl,
    ImportDecl,
    Script,
    AggregateOp,
    AssertOp,
    AssignmentOp,
    CallOp,
    CountOp,
    CutOp,
    DebugOp,
    DistinctOp,
    DropOp,
    FromOp,
    FuseOp,
    ExprOp,
    ForkOp,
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
    SearchOp,
    ShapesOp,
    SkipOp,
    SQLOp,
    SortOp,
    SwitchOp,
    TailOp,
    TopOp,
    UniqOp,
    UnnestOp,
    ValuesOp,
    WhereOp,
    DBMeta,
    Delete,
    FileScan,
    Text,
    FromEval,
    FromItem,
    ArgExpr,
    ArgText,
    JoinAlias,
    SortExpr,
    Assignment,
    SQLQuery,
    SQLSelect,
    SQLUnion,
    SQLValues,
    SQLCTE,
    SQLLimitOffset,
    SQLOrderBy,
    SQLSelection,
    SQLWith,
    SQLCrossJoin,
    SQLFromItem,
    SQLJoin,
    SQLPipe,
    Ordinality,
    TableAlias,
    JoinOnCond,
    JoinUsingCond,
    TypePrimitive,
    TypeRecord,
    TypeField,
    TypeArray,
    TypeSet,
    TypeUnion,
    TypeEnum,
    TypeMap,
    TypeError,
    TypeSuper,
    TypeOption,
    TypeRef,
    TypeTableRef,
    TypeDecimal,
    DateTypeHack,
);

impl Located for ast::IDExpr {
    fn loc(&self) -> Loc {
        self.id.loc
    }
}

macro_rules! located_enum {
    ($name:ident { $($variant:ident),* $(,)? }) => {
        impl Located for ast::$name {
            fn loc(&self) -> Loc {
                match self {
                    $(ast::$name::$variant(x) => x.loc(),)*
                }
            }
        }
    };
}

located_enum!(Expr {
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
});
located_enum!(Op {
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
});
located_enum!(Decl {
    ConstDecl,
    FuncDecl,
    OpDecl,
    PragmaDecl,
    QueryDecl,
    TypeDecl,
    TypeQueryDecl,
    ImportDecl,
});
located_enum!(ArrayElem {
    ExprElem,
    SpreadElem
});
located_enum!(RecordElem {
    ExprElem,
    FieldElem,
    SpreadElem
});
located_enum!(FStringElem {
    FStringTextElem,
    FStringExprElem
});
located_enum!(FromSource {
    GlobExpr,
    RegexpExpr,
    FromEval,
    DBMeta,
    Text
});
located_enum!(OpArg { ArgExpr, ArgText });
located_enum!(SQLQueryBody {
    SQLQuery,
    SQLSelect,
    SQLUnion,
    SQLValues
});
located_enum!(SQLTableExpr {
    SQLCrossJoin,
    SQLFromItem,
    SQLJoin
});
located_enum!(SQLTableInput { FromItem, SQLPipe });
located_enum!(JoinCond {
    JoinOnCond,
    JoinUsingCond
});
located_enum!(Type {
    TypePrimitive,
    TypeRecord,
    TypeArray,
    TypeSet,
    TypeUnion,
    TypeEnum,
    TypeMap,
    TypeError,
    TypeSuper,
    TypeOption,
    TypeRef,
    TypeTableRef,
    TypeDecimal,
    DateTypeHack,
});

/// Go's `Assignments.Pos` and `Assignments.End`.
pub fn assignments_loc(a: &[ast::Assignment]) -> Loc {
    Loc::new(a[0].loc.pos(), a[a.len() - 1].loc.end())
}

//! DAG operators and the DAG's entry point.
//!
//! Go: `compiler/dag/op.go`.  Go's `Op` interface is the enum [`Op`], whose
//! variants are the Go types that implement it (see `unpack.go`), and Go's
//! `Seq` is [`Seq`].  Go's helpers (`CopyOp`, `WalkT`, ...) aren't ported
//! yet: they come with the code that needs them.

use std::collections::BTreeMap;

use crate::Uuid;
use crate::expr::{Expr, SortExpr};
use crate::field::{AssertPath, GuardPath, Path, TypePath};
use crate::marshal::{go_interface, go_struct};
use crate::typedefs::TypeDefs;

go_struct! {
    /// A compiled query: its body and what the body refers to.
    pub struct Main {
        pub types: TypeDefs => "types",
        pub funcs: Vec<FuncDef> => "funcs",
        pub materialized_defs: Vec<MaterializedDef> => "materialized_defs",
        pub body: Seq => "body",
    }
    rust_only {
        /// The commits at which `deref` and `resolve` read tables, by table
        /// ID, for the tables that must be read at the commit the compiler
        /// used.  They read any other table at the head of its main branch
        /// when they first need it, as Go does for every table.
        pub ref_commits: Vec<(Uuid, Uuid)>,
    }
}

go_struct! {
    /// A user-defined function.  `tag` identifies it in [`CallExpr::tag`].
    ///
    /// [`CallExpr::tag`]: crate::CallExpr
    pub struct FuncDef [kind] {
        pub tag: String => "tag",
        pub name: String => "name",
        pub params: Vec<String> => "params",
        pub expr: Option<Expr> => "expr",
    }
}

go_struct! {
    /// A query whose results are computed once and read by
    /// [`MaterializedScan`]s.
    pub struct MaterializedDef [kind] {
        pub name: String => "name",
        pub body: Seq => "body",
    }
}

/// A sequence of operators, each feeding the next.
pub type Seq = Vec<Op>;

go_interface! {
    /// A DAG operator (Go's `Op` interface).  Operators have the suffix
    /// "Op" and sources (scanners) the suffix "Scan".
    pub enum Op {
        AggregateOp,
        CombineOp,
        CountOp,
        DebugOp,
        DistinctOp,
        DropOp,
        FilterOp,
        ForkOp,
        FuseOp,
        HashJoinOp,
        HeadOp,
        InferOp,
        JoinOp,
        LoadOp,
        MaterializedScan,
        MergeOp,
        OutputOp,
        PassOp,
        PutOp,
        RenameOp,
        ScatterOp,
        SkipOp,
        SlicerOp,
        SortOp,
        SwitchOp,
        TailOp,
        TopOp,
        UniqOp,
        UnnestOp,
        ValuesOp,
        CommitMetaScan,
        DBMetaScan,
        DeleterScan,
        DeleteScan,
        FileScan,
        HTTPScan,
        ListerScan,
        NullScan,
        RobotScan,
        TableMetaScan,
        TableScan,
        SeqScan,
    }
}

// Ops all have suffix "Op".

go_struct! {
    pub struct AggregateOp [kind] {
        pub limit: i64 => "limit",
        pub keys: Vec<Assignment> => "keys",
        pub aggs: Vec<Assignment> => "aggs",
        pub partials_in: bool => "partials_in",
        pub partials_out: bool => "partials_out",
    }
}

go_struct! {
    pub struct CombineOp [kind] {}
}

go_struct! {
    pub struct CountOp [kind] {
        pub alias: String => "alias",
        pub expr: Option<Expr> => "expr",
    }
}

go_struct! {
    pub struct DebugOp [kind] {
        pub expr: Option<Expr> => "expr",
        pub filter: Option<Expr> => "filter",
    }
}

go_struct! {
    pub struct DistinctOp [kind] {
        pub expr: Option<Expr> => "expr",
        pub tuple: bool => "tuple",
    }
}

go_struct! {
    pub struct DropOp [kind] {
        pub args: Vec<Expr> => "args",
    }
}

go_struct! {
    pub struct FilterOp [kind] {
        pub expr: Option<Expr> => "expr",
    }
}

go_struct! {
    pub struct ForkOp [kind] {
        pub paths: Vec<Seq> => "paths",
    }
}

go_struct! {
    pub struct FuseOp [kind] {
        pub complete: bool => "complete",
    }
}

go_struct! {
    pub struct HashJoinOp [kind] {
        pub style: String => "style",
        pub left_alias: String => "left_alias",
        pub right_alias: String => "right_alias",
        pub left_key: Option<Expr> => "left_key",
        pub right_key: Option<Expr> => "right_key",
        pub tuple: bool => "tuple",
    }
}

go_struct! {
    pub struct HeadOp [kind] {
        pub count: i64 => "count",
    }
}

go_struct! {
    pub struct InferOp [kind] {
        pub limit: i64 => "limit",
    }
}

go_struct! {
    pub struct JoinOp [kind] {
        pub style: String => "style",
        pub left_alias: String => "left_alias",
        pub right_alias: String => "right_alias",
        pub cond: Option<Expr> => "cond",
    }
}

go_struct! {
    pub struct LoadOp [kind] {
        pub table: Uuid => "table",
        pub branch: String => "branch",
        pub author: String => "author",
        pub message: String => "message",
        pub meta: String => "meta",
    }
}

go_struct! {
    pub struct MaterializedScan [kind] {
        pub tag: i64 => "tag",
    }
}

go_struct! {
    pub struct MergeOp [kind] {
        pub exprs: Vec<SortExpr> => "exprs",
    }
}

go_struct! {
    pub struct OutputOp [kind] {
        pub name: String => "name",
    }
}

go_struct! {
    pub struct PassOp [kind] {}
}

go_struct! {
    pub struct PutOp [kind] {
        pub args: Vec<Assignment> => "args",
    }
}

go_struct! {
    pub struct RenameOp [kind] {
        pub args: Vec<Assignment> => "args",
    }
}

go_struct! {
    pub struct ScatterOp [kind] {
        pub paths: Vec<Seq> => "paths",
    }
}

go_struct! {
    pub struct SkipOp [kind] {
        pub count: i64 => "count",
    }
}

go_struct! {
    pub struct SlicerOp [kind] {}
}

go_struct! {
    pub struct SortOp [kind] {
        pub exprs: Vec<SortExpr> => "exprs",
        /// Always false if `exprs` isn't empty.
        pub reverse: bool => "reverse",
    }
}

go_struct! {
    pub struct SwitchOp [kind] {
        pub expr: Option<Expr> => "expr",
        pub cases: Vec<Case> => "cases",
    }
}

go_struct! {
    pub struct TailOp [kind] {
        pub count: i64 => "count",
    }
}

go_struct! {
    pub struct TopOp [kind] {
        pub limit: i64 => "limit",
        pub exprs: Vec<SortExpr> => "exprs",
        /// Always false if `exprs` isn't empty.
        pub reverse: bool => "reverse",
    }
}

go_struct! {
    pub struct UniqOp [kind] {
        pub cflag: bool => "cflag",
    }
}

go_struct! {
    /// Unnests `expr`.  If `field` isn't empty, `expr` is a record whose
    /// field named `field` is unnested and whose other fields are copied to
    /// each unnested value.  (Go's JSON tag for `Expr` is "exprs".)
    pub struct UnnestOp [kind] {
        pub expr: Option<Expr> => "exprs",
        pub field: String => "field",
    }
}

go_struct! {
    pub struct ValuesOp [kind] {
        pub exprs: Vec<Expr> => "exprs",
    }
}

// Support types for Ops.

go_struct! {
    /// `lhs := rhs`.
    pub struct Assignment [kind] {
        pub lhs: Option<Expr> => "lhs",
        pub rhs: Option<Expr> => "rhs",
    }
}

go_struct! {
    /// A case of a [`SwitchOp`].  (Go's JSON tag for `Path` is "seq".)
    pub struct Case {
        pub expr: Option<Expr> => "expr",
        pub path: Seq => "seq",
    }
}

// Scanner sources also implement Op and all have suffix "Scan".

go_struct! {
    pub struct CommitMetaScan [kind] {
        pub table: Uuid => "table",
        pub commit: Uuid => "commit",
        pub meta: String => "meta",
        pub tap: bool => "tap",
        pub key_pruner: Option<Expr> => "key_pruner",
    }
}

go_struct! {
    pub struct DBMetaScan [kind] {
        pub meta: String => "meta",
    }
}

go_struct! {
    pub struct DeleterScan [kind] {
        pub table: Uuid => "table",
        pub r#where: Option<Expr> => "where",
        pub key_pruner: Option<Expr> => "key_pruner",
    }
}

go_struct! {
    pub struct DeleteScan [kind] {
        pub id: Uuid => "id",
        pub commit: Uuid => "commit",
    }
}

go_struct! {
    pub struct FileScan [kind] {
        pub paths: Vec<String> => "paths",
        pub formats: Vec<String> => "formats",
        pub delim: String => "delim",
        pub pushdown: Pushdown => "pushdown",
        pub r#type: String => "type",
    }
}

go_struct! {
    pub struct ListerScan [kind] {
        pub table: Uuid => "table",
        pub commit: Uuid => "commit",
        pub key_pruner: Option<Expr> => "key_pruner",
    }
}

go_struct! {
    /// Reads a URL.  `headers` is `None` for Go's nil map.
    pub struct HTTPScan [kind] {
        pub url: String => "url",
        pub format: String => "format",
        pub delim: String => "delim",
        pub method: String => "method",
        pub headers: Option<BTreeMap<String, Vec<String>>> => "headers",
        pub body: String => "body",
        pub r#type: String => "type",
    }
}

go_struct! {
    pub struct TableScan [kind] {
        pub id: Uuid => "id",
        pub commit: Uuid => "commit",
        pub r#type: String => "type",
    }
}

go_struct! {
    pub struct RobotScan [kind] {
        pub expr: Option<Expr> => "expr",
        pub format: String => "format",
        pub delim: String => "delim",
        pub filter: Option<Expr> => "filter",
        pub method: Option<Expr> => "method",
        pub headers: Option<Expr> => "headers",
        pub body: Option<Expr> => "body",
    }
}

go_struct! {
    pub struct TableMetaScan [kind] {
        pub id: Uuid => "id",
        pub meta: String => "meta",
    }
}

go_struct! {
    pub struct NullScan [kind] {}
}

go_struct! {
    pub struct SeqScan [kind] {
        pub table: Uuid => "table",
        pub commit: Uuid => "commit",
        pub pushdown: Pushdown => "pushdown",
        pub key_pruner: Option<Expr> => "key_pruner",
    }
}

// Support type for scanner types.

go_struct! {
    /// What a scanner may skip or filter.
    pub struct Pushdown {
        pub has_projection: bool => "has_projection",
        pub projection: Vec<Path> => "projection",
        /// The paths whose types are needed but not their data (except for
        /// the paths in `projection`).
        pub type_projection: Vec<Path> => "type_projection",
        /// Leads to the values used only through type assertions (see
        /// Go's `field.Projection`), which are not in `projection` or
        /// `type_projection`.
        pub assert_projection: Vec<AssertPath> => "assert_projection",
        pub data_filter: Option<ScanFilter> => "data_filter",
        pub meta_filter: Option<ScanFilter> => "meta_filter",
        pub search_filter: Option<ScanFilter> => "search_filter",
        pub unordered: bool => "unordered",
    }
    rust_only {
        /// The guards of the projection (Go has none): where all of a
        /// value is needed if it isn't a record or if it may have certain
        /// paths, outer ones first.  They're not part of Go's DAG, so a
        /// DAG read from Go has none.
        pub guard_projection: Vec<GuardPath>,
        /// How much of each type is needed, for the paths in
        /// `type_projection` and for those that expressions reach through
        /// them.  A DAG without them (e.g., Go's) loads more than is
        /// needed.
        pub type_paths: Vec<TypePath>,
    }
}

go_struct! {
    pub struct ScanFilter {
        pub has_projection: bool => "has_projection",
        pub projection: Vec<Path> => "projection",
        pub type_projection: Vec<Path> => "type_projection",
        pub expr: Option<Expr> => "expr",
    }
    rust_only {
        /// See [`Pushdown::type_paths`].
        pub type_paths: Vec<TypePath>,
    }
}

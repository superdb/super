//! Walking a DAG: Go's `walkT` and `dag.WalkT`.
//!
//! Go's `walkT[T](v, post)` walks the value `v` by reflection: it descends
//! into every field (in declaration order), slice element and pointer or
//! interface target, and then, after a value's descendants, calls `post`
//! on the value if it's settable (a field, slice element or pointer
//! target) and of type `T`, replacing it with `post`'s result.  The DAG's
//! values of the types the optimizer walks for (`dag.Seq`, `dag.Op`,
//! `dag.Expr` and pointers to a few of their implementations) are in a
//! handful of places, so here a [`Visitor`] has a hook for each place and
//! the walk calls them in Go's order: [`Visitor::seq`] for each `Seq`,
//! [`Visitor::op`] for each `Op` slot, [`Visitor::expr`] for each `Expr`
//! slot, and [`Visitor::lambda`] for a `MapCallExpr`'s lambda (and an
//! `IterateCallExpr`'s functions), which Go
//! holds as a `*CallExpr`.  A walk for a pointer type, e.g.,
//! `*dag.RecordExpr`, is a walk for `Expr` that looks at that variant, as
//! is a walk for `dag.ThisExpr` (whose values are the targets of the
//! `Expr` slots holding a `*ThisExpr`, visited just before the slots).
//!
//! The `walk_*` functions visit the value they're given, as Go does when
//! the root is settable (e.g., `walkT(reflect.ValueOf(&seq), ...)`), and
//! the `walk_*_fields` functions visit only what's within it, as Go does
//! when it isn't (e.g., `walkT(reflect.ValueOf(op), ...)`).
//!
//! The walks recurse once per level of the DAG, so they run with stack to
//! spare (see [`crate::semantic::grow`]).

use superdb_dag as dag;
use superdb_dag::{CallExpr, Expr, Op, Pushdown, RecordElem, Seq, SortExpr, VectorElem};

use crate::semantic::grow;

/// The hooks a walk calls, after the value's descendants.  Each may replace
/// the value it's given.
pub(super) trait Visitor {
    fn seq(&mut self, _seq: &mut Seq) {}
    fn op(&mut self, _op: &mut Op) {}
    fn expr(&mut self, _e: &mut Expr) {}
    fn lambda(&mut self, _call: &mut CallExpr) {}
}

/// A visitor of the `Seq`s.
pub(super) struct SeqFn<F>(pub F);

impl<F: FnMut(&mut Seq)> Visitor for SeqFn<F> {
    fn seq(&mut self, seq: &mut Seq) {
        (self.0)(seq)
    }
}

/// A visitor of the `Op`s.
pub(super) struct OpFn<F>(pub F);

impl<F: FnMut(&mut Op)> Visitor for OpFn<F> {
    fn op(&mut self, op: &mut Op) {
        (self.0)(op)
    }
}

/// A visitor of the `Expr`s.
pub(super) struct ExprFn<F>(pub F);

impl<F: FnMut(&mut Expr)> Visitor for ExprFn<F> {
    fn expr(&mut self, e: &mut Expr) {
        (self.0)(e)
    }
}

/// Walks the funcs, materialized defs and body of `main` (Go's walk of a
/// `*dag.Main`).
pub(super) fn walk_main(main: &mut dag::Main, v: &mut impl Visitor) {
    for f in main.funcs.iter_mut() {
        opt_expr(&mut f.expr, v);
    }
    for m in main.materialized_defs.iter_mut() {
        walk_seq(&mut m.body, v);
    }
    walk_seq(&mut main.body, v);
}

/// Walks `seq` and visits it.
pub(super) fn walk_seq(seq: &mut Seq, v: &mut impl Visitor) {
    walk_ops(seq, v);
    v.seq(seq);
}

/// Walks the ops of `ops` (Go's walk of a `[]Op` that isn't settable or a
/// slice of a `Seq`).
pub(super) fn walk_ops(ops: &mut [Op], v: &mut impl Visitor) {
    for op in ops.iter_mut() {
        walk_op(op, v);
    }
}

/// Walks `op` and visits it.
pub(super) fn walk_op(op: &mut Op, v: &mut impl Visitor) {
    grow(|| {
        walk_op_fields(op, v);
        v.op(op);
    })
}

/// Walks what's within `op`.
pub(super) fn walk_op_fields(op: &mut Op, v: &mut impl Visitor) {
    grow(|| match op {
        Op::AggregateOp(o) => {
            assignments(&mut o.keys, v);
            assignments(&mut o.aggs, v);
        }
        Op::CountOp(o) => opt_expr(&mut o.expr, v),
        Op::DebugOp(o) => {
            opt_expr(&mut o.expr, v);
            opt_expr(&mut o.filter, v);
        }
        Op::DistinctOp(o) => opt_expr(&mut o.expr, v),
        Op::DropOp(o) => exprs(&mut o.args, v),
        Op::FilterOp(o) => opt_expr(&mut o.expr, v),
        Op::ForkOp(o) => seqs(&mut o.paths, v),
        Op::HashJoinOp(o) => {
            opt_expr(&mut o.left_key, v);
            opt_expr(&mut o.right_key, v);
        }
        Op::JoinOp(o) => opt_expr(&mut o.cond, v),
        Op::MergeOp(o) => sort_exprs(&mut o.exprs, v),
        Op::PutOp(o) => assignments(&mut o.args, v),
        Op::RenameOp(o) => assignments(&mut o.args, v),
        Op::ScatterOp(o) => seqs(&mut o.paths, v),
        Op::SortOp(o) => sort_exprs(&mut o.exprs, v),
        Op::SwitchOp(o) => {
            opt_expr(&mut o.expr, v);
            for c in o.cases.iter_mut() {
                opt_expr(&mut c.expr, v);
                walk_seq(&mut c.path, v);
            }
        }
        Op::TopOp(o) => sort_exprs(&mut o.exprs, v),
        Op::UnnestOp(o) => opt_expr(&mut o.expr, v),
        Op::ValuesOp(o) => exprs(&mut o.exprs, v),
        Op::CommitMetaScan(o) => opt_expr(&mut o.key_pruner, v),
        Op::DeleterScan(o) => {
            opt_expr(&mut o.r#where, v);
            opt_expr(&mut o.key_pruner, v);
        }
        Op::FileScan(o) => pushdown(&mut o.pushdown, v),
        Op::ListerScan(o) => opt_expr(&mut o.key_pruner, v),
        Op::RobotScan(o) => {
            opt_expr(&mut o.expr, v);
            opt_expr(&mut o.filter, v);
            opt_expr(&mut o.method, v);
            opt_expr(&mut o.headers, v);
            opt_expr(&mut o.body, v);
        }
        Op::SeqScan(o) => {
            pushdown(&mut o.pushdown, v);
            opt_expr(&mut o.key_pruner, v);
        }
        Op::CombineOp(_)
        | Op::FuseOp(_)
        | Op::HeadOp(_)
        | Op::InferOp(_)
        | Op::LoadOp(_)
        | Op::MaterializedScan(_)
        | Op::OutputOp(_)
        | Op::PassOp(_)
        | Op::SkipOp(_)
        | Op::SlicerOp(_)
        | Op::TailOp(_)
        | Op::UniqOp(_)
        | Op::DBMetaScan(_)
        | Op::DeleteScan(_)
        | Op::HTTPScan(_)
        | Op::NullScan(_)
        | Op::TableMetaScan(_)
        | Op::TableScan(_) => {}
    })
}

/// Walks `e` and visits it.
pub(super) fn walk_expr(e: &mut Expr, v: &mut impl Visitor) {
    grow(|| {
        walk_expr_fields(e, v);
        v.expr(e);
    })
}

/// Walks what's within `e`.
pub(super) fn walk_expr_fields(e: &mut Expr, v: &mut impl Visitor) {
    grow(|| match e {
        Expr::AggExpr(e) => {
            opt_expr(&mut e.expr, v);
            exprs(&mut e.params, v);
            opt_expr(&mut e.filter, v);
        }
        Expr::ArrayExpr(e) => vector_elems(&mut e.elems, v),
        Expr::BinaryExpr(e) => {
            opt_expr(&mut e.lhs, v);
            opt_expr(&mut e.rhs, v);
        }
        Expr::CallExpr(e) => exprs(&mut e.args, v),
        Expr::CondExpr(e) => {
            opt_expr(&mut e.cond, v);
            opt_expr(&mut e.then, v);
            opt_expr(&mut e.r#else, v);
        }
        Expr::DotExpr(e) => opt_expr(&mut e.lhs, v),
        Expr::IndexExpr(e) => {
            opt_expr(&mut e.expr, v);
            opt_expr(&mut e.index, v);
        }
        Expr::IsNullExpr(e) => opt_expr(&mut e.expr, v),
        Expr::TypeAssertExpr(e) => {
            opt_expr(&mut e.expr, v);
            opt_expr(&mut e.r#type, v);
        }
        Expr::MatchExpr(e) => {
            opt_expr(&mut e.expr, v);
            for c in e.cases.iter_mut() {
                opt_expr(&mut c.r#type, v);
                opt_expr(&mut c.input, v);
                opt_expr(&mut c.expr, v);
            }
            opt_expr(&mut e.r#else, v);
            opt_expr(&mut e.else_input, v);
        }
        Expr::MapCallExpr(e) => {
            opt_expr(&mut e.expr, v);
            if let Some(call) = &mut e.lambda {
                exprs(&mut call.args, v);
                v.lambda(call);
            }
        }
        Expr::IterateCallExpr(e) => {
            opt_expr(&mut e.expr, v);
            if let Some(call) = &mut e.lambda {
                exprs(&mut call.args, v);
                v.lambda(call);
            }
            if let Some(call) = &mut e.done {
                exprs(&mut call.args, v);
                v.lambda(call);
            }
        }
        Expr::MapExpr(e) => {
            for entry in e.entries.iter_mut() {
                opt_expr(&mut entry.key, v);
                opt_expr(&mut entry.value, v);
            }
        }
        Expr::RecordExpr(e) => {
            for elem in e.elems.iter_mut() {
                match elem {
                    RecordElem::Field(f) => opt_expr(&mut f.value, v),
                    RecordElem::Spread(s) => opt_expr(&mut s.expr, v),
                }
            }
        }
        Expr::RegexpMatchExpr(e) => opt_expr(&mut e.expr, v),
        Expr::RegexpSearchExpr(e) => opt_expr(&mut e.expr, v),
        Expr::SearchExpr(e) => opt_expr(&mut e.expr, v),
        Expr::SetExpr(e) => vector_elems(&mut e.elems, v),
        Expr::SliceExpr(e) => {
            opt_expr(&mut e.expr, v);
            opt_expr(&mut e.from, v);
            opt_expr(&mut e.to, v);
        }
        Expr::StringMatchExpr(e) => opt_expr(&mut e.expr, v),
        Expr::SubqueryExpr(e) => walk_seq(&mut e.body, v),
        Expr::UnaryExpr(e) => opt_expr(&mut e.operand, v),
        Expr::BadExpr(_) | Expr::PrimitiveExpr(_) | Expr::ThisExpr(_) | Expr::TypeExpr(_) => {}
    })
}

/// Walks `e` and visits it if it isn't nil.
pub(super) fn opt_expr(e: &mut Option<Expr>, v: &mut impl Visitor) {
    if let Some(e) = e {
        walk_expr(e, v);
    }
}

/// Walks the expressions of `es` (Go's walk of a `[]Expr`).
pub(super) fn exprs(es: &mut [Expr], v: &mut impl Visitor) {
    for e in es.iter_mut() {
        walk_expr(e, v);
    }
}

fn seqs(seqs: &mut [Seq], v: &mut impl Visitor) {
    for seq in seqs.iter_mut() {
        walk_seq(seq, v);
    }
}

fn assignments(args: &mut [dag::Assignment], v: &mut impl Visitor) {
    for a in args.iter_mut() {
        opt_expr(&mut a.lhs, v);
        opt_expr(&mut a.rhs, v);
    }
}

fn sort_exprs(exprs: &mut [SortExpr], v: &mut impl Visitor) {
    for s in exprs.iter_mut() {
        opt_expr(&mut s.key, v);
    }
}

fn vector_elems(elems: &mut [VectorElem], v: &mut impl Visitor) {
    for elem in elems.iter_mut() {
        match elem {
            VectorElem::Spread(s) => opt_expr(&mut s.expr, v),
            VectorElem::VectorValue(e) => opt_expr(&mut e.expr, v),
        }
    }
}

fn pushdown(p: &mut Pushdown, v: &mut impl Visitor) {
    for f in [&mut p.data_filter, &mut p.meta_filter, &mut p.search_filter]
        .into_iter()
        .flatten()
    {
        opt_expr(&mut f.expr, v);
    }
}

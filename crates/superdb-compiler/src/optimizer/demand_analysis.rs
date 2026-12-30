//! Demand analysis: what of its input each operator needs.
//!
//! Go: `compiler/optimizer/demand.go`.  Go's `demandTable` maps each
//! operator (a pointer) to the demand on its output.  Here it maps an
//! operator's address, which stays put while the DAG isn't restructured,
//! so the passes that read the table walk the DAG and look each operator
//! up (see [`DemandTable::get`]).

use std::collections::HashMap;

use superdb_dag::{Assignment, Expr, Op, RecordElem, Seq, SortExpr, TypeNeed, VectorElem};

use super::demand::{self as dm, Demand};
use crate::semantic::grow;

/// Go's `demandTable`: the demand on each operator's output.
#[derive(Default)]
pub(super) struct DemandTable(HashMap<usize, Demand>);

impl DemandTable {
    fn key(op: &Op) -> usize {
        op as *const Op as usize
    }

    /// The demand on the output of `op`, if the analysis reached it.
    pub(super) fn get(&self, op: &Op) -> Option<&Demand> {
        self.0.get(&Self::key(op))
    }

    fn insert(&mut self, op: &Op, d: Demand) {
        self.0.insert(Self::key(op), d);
    }

    pub(super) fn set(&mut self, op: &Op, d: Demand) {
        self.insert(op, d)
    }
}

/// Computes the demand table for `seq` given that all of its output is
/// needed.  It does not modify `seq`.
pub(super) fn analyze_demand(seq: &Seq) -> DemandTable {
    let mut a = DemandAnalyzer::default();
    a.demand_for_seq(seq, vec![dm::all()]);
    a.table
}

/// Go's `DemandForSeq`.
pub fn demand_for_seq(seq: &Seq, downstreams: Vec<Demand>) -> Vec<Demand> {
    DemandAnalyzer::default().demand_for_seq(seq, downstreams)
}

/// Returns the demand of `expr` on its input.
pub(super) fn demand_for_expr(expr: Option<&Expr>) -> Demand {
    DemandAnalyzer::default().demand_for_expr(expr)
}

#[derive(Default)]
struct DemandAnalyzer {
    table: DemandTable,
    /// What the values flowing into the op being analyzed reach.
    reaches: Reaches,
    /// True if the values out of the op being analyzed aren't read, only
    /// counted (e.g., `values a | count()`), and `next_unread` if that's
    /// so for its input too.  Put and rename need no guard then, since
    /// the values their errors wrap aren't read.  (Rust only: the demand
    /// itself, and so the scan's projection and `-C`, are Go's.)
    output_unread: bool,
    next_unread: bool,
}

/// The kinds of operators that values flow into, on any path.
#[derive(Clone, Copy, Default)]
struct Reaches {
    /// True if the values flowing into the op being analyzed reach an
    /// operator that materializes them (e.g., sort), in which case the
    /// demand for them can't be type-only.  A materializing operator sees
    /// all of the fields of its input values, including those demanded
    /// only for their types by other operators upstream of it or on other
    /// paths.
    materializing: bool,
    /// True if they reach an operator that defuses them (e.g., drop), in
    /// which case the demand for them can't be shallow, for the same
    /// reason.
    defusing: bool,
}

impl Reaches {
    fn add(&mut self, r: Reaches) {
        self.materializing |= r.materializing;
        self.defusing |= r.defusing;
    }
}

impl DemandAnalyzer {
    fn demand_for_seq(&mut self, seq: &[Op], mut downstreams: Vec<Demand>) -> Vec<Demand> {
        // A sequence analyzed within an op (e.g., a subquery's) starts
        // with its output read, and leaves the op's flags as they were.
        let save = (self.output_unread, self.next_unread);
        self.next_unread = false;
        for op in seq.iter().rev() {
            downstreams = self.demand_for_op(op, downstreams);
        }
        (self.output_unread, self.next_unread) = save;
        downstreams
    }

    fn demand_for_op(&mut self, op: &Op, downstreams: Vec<Demand>) -> Vec<Demand> {
        grow(|| {
            self.output_unread = std::mem::take(&mut self.next_unread);
            let mut out = self.demand_for_op_input(op, downstreams);
            match op {
                // The input values don't flow through these operators.
                Op::AggregateOp(_) | Op::UnnestOp(_) | Op::ValuesOp(_) => {
                    self.reaches = Reaches::default()
                }
                Op::HashJoinOp(_)
                | Op::InferOp(_)
                | Op::MergeOp(_)
                | Op::SortOp(_)
                | Op::TopOp(_) => self.reaches.materializing = true,
                Op::DropOp(_) | Op::PutOp(_) | Op::RenameOp(_) => self.reaches.defusing = true,
                _ => {}
            }
            if self.reaches.defusing {
                out = out.into_iter().map(dm::without_shallow).collect();
            }
            if self.reaches.materializing {
                out = out.into_iter().map(dm::without_types).collect();
            }
            out
        })
    }

    /// Returns the demand for the input of `path`, which is one of several
    /// paths whose input values are shared (e.g., by a fork), and
    /// adds what they reach on the path to `reaches`.
    fn demand_for_path(
        &mut self,
        path: &[Op],
        downstream: Demand,
        reaches: &mut Reaches,
    ) -> Demand {
        let save = self.reaches;
        let d = dm::union(self.demand_for_seq(path, vec![downstream]));
        reaches.add(self.reaches);
        self.reaches = save;
        d
    }

    fn demand_for_op_input(&mut self, op: &Op, downstreams: Vec<Demand>) -> Vec<Demand> {
        self.table.insert(op, dm::union(downstreams.clone()));
        let pick = |i: usize| downstreams[i.min(downstreams.len() - 1)].clone();
        match op {
            // A fork has one input, which every path reads, so its demand
            // is the union of the paths' demands.
            Op::ForkOp(o) => {
                let mut d = dm::none();
                let mut reaches = Reaches::default();
                for (i, p) in o.paths.iter().enumerate() {
                    let pd = self.demand_for_path(p, pick(i), &mut reaches);
                    d = dm::union2(d, pd);
                }
                self.reaches = reaches;
                vec![d]
            }
            Op::HashJoinOp(o) => {
                let downstream = &downstreams[0];
                let left = dm::union2(
                    dm::get_key(downstream, &o.left_alias),
                    self.demand_for_expr(o.left_key.as_ref()),
                );
                let right = dm::union2(
                    dm::get_key(downstream, &o.right_alias),
                    self.demand_for_expr(o.right_key.as_ref()),
                );
                vec![left, right]
            }
            Op::JoinOp(o) => {
                let d = dm::union2(
                    downstreams[0].clone(),
                    self.demand_for_expr(o.cond.as_ref()),
                );
                let left = dm::get_key(&d, &o.left_alias);
                let right = dm::get_key(&d, &o.right_alias);
                vec![left, right]
            }
            Op::ScatterOp(o) => {
                let mut d = dm::none();
                let mut reaches = Reaches::default();
                for (i, p) in o.paths.iter().enumerate() {
                    let pd = self.demand_for_path(p, pick(i), &mut reaches);
                    d = dm::union2(d, pd);
                }
                self.reaches = reaches;
                vec![d]
            }
            Op::SwitchOp(o) => {
                let mut d = self.demand_for_expr(o.expr.as_ref());
                let mut reaches = Reaches::default();
                for (i, c) in o.cases.iter().enumerate() {
                    d = dm::union2(d, self.demand_for_expr(c.expr.as_ref()));
                    let pd = self.demand_for_path(&c.path, pick(i), &mut reaches);
                    d = dm::union2(d, pd);
                }
                self.reaches = reaches;
                vec![d]
            }
            _ => {
                let mut d = self.demand_for_simple_op(op, dm::union(downstreams));
                for path in changed_paths(op) {
                    d = dm::through(d, &path);
                }
                vec![d]
            }
        }
    }

    fn demand_for_simple_op(&mut self, op: &Op, downstream: Demand) -> Demand {
        match op {
            Op::AggregateOp(o) => {
                let mut d = dm::none();
                for a in &o.keys {
                    d = dm::union2(d, self.demand_for_expr(a.rhs.as_ref()));
                }
                for a in &o.aggs {
                    d = dm::union2(d, self.demand_for_expr(a.rhs.as_ref()));
                }
                d
            }
            Op::CombineOp(_) => downstream,
            Op::CountOp(o) => dm::union2(downstream, self.demand_for_expr(o.expr.as_ref())),
            Op::DebugOp(o) => {
                let d = dm::union2(downstream, self.demand_for_expr(o.expr.as_ref()));
                dm::union2(d, self.demand_for_expr(o.filter.as_ref()))
            }
            Op::DistinctOp(o) => dm::union2(downstream, self.demand_for_expr(o.expr.as_ref())),
            Op::DropOp(o) => without_asserts_on(downstream, o.args.iter().map(Some)),
            Op::FilterOp(o) => dm::union2(downstream, self.demand_for_expr(o.expr.as_ref())),
            Op::FuseOp(_) => dm::all(),
            Op::HeadOp(_) => downstream,
            Op::InferOp(_) => downstream,
            Op::LoadOp(_) => dm::all(),
            Op::MergeOp(o) => self.demand_for_sort_exprs(&o.exprs, downstream),
            Op::OutputOp(_) => dm::all(),
            Op::PassOp(_) => downstream,
            // Put and rename give a value for each value, so when no data
            // of their output is needed (e.g., for count()), neither is
            // any of the values their errors would wrap: they need no
            // guard.
            Op::PutOp(o) if self.output_unread || dm::is_none(&downstream) => {
                self.next_unread = true;
                self.demand_for_put(&o.args, downstream)
            }
            Op::RenameOp(o) if self.output_unread || dm::is_none(&downstream) => {
                self.next_unread = true;
                self.demand_for_assignments(&o.args, downstream)
            }
            Op::PutOp(o) => {
                let d = without_asserts_on(downstream, assignment_lvals(&o.args, false));
                let mut d = put_guards(d, &o.args);
                // A put into a field of a value that isn't a record (e.g., a
                // key of a map) changes the value rather than replacing it,
                // so all of it is needed.
                for a in &o.args {
                    if let Some(path) = this_path(a.lhs.as_ref()) {
                        for i in 1..path.len() {
                            let mut g = dm::non_record(dm::none());
                            for name in path[..i].iter().rev() {
                                g = dm::key(name, g);
                            }
                            d = dm::union2(d, g);
                        }
                    }
                }
                // Put wraps a value that isn't a record in an error.
                dm::non_record(self.demand_for_put(&o.args, d))
            }
            Op::RenameOp(o) => {
                let d = without_asserts_on(downstream, assignment_lvals(&o.args, true));
                let d = rename_guards(d, &o.args);
                // Rename wraps a record in an error if a field it renames
                // to is already there when it renames it: after the
                // assignments before it, so in the input where they
                // undo it to.  (A dynamic path demands all.)
                let mut dsts = Some(Vec::new());
                for (i, a) in o.args.iter().enumerate() {
                    let paths =
                        this_path(a.lhs.as_ref()).and_then(|dst| unrename(&dst, &o.args[..i]));
                    match (paths, &mut dsts) {
                        (Some(p), Some(dsts)) => dsts.extend(p),
                        _ => dsts = None,
                    }
                }
                let d = self.demand_for_assignments(&o.args, d);
                match dsts {
                    Some(dsts) => dm::has_any(d, dsts),
                    None => dm::all(),
                }
            }
            Op::SkipOp(_) => downstream,
            Op::SortOp(o) => self.demand_for_sort_exprs(&o.exprs, downstream),
            Op::TailOp(_) => downstream,
            Op::TopOp(o) => self.demand_for_sort_exprs(&o.exprs, downstream),
            // Uniq compares entire values.
            Op::UniqOp(_) => dm::all(),
            Op::UnnestOp(o) => self.demand_for_expr(o.expr.as_ref()),
            Op::ValuesOp(o) => {
                // Paths of this give a value each for each value, so when
                // their values aren't read, neither are their inputs.
                if (self.output_unread || dm::is_none(&downstream))
                    && o.exprs.iter().all(|e| matches!(e, Expr::ThisExpr(_)))
                {
                    self.next_unread = true;
                }
                let mut d = dm::none();
                for e in &o.exprs {
                    d = dm::union2(d, self.demand_for_expr(Some(e)));
                }
                d
            }
            Op::CommitMetaScan(_) | Op::DeleterScan(_) | Op::DeleteScan(_) | Op::DBMetaScan(_) => {
                dm::none()
            }
            Op::FileScan(o) => {
                // Traverse the pushdown filters so any subqueries within
                // them are entered into the table.
                if let Some(mf) = &o.pushdown.meta_filter {
                    self.demand_for_expr(mf.expr.as_ref());
                }
                if let Some(df) = &o.pushdown.data_filter {
                    self.demand_for_expr(df.expr.as_ref());
                }
                dm::none()
            }
            Op::HTTPScan(_)
            | Op::ListerScan(_)
            | Op::MaterializedScan(_)
            | Op::NullScan(_)
            | Op::TableMetaScan(_)
            | Op::TableScan(_) => dm::none(),
            Op::RobotScan(o) => dm::union(vec![
                self.demand_for_expr(o.expr.as_ref()),
                self.demand_for_expr(o.method.as_ref()),
                self.demand_for_expr(o.headers.as_ref()),
                self.demand_for_expr(o.body.as_ref()),
            ]),
            Op::SeqScan(o) => {
                if let Some(mf) = &o.pushdown.meta_filter {
                    self.demand_for_expr(mf.expr.as_ref());
                }
                if let Some(df) = &o.pushdown.data_filter {
                    self.demand_for_expr(df.expr.as_ref());
                }
                self.demand_for_expr(o.key_pruner.as_ref());
                dm::none()
            }
            Op::SlicerOp(_) => dm::none(),
            // Handled by demand_for_op_input.
            Op::ForkOp(_)
            | Op::HashJoinOp(_)
            | Op::JoinOp(_)
            | Op::ScatterOp(_)
            | Op::SwitchOp(_) => {
                unreachable!("demand_for_simple_op on {}", op.kind())
            }
        }
    }

    fn demand_for_expr(&mut self, expr: Option<&Expr>) -> Demand {
        let Some(expr) = expr else {
            return dm::none();
        };
        grow(|| match expr {
            Expr::AggExpr(e) => {
                if e.name == "fuse" || e.name == "superfuse" {
                    // These depend only on what typeof gives for their
                    // argument.
                    if let Some(d) = type_demand(e.expr.as_ref(), TypeNeed::Shallow) {
                        return dm::union2(d, self.demand_for_expr(e.filter.as_ref()));
                    }
                }
                let d = self.demand_for_expr(e.expr.as_ref());
                dm::union2(d, self.demand_for_expr(e.filter.as_ref()))
            }
            Expr::ArrayExpr(e) => self.demand_for_array_or_set_expr(&e.elems),
            Expr::BinaryExpr(e) => {
                let d = self.demand_for_expr(e.lhs.as_ref());
                dm::union2(d, self.demand_for_expr(e.rhs.as_ref()))
            }
            Expr::CallExpr(e) => {
                if is_type_func(e)
                    && let Some(d) = type_demand(e.args.first(), TypeNeed::Shallow)
                {
                    return d;
                }
                if e.tag == "is"
                    && let [val, typ] = &e.args[..]
                    && let Some(d) = type_demand(Some(val), TypeNeed::Tags)
                {
                    // Like a type assertion, is looks inside the unions and
                    // options of its first argument.
                    return dm::union2(d, self.demand_for_expr(Some(typ)));
                }
                let mut d = dm::none();
                for arg in &e.args {
                    d = dm::union2(d, self.demand_for_expr(Some(arg)));
                }
                d
            }
            Expr::CondExpr(e) => {
                let c = self.demand_for_expr(e.cond.as_ref());
                let t = self.demand_for_expr(e.then.as_ref());
                let f = self.demand_for_expr(e.r#else.as_ref());
                dm::union2(c, dm::union2(t, f))
            }
            Expr::DotExpr(e) => {
                if has_type_assert(e.lhs.as_ref())
                    && let Some(d) = path_demand(expr, dm::all())
                {
                    return d;
                }
                self.demand_for_expr(e.lhs.as_ref())
            }
            Expr::IndexExpr(e) => {
                let d = self.demand_for_expr(e.expr.as_ref());
                dm::union2(d, self.demand_for_expr(e.index.as_ref()))
            }
            Expr::IsNullExpr(e) => self.demand_for_expr(e.expr.as_ref()),
            Expr::TypeAssertExpr(e) => {
                if let Some(d) = path_demand(expr, dm::all()) {
                    return d;
                }
                let d = self.demand_for_expr(e.expr.as_ref());
                dm::union2(d, self.demand_for_expr(e.r#type.as_ref()))
            }
            Expr::MatchExpr(e) => {
                // The results are evaluated on their inputs, not on this, so
                // only the inputs (and the matched value and case types)
                // demand fields of this.
                let d = self.demand_for_expr(e.expr.as_ref());
                let mut d = dm::union2(d, self.demand_for_expr(e.else_input.as_ref()));
                for c in &e.cases {
                    let t = self.demand_for_expr(c.r#type.as_ref());
                    let i = self.demand_for_expr(c.input.as_ref());
                    d = dm::union(vec![d, t, i]);
                }
                d
            }
            Expr::PrimitiveExpr(_) | Expr::TypeExpr(_) => dm::none(),
            Expr::MapCallExpr(e) => self.demand_for_expr(e.expr.as_ref()),
            Expr::MapExpr(e) => {
                let mut d = dm::none();
                for entry in &e.entries {
                    d = dm::union2(d, self.demand_for_expr(entry.key.as_ref()));
                    d = dm::union2(d, self.demand_for_expr(entry.value.as_ref()));
                }
                d
            }
            Expr::RecordExpr(e) => {
                let mut d = dm::none();
                for elem in &e.elems {
                    let ed = match elem {
                        RecordElem::Field(f) => self.demand_for_expr(f.value.as_ref()),
                        RecordElem::Spread(s) => self.demand_for_expr(s.expr.as_ref()),
                    };
                    d = dm::union2(d, ed);
                }
                d
            }
            Expr::RegexpMatchExpr(e) => self.demand_for_expr(e.expr.as_ref()),
            Expr::StringMatchExpr(e) => self.demand_for_expr(e.expr.as_ref()),
            Expr::RegexpSearchExpr(e) => self.demand_for_expr(e.expr.as_ref()),
            Expr::SearchExpr(e) => self.demand_for_expr(e.expr.as_ref()),
            Expr::SemiJoinExpr(e) => {
                let d = self.demand_for_expr(e.r#ref.as_ref());
                let pred = self.demand_for_expr(e.pred.as_ref());
                let join = self.demand_for_expr(e.join.as_ref());
                dm::union(vec![d, pred, join])
            }
            Expr::SetExpr(e) => self.demand_for_array_or_set_expr(&e.elems),
            Expr::SliceExpr(e) => {
                let d = self.demand_for_expr(e.expr.as_ref());
                let from = self.demand_for_expr(e.from.as_ref());
                let to = self.demand_for_expr(e.to.as_ref());
                dm::union2(d, dm::union2(from, to))
            }
            Expr::SubqueryExpr(e) => {
                // The body's input values don't flow past it.
                let save = std::mem::take(&mut self.reaches);
                let d = dm::union(self.demand_for_seq(&e.body, vec![dm::all()]));
                self.reaches = save;
                d
            }
            Expr::ThisExpr(e) => chain_demand(&e.chain, dm::all()),
            Expr::UnaryExpr(e) => self.demand_for_expr(e.operand.as_ref()),
            // A DAG that compiled has no BadExpr (Go panics on one).
            Expr::BadExpr(_) => dm::all(),
        })
    }

    fn demand_for_array_or_set_expr(&mut self, elems: &[VectorElem]) -> Demand {
        let mut d = dm::none();
        for elem in elems {
            let ed = match elem {
                VectorElem::Spread(s) => self.demand_for_expr(s.expr.as_ref()),
                VectorElem::VectorValue(v) => self.demand_for_expr(v.expr.as_ref()),
            };
            d = dm::union2(d, ed);
        }
        d
    }

    fn demand_for_assignments(&mut self, assignments: &[Assignment], downstream: Demand) -> Demand {
        let mut d = downstream;
        for a in assignments {
            let lhs = self.demand_for_expr(a.lhs.as_ref());
            if matches!(a.lhs, Some(Expr::ThisExpr(_))) {
                // Assignment clobbers a static field.
                d = dm::delete(d, &lhs);
            } else {
                // Add anything needed by a dynamic field.
                d = dm::union2(d, lhs);
            }
            d = dm::union2(d, self.demand_for_expr(a.rhs.as_ref()));
        }
        d
    }

    /// The demand for the input of a put of `assignments` whose output
    /// has the demand `downstream`.  Put evaluates every RHS on its input
    /// before it assigns any, so each LHS is deleted from `downstream`
    /// before any RHS's demand is added (unlike Go's
    /// `demandForAssignments`, which lets a later LHS delete an earlier
    /// RHS's demand; see DIVERGENCES.md).  An RHS that's a record
    /// expression is put into the field (merged with it, as Go's runtime
    /// does), so all of the field is needed: its fields are the output's,
    /// and a map's keys are data even when only its type is read.
    fn demand_for_put(&mut self, assignments: &[Assignment], downstream: Demand) -> Demand {
        let mut d = downstream;
        for a in assignments {
            if matches!(a.rhs, Some(Expr::RecordExpr(_))) {
                if let Some(Expr::ThisExpr(this)) = &a.lhs {
                    d = dm::union2(d, chain_demand(&this.chain, dm::all()));
                } else {
                    d = dm::union2(d, self.demand_for_expr(a.lhs.as_ref()));
                }
                continue;
            }
            let lhs = self.demand_for_expr(a.lhs.as_ref());
            if matches!(a.lhs, Some(Expr::ThisExpr(_))) {
                d = dm::delete(d, &lhs);
            } else {
                d = dm::union2(d, lhs);
            }
        }
        for a in assignments {
            d = dm::union2(d, self.demand_for_expr(a.rhs.as_ref()));
        }
        d
    }

    fn demand_for_sort_exprs(&mut self, sort_exprs: &[SortExpr], downstream: Demand) -> Demand {
        if sort_exprs.is_empty() {
            // Need all fields to guess sort key.
            return dm::all();
        }
        let mut d = downstream;
        for s in sort_exprs {
            d = dm::union2(d, self.demand_for_expr(s.key.as_ref()));
        }
        d
    }
}

/// The demand `inner` for the value at the end of `chain`.
fn chain_demand(chain: &[superdb_dag::ChainElem], inner: Demand) -> Demand {
    let mut d = inner;
    for elem in chain.iter().rev() {
        d = dm::key(&elem.id, d);
    }
    d
}

/// Returns the demand for the type of `expr` if the type depends only on
/// the types of paths of this (and on the tags of their unions and options,
/// which a type-only projection loads), e.g., a path, under applied to a
/// path, or a field of either.  `need` is how much is needed of the type of
/// `expr` itself: for a path, that's all, but under needs the tags of its
/// argument, and a field of a value, which may be a key of a map, whatever
/// the value has.
fn type_demand(expr: Option<&Expr>, mut need: TypeNeed) -> Option<Demand> {
    let mut expr = expr?;
    // Go recurses through the calls and dots; this loops.
    loop {
        match expr {
            Expr::ThisExpr(e) => return Some(chain_demand(&e.chain, dm::types_only(need))),
            Expr::CallExpr(e) if e.tag == "under" && e.args.len() == 1 => {
                need = need.max(TypeNeed::Tags);
                expr = &e.args[0];
            }
            // The type of a field of a value depends only on the type of
            // the value, e.g., typeof(under(this).a), since a type-only
            // projection of a record has all of its fields.
            Expr::DotExpr(e) => {
                need = TypeNeed::Deep;
                expr = e.lhs.as_ref()?;
            }
            _ => return None,
        }
    }
}

/// Returns `d` for the output of an operator that changes the values at
/// `lvals` (e.g., put) with the demands for assertions replaced (see
/// [`dm::without_asserts_on`]) for the values whose types the operator
/// changes, since a value may have an asserted type in the output but not
/// in the input.
fn without_asserts_on<'a>(d: Demand, lvals: impl IntoIterator<Item = Option<&'a Expr>>) -> Demand {
    let mut paths = Vec::new();
    for lval in lvals {
        let Some(Expr::ThisExpr(this)) = lval else {
            // A dynamic path may change any value.
            return dm::without_asserts(d);
        };
        paths.push(super::chain_path(&this.chain));
    }
    let paths: Vec<&[String]> = paths.iter().map(|p| p.as_slice()).collect();
    dm::without_asserts_on(d, &paths)
}

/// The static path of `e`, if it's a path of this.
fn this_path(e: Option<&Expr>) -> Option<Vec<String>> {
    match e {
        Some(Expr::ThisExpr(this)) => Some(super::chain_path(&this.chain)),
        _ => None,
    }
}

/// Rewrites the paths of the guard of `d`, the demand for the output of a
/// put of `assignments`, for its input (see [`dm::map_has`]).  A put
/// replaces the value at each LHS with its RHS, which it evaluates on the
/// input, so a path through an LHS is in the output where the rest of it
/// is in the RHS, a path of this, and isn't known otherwise; and a path
/// to an LHS or its parents is in every output record.  Every RHS is
/// evaluated on the input, so a path goes through at most one assignment
/// (the semantic pass rejects an LHS under another).
fn put_guards(d: Demand, assignments: &[Assignment]) -> Demand {
    dm::map_has(d, |path| {
        for a in assignments {
            let lhs = this_path(a.lhs.as_ref())?;
            if lhs.starts_with(path) {
                // The put creates the path.
                return None;
            }
            if path.starts_with(&lhs) {
                let mut q = this_path(a.rhs.as_ref())?;
                q.extend_from_slice(&path[lhs.len()..]);
                return Some(vec![q]);
            }
        }
        Some(vec![path.to_vec()])
    })
}

/// Rewrites the paths of the guard of `d`, the demand for the output of a
/// rename of `assignments` (LHS the new path, RHS the old), for its input
/// (see [`dm::map_has`]): a path through a new path is in the output where
/// it's through the old one in the input.  (A path through an old path is
/// kept, though the rename moves it, which only loads more.)
fn rename_guards(d: Demand, assignments: &[Assignment]) -> Demand {
    dm::map_has(d, |path| unrename(path, assignments))
}

/// The path in the input of a rename of `assignments`, which apply one
/// after another, of `path` in its output (see [`rename_guards`]), or
/// `None` for a dynamic path.
fn unrename(path: &[String], assignments: &[Assignment]) -> Option<Vec<Vec<String>>> {
    let mut p = path.to_vec();
    for a in assignments.iter().rev() {
        let dst = this_path(a.lhs.as_ref())?;
        let src = this_path(a.rhs.as_ref())?;
        if p.starts_with(&dst) {
            let mut q = src;
            q.extend_from_slice(&p[dst.len()..]);
            p = q;
        }
    }
    Some(vec![p])
}

/// The static paths of the values that `op` changes in place.
fn changed_paths(op: &Op) -> Vec<Vec<String>> {
    let exprs = match op {
        Op::DropOp(o) => o.args.iter().map(Some).collect(),
        Op::PutOp(o) => assignment_lvals(&o.args, false),
        Op::RenameOp(o) => assignment_lvals(&o.args, true),
        _ => return Vec::new(),
    };
    exprs.into_iter().filter_map(this_path).collect()
}

/// Returns the paths changed by `assignments`, which are the LHSs and, if
/// `rhs` is true (for a rename), the RHSs too.
fn assignment_lvals(assignments: &[Assignment], rhs: bool) -> Vec<Option<&Expr>> {
    let mut lvals = Vec::new();
    for a in assignments {
        lvals.push(a.lhs.as_ref());
        if rhs {
            lvals.push(a.rhs.as_ref());
        }
    }
    lvals
}

/// Returns the demand for `expr`, where `inner` is the demand for the value
/// of `expr`, if `expr` is a path of this through fields and type assertions
/// of type expressions, e.g., this.(T).a or this.a.(T).
fn path_demand(expr: &Expr, inner: Demand) -> Option<Demand> {
    let mut expr = expr;
    let mut inner = inner;
    // Go recurses down the path; this loops.
    loop {
        match expr {
            Expr::ThisExpr(e) => return Some(chain_demand(&e.chain, inner)),
            Expr::DotExpr(e) => {
                inner = dm::key(&e.rhs, inner);
                expr = e.lhs.as_ref()?;
            }
            Expr::TypeAssertExpr(e) => {
                let Some(Expr::TypeExpr(typ)) = &e.r#type else {
                    return None;
                };
                inner = dm::assert(typ.id, inner);
                expr = e.expr.as_ref()?;
            }
            _ => return None,
        }
    }
}

fn has_type_assert(expr: Option<&Expr>) -> bool {
    let mut expr = expr;
    loop {
        match expr {
            Some(Expr::DotExpr(e)) => expr = e.lhs.as_ref(),
            Some(Expr::TypeAssertExpr(_)) => return true,
            _ => return false,
        }
    }
}

/// Returns true if `call` is a call to a built-in function whose result
/// depends only on the type of its argument.
fn is_type_func(call: &superdb_dag::CallExpr) -> bool {
    call.args.len() == 1 && matches!(call.tag.as_str(), "kind" | "typeof" | "supertypeof")
}

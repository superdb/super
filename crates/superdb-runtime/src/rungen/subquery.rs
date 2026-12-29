//! rungen for subquery expressions (Go's `compileVamSubquery` and
//! `compileVectorSubquery`).

use std::cell::RefCell;
use std::collections::HashMap;

use superdb_dag as dag;

use super::{Builder, need};
use crate::error::Result;
use crate::exec::SubqueryMode;
use crate::expr::BoxEval;
use crate::expr::function::is_volatile;
use crate::op::unnest::Unnester;
use crate::op::vsubquery::{Step, VectorSubquery};
use crate::op::{CachedSubquery, Subquery};

/// How deep a function's calls of itself may be nested for the subqueries in
/// the deepest call to evaluate many values at once.  If a [`VectorSubquery`]
/// finds that it must evaluate its values one at a time after all, it starts
/// over, as do those in the calls around it, each making all the calls below
/// it again.
const BATCH_DEPTH: usize = 8;

/// How evaluating an expression on the values from many of a subquery's
/// input values at once compares with evaluating it on those from one input
/// value at a time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Batching {
    /// The results are the same, and so is whether the numbers in them are in
    /// constant or dictionary vectors, whose sums can have other last digits
    /// than those of the same numbers in a flat vector.
    #[default]
    Exact,
    /// The results are the same.
    Same,
    /// The results may differ.
    Differs,
}

use Batching::{Differs, Exact, Same};

/// The [`Batching`] of a query's functions and materialized queries.
pub(super) struct DefsBatching {
    /// The position in `classes` of each function, by tag.
    funcs: HashMap<String, usize>,
    /// The position in `classes` of the first materialized query.
    materialized: usize,
    /// First of the functions and then of the materialized queries.
    classes: Vec<Batching>,
}

impl DefsBatching {
    pub(super) fn new<'a>(
        funcs: impl IntoIterator<Item = &'a dag::FuncDef>,
        materialized_defs: &[dag::MaterializedDef],
    ) -> DefsBatching {
        let funcs: Vec<&dag::FuncDef> = funcs.into_iter().collect();
        let mut defs = DefsBatching {
            funcs: (funcs.iter().enumerate())
                .map(|(k, f)| (f.tag.clone(), k))
                .collect(),
            materialized: funcs.len(),
            classes: vec![Exact; funcs.len() + materialized_defs.len()],
        };
        // The class of each apart from what it uses, and what uses each.
        let mut users = vec![Vec::new(); defs.classes.len()];
        let mut classes = Vec::with_capacity(defs.classes.len());
        let mut add = |class: &dyn Fn(&Classifier) -> Batching| {
            let classifier = defs.classifier();
            let class = class(&classifier);
            for used in classifier.used.into_inner() {
                users[used].push(classes.len());
            }
            classes.push(class);
        };
        for f in &funcs {
            add(&|c| c.opt(&f.expr));
        }
        for m in materialized_defs {
            add(&|c| c.seq(&m.body));
        }
        // They may use one another, so pass each class on until nothing
        // changes.
        let mut todo: Vec<usize> = (0..classes.len()).collect();
        while let Some(k) = todo.pop() {
            for &user in &users[k] {
                if classes[user] < classes[k] {
                    classes[user] = classes[k];
                    todo.push(user);
                }
            }
        }
        defs.classes = classes;
        defs
    }

    fn classifier(&self) -> Classifier<'_> {
        Classifier {
            defs: self,
            used: RefCell::default(),
        }
    }
}

/// Finds the [`Batching`] of parts of a query.
struct Classifier<'a> {
    defs: &'a DefsBatching,
    /// The positions of the functions and materialized queries found.
    used: RefCell<Vec<usize>>,
}

impl Classifier<'_> {
    fn def(&self, k: usize) -> Option<Batching> {
        let class = self.defs.classes.get(k).copied()?;
        self.used.borrow_mut().push(k);
        Some(class)
    }

    fn opt(&self, e: &Option<dag::Expr>) -> Batching {
        e.as_ref().map_or(Exact, |e| self.expr(e))
    }

    fn exprs<'a>(&self, exprs: impl IntoIterator<Item = &'a Option<dag::Expr>>) -> Batching {
        exprs
            .into_iter()
            .map(|e| self.opt(e))
            .max()
            .unwrap_or(Exact)
    }

    fn expr(&self, e: &dag::Expr) -> Batching {
        superdb_vector::stack::grow(|| self.expr_of(e))
    }

    fn expr_of(&self, e: &dag::Expr) -> Batching {
        use dag::Expr;
        match e {
            Expr::PrimitiveExpr(_) | Expr::ThisExpr(_) | Expr::TypeExpr(_) => Exact,
            Expr::BinaryExpr(e) => {
                let class = self.opt(&e.lhs).max(self.opt(&e.rhs));
                if e.op == "??" { class.max(Same) } else { class }
            }
            Expr::DotExpr(e) => self.opt(&e.lhs),
            Expr::IsNullExpr(e) => self.opt(&e.expr),
            Expr::UnaryExpr(e) => self.opt(&e.operand),
            Expr::RecordExpr(e) => e
                .elems
                .iter()
                .map(|elem| match elem {
                    dag::RecordElem::Field(f) => self.opt(&f.value),
                    dag::RecordElem::Spread(s) => self.opt(&s.expr).max(Same),
                })
                .max()
                .unwrap_or(Exact),
            Expr::CallExpr(e) => self.call(e),
            // The rest may merge vectors, which copies constants, so the
            // structure of a result depends on the other values.
            Expr::AggExpr(e) => self.opt(&e.expr).max(self.opt(&e.filter)).max(Same),
            Expr::ArrayExpr(e) => self.elems(&e.elems),
            Expr::SetExpr(e) => self.elems(&e.elems),
            Expr::CondExpr(e) => self.exprs([&e.cond, &e.then, &e.r#else]).max(Same),
            Expr::IndexExpr(e) => self.exprs([&e.expr, &e.index]).max(Same),
            Expr::SliceExpr(e) => self.exprs([&e.expr, &e.from, &e.to]).max(Same),
            Expr::TypeAssertExpr(e) => self.exprs([&e.expr, &e.r#type]).max(Same),
            Expr::MatchExpr(e) => {
                let cases = e.cases.iter().flat_map(|c| [&c.r#type, &c.input, &c.expr]);
                self.exprs(cases.chain([&e.expr, &e.r#else, &e.else_input]))
                    .max(Same)
            }
            Expr::MapExpr(e) => self
                .exprs(e.entries.iter().flat_map(|e| [&e.key, &e.value]))
                .max(Same),
            Expr::RegexpMatchExpr(e) => self.opt(&e.expr).max(Same),
            Expr::RegexpSearchExpr(e) => self.opt(&e.expr).max(Same),
            Expr::SearchExpr(e) => self.opt(&e.expr).max(Same),
            Expr::StringMatchExpr(e) => self.opt(&e.expr).max(Same),
            Expr::SubqueryExpr(e) => self.seq(&e.body),
            // The type of an array that map returns depends on the results for
            // the elements of all of the arrays.
            Expr::MapCallExpr(_) => Differs,
            // So may iterate's, whose rounds run on the rows still changing.
            Expr::IterateCallExpr(_) => Differs,
            Expr::BadExpr(_) => Differs,
        }
    }

    /// The [`Batching`] of the arguments and filters of `aggs`.
    fn agg_args(&self, aggs: &[dag::Assignment]) -> Batching {
        aggs.iter()
            .map(|a| match &a.rhs {
                Some(dag::Expr::AggExpr(e)) => self.opt(&e.expr).max(self.opt(&e.filter)),
                e => self.opt(e),
            })
            .max()
            .unwrap_or(Exact)
    }

    fn call(&self, call: &dag::CallExpr) -> Batching {
        let args = call.args.iter().map(|e| self.expr(e)).max();
        let func = match self.defs.funcs.get(&call.tag).and_then(|&k| self.def(k)) {
            Some(func) => func,
            None if is_volatile(&call.tag) || declares_types(call) => Differs,
            None => Same,
        };
        args.map_or(func, |args| args.max(func))
    }

    fn elems(&self, elems: &[dag::VectorElem]) -> Batching {
        self.exprs(elems.iter().map(|elem| match elem {
            dag::VectorElem::Spread(s) => &s.expr,
            dag::VectorElem::VectorValue(v) => &v.expr,
        }))
        .max(Same)
    }

    /// The [`Batching`] of a query in an expression.
    fn seq(&self, seq: &dag::Seq) -> Batching {
        superdb_vector::stack::grow(|| seq.iter().map(|o| self.op(o)).max())
            .unwrap_or(Exact)
            .max(Same)
    }

    fn op(&self, o: &dag::Op) -> Batching {
        use dag::Op;
        let sort = |exprs: &[dag::SortExpr]| self.exprs(exprs.iter().map(|e| &e.key));
        let assignments = |list: &[dag::Assignment]| {
            // The left side may have an index expression.
            self.exprs(list.iter().flat_map(|a| [&a.lhs, &a.rhs]))
        };
        let paths = |paths: &[dag::Seq]| paths.iter().map(|s| self.seq(s)).max().unwrap_or(Exact);
        match o {
            Op::AggregateOp(o) => assignments(&o.keys).max(assignments(&o.aggs)),
            Op::CountOp(o) => self.opt(&o.expr),
            Op::DistinctOp(o) => self.opt(&o.expr),
            Op::DropOp(_) => Same,
            Op::FilterOp(o) => self.opt(&o.expr),
            Op::ForkOp(o) => paths(&o.paths),
            Op::HashJoinOp(o) => self.exprs([&o.left_key, &o.right_key]),
            Op::JoinOp(o) => self.opt(&o.cond),
            Op::MaterializedScan(o) => usize::try_from(o.tag)
                .ok()
                .and_then(|tag| self.def(self.defs.materialized + tag))
                .unwrap_or(Differs),
            Op::MergeOp(o) => sort(&o.exprs),
            Op::PutOp(o) => assignments(&o.args).max(Same),
            Op::RenameOp(o) => assignments(&o.args).max(Same),
            Op::ScatterOp(o) => paths(&o.paths),
            Op::SortOp(o) => sort(&o.exprs),
            Op::SwitchOp(o) => o
                .cases
                .iter()
                .map(|c| self.opt(&c.expr).max(self.seq(&c.path)))
                .max()
                .unwrap_or(Exact)
                .max(self.opt(&o.expr)),
            Op::TopOp(o) => sort(&o.exprs),
            Op::UnnestOp(o) => self.opt(&o.expr),
            Op::ValuesOp(o) => o.exprs.iter().map(|e| self.expr(e)).max().unwrap_or(Exact),
            Op::CombineOp(_)
            | Op::FuseOp(_)
            | Op::HeadOp(_)
            | Op::InferOp(_)
            | Op::PassOp(_)
            | Op::SkipOp(_)
            | Op::TailOp(_)
            | Op::UniqOp(_) => Exact,
            // The optimizer pushes only filters into scans.
            Op::FileScan(_)
            | Op::NullScan(_)
            | Op::ListerScan(_)
            | Op::SlicerOp(_)
            | Op::TableScan(_)
            | Op::SeqScan(_) => Exact,
            // The rest write something, send requests or read what they
            // or put may change.
            _ => Differs,
        }
    }
}

/// Whether a call of a built-in function may declare a named type.  If calls
/// give a name different types, the first call wins, so their order matters.
fn declares_types(call: &dag::CallExpr) -> bool {
    match call.tag.as_str() {
        "named_type" | "parse_sup" => true,
        "cast" => {
            !matches!(call.args.get(1), Some(dag::Expr::TypeExpr(_)))
                && !matches!(call.args.get(1), Some(dag::Expr::PrimitiveExpr(p)) if p.value.starts_with('<'))
        }
        _ => false,
    }
}

impl Builder {
    /// Go's `compileVamSubquery`.  A materialized (uncorrelated) subquery
    /// runs its body once, with no parent.  Any other subquery's body is
    /// evaluated a vector at a time, if it can be, or compiled with the
    /// subquery's input as its parent.
    pub(super) fn compile_subquery(&mut self, query: &dag::SubqueryExpr) -> Result<BoxEval> {
        if query.materialized {
            let exits = self.compile_seq(&query.body, Vec::new())?;
            let body = need(self.combine(exits))?;
            return Ok(Box::new(CachedSubquery::new(&self.rctx, body, query.sql)));
        }
        let mode = self.env.subquery_mode;
        if mode != SubqueryMode::Serial && self.is_steps(&query.body) {
            let (steps, ordered) = self.compile_steps(&query.body)?;
            let depth = self.udf_depths.values().copied().max().unwrap_or(1);
            let one_row = mode == SubqueryMode::OneRow || depth > BATCH_DEPTH;
            return Ok(Box::new(VectorSubquery::new(
                &self.rctx, query.sql, steps, ordered, depth, one_row,
            )));
        }
        let (mut subquery, input) = Subquery::new(&self.rctx, query.sql);
        let exits = self.compile_seq(&query.body, vec![Box::new(input)])?;
        subquery.set_body(self.combine(exits));
        Ok(Box::new(subquery))
    }

    /// Whether `seq`, the body of a correlated subquery, is made of
    /// operators that [`Builder::compile_steps`] compiles and gives the
    /// same results when evaluated on many input values at once.
    fn is_steps(&self, seq: &dag::Seq) -> bool {
        use dag::Op;
        seq.iter().all(|o| match o {
            Op::PassOp(_) | Op::FilterOp(_) | Op::ValuesOp(_) | Op::UnnestOp(_) => true,
            Op::PutOp(_) | Op::DropOp(_) | Op::RenameOp(_) => true,
            Op::AggregateOp(o) => {
                o.keys.is_empty() && !o.aggs.is_empty() && !o.partials_in && !o.partials_out
            }
            _ => false,
        }) && self.defs.batching().classifier().seq(seq) != Differs
    }

    /// Go's `compileVectorSubquery`.  Also returns whether the steps output
    /// just one vector for one input value, as an aggregation does, and not
    /// a Dynamic that may have empty vectors.
    fn compile_steps(&mut self, seq: &dag::Seq) -> Result<(Vec<Step>, bool)> {
        use dag::Op;
        let defs = self.defs.clone();
        let classifier = defs.batching().classifier();
        let mut batching = Exact;
        let mut ordered = false;
        let mut steps = Vec::with_capacity(seq.len());
        for o in seq {
            let args = match o {
                Op::AggregateOp(o) => batching.max(classifier.agg_args(&o.aggs)),
                _ => Exact,
            };
            // A filter doesn't change the vectors it passes.
            if !matches!(o, Op::FilterOp(_)) {
                let class = classifier.op(o);
                batching = batching.max(class);
                ordered = match o {
                    Op::AggregateOp(_) => true,
                    Op::ValuesOp(o) => ordered && o.exprs.len() == 1 && class == Exact,
                    Op::PassOp(_) => ordered,
                    _ => false,
                };
            }
            steps.push(match o {
                Op::PassOp(_) => continue,
                Op::FilterOp(o) => Step::Filter(self.compile_expr_opt(&o.expr)?),
                Op::ValuesOp(o) => Step::Values(self.compile_exprs(&o.exprs)?),
                Op::PutOp(o) => Step::Reshape(self.compile_put(o)?),
                Op::DropOp(o) => Step::Reshape(self.compile_drop(o)?),
                Op::RenameOp(o) => Step::Reshape(self.compile_rename(o)?),
                Op::UnnestOp(o) => {
                    let e = self.compile_expr_opt(&o.expr)?;
                    Step::Unnest(Unnester::new(&self.rctx, e, &o.field))
                }
                Op::AggregateOp(o) => {
                    Step::Aggregate(self.compile_segmented(&o.aggs, args == Exact)?)
                }
                o => unreachable!("is_steps allows {}", o.kind()),
            });
        }
        Ok((steps, ordered))
    }
}

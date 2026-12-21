//! An aggregate function call's evaluation (Go's
//! `runtime/expr/aggregator.go`).

use std::sync::Arc;

use superdb_vector::types::Type;
use superdb_vector::{Any, NoRip, NoneVec, Uint, add_no_rip, combine, pick};

use super::agg::Pattern;
use super::{BoxEval, Evaluator, Literal};
use crate::context::Context;
use crate::op::filter::bool_mask;

/// An aggregate function call: the function's pattern, its argument and
/// its filter clause (Go's `Aggregator`).
pub struct Aggregator {
    /// Makes the function's state for a set of groups.
    pub pattern: Pattern,
    /// The function's name.
    pub name: String,
    /// Whether the call has the distinct modifier.
    pub distinct: bool,
    expr: BoxEval,
    filter: Option<BoxEval>,
    /// Whether the function wants union and super vectors intact.
    pub no_rip: bool,
    /// Whether the function's result depends on the order of its values
    /// (see [`AggFunc::order_sensitive`](super::agg::AggFunc::order_sensitive)).
    pub order_sensitive: bool,
    /// Whether the values the filter drops are left out rather than made
    /// nones (see
    /// [`AggFunc::skips_filtered`](super::agg::AggFunc::skips_filtered)).
    pub skips_filtered: bool,
}

impl Aggregator {
    /// Go's `NewAggregator`.  A call without an argument (count()) counts
    /// each value, as if its argument were true.
    pub fn new(
        rctx: &Arc<Context>,
        name: &str,
        distinct: bool,
        expr: Option<BoxEval>,
        filter: Option<BoxEval>,
        pattern: Pattern,
    ) -> Aggregator {
        let f = pattern();
        let (no_rip, order_sensitive) = (f.no_rip(), f.order_sensitive());
        let skips_filtered = f.skips_filtered();
        let expr =
            expr.unwrap_or_else(|| Box::new(Literal::new(&rctx.sctx, superdb::Value::Bool(true))));
        Aggregator {
            pattern,
            name: name.to_string(),
            distinct,
            expr,
            filter,
            no_rip,
            order_sensitive,
            skips_filtered,
        }
    }

    /// Evaluates the argument on `this`, with a none for each value the
    /// filter clause drops (Go's `Eval`).
    pub fn eval(&mut self, this: &Any) -> Any {
        self.eval_with_drops(this).0
    }

    /// [`Aggregator::eval`], also returning, if the function
    /// [skips filtered values](Aggregator::skips_filtered) and the filter
    /// drops any, a vector with a 1 for each value it drops and a 0 for
    /// each it keeps, for the aggregate to leave the dropped values out.
    pub fn eval_with_drops(&mut self, this: &Any) -> (Any, Option<Any>) {
        let mut vec = self.expr.eval(this);
        let mut drops = None;
        if let Some(filter) = &mut self.filter {
            // Go notes that errors in the filter clause should be
            // propagated; like Go, this treats them as false.
            let index = bool_mask(&filter.eval(this));
            if index.len() != vec.len() as usize && self.skips_filtered {
                let mut mask = vec![1u64; vec.len() as usize];
                for &i in &index {
                    mask[i as usize] = 0;
                }
                drops = Some(Uint::new(Type::UINT8, mask).into());
            }
            if index.is_empty() {
                // Everything is filtered.
                return (NoneVec::new(vec.len()).into(), drops);
            }
            if index.len() != vec.len() as usize {
                let none: Any = NoneVec::new(vec.len() - index.len() as u32).into();
                vec = combine(&none, &index, pick(&vec, &index));
            }
        }
        if self.no_rip {
            vec = NoRip { any: vec }.into();
        }
        (vec, drops)
    }
}

/// An evaluator whose result isn't ripped by apply (Go's `NoRipEval`).
pub struct NoRipEval(pub BoxEval);

impl Evaluator for NoRipEval {
    fn eval(&mut self, this: &Any) -> Any {
        let vec = self.0.eval(this);
        add_no_rip(Some(&vec)).unwrap_or(vec)
    }
}

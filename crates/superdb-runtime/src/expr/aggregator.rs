//! An aggregate function call's evaluation (Go's
//! `runtime/expr/aggregator.go`).

use std::sync::Arc;

use superdb_vector::{Any, NoRip, NoneVec, add_no_rip, combine, pick};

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
        let no_rip = pattern().no_rip();
        let expr =
            expr.unwrap_or_else(|| Box::new(Literal::new(&rctx.sctx, superdb::Value::Bool(true))));
        Aggregator {
            pattern,
            name: name.to_string(),
            distinct,
            expr,
            filter,
            no_rip,
        }
    }

    /// Evaluates the argument on `this`, with a none for each value the
    /// filter clause drops (Go's `Eval`).
    pub fn eval(&mut self, this: &Any) -> Any {
        let mut vec = self.expr.eval(this);
        if let Some(filter) = &mut self.filter {
            // Go notes that errors in the filter clause should be
            // propagated; like Go, this treats them as false.
            let index = bool_mask(&filter.eval(this));
            if index.is_empty() {
                // Everything is filtered.
                return NoneVec::new(vec.len()).into();
            }
            if index.len() != vec.len() as usize {
                let none: Any = NoneVec::new(vec.len() - index.len() as u32).into();
                vec = combine(&none, &index, pick(&vec, &index));
            }
        }
        if self.no_rip {
            vec = NoRip { any: vec }.into();
        }
        vec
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

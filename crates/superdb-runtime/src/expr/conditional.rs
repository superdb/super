//! The conditional expression `predicate ? then : else`, which is also
//! how the DAG gives SQL's CASE (Go's `conditional` in
//! `runtime/expr/conditional.go`).

use std::sync::Arc;

use superdb_vector::{
    APPLY_RIP_UNIONS, Any, Error as ErrorVec, Kind, NoRip, bool_value, combine, pick, reverse_pick,
    under,
};

use super::{BoxEval, Evaluator, SuperDefuse, apply_all};
use crate::context::Context;

/// `predicate ? then : else` (Go's `conditional`).
pub struct Conditional {
    rctx: Arc<Context>,
    defuse: SuperDefuse,
    predicate: BoxEval,
    then_expr: BoxEval,
    else_expr: BoxEval,
}

impl Conditional {
    /// Go's `NewConditional`.
    pub fn new(
        rctx: &Arc<Context>,
        predicate: BoxEval,
        then_expr: BoxEval,
        else_expr: BoxEval,
    ) -> Conditional {
        Conditional {
            rctx: rctx.clone(),
            defuse: SuperDefuse::new(rctx),
            predicate,
            then_expr,
            else_expr,
        }
    }

    /// Go's `eval`: the result for a predicate vector of one type and
    /// the values of `this` at its slots.
    fn eval2(&mut self, pred: &Any, this: &Any) -> Any {
        match pred.kind() {
            Kind::Bool => {}
            Kind::Null => return self.else_expr.eval(this),
            Kind::Error => return pred.clone(),
            _ => {
                return ErrorVec::new_wrapped(
                    &self.rctx.sctx,
                    "?-operator: bool predicate required",
                    pred,
                )
                .into();
            }
        }
        let pred = under(pred);
        let else_index: Vec<u32> = match pred {
            Any::Const(_) => {
                return if bool_value(pred, 0) {
                    self.then_expr.eval(this)
                } else {
                    self.else_expr.eval(this)
                };
            }
            Any::Bool(b) => {
                if b.bits.is_zero() {
                    return self.else_expr.eval(this);
                }
                (0..b.bits.len()).filter(|&i| !b.is_set(i)).collect()
            }
            _ => (0..pred.len()).filter(|&i| !bool_value(pred, i)).collect(),
        };
        if else_index.is_empty() {
            return self.then_expr.eval(this);
        }
        if else_index.len() as u32 == this.len() {
            return self.else_expr.eval(this);
        }
        // Evaluate each expression on just the slots it's for.
        let then_vec = self.then_expr.eval(&reverse_pick(this, &else_index));
        let else_vec = self.else_expr.eval(&pick(this, &else_index));
        combine(&then_vec, &else_index, else_vec)
    }
}

impl Evaluator for Conditional {
    fn eval(&mut self, this: &Any) -> Any {
        let pred = self.predicate.eval(this);
        let pred = self.defuse.eval(&pred);
        let this = Any::from(NoRip { any: this.clone() });
        apply_all(
            APPLY_RIP_UNIONS,
            |vecs| self.eval2(&vecs[0], &vecs[1]),
            vec![pred, this],
        )
    }
}

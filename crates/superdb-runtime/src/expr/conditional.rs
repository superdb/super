//! The conditional expression `predicate ? then : else`, which is also
//! how the DAG gives SQL's CASE (Go's `conditional` in
//! `runtime/expr/conditional.go`).

use std::sync::Arc;

use superdb_vector::{
    APPLY_RIP_UNIONS, Any, Error as ErrorVec, Kind, NoRip, bool_value, combine, merge_same_types,
    pick, reverse_pick, under,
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
        // Two branches of one type make one vector of that type, not a
        // Dynamic of two: every operator downstream would otherwise rip the
        // Dynamic and stitch its result again, at each step.
        let same = !holds_dynamic(&then_vec)
            && !holds_dynamic(&else_vec)
            && then_vec.typ() == else_vec.typ();
        // float64 on both sides: the values are interleaved in one flat
        // vector directly.
        if same && then_vec.typ() == superdb_vector::types::Type::FLOAT64 {
            let n = this.len() as usize;
            let mut vals = Vec::with_capacity(n);
            let (mut t, mut e) = (0u32, 0usize);
            for i in 0..n as u32 {
                if e < else_index.len() && else_index[e] == i {
                    vals.push(superdb_vector::float_value(&else_vec, e as u32));
                    e += 1;
                } else {
                    vals.push(superdb_vector::float_value(&then_vec, t));
                    t += 1;
                }
            }
            return superdb_vector::Float::new(superdb_vector::types::Type::FLOAT64, vals).into();
        }
        let out = combine(&then_vec, &else_index, else_vec);
        if same { merge_same_types(&out) } else { out }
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

/// Whether the vector is a Dynamic, under any wrapper (typ() panics on one).
fn holds_dynamic(vec: &Any) -> bool {
    let mut v = vec;
    loop {
        v = match v {
            Any::Dynamic(_) => return true,
            Any::Named(x) => &x.any,
            Any::Const(x) => &x.any,
            Any::Dict(x) => &x.any,
            Any::View(x) => &x.any,
            Any::NoRip(x) => &x.any,
            Any::Control(x) => &x.any,
            Any::Labeled(x) => match x.any.as_ref() {
                Some(a) => a,
                None => return true,
            },
            _ => return false,
        }
    }
}

//! The logical operators (Go's `And`, `Or` and `Not` in
//! `runtime/expr/logic.go`).  Go's `In` and `PredicateWalk`, in the same
//! file, are in [`super::inexpr`] and [`super::predicatewalk`].

use std::sync::Arc;

use superdb_vector::bitvec;
use superdb_vector::{
    APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, Bool, Const, Error as ErrorVec, Kind, bool_value,
    combine as combine_vec, not, or, pick, reverse_pick, under,
};

use super::{BoxEval, CATCH_ALL, Evaluator, apply_all, catch_first};
use crate::context::Context;

/// Logical not (Go's `Not`).
pub struct Not {
    rctx: Arc<Context>,
    expr: BoxEval,
}

impl Not {
    /// Go's `NewLogicalNot`.
    pub fn new(rctx: &Arc<Context>, expr: BoxEval) -> Not {
        Not {
            rctx: rctx.clone(),
            expr,
        }
    }
}

impl Evaluator for Not {
    fn eval(&mut self, this: &Any) -> Any {
        let vec = self.expr.eval(this);
        let sctx = &self.rctx.sctx;
        eval_bool(
            sctx,
            |vecs| {
                if let Some(vec) = catch_first(sctx, CATCH_ALL, vecs, "'not' operator") {
                    return vec;
                }
                match &vecs[0] {
                    Any::Bool(b) => not(b).into(),
                    vec @ Any::Const(_) => Const::new_bool(!bool_value(vec, 0), vec.len()).into(),
                    // Go panics here, but any vector of kind bool
                    // negates by its values.
                    vec => not(&flatten_bool(vec)).into(),
                }
            },
            vec![vec],
        )
    }
}

/// Logical and (Go's `And`).
pub struct And {
    rctx: Arc<Context>,
    lhs: BoxEval,
    rhs: BoxEval,
}

impl And {
    /// Go's `NewLogicalAnd`.
    pub fn new(rctx: &Arc<Context>, lhs: BoxEval, rhs: BoxEval) -> And {
        And {
            rctx: rctx.clone(),
            lhs,
            rhs,
        }
    }
}

impl Evaluator for And {
    fn eval(&mut self, this: &Any) -> Any {
        let lhs = self.lhs.eval(this);
        // false and anything is false: evaluate rhs only on the other slots.
        let rhs = &mut self.rhs;
        short_circuit(&self.rctx.sctx, and, lhs, false, |vec| rhs.eval(vec), this)
    }
}

fn and(vecs: &[Any]) -> Any {
    let (lhs, rhs) = (&vecs[0], &vecs[1]);
    let (lk, rk) = (lhs.kind(), rhs.kind());
    if lk == Kind::Null {
        if rk == Kind::Null {
            return lhs.clone();
        }
        if rk == Kind::Error {
            return rhs.clone();
        }
        return and_with_null_or_error(rhs, lhs);
    }
    if rk == Kind::Null {
        if lk == Kind::Error {
            return lhs.clone();
        }
        return and_with_null_or_error(lhs, rhs);
    }
    if lk == Kind::Error {
        if rk == Kind::Error {
            return lhs.clone();
        }
        return and_with_null_or_error(rhs, lhs);
    }
    if rk == Kind::Error {
        return and_with_null_or_error(lhs, rhs);
    }
    let (bl, br) = (flatten_bool(lhs), flatten_bool(rhs));
    Bool::new(bitvec::and(&bl.bits, &br.bits)).into()
}

/// true and nullOrError = nullOrError; false and any = false.
fn and_with_null_or_error(bool_vec: &Any, null_or_error: &Any) -> Any {
    let index: Vec<u32> = (0..bool_vec.len())
        .filter(|&i| bool_value(bool_vec, i))
        .collect();
    combine(bool_vec, null_or_error, &index)
}

/// Go's `combine` in `logic.go`: `base` with the slots in `index` taken
/// from `overlay`.
fn combine(base: &Any, overlay: &Any, index: &[u32]) -> Any {
    if index.is_empty() {
        return base.clone();
    }
    if index.len() == overlay.len() as usize {
        return overlay.clone();
    }
    let base = reverse_pick(base, index);
    let overlay = pick(overlay, index);
    combine_vec(&base, index, overlay)
}

/// Logical or (Go's `Or`).
pub struct Or {
    rctx: Arc<Context>,
    lhs: BoxEval,
    rhs: BoxEval,
}

impl Or {
    /// Go's `NewLogicalOr`.
    pub fn new(rctx: &Arc<Context>, lhs: BoxEval, rhs: BoxEval) -> Or {
        Or {
            rctx: rctx.clone(),
            lhs,
            rhs,
        }
    }
}

impl Evaluator for Or {
    fn eval(&mut self, this: &Any) -> Any {
        let lhs = self.lhs.eval(this);
        // true or anything is true: evaluate rhs only on the other slots.
        let rhs = &mut self.rhs;
        short_circuit(
            &self.rctx.sctx,
            or_eval,
            lhs,
            true,
            |vec| rhs.eval(vec),
            this,
        )
    }
}

/// Evaluates `rhs` only on the slots of `this` where `lhs` is not the
/// Boolean `decided`, which alone determines the result of the operator
/// there (false for and, true for or).  Slots where `lhs` is null, an error
/// or not a Boolean take the full path, so the results don't change; only an
/// `rhs` with side effects would see the difference, as it no longer runs
/// there.
fn short_circuit(
    sctx: &superdb::Context,
    f: fn(&[Any]) -> Any,
    lhs: Any,
    decided: bool,
    mut rhs: impl FnMut(&Any) -> Any,
    this: &Any,
) -> Any {
    let index: Vec<u32> = match &lhs {
        Any::Bool(_) => (0..lhs.len())
            .filter(|&i| bool_value(&lhs, i) == decided)
            .collect(),
        Any::Const(c) => {
            if c.any.kind() == Kind::Bool && bool_value(&lhs, 0) == decided {
                // a plain bool, as the full path gives, even for a named bool
                return Const::new_bool(decided, lhs.len()).into();
            }
            Vec::new()
        }
        // e.g. the result of a previous short circuit with nulls or errors
        Any::Dynamic(d) => (0..d.len())
            .filter(|&i| {
                under(&d.values[d.tags[i as usize] as usize]).kind() == Kind::Bool
                    && bool_value(&lhs, i) == decided
            })
            .collect(),
        _ => Vec::new(),
    };
    let n = index.len();
    if n == 0 {
        let r = rhs(this);
        return eval_bool(sctx, f, vec![lhs, r]);
    }
    if n == this.len() as usize {
        return Const::new_bool(decided, n as u32).into();
    }
    let r = rhs(&reverse_pick(this, &index));
    let rest = eval_bool(sctx, f, vec![reverse_pick(&lhs, &index), r]);
    let out = combine_vec(&rest, &index, Const::new_bool(decided, n as u32).into());
    if rest.kind() == Kind::Bool {
        // keep a plain bool vector, so that an enclosing and/or short-circuits too
        return flatten_bool(&out).into();
    }
    out
}

/// Go's `EvalOr`.
pub fn eval_or(sctx: &superdb::Context, lhs: Any, rhs: Any) -> Any {
    eval_bool(sctx, or_eval, vec![lhs, rhs])
}

fn or_eval(vecs: &[Any]) -> Any {
    let (lhs, rhs) = (&vecs[0], &vecs[1]);
    let (lk, rk) = (lhs.kind(), rhs.kind());
    if lk == Kind::Null {
        if rk == Kind::Null || rk == Kind::Error {
            return lhs.clone();
        }
        return or_with_null_or_error(rhs, lhs);
    }
    if rk == Kind::Null {
        if lk == Kind::Error {
            return rhs.clone();
        }
        return or_with_null_or_error(lhs, rhs);
    }
    if lk == Kind::Error {
        if rk == Kind::Error {
            return lhs.clone();
        }
        return or_with_null_or_error(rhs, lhs);
    }
    if rk == Kind::Error {
        return or_with_null_or_error(lhs, rhs);
    }
    or(&flatten_bool(lhs), &flatten_bool(rhs)).into()
}

/// false or nullOrError = nullOrError; true or any = true.
fn or_with_null_or_error(bool_vec: &Any, null_or_error: &Any) -> Any {
    let index: Vec<u32> = (0..bool_vec.len())
        .filter(|&i| !bool_value(bool_vec, i))
        .collect();
    combine(bool_vec, null_or_error, &index)
}

/// Go's `evalBool`: applies `f` to `vecs` with each value that isn't a
/// Boolean, null or error replaced by a "not type bool" error.
fn eval_bool(sctx: &superdb::Context, mut f: impl FnMut(&[Any]) -> Any, vecs: Vec<Any>) -> Any {
    apply_all(
        APPLY_RIP_UNIONS | APPLY_RIP_SUPERS,
        |vecs| {
            let vecs: Vec<Any> = vecs
                .iter()
                .map(|vec| {
                    let vec = under(vec);
                    match vec.kind() {
                        Kind::Bool | Kind::Null | Kind::Error => vec.clone(),
                        _ => ErrorVec::new_wrapped(sctx, "not type bool", vec).into(),
                    }
                })
                .collect();
            f(&vecs)
        },
        vecs,
    )
}

/// Go's `FlattenBool`: the values of `vec`, a vector of Booleans or
/// nulls, as a [`Bool`], with null and non-Boolean values false.
pub fn flatten_bool(vec: &Any) -> Bool {
    match vec {
        Any::Bool(b) => (**b).clone(),
        Any::Null(_) => Bool::new_false(vec.len()),
        Any::Const(c) if c.any.kind() != Kind::Bool => Bool::new_false(vec.len()),
        Any::Dynamic(d) => {
            let mut out = Bool::new_false(d.len());
            for i in 0..d.len() {
                if d.values[d.tags[i as usize] as usize].kind() == Kind::Bool && bool_value(vec, i)
                {
                    out.bits.set(i);
                }
            }
            out
        }
        // Go panics on other vectors.  Any other vector of kind bool
        // (a const, view or dict) flattens by its values, and anything
        // else is all false, as for a null.
        vec if vec.kind() == Kind::Bool => {
            let mut out = Bool::new_false(vec.len());
            for i in 0..vec.len() {
                if bool_value(vec, i) {
                    out.bits.set(i);
                }
            }
            out
        }
        vec => Bool::new_false(vec.len()),
    }
}

//! The `map` function (Go's `runtime/expr/mapcall.go`).

use std::sync::Arc;

use superdb_vector::{
    APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, Array, Error as ErrorVec, pick, under,
    unwrap_view_or_const,
};

use super::listexpr::merge_into_one;
use super::{BoxEval, CATCH_ALL, Evaluator, apply_all, catch_first};
use crate::context::Context;

/// `map(e, f)`, which applies the function `f` to each element of the
/// array or set `e` (Go's `mapCall`).  `lambda` is a call of `f` on
/// `this`, which is evaluated on the elements of all the values of `e` at
/// once.  Elements whose results differ in type make a union element
/// type.
pub struct MapCall {
    rctx: Arc<Context>,
    expr: BoxEval,
    lambda: BoxEval,
}

impl MapCall {
    /// Go's `NewMapCall`.
    pub fn new(rctx: &Arc<Context>, expr: BoxEval, lambda: BoxEval) -> MapCall {
        MapCall {
            rctx: rctx.clone(),
            expr,
            lambda,
        }
    }

    /// Go's `mapCall.eval`, on a vector of one type.
    fn eval_one(&mut self, vecs: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, vecs, "map") {
            return vec;
        }
        let (vec, index) = unwrap_view_or_const(under(&vecs[0]));
        let (offsets, values) = match vec {
            Any::Array(a) => (&a.offsets, &a.values),
            Any::Set(s) => (&s.offsets, &s.values),
            _ => {
                return ErrorVec::new_wrapped(sctx, "map: expected array or set value", &vecs[0])
                    .into();
            }
        };
        let mut inner = self.lambda.eval(values);
        if let Any::Dynamic(d) = &inner {
            inner = merge_into_one(sctx, d.tags.clone(), d.values.clone());
        }
        let out: Any = match vec {
            Any::Array(_) => {
                let typ = sctx.lookup_type_array(&inner.typ());
                Array::new(typ, offsets.clone(), inner).into()
            }
            _ => {
                let typ = sctx.lookup_type_set(&inner.typ());
                superdb_vector::normalize_set(typ, offsets.clone(), inner).into()
            }
        };
        match index {
            Some(index) => pick(&out, &index),
            None => out,
        }
    }
}

impl Evaluator for MapCall {
    fn eval(&mut self, this: &Any) -> Any {
        let vec = self.expr.eval(this);
        apply_all(
            APPLY_RIP_UNIONS | APPLY_RIP_SUPERS,
            |vecs| self.eval_one(vecs),
            vec![vec],
        )
    }
}

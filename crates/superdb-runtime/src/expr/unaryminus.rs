//! Unary minus (Go's `runtime/expr/unaryminus.go`).

use std::sync::Arc;

use superdb_vector::types::Type;
use superdb_vector::{
    APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, Const, Dict, Error as ErrorVec, Float, Int, Kind,
    View, combine, flatten_view, float_value, int_value, is_dynamic, pick, under,
};

use super::cast;
use super::coerce::{is_float, is_number, is_unsigned};
use super::{BoxEval, CATCH_ALL, Evaluator, apply_all, catch_first};
use crate::context::Context;

/// Unary minus (Go's `unaryMinus`).
pub struct UnaryMinus {
    rctx: Arc<Context>,
    expr: BoxEval,
}

impl UnaryMinus {
    /// Go's `NewUnaryMinus`.
    pub fn new(rctx: &Arc<Context>, expr: BoxEval) -> UnaryMinus {
        UnaryMinus {
            rctx: rctx.clone(),
            expr,
        }
    }

    fn sctx(&self) -> &superdb::Context {
        &self.rctx.sctx
    }

    /// Go's `eval`: negates a vector of one type.
    fn eval1(&self, vecs: &[Any]) -> Any {
        if let Some(vec) = catch_first(self.sctx(), CATCH_ALL, vecs, "unary '-'") {
            return vec;
        }
        let vec = under(&vecs[0]).clone();
        let typ = vec.typ();
        let id = typ.id();
        if !is_number(id) {
            return ErrorVec::new_wrapped(
                self.sctx(),
                "type incompatible with unary '-' operator",
                &vecs[0],
            )
            .into();
        }
        if is_unsigned(id) {
            // Negate as the signed type of the same width.
            let signed = if typ == Type::UINT8 {
                Type::INT8
            } else if typ == Type::UINT16 {
                Type::INT16
            } else if typ == Type::UINT32 {
                Type::INT32
            } else {
                Type::INT64
            };
            let cast = cast::to(&self.rctx, &vec, &signed);
            if cast.kind() == Kind::Error || is_dynamic(&cast) {
                // Some values don't fit the signed type, leaving errors
                // in their slots, which stay.  (Go panics.)
                return apply_all(
                    APPLY_RIP_UNIONS,
                    |vecs| {
                        if vecs[0].kind() == Kind::Error {
                            return vecs[0].clone();
                        }
                        self.eval1(vecs)
                    },
                    vec![cast],
                );
            }
            return self.eval1(&[cast]);
        }
        match convert(&vec) {
            Some(out) => out,
            // A value is the minimum of its type, whose negation
            // overflows.
            None => self.slow_path(&vec),
        }
    }

    /// Go's `slowPath`: negates the integers of `vec`, with an error for
    /// each that's the minimum of its type.
    fn slow_path(&self, vec: &Any) -> Any {
        let typ = vec.typ();
        let min = min_int(&typ);
        let mut ints = Vec::new();
        let mut errs = Vec::new();
        for i in 0..vec.len() {
            let v = int_value(vec, i);
            if v == min {
                errs.push(i);
            } else {
                ints.push(-v);
            }
        }
        let out: Any = Int::new(typ, ints).into();
        let err = ErrorVec::new_wrapped(self.sctx(), "unary '-' underflow", &pick(vec, &errs));
        combine(&out, &errs, err.into())
    }
}

impl Evaluator for UnaryMinus {
    fn eval(&mut self, this: &Any) -> Any {
        let vec = self.expr.eval(this);
        apply_all(
            APPLY_RIP_UNIONS | APPLY_RIP_SUPERS,
            |vecs| self.eval1(vecs),
            vec![vec],
        )
    }
}

/// Go's `convert`: the negation of the signed integers or floats of
/// `vec`, or `None` if an integer is the minimum of its type.
fn convert(vec: &Any) -> Option<Any> {
    Some(match vec {
        Any::Const(_) => {
            let typ = vec.typ();
            if is_float(typ.id()) {
                return Some(Const::new_float(typ, -float_value(vec, 0), vec.len()).into());
            }
            let v = int_value(vec, 0);
            if v == min_int(&typ) {
                return None;
            }
            Const::new_int(typ, -v, vec.len()).into()
        }
        Any::Dict(d) => Dict::new(convert(&d.any)?, d.index.clone(), d.counts.clone()).into(),
        Any::View(v) => match flatten_view(v) {
            Some(flat) => convert(&flat)?,
            None => View::new(convert(&v.any)?, v.index.clone()).into(),
        },
        Any::Int(v) => {
            let min = min_int(&v.typ);
            let mut out = Vec::with_capacity(v.values.len());
            for &x in &v.values {
                if x == min {
                    return None;
                }
                out.push(-x);
            }
            Int::new(v.typ.clone(), out).into()
        }
        Any::Float(v) => Float::new(v.typ.clone(), v.values.iter().map(|x| -x).collect()).into(),
        vec => panic!("unary minus of {}", vec.go_type()),
    })
}

/// Go's `minInt`: the minimum of a signed integer type (int64's for a
/// duration or time).
fn min_int(typ: &Type) -> i64 {
    if *typ == Type::INT8 {
        i8::MIN as i64
    } else if *typ == Type::INT16 {
        i16::MIN as i64
    } else if *typ == Type::INT32 {
        i32::MIN as i64
    } else {
        i64::MIN
    }
}

#[cfg(test)]
mod tests {
    use superdb_vector::{Named, Uint};

    use super::*;
    use crate::expr::function::math::testing::{rctx, sup};

    fn negate(rctx: &Arc<Context>, vec: impl Into<Any>, index: &[u32]) -> Vec<String> {
        let view: Any = View::new(vec.into(), index.to_vec()).into();
        sup(&UnaryMinus::new(rctx, Box::new(crate::expr::This)).eval(&view))
    }

    #[test]
    fn views() {
        let r = rctx();
        let floats = Float::new(Type::FLOAT64, vec![1.5, 2.5, -3.5]);
        assert_eq!(
            negate(&r, floats.clone(), &[2, 0, 0]),
            ["3.5", "-1.5", "-1.5"]
        );
        assert!(negate(&r, floats.clone(), &[]).is_empty());
        // Only the viewed slots are computed, not the vector under the view.
        let out = convert(&View::new(floats.clone().into(), vec![1, 1]).into());
        assert!(matches!(out, Some(Any::Float(v)) if v.len() == 2));
        let uints = Uint::new(Type::UINT8, vec![1, 2]);
        assert_eq!(negate(&r, uints, &[1, 1]), ["-2::int8", "-2::int8"]);
        let foo = r.sctx.lookup_type_named("foo", &Type::FLOAT64).unwrap();
        let view = View::new(floats.into(), vec![1, 1]);
        let named = Named::new(foo, view.into()).into();
        let out = UnaryMinus::new(&r, Box::new(crate::expr::This)).eval(&named);
        assert_eq!(sup(&out), ["-2.5", "-2.5"]);
    }

    /// The minimum of a type is an error only where it's viewed.
    #[test]
    fn views_of_minimum() {
        let r = rctx();
        for (typ, min, suffix) in [
            (Type::INT8, i8::MIN.into(), "::int8"),
            (Type::INT16, i16::MIN.into(), "::int16"),
            (Type::INT32, i32::MIN.into(), "::int32"),
            (Type::INT64, i64::MIN, ""),
        ] {
            let ints = Int::new(typ, vec![1, min, 3]);
            assert_eq!(
                negate(&r, ints.clone(), &[2, 0, 2]),
                ["-3", "-1", "-3"].map(|s| format!("{s}{suffix}"))
            );
            assert!(negate(&r, ints.clone(), &[]).is_empty());
            let err = format!("error({{message:\"unary '-' underflow\",on:{min}{suffix}}})");
            assert_eq!(
                negate(&r, ints, &[1, 0, 1]),
                [err.clone(), format!("-1{suffix}"), err]
            );
        }
    }
}

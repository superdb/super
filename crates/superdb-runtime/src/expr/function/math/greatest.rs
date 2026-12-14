//! `greatest` and `least`, which Go implements as `samFunc` wrappers (in
//! `runtime/expr/function/function.go`) of the sam package's reducer
//! (`runtime/sam/expr/function/math.go`) with `anymath.Max` and
//! `anymath.Min`.
//!
//! Go calls the reducer on each row's values.  Here each argument is a
//! vector of one type (`Call` rips unions and dynamics), so the checks
//! of the reducer, which depend only on the types, are made once per
//! call and the values are reduced row by row.

use std::sync::Arc;

use superdb_vector::types::Type;
use superdb_vector::{
    Any, Combiner, Error as ErrorVec, Float, Int, Kind, Null, Uint, float_value, int_value,
    uint_value, under,
};

use crate::context::Context;
use crate::expr::coerce::{is_float, is_number, is_signed, is_unsigned};
use crate::expr::function::Function;
use crate::expr::unsupported;

/// Go's `reducer`.
pub struct Reducer {
    rctx: Arc<Context>,
    name: &'static str,
    /// Whether this is `anymath.Max` (else `anymath.Min`).
    max: bool,
}

impl Reducer {
    pub(super) fn new(rctx: &Arc<Context>, name: &'static str, max: bool) -> Reducer {
        Reducer {
            rctx: rctx.clone(),
            name,
            max,
        }
    }

    fn float64(&self, a: f64, b: f64) -> f64 {
        if self.max { go_max(a, b) } else { go_min(a, b) }
    }
}

impl Function for Reducer {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        let args: Vec<&Any> = args.iter().map(under).collect();
        let n = args[0].len();
        if args.iter().any(|a| a.kind() == Kind::Null) {
            return Null::new(n).into();
        }
        if let Some(err) = args.iter().find(|a| a.kind() == Kind::Error) {
            return (*err).clone();
        }
        // If all arguments have the same underlying type, so does the
        // result.  Otherwise, it's float64 if any argument is a float,
        // int64 if any is signed, and uint64 if all are unsigned.
        let mut typ = Some(args[0].typ());
        let (mut float, mut signed) = (false, false);
        for val in &args {
            let id = val.typ().id();
            if !is_number(id) {
                let msg = format!("{}: not a number", self.name);
                return ErrorVec::new_wrapped(sctx, &msg, val).into();
            }
            if !matches!(val.kind(), Kind::Int | Kind::Uint | Kind::Float) {
                let what = format!("{} of type {}", self.name, val.typ());
                return unsupported(&self.rctx, &what, n);
            }
            if typ.as_ref().is_some_and(|t| *t != val.typ()) {
                typ = None;
            }
            float = float || is_float(id);
            signed = signed || is_signed(id);
        }
        if float {
            let typ = typ.unwrap_or(Type::FLOAT64);
            let vals = (0..n)
                .map(|i| {
                    let first = to_float64(args[0], i);
                    args[1..]
                        .iter()
                        .fold(first, |r, val| self.float64(r, to_float64(val, i)))
                })
                .collect();
            return Float::new(typ, vals).into();
        }
        if signed {
            let typ = typ.unwrap_or(Type::INT64);
            let init = if self.max { i64::MIN } else { i64::MAX };
            let mut vals = Vec::with_capacity(n as usize);
            // The rows of each argument too large for int64.
            let mut overflows: Vec<Vec<u32>> = vec![Vec::new(); args.len()];
            'rows: for i in 0..n {
                let mut result = init;
                for (j, val) in args.iter().enumerate() {
                    let v = if is_unsigned(val.typ().id()) {
                        match i64::try_from(uint_value(val, i)) {
                            Ok(v) => v,
                            Err(_) => {
                                overflows[j].push(i);
                                continue 'rows;
                            }
                        }
                    } else {
                        int_value(val, i)
                    };
                    result = if self.max {
                        result.max(v)
                    } else {
                        result.min(v)
                    };
                }
                vals.push(result);
            }
            let mut b = Combiner::new(Int::new(typ, vals).into());
            let msg = format!(
                "{}: integer overflow: uint64 value too large for int64",
                self.name
            );
            for (j, rows) in overflows.into_iter().enumerate() {
                b.wrapped_error(sctx, rows, &msg, args[j]);
            }
            return b.result();
        }
        let typ = typ.unwrap_or(Type::UINT64);
        let vals = (0..n)
            .map(|i| {
                let first = uint_value(args[0], i);
                args[1..].iter().fold(first, |r, val| {
                    let v = uint_value(val, i);
                    if self.max { r.max(v) } else { r.min(v) }
                })
            })
            .collect();
        Uint::new(typ, vals).into()
    }
}

/// Go's `toFloat64` in the sam package's `math.go`.
fn to_float64(val: &Any, slot: u32) -> f64 {
    let id = val.typ().id();
    if is_float(id) {
        float_value(val, slot)
    } else if is_signed(id) {
        int_value(val, slot) as f64
    } else {
        uint_value(val, slot) as f64
    }
}

/// Go's builtin `max` for floats: NaN if either is NaN, and +0 is
/// greater than -0.
fn go_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        return f64::NAN;
    }
    if a == 0.0 && b == 0.0 {
        return if a.is_sign_negative() { b } else { a };
    }
    if a > b { a } else { b }
}

/// Go's builtin `min` for floats: NaN if either is NaN, and -0 is less
/// than +0.
fn go_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        return f64::NAN;
    }
    if a == 0.0 && b == 0.0 {
        return if a.is_sign_negative() { a } else { b };
    }
    if a < b { a } else { b }
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::{go_max, go_min};

    #[test]
    fn min_max() {
        assert!(go_max(f64::NAN, 1.0).is_nan());
        assert!(go_min(1.0, f64::NAN).is_nan());
        assert!(go_max(-0.0, 0.0).is_sign_positive());
        assert!(go_max(0.0, -0.0).is_sign_positive());
        assert!(go_min(0.0, -0.0).is_sign_negative());
        assert!(go_min(-0.0, 0.0).is_sign_negative());
    }

    #[test]
    fn greatest_least() {
        let r = rctx();
        let a = vec_of(&r, &["1", "1::uint8", "1.5::float32", "1h"]);
        let b = vec_of(&r, &["2", "2::uint16", "0.5::float32", "2"]);
        assert_eq!(
            call(&r, "greatest", vec![a.clone(), b.clone()]),
            ["2", "2::uint64", "1.5::float32", "3600000000000"]
        );
        assert_eq!(
            call(&r, "least", vec![a.clone(), b.clone()]),
            ["1", "1::uint64", "0.5::float32", "2"]
        );
        let c = vec_of(
            &r,
            &[
                "18446744073709551615::uint64",
                "3::uint64",
                "1::uint64",
                "1::uint64",
            ],
        );
        assert_eq!(
            call(&r, "greatest", vec![a.clone(), c])[..2],
            [
                "error({message:\"greatest: integer overflow: uint64 value too large for int64\",on:18446744073709551615::uint64})",
                "3::uint64"
            ]
        );
        let d = vec_of(&r, &["null", "error(1)", "\"x\"", "NaN"]);
        assert_eq!(
            call(&r, "greatest", vec![a, d]),
            [
                "null",
                "error(1)",
                "error({message:\"greatest: not a number\",on:\"x\"})",
                "NaN"
            ]
        );
    }
}

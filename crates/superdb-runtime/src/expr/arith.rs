//! The arithmetic operators `+ - * / %` (Go's `runtime/expr/arith.go`,
//! `arithfuncs.go` and `coerceVals` in `coerce.go`).
//!
//! Go generates a function for each combination of operator, kind and
//! the forms (flat, dict, view, const) of the operands
//! (`genarithfuncs.go`).  Here one generic loop over the operands' values
//! ([`Nums`]) stands in for them, with the same results except for the Go
//! bugs this port fixes (see port/DIVERGENCES.md, "arith"):
//!
//! * A result out of the range of a narrow integer type wraps around, as
//!   an int64 does, rather than leaving e.g. `128::int8`.
//! * A float16 or float32 result is rounded to its type, as a cast
//!   rounds it.
//! * A division or modulo by zero keeps the type of the other results
//!   (Go makes them int64 or uint64 when a slot of the vector divides by
//!   zero).
//! * An operand that can't be cast to the type both operands are promoted
//!   to (e.g., `255::uint8` to int8) gives the cast's error at its slot
//!   (Go panics).

use std::sync::Arc;

use superdb_vector::types::{Primitive, Type};
use superdb_vector::{
    APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, ARITH_ADD, ARITH_DIV, ARITH_MOD, ARITH_MUL, ARITH_SUB, Any,
    Const, Error as ErrorVec, Float, Int, Kind, Uint, arith_op_from_string, combine, float_value,
    int_value, is_dynamic, uint_value, under,
};

use super::cast::{self, adjust_float_precision};
use super::coerce::{ERR_INCOMPATIBLE_TYPES, int_bits, is_number, promote, uint_bits};
use super::{BoxEval, CATCH_ALL, Evaluator, apply_all, catch_first};
use crate::context::Context;

/// An arithmetic operator (Go's `Arith`).
pub struct Arith {
    rctx: Arc<Context>,
    op: String,
    op_code: i32,
    lhs: BoxEval,
    rhs: BoxEval,
}

impl Arith {
    /// Go's `NewArith`.  `op` must be one of `+ - * / %`.
    pub fn new(rctx: &Arc<Context>, op: &str, lhs: BoxEval, rhs: BoxEval) -> Arith {
        Arith {
            rctx: rctx.clone(),
            op: op.to_string(),
            op_code: arith_op_from_string(op),
            lhs,
            rhs,
        }
    }

    fn sctx(&self) -> &superdb::Context {
        &self.rctx.sctx
    }

    /// Go's `eval`: the operator on vectors of one type each.
    fn eval2(&mut self, vecs: &[Any]) -> Any {
        // Fast path: two float64 or two int64 operands (flat, or a
        // constant, view or dictionary of flat values) have nothing to
        // catch, unwrap or coerce.
        if let (Some(a), Some(b)) = (plain_number_type(&vecs[0]), plain_number_type(&vecs[1]))
            && a == b
        {
            return self.eval_coerced(&vecs[0], &vecs[1], false);
        }
        if let Some(vec) = catch_first(self.sctx(), CATCH_ALL, vecs, &self.op) {
            return vec;
        }
        let lhs = under(&vecs[0]).clone();
        let rhs = under(&vecs[1]).clone();
        // The difference of two timestamps is a duration.
        let time_diff = self.op_code == ARITH_SUB
            && lhs.typ() == Type::TIMESTAMP
            && rhs.typ() == Type::TIMESTAMP;
        let (lhs, rhs) = match coerce_vals(&self.rctx, &lhs, &rhs) {
            Ok(vecs) => vecs,
            Err(err) => return err,
        };
        if lhs.kind() == Kind::Error
            || rhs.kind() == Kind::Error
            || is_dynamic(&lhs)
            || is_dynamic(&rhs)
        {
            // Some values couldn't be cast to the promoted type, leaving
            // a Dynamic of values and errors (or an error vector), so
            // give each failed value's error in its slot.  (Go panics.)
            return apply_all(
                APPLY_RIP_UNIONS,
                |vecs| {
                    if vecs[0].kind() == Kind::Error {
                        return vecs[0].clone();
                    }
                    if vecs[1].kind() == Kind::Error {
                        return vecs[1].clone();
                    }
                    self.eval_coerced(&vecs[0], &vecs[1], time_diff)
                },
                vec![lhs, rhs],
            );
        }
        self.eval_coerced(&lhs, &rhs, time_diff)
    }

    /// The operator on `lhs` and `rhs`, which have the same type.
    fn eval_coerced(&self, lhs: &Any, rhs: &Any, time_diff: bool) -> Any {
        let typ = lhs.typ();
        let kind = lhs.kind();
        let out = match kind {
            Kind::Int => {
                let bits = int_bits(&typ).unwrap_or(64);
                self.eval_ints(lhs, rhs, bits)
            }
            Kind::Uint => {
                let bits = uint_bits(&typ).unwrap_or(64);
                self.eval_uints(lhs, rhs, bits)
            }
            Kind::Float if self.op_code != ARITH_MOD => self.eval_floats(lhs, rhs, &typ),
            _ => return self.incompatible_error(lhs),
        };
        let Some((out, errs)) = out else {
            return self.incompatible_error(lhs);
        };
        let n = lhs.len();
        let typ = if time_diff { Type::DURATION } else { typ };
        let out = match out {
            Out::Const(v) => {
                return match v {
                    Num::Int(v) => Const::new_int(typ, v, n).into(),
                    Num::Uint(v) => Const::new_uint(typ, v, n).into(),
                    Num::Float(v) => Const::new_float(typ, v, n).into(),
                };
            }
            Out::Int(vals) => Int::new(typ, vals).into(),
            Out::Uint(vals) => Uint::new(typ, vals).into(),
            Out::Float(vals) => Float::new(typ, vals).into(),
        };
        if errs.is_empty() {
            return out;
        }
        let err: Any =
            ErrorVec::new_string(self.sctx(), "divide by zero", errs.len() as u32).into();
        if errs.len() as u32 == n {
            return err;
        }
        combine(&out, &errs, err)
    }

    /// The operator on vectors of signed integers (including durations
    /// and times) whose type has `bits` bits.
    fn eval_ints(&self, lhs: &Any, rhs: &Any, bits: u32) -> Option<(Out, Vec<u32>)> {
        let (l, r) = (Nums::<i64>::of(lhs)?, Nums::of(rhs)?);
        // Wrap a result to the width of its type, as Go does for int64.
        let wrap = move |v: i64| -> i64 {
            match bits {
                8 => v as i8 as i64,
                16 => v as i16 as i64,
                32 => v as i32 as i64,
                _ => v,
            }
        };
        // Operators that never fail: one monomorphized loop each.
        let total = match self.op_code {
            ARITH_ADD => Some(apply_total(lhs.len(), &l, &r, |a, b| {
                wrap(a.wrapping_add(b))
            })),
            ARITH_SUB => Some(apply_total(lhs.len(), &l, &r, |a, b| {
                wrap(a.wrapping_sub(b))
            })),
            ARITH_MUL => Some(apply_total(lhs.len(), &l, &r, |a, b| {
                wrap(a.wrapping_mul(b))
            })),
            _ => None,
        };
        if let Some(out) = total {
            return Some((out.map(Out::Int, |v| Out::Const(Num::Int(v))), Vec::new()));
        }
        let f: fn(i64, i64) -> Option<i64> = match self.op_code {
            // Go's i64::MIN / -1 is i64::MIN, and i64::MIN % -1 is 0, as
            // the wrapping operations give.
            ARITH_DIV => |a, b| (b != 0).then(|| a.wrapping_div(b)),
            ARITH_MOD => |a, b| (b != 0).then(|| a.wrapping_rem(b)),
            _ => return None,
        };
        let (out, errs) = apply_op(lhs.len(), &l, &r, |a, b| f(a, b).map(wrap));
        Some((out.map(Out::Int, |v| Out::Const(Num::Int(v))), errs))
    }

    /// The operator on vectors of unsigned integers whose type has `bits`
    /// bits.
    fn eval_uints(&self, lhs: &Any, rhs: &Any, bits: u32) -> Option<(Out, Vec<u32>)> {
        let (l, r) = (Nums::<u64>::of(lhs)?, Nums::of(rhs)?);
        let wrap = move |v: u64| -> u64 {
            match bits {
                8 => v as u8 as u64,
                16 => v as u16 as u64,
                32 => v as u32 as u64,
                _ => v,
            }
        };
        let f: fn(u64, u64) -> Option<u64> = match self.op_code {
            ARITH_ADD => |a, b| Some(a.wrapping_add(b)),
            ARITH_SUB => |a, b| Some(a.wrapping_sub(b)),
            ARITH_MUL => |a, b| Some(a.wrapping_mul(b)),
            ARITH_DIV => |a, b| a.checked_div(b),
            ARITH_MOD => |a, b| a.checked_rem(b),
            _ => return None,
        };
        let (out, errs) = apply_op(lhs.len(), &l, &r, |a, b| f(a, b).map(wrap));
        Some((out.map(Out::Uint, |v| Out::Const(Num::Uint(v))), errs))
    }

    /// The operator (not `%`) on vectors of floats of type `typ`.
    fn eval_floats(&self, lhs: &Any, rhs: &Any, typ: &Type) -> Option<(Out, Vec<u32>)> {
        let (l, r) = (Nums::<f64>::of(lhs)?, Nums::of(rhs)?);
        // One monomorphized loop per operator (no call through a function
        // pointer per value): a float operator never fails.
        let n = lhs.len();
        let out = match self.op_code {
            ARITH_ADD => apply_total(n, &l, &r, |a, b| a + b),
            ARITH_SUB => apply_total(n, &l, &r, |a, b| a - b),
            ARITH_MUL => apply_total(n, &l, &r, |a, b| a * b),
            ARITH_DIV => apply_total(n, &l, &r, |a, b| a / b),
            _ => return None,
        };
        let errs: Vec<u32> = Vec::new();
        // Round a float16 or float32 result to its type, as a cast does.
        let id = typ.id();
        let out = out.map(
            |mut vals| {
                adjust_float_precision(&mut vals, id);
                Out::Float(vals)
            },
            |v| {
                let mut vals = [v];
                adjust_float_precision(&mut vals, id);
                Out::Const(Num::Float(vals[0]))
            },
        );
        Some((out, errs))
    }

    /// Go's `incompatibleError`.
    fn incompatible_error(&self, vec: &Any) -> Any {
        let msg = format!(
            "type {} incompatible with '{}' operator",
            superdb::sup::format_type(&vec.typ()),
            self.op
        );
        ErrorVec::new_string(self.sctx(), &msg, vec.len()).into()
    }
}

impl Evaluator for Arith {
    fn eval(&mut self, this: &Any) -> Any {
        let lhs = self.lhs.eval(this);
        let rhs = self.rhs.eval(this);
        // (the fast path of eval2, without building the operands' Vec)
        if let (Some(a), Some(b)) = (plain_number_type(&lhs), plain_number_type(&rhs))
            && a == b
        {
            return self.eval_coerced(&lhs, &rhs, false);
        }
        apply_all(
            APPLY_RIP_UNIONS | APPLY_RIP_SUPERS,
            |vecs| self.eval2(vecs),
            vec![lhs, rhs],
        )
    }
}

/// 0 for a vector of float64 values, 1 for int64 values (flat, or a
/// constant, view or dictionary of them), else `None`.
fn plain_number_type(vec: &Any) -> Option<u8> {
    match vec {
        Any::Float(f) if f.typ == Type::FLOAT64 => Some(0),
        Any::Int(i) if i.typ == Type::INT64 => Some(1),
        Any::Const(c) => plain_number_type(&c.any),
        Any::View(v) => plain_number_type(&v.any),
        Any::Dict(d) => plain_number_type(&d.any),
        _ => None,
    }
}

/// Go's `coerceVals`: `a` and `b`, which are of one type each, cast to
/// the type they're promoted to, or the error for types that can't be.
/// A value that can't be cast to the promoted type is an error in its
/// slot of the cast vector.
pub(crate) fn coerce_vals(rctx: &Context, a: &Any, b: &Any) -> Result<(Any, Any), Any> {
    let (atyp, btyp) = (a.typ(), b.typ());
    if atyp == btyp {
        return Ok((a.clone(), b.clone()));
    }
    let (aid, bid) = (atyp.id(), btyp.id());
    if !is_number(aid) || !is_number(bid) {
        return Err(ErrorVec::new_string(&rctx.sctx, ERR_INCOMPATIBLE_TYPES, a.len()).into());
    }
    let typ = Type::Primitive(Primitive::from_id(promote(aid, bid)).expect("a number type"));
    Ok((cast::to(rctx, a, &typ), cast::to(rctx, b, &typ)))
}

/// A number of one of the three kinds.
enum Num {
    Int(i64),
    Uint(u64),
    Float(f64),
}

/// The result of an operator: a vector of values, or one value for every
/// slot when both operands are constants.
enum Out {
    Const(Num),
    Int(Vec<i64>),
    Uint(Vec<u64>),
    Float(Vec<f64>),
}

/// The results of [`apply_op`]: a value for each slot, or one value when
/// both operands are constants.
enum Vals<T> {
    Each(Vec<T>),
    Const(T),
}

impl<T> Vals<T> {
    fn map<R>(self, each: impl FnOnce(Vec<T>) -> R, one: impl FnOnce(T) -> R) -> R {
        match self {
            Vals::Each(v) => each(v),
            Vals::Const(v) => one(v),
        }
    }
}

/// A number type of the vectors of one kind: i64 for [`Int`], u64 for
/// [`Uint`] and f64 for [`Float`].
trait Number: Copy {
    /// The values of `vec` if it's a flat vector of this kind.
    fn flat(vec: &Any) -> Option<&[Self]>;

    /// The value at `slot` of `vec`, a vector of this kind in any form
    /// (Go's `IntValue`, `UintValue` and `FloatValue`).
    fn value(vec: &Any, slot: u32) -> Self;
}

impl Number for i64 {
    fn flat(vec: &Any) -> Option<&[i64]> {
        match vec {
            Any::Int(v) => Some(&v.values),
            _ => None,
        }
    }

    fn value(vec: &Any, slot: u32) -> i64 {
        int_value(vec, slot)
    }
}

impl Number for u64 {
    fn flat(vec: &Any) -> Option<&[u64]> {
        match vec {
            Any::Uint(v) => Some(&v.values),
            _ => None,
        }
    }

    fn value(vec: &Any, slot: u32) -> u64 {
        uint_value(vec, slot)
    }
}

impl Number for f64 {
    fn flat(vec: &Any) -> Option<&[f64]> {
        match vec {
            Any::Float(v) => Some(&v.values),
            _ => None,
        }
    }

    fn value(vec: &Any, slot: u32) -> f64 {
        float_value(vec, slot)
    }
}

/// The values of an operand vector of numbers of one kind in one of the
/// forms Go's generated functions take: flat, dict, view or const.  (Go's
/// generated functions assume a dict or view holds a flat vector; a dict
/// or view of anything else reads its values one at a time, as `Other`.)
enum Nums<'a, T> {
    Flat(&'a [T]),
    Dict(&'a [T], &'a [u8]),
    View(&'a [T], &'a [u32]),
    Const(T),
    Other(Vec<T>),
}

impl<'a, T: Number> Nums<'a, T> {
    /// The values of `vec`, a vector of `T`'s kind, or `None` if `vec`
    /// isn't in one of the forms (Go's `FormOf`).
    fn of(vec: &'a Any) -> Option<Self> {
        let other = || Nums::Other((0..vec.len()).map(|i| T::value(vec, i)).collect());
        Some(match vec {
            Any::Const(_) => Nums::Const(T::value(vec, 0)),
            Any::Dict(d) => match T::flat(&d.any) {
                Some(vals) => Nums::Dict(vals, &d.index),
                None => other(),
            },
            Any::View(v) => match T::flat(&v.any) {
                Some(vals) => Nums::View(vals, &v.index),
                None => other(),
            },
            _ => Nums::Flat(T::flat(vec)?),
        })
    }

    /// The value at slot `k`.
    #[inline]
    fn get(&self, k: usize) -> T {
        match self {
            Nums::Flat(v) => v[k],
            Nums::Dict(v, index) => v[index[k] as usize],
            Nums::View(v, index) => v[index[k] as usize],
            Nums::Const(v) => *v,
            Nums::Other(v) => v[k],
        }
    }

    fn is_const(&self) -> bool {
        matches!(self, Nums::Const(_))
    }

    /// The values at slots 0..n, as one slice (gathered for a dict or view).
    fn dense(&self, n: usize) -> std::borrow::Cow<'_, [T]> {
        match self {
            Nums::Flat(v) => std::borrow::Cow::Borrowed(&v[..n]),
            Nums::Other(v) => std::borrow::Cow::Borrowed(&v[..n]),
            Nums::Dict(v, index) => index[..n].iter().map(|&i| v[i as usize]).collect(),
            Nums::View(v, index) => index[..n].iter().map(|&i| v[i as usize]).collect(),
            Nums::Const(v) => std::borrow::Cow::Owned(vec![*v; n]),
        }
    }
}

/// Applies `f`, which never fails, to the values of `l` and `r` at each of
/// `n` slots, with a plain loop over the slices of the common forms (flat
/// or const operands) that the compiler can vectorize.
fn apply_total<T: Number>(n: u32, l: &Nums<T>, r: &Nums<T>, f: impl Fn(T, T) -> T) -> Vals<T> {
    let n = n as usize;
    match (l, r) {
        (Nums::Const(a), Nums::Const(b)) => Vals::Const(f(*a, *b)),
        (Nums::Flat(a), Nums::Flat(b)) => {
            Vals::Each(a[..n].iter().zip(&b[..n]).map(|(&x, &y)| f(x, y)).collect())
        }
        (Nums::Flat(a), Nums::Const(b)) => {
            let b = *b;
            Vals::Each(a[..n].iter().map(|&x| f(x, b)).collect())
        }
        (Nums::Const(a), Nums::Flat(b)) => {
            let a = *a;
            Vals::Each(b[..n].iter().map(|&y| f(a, y)).collect())
        }
        // A dict or view operand: its values gathered once, then the same
        // plain loops.
        _ if l.is_const() => {
            let (a, b) = (l.get(0), r.dense(n));
            Vals::Each(b.iter().map(|&y| f(a, y)).collect())
        }
        _ if r.is_const() => {
            let (a, b) = (l.dense(n), r.get(0));
            Vals::Each(a.iter().map(|&x| f(x, b)).collect())
        }
        _ => {
            let (a, b) = (l.dense(n), r.dense(n));
            Vals::Each(a.iter().zip(b.iter()).map(|(&x, &y)| f(x, y)).collect())
        }
    }
}

/// Applies `f` to the values of `l` and `r` at each of `n` slots.  `f`
/// gives `None` for a division by zero, whose slots are returned too.
fn apply_op<T: Number>(
    n: u32,
    l: &Nums<T>,
    r: &Nums<T>,
    mut f: impl FnMut(T, T) -> Option<T>,
) -> (Vals<T>, Vec<u32>) {
    if l.is_const() && r.is_const() {
        return match f(l.get(0), r.get(0)) {
            Some(v) => (Vals::Const(v), Vec::new()),
            // Every slot divides by zero.
            None => (Vals::Each(Vec::new()), (0..n).collect()),
        };
    }
    let mut out = Vec::with_capacity(n as usize);
    let mut errs = Vec::new();
    for k in 0..n {
        match f(l.get(k as usize), r.get(k as usize)) {
            Some(v) => out.push(v),
            None => errs.push(k),
        }
    }
    (Vals::Each(out), errs)
}

#[cfg(test)]
mod tests {
    use superdb_vector::{Any, Dict, View};

    use super::Arith;
    use crate::expr::function::math::testing::{const_of, rctx, sup, vec_of};
    use crate::expr::{EvalFn, Evaluator, UnaryMinus};

    /// An evaluator that gives `vec` whatever `this` is.
    fn fixed(vec: &Any) -> Box<dyn Evaluator> {
        let vec = vec.clone();
        Box::new(EvalFn(move |_: &Any| vec.clone()))
    }

    /// The vector `vals[i]` for each `i` of `index` in every form: flat,
    /// a view and a dict, and a const if the values are all the same.
    fn forms(r: &std::sync::Arc<crate::Context>, vals: &[&str], index: &[u8]) -> Vec<Any> {
        let seq: Vec<&str> = index.iter().map(|&i| vals[i as usize]).collect();
        let flat = vec_of(r, &seq);
        let rev: Vec<&str> = seq.iter().rev().copied().collect();
        let n = seq.len() as u32;
        let view: Any = View::new(vec_of(r, &rev), (0..n).rev().collect()).into();
        let mut counts = vec![0; vals.len()];
        for &i in index {
            counts[i as usize] += 1;
        }
        let dict: Any = Dict::new(vec_of(r, vals), index.to_vec(), counts).into();
        let mut out = vec![flat, view, dict];
        if index.iter().all(|&i| i == index[0]) {
            out.push(const_of(r, vals[index[0] as usize], n));
        }
        out
    }

    /// Every form of each operand gives the same results as flat operands
    /// for every operator, for each kind of number.
    #[test]
    fn forms_agree() {
        let r = rctx();
        let cases: &[(&[&str], &[&str])] = &[
            (
                &["7", "-9223372036854775808", "0", "9223372036854775807"],
                &["-1", "0", "3", "2"],
            ),
            (
                &["127::int8", "-128::int8", "5::int8"],
                &["1::int8", "0::int8", "-1::int8"],
            ),
            (
                &["255::uint8", "7::uint8", "0::uint8"],
                &["2::uint8", "0::uint8", "9::uint8"],
            ),
            (
                &["18446744073709551615", "7::uint64"],
                &["0::uint64", "2::uint64"],
            ),
            (&["1.5", "-0.", "NaN"], &["0.", "+Inf", "-2.5"]),
            (
                &["0.1::float32", "3.5::float32"],
                &["0.2::float32", "0.::float32"],
            ),
            (
                &["2020-01-01T00:00:00Z", "1970-01-01T00:00:00Z"],
                &["1970-01-01T00:00:01Z", "2020-01-01T00:00:00Z"],
            ),
            (&["1s", "-3ns"], &["0s", "2ns"]),
        ];
        for (lvals, rvals) in cases {
            for (lindex, rindex) in [
                (&[0u8, 1, 0, 2][..], &[1u8, 0, 1, 1][..]),
                (&[1, 1, 1, 1], &[0, 0, 0, 0]),
            ] {
                let lindex: Vec<u8> = lindex.iter().map(|&i| i % lvals.len() as u8).collect();
                let rindex: Vec<u8> = rindex.iter().map(|&i| i % rvals.len() as u8).collect();
                let lforms = forms(&r, lvals, &lindex);
                let rforms = forms(&r, rvals, &rindex);
                for op in ["+", "-", "*", "/", "%"] {
                    let want =
                        sup(&Arith::new(&r, op, fixed(&lforms[0]), fixed(&rforms[0]))
                            .eval(&lforms[0]));
                    for l in &lforms {
                        for rv in &rforms {
                            let got = sup(&Arith::new(&r, op, fixed(l), fixed(rv)).eval(l));
                            assert_eq!(
                                got,
                                want,
                                "{lvals:?} {op} {rvals:?} ({} {})",
                                l.go_type(),
                                rv.go_type()
                            );
                        }
                    }
                }
                for (vals, index) in [(lvals, &lindex), (rvals, &rindex)] {
                    let fs = forms(&r, vals, index);
                    let want = sup(&UnaryMinus::new(&r, fixed(&fs[0])).eval(&fs[0]));
                    for f in &fs {
                        let got = sup(&UnaryMinus::new(&r, fixed(f)).eval(f));
                        assert_eq!(got, want, "-{vals:?} ({})", f.go_type());
                    }
                }
            }
        }
    }

    /// Some results, to check the comparison above isn't of wrong
    /// results.
    #[test]
    fn results() {
        let r = rctx();
        let l = vec_of(
            &r,
            &[
                "7",
                "127::int8",
                "1::uint8",
                "1.5::float32",
                "2020-01-01T00:00:01Z",
                "-128::int8",
            ],
        );
        let rv = vec_of(
            &r,
            &[
                "0",
                "1::int8",
                "2::uint8",
                "0.25::float32",
                "2020-01-01T00:00:00Z",
                "-1::int8",
            ],
        );
        let div = sup(&Arith::new(&r, "/", fixed(&l), fixed(&rv)).eval(&l));
        assert_eq!(
            div,
            [
                "error(\"divide by zero\")",
                "127::int8",
                "0::uint8",
                "6.::float32",
                "1970-01-01T00:00:00.000000001Z",
                "-128::int8"
            ],
        );
        let sub = sup(&Arith::new(&r, "-", fixed(&l), fixed(&rv)).eval(&l));
        assert_eq!(
            sub,
            [
                "7",
                "126::int8",
                "255::uint8",
                "1.25::float32",
                "1s",
                "-127::int8"
            ]
        );
        let c = const_of(&r, "5::int16", 2);
        let z = const_of(&r, "0::int16", 2);
        assert_eq!(
            sup(&Arith::new(&r, "%", fixed(&c), fixed(&z)).eval(&c)),
            ["error(\"divide by zero\")", "error(\"divide by zero\")"]
        );
        assert_eq!(
            sup(&Arith::new(&r, "*", fixed(&c), fixed(&c)).eval(&c)),
            ["25::int16", "25::int16"]
        );
    }
}

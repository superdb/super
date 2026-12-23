//! Comparison operators (Go's `runtime/expr/compare.go`).
//!
//! Go generates a function for each combination of operator, kind and
//! the forms of the operands (`gencomparefuncs.go`).  Here one generic
//! loop over the operands' values ([`compare_forms`]) stands in for them,
//! with the same results.
//!
//! Values of complex types are compared one at a time by their bodies
//! (see [`super::order`]).

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use superdb_vector::scode::Builder;
use superdb_vector::types::{Primitive, Type};
use superdb_vector::{
    APPLY_RIP_OPTIONS, APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, Bool, COMP_EQ, COMP_GE, COMP_GT,
    COMP_LE, COMP_LT, COMP_NE, Const, Error as ErrorVec, Kind, bool_value, compare_op_from_string,
    float_value, form_of, fused, int_value, ip_value, is_dynamic, net_value, type_value_value,
    uint_value, under, under_option, uuid_value, value_at,
};

use super::cast;
use super::coerce::{
    ERR_INCOMPATIBLE_TYPES, compare_floats, comparison_type, int_bits, is_unknown, type_mismatch,
    uint_bits,
};
use super::order::{compare_ips, compare_nets, order_mixed, order_uint_int, order_values};
use super::{
    BoxEval, CATCH_BASIC, CATCH_OPTION, Evaluator, SuperChecker, SuperDefuse, apply_all,
    catch_first,
};
use crate::context::Context;

/// A comparison operator (Go's `Compare`).
pub struct Compare {
    rctx: Arc<Context>,
    defuse: SuperDefuse,
    op_code: i32,
    lhs: Option<BoxEval>,
    rhs: Option<BoxEval>,
    op: String,
    lenient: bool,
    has_super: SuperChecker,
    /// Caches [`comparison_type`] for pairs of operand types.
    comparison_types: HashMap<(Type, Type), Option<Type>>,
}

impl Compare {
    /// Go's `NewCompare`: values whose types have no comparison type are an
    /// error.  `op` must be a comparison operator.
    pub fn new(rctx: &Arc<Context>, op: &str, lhs: BoxEval, rhs: BoxEval) -> Compare {
        Compare::new_with(rctx, op, Some(lhs), Some(rhs))
    }

    fn new_with(
        rctx: &Arc<Context>,
        op: &str,
        lhs: Option<BoxEval>,
        rhs: Option<BoxEval>,
    ) -> Compare {
        Compare {
            rctx: rctx.clone(),
            defuse: SuperDefuse::new(rctx),
            op_code: compare_op_from_string(op),
            lhs,
            rhs,
            op: op.to_string(),
            lenient: false,
            has_super: SuperChecker::default(),
            comparison_types: HashMap::new(),
        }
    }

    /// Go's `NewLenientCompare`: like [`Compare::new`] but values whose
    /// types can't be compared are unequal rather than an error, as for the
    /// in operator.  Use it with [`Compare::compare`].
    pub fn new_lenient(rctx: &Arc<Context>, op: &str) -> Compare {
        let mut c = Compare::new_with(rctx, op, None, None);
        c.lenient = true;
        c
    }

    /// Go's `Compare.Compare`: compares two vectors.
    pub fn compare(&mut self, lhs: &Any, rhs: &Any) -> Any {
        self.eval2(&[lhs.clone(), rhs.clone()])
    }

    fn sctx(&self) -> &superdb::Context {
        &self.rctx.sctx
    }

    fn eval2(&mut self, vecs: &[Any]) -> Any {
        if vecs[0].kind() == Kind::Option && vecs[1].kind() == Kind::Option {
            return self.compare_options(&vecs[0], &vecs[1]);
        }
        // An error or null operand takes precedence over an unhandled
        // option.  An equality operator compares an option by its payload
        // (see compare_options), so only an ordering operator leaves it
        // unhandled.
        let mut opts = CATCH_BASIC;
        if !self.is_equality() {
            opts |= CATCH_OPTION;
        }
        if let Some(vec) = catch_first(self.sctx(), opts, vecs, &self.op) {
            return vec;
        }
        self.eval_caught(vecs)
    }

    fn is_equality(&self) -> bool {
        self.op_code == COMP_EQ || self.op_code == COMP_NE
    }

    /// Go's `evalAllowingOption`: compares operands that may be options
    /// with no unhandled-option error.
    pub(crate) fn eval_allowing_option(&mut self, vecs: &[Any]) -> Any {
        if let Some(vec) = catch_first(self.sctx(), CATCH_BASIC, vecs, &self.op) {
            return vec;
        }
        self.eval_caught(vecs)
    }

    /// Go's `evalCaught`: [`Compare::eval_allowing_option`] for operands
    /// already checked for errors and nulls.
    fn eval_caught(&mut self, vecs: &[Any]) -> Any {
        if vecs[0].kind() == Kind::Option || vecs[1].kind() == Kind::Option {
            return self.compare_options(&vecs[0], &vecs[1]);
        }
        let (lhs, rhs) = (fused(&vecs[0]), fused(&vecs[1]));
        let (ltyp, rtyp) = (lhs.typ(), rhs.typ());
        let (lhs, rhs) = (under(&lhs).clone(), under(&rhs).clone());
        if let Some(vec) = self.compare_none(&lhs, &rhs) {
            return vec;
        }
        if let Some(vec) = self.compare_mixed_ints(&lhs, &rhs) {
            return vec;
        }
        let (lhs0, rhs0) = (lhs.clone(), rhs.clone());
        let (typ, lhs, rhs) = match self.coerce(lhs, rhs) {
            Coerced::Ok(typ, lhs, rhs) => (typ, lhs, rhs),
            Coerced::Defused(lhs, rhs) => {
                return apply_all(
                    APPLY_RIP_UNIONS,
                    |vecs| self.eval_allowing_option(vecs),
                    vec![lhs, rhs],
                );
            }
            Coerced::Incomparable(lhs) => {
                if self.lenient {
                    return Const::new_bool(self.op_code == COMP_NE, lhs.len()).into();
                }
                return ErrorVec::new_string(
                    self.sctx(),
                    &type_mismatch(&self.op, &ltyp, &rtyp),
                    lhs.len(),
                )
                .into();
            }
        };
        if !matches!(typ, Type::Primitive(_)) {
            return self.compare_complex(&typ, &lhs0, &rhs0, &lhs, &rhs);
        }
        let kind = lhs.kind();
        if kind != rhs.kind() || kind == Kind::Error {
            // A value couldn't be cast to the comparison type, leaving an
            // error in its place, so it's unequal.
            if lhs.kind() == Kind::Error || rhs.kind() == Kind::Error {
                return Const::new_bool(self.op_code == COMP_NE, lhs.len()).into();
            }
            // Some values couldn't be cast, leaving a Dynamic of values
            // and errors, so handle each part as above.  (Go panics if
            // neither operand is a Dynamic, which a cast never leaves.)
            return apply_all(
                APPLY_RIP_UNIONS,
                |vecs| {
                    if vecs[0].kind() == Kind::Error
                        || vecs[1].kind() == Kind::Error
                        || vecs[0].typ() != vecs[1].typ()
                    {
                        return Const::new_bool(self.op_code == COMP_NE, vecs[0].len()).into();
                    }
                    self.eval_allowing_option(vecs)
                },
                vec![lhs, rhs],
            );
        }
        match kind {
            Kind::Bool => self.compare_bool(&lhs, &rhs),
            Kind::Ip => self.compare_each(&lhs, |i| {
                compare_ips(&ip_value(&lhs, i), &ip_value(&rhs, i))
            }),
            Kind::Uuid => {
                self.compare_each(&lhs, |i| uuid_value(&lhs, i).cmp(&uuid_value(&rhs, i)))
            }
            Kind::Net => self.compare_each(&lhs, |i| {
                compare_nets(&net_value(&lhs, i), &net_value(&rhs, i))
            }),
            Kind::Type => self.compare_each(&lhs, |i| {
                superdb::compare_types(&type_value_value(&lhs, i), &type_value_value(&rhs, i))
            }),
            _ => self.compare_forms(kind, &lhs, &rhs),
        }
    }

    /// The result of the operator for each slot of `lhs` given the order
    /// of the operands at that slot (Go's `compareIPs`, `compareUUIDs`,
    /// `compareNets` and `compareTypeVals`).
    fn compare_each(&self, lhs: &Any, order: impl Fn(u32) -> Ordering) -> Any {
        let n = lhs.len();
        let mut out = Bool::new_false(n);
        for i in 0..n {
            if satisfied(self.op_code, order(i)) {
                out.bits.set(i);
            }
        }
        out.into()
    }

    /// Go's `compareComplex`: compares values of complex types, which have
    /// been cast to their comparison type `typ` as `lhs` and `rhs`.  A
    /// value that couldn't be cast (e.g., one with a uint64 too large for
    /// an int64 in `typ`) is compared as it was in `lhs0` and `rhs0`
    /// instead.
    fn compare_complex(&self, typ: &Type, lhs0: &Any, rhs0: &Any, lhs: &Any, rhs: &Any) -> Any {
        let sctx = self.sctx();
        let (mut lb, mut rb) = (Builder::new(), Builder::new());
        let n = lhs.len();
        let mut out = Bool::new_false(n);
        for i in 0..n {
            let (ltyp, l) = value_at(&mut lb, lhs, i);
            let (rtyp, r) = value_at(&mut rb, rhs, i);
            let ord = if ltyp == *typ && rtyp == *typ {
                order_values(sctx, typ, l, r)
            } else {
                let (ltyp, l) = value_at(&mut lb, lhs0, i);
                let (rtyp, r) = value_at(&mut rb, rhs0, i);
                order_mixed(sctx, &ltyp, l, &rtyp, r)
            };
            // Values with no order are unequal.
            let v = match ord {
                Some(ord) => satisfied(self.op_code, ord),
                None => self.op_code == COMP_NE,
            };
            if v {
                out.bits.set(i);
            }
        }
        out.into()
    }

    /// Go's `compareForms`, with the generated functions it dispatches to
    /// done by one loop.
    fn compare_forms(&self, kind: Kind, lhs: &Any, rhs: &Any) -> Any {
        if form_of(lhs).is_none() || form_of(rhs).is_none() {
            return ErrorVec::new_string(self.sctx(), ERR_INCOMPATIBLE_TYPES, lhs.len()).into();
        }
        let n = lhs.len();
        let op = self.op_code;
        // Floats, flat or const: one plain loop over the values.
        if kind == Kind::Float
            && let (Some(a), Some(b)) = (float_operand(lhs), float_operand(rhs))
            && !(matches!(a, FloatOperand::Const(_)) && matches!(b, FloatOperand::Const(_)))
        {
            let mut out = Bool::new_false(n);
            let at = |o: &FloatOperand, i: usize| match o {
                FloatOperand::Flat(v) => v[i],
                FloatOperand::Const(c) => *c,
            };
            for i in 0..n as usize {
                if float_cond(op, at(&a, i), at(&b, i)) {
                    out.bits.set(i as u32);
                }
            }
            return out.into();
        }
        let cmp: Box<dyn Fn(u32) -> bool> = match kind {
            Kind::Int => Box::new(|i| satisfied(op, int_value(lhs, i).cmp(&int_value(rhs, i)))),
            Kind::Uint => Box::new(|i| satisfied(op, uint_value(lhs, i).cmp(&uint_value(rhs, i)))),
            Kind::Float => Box::new(|i| float_cond(op, float_value(lhs, i), float_value(rhs, i))),
            Kind::String | Kind::Bytes => {
                Box::new(|i| satisfied(op, bytes_of(lhs, i).cmp(bytes_of(rhs, i))))
            }
            // There's no generated function for the other kinds, for which
            // Go returns false.
            _ => return Const::new_bool(false, n).into(),
        };
        if matches!(lhs, Any::Const(_)) && matches!(rhs, Any::Const(_)) {
            return Const::new_bool(n > 0 && cmp(0), n).into();
        }
        let mut out = Bool::new_false(n);
        for i in 0..n {
            if cmp(i) {
                out.bits.set(i);
            }
        }
        out.into()
    }

    /// Go's `compareOptions`: compares the payloads of some values while an
    /// option none equals only another none.  For an ordering operator,
    /// an option is never equal to a non-option, while an equality operator
    /// compares an option with a non-option by its payload.
    fn compare_options(&mut self, lhs: &Any, rhs: &Any) -> Any {
        apply_all(
            APPLY_RIP_OPTIONS,
            |vecs| {
                let (mut lhs, mut rhs) = (vecs[0].clone(), vecs[1].clone());
                let lopt = lhs.kind() == Kind::Option;
                let ropt = rhs.kind() == Kind::Option;
                if (!lopt || !ropt) && !self.is_equality() {
                    return Const::new_bool(self.op_code == COMP_NE, lhs.len()).into();
                }
                if lopt {
                    lhs = under_option(&lhs).any.clone();
                }
                if ropt {
                    rhs = under_option(&rhs).any.clone();
                }
                if let Some(vec) = self.compare_none(&lhs, &rhs) {
                    return vec;
                }
                apply_all(
                    APPLY_RIP_SUPERS | APPLY_RIP_UNIONS,
                    |vecs| self.eval_allowing_option(vecs),
                    vec![lhs, rhs],
                )
            },
            vec![lhs.clone(), rhs.clone()],
        )
    }

    /// Go's `compareNone`: none equals only none and has no order.
    fn compare_none(&self, lhs: &Any, rhs: &Any) -> Option<Any> {
        let lnone = lhs.kind() == Kind::None;
        let rnone = rhs.kind() == Kind::None;
        if !lnone && !rnone {
            return None;
        }
        let eq = lnone && rnone;
        let v = self.op_code == COMP_EQ && eq || self.op_code == COMP_NE && !eq;
        Some(Const::new_bool(v, lhs.len()).into())
    }

    /// Go's `compareMixedInts`: compares an unsigned integer with a signed
    /// integer that is no wider, for which the signed type they would
    /// otherwise be cast to can't hold every unsigned value.  (Go
    /// vectorizes a comparison with a nonnegative signed constant, with the
    /// same results.)
    fn compare_mixed_ints(&self, lhs: &Any, rhs: &Any) -> Option<Any> {
        let unsigned = |t: &Type| {
            (Primitive::Uint8.id()..=Primitive::Uint64.id()).contains(&t.id())
                && matches!(t, Type::Primitive(_))
        };
        let signed = |t: &Type| {
            (Primitive::Int8.id()..=Primitive::Int64.id()).contains(&t.id())
                && matches!(t, Type::Primitive(_))
        };
        let (ltyp, rtyp) = (lhs.typ(), rhs.typ());
        let (u, s, flip) = if unsigned(&ltyp) && signed(&rtyp) {
            (lhs, rhs, false)
        } else if signed(&ltyp) && unsigned(&rtyp) {
            (rhs, lhs, true)
        } else {
            return None;
        };
        if uint_bits(&u.typ())? < int_bits(&s.typ())? {
            return None;
        }
        let n = u.len();
        let mut out = Bool::new_false(n);
        for i in 0..n {
            let mut ord = order_uint_int(uint_value(u, i), int_value(s, i));
            if flip {
                ord = ord.reverse();
            }
            if satisfied(self.op_code, ord) {
                out.bits.set(i);
            }
        }
        Some(out.into())
    }

    /// Go's `coerce`: the comparison type of `lhs` and `rhs` and them cast
    /// to it.
    fn coerce(&mut self, lhs: Any, rhs: Any) -> Coerced {
        let (ltyp, rtyp) = (lhs.typ(), rhs.typ());
        if ltyp == rtyp {
            return Coerced::Ok(ltyp, lhs, rhs);
        }
        let key = (ltyp.clone(), rtyp.clone());
        let typ = match self.comparison_types.get(&key) {
            Some(typ) => typ.clone(),
            None => {
                let sctx = self.rctx.sctx.clone();
                let has_super = &mut self.has_super;
                let typ = comparison_type(&sctx, &mut |t| has_super.check(t), &ltyp, &rtyp);
                self.comparison_types.insert(key, typ.clone());
                typ
            }
        };
        let Some(typ) = typ else {
            return Coerced::Incomparable(lhs);
        };
        if is_unknown(&typ) {
            if self.has_super.check(&ltyp) || self.has_super.check(&rtyp) {
                let (lhs, rhs) = (self.defuse.eval(&lhs), self.defuse.eval(&rhs));
                // Compare again only if defusing removed the super types
                // so this can't recur forever.
                if self.defused(&lhs) && self.defused(&rhs) {
                    return Coerced::Defused(lhs, rhs);
                }
            }
            return Coerced::Incomparable(lhs);
        }
        let to = if matches!(typ, Type::Primitive(_)) {
            cast::to
        } else {
            cast::cast
        };
        let lhs = if ltyp != typ {
            to(&self.rctx, &lhs, &typ)
        } else {
            lhs
        };
        let rhs = if rtyp != typ {
            to(&self.rctx, &rhs, &typ)
        } else {
            rhs
        };
        Coerced::Ok(typ, under(&lhs).clone(), under(&rhs).clone())
    }

    /// Go's `defused`: whether `vec`, the result of defusing a vector, has
    /// no super types (or is a Dynamic, whose parts are checked when
    /// compared).
    fn defused(&mut self, vec: &Any) -> bool {
        is_dynamic(vec) || !self.has_super.check(&vec.typ())
    }

    /// Go's `compareBool`: false orders before true.
    fn compare_bool(&self, lhs: &Any, rhs: &Any) -> Any {
        let n = lhs.len();
        let mut out = Bool::new_false(n);
        for i in 0..n {
            if satisfied(self.op_code, bool_value(lhs, i).cmp(&bool_value(rhs, i))) {
                out.bits.set(i);
            }
        }
        out.into()
    }
}

/// The result of [`Compare::coerce`].
enum Coerced {
    /// The comparison type and the operands cast to it.
    Ok(Type, Any, Any),
    /// The types can't be compared (the operand is the left one).
    Incomparable(Any),
    /// The operands had super types that left the comparison type
    /// unknown, so here they are defused, to be compared again.
    Defused(Any, Any),
}

impl Evaluator for Compare {
    fn eval(&mut self, this: &Any) -> Any {
        let (Some(lhs), Some(rhs)) = (self.lhs.as_mut(), self.rhs.as_mut()) else {
            // A lenient compare has no operands and is used through
            // Compare::compare.
            return ErrorVec::new_string(&self.rctx.sctx, "compare has no operands", this.len())
                .into();
        };
        let (l, r) = (lhs.eval(this), rhs.eval(this));
        let l = self.defuse.eval(&l);
        let r = self.defuse.eval(&r);
        apply_all(APPLY_RIP_UNIONS, |vecs| self.eval2(vecs), vec![l, r])
    }
}

/// Go's `isCompareOpSatisfied`.
fn satisfied(op: i32, ord: Ordering) -> bool {
    match op {
        COMP_LT => ord.is_lt(),
        COMP_LE => ord.is_le(),
        COMP_GT => ord.is_gt(),
        COMP_GE => ord.is_ge(),
        COMP_EQ => ord.is_eq(),
        COMP_NE => ord.is_ne(),
        _ => false,
    }
}

/// A float operand of a comparison in a form read without dispatch.
enum FloatOperand<'a> {
    Flat(&'a [f64]),
    Const(f64),
}

fn float_operand(vec: &Any) -> Option<FloatOperand<'_>> {
    match vec {
        Any::Float(v) => Some(FloatOperand::Flat(&v.values)),
        Any::Const(c) if matches!(c.any, Any::Float(_)) => {
            Some(FloatOperand::Const(float_value(vec, 0)))
        }
        _ => None,
    }
}

/// Go's `floatCond` in `gencomparefuncs.go`: NaN orders after all other
/// values and equals NaN (as Postgres does).
#[inline]
fn float_cond(op: i32, a: f64, b: f64) -> bool {
    satisfied(op, compare_floats(a, b))
}

/// The bytes of the string or bytes value at `slot` of `vec`.
pub(crate) fn bytes_of(vec: &Any, slot: u32) -> &[u8] {
    match vec {
        Any::String(v) => v.table().bytes(slot),
        Any::Bytes(v) => v.value(slot),
        Any::Const(c) => bytes_of(&c.any, 0),
        Any::Dict(d) => bytes_of(&d.any, u32::from(d.index[slot as usize])),
        Any::View(v) => bytes_of(&v.any, v.index[slot as usize]),
        Any::Named(n) => bytes_of(&n.any, slot),
        _ => &[],
    }
}

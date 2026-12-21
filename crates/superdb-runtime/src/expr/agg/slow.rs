//! The slow path of sum, min and max (Go's `runtime/expr/agg/slow.go`
//! and the parts of `runtime/sam/expr/coerce` it uses).

use std::cmp::Ordering;

use superdb_vector::scode::{self, Builder};
use superdb_vector::types::{Primitive, Type};
use superdb_vector::{Any, DynamicValueBuilder};

use super::{TypedBytes, compare_nan_last_f64, extend, numeric_state_type};
use crate::context::Context;
use crate::expr::coerce::{is_float, is_number, is_signed, is_unsigned};

/// What a slow path computes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    Sum,
    Min,
    Max,
}

/// A number as it was given: a signed integer (of any signed state type),
/// an unsigned integer or a float.
#[derive(Clone, Copy, Debug)]
enum Num {
    I(i64),
    U(u64),
    F(f64),
}

impl Num {
    fn f64(self) -> f64 {
        match self {
            Num::I(v) => v as f64,
            Num::U(v) => v as f64,
            Num::F(v) => v,
        }
    }

    /// Compares by numeric value, exactly between integers, with NaN
    /// last (as Go's `compareNaNLast`).
    fn compare(self, other: Num) -> i32 {
        match (self, other) {
            (Num::I(a), Num::I(b)) => ord(a.cmp(&b)),
            (Num::U(a), Num::U(b)) => ord(a.cmp(&b)),
            (Num::I(a), Num::U(b)) => {
                if a < 0 {
                    -1
                } else {
                    ord((a as u64).cmp(&b))
                }
            }
            (Num::U(_), Num::I(_)) => -other.compare(self),
            (a, b) => compare_nan_last_f64(a.f64(), b.f64()),
        }
    }
}

/// The numeric state of a group.  `typ` is the state type to which all
/// its values promote (Go's `coerce.Promote`, without its overflow
/// check).
#[derive(Clone, Debug)]
struct NumState {
    typ: Type,
    acc: Acc,
}

/// A sum keeps the sums of its signed and unsigned integers apart, so
/// that an integer sum depends only on the values and not on their
/// order: Go's slow path instead promotes the state as each value arrives
/// and skips values that can't be promoted.  Once a float arrives, the
/// integer sums are converted to a float, which then adds each value in
/// order of arrival, as Go's does.  A min or max keeps the extreme value
/// as it was given and compares values by their numeric values.
#[derive(Clone, Debug)]
enum Acc {
    Sum {
        ints: Option<i64>,
        uints: Option<u64>,
        float: Option<f64>,
    },
    Best(Num),
}

/// A group's state.
#[derive(Clone, Debug)]
enum SlowVal {
    Num(NumState),
    Str(Vec<u8>),
}

/// Go's `slowMath`: the slow path for sum, min, and max, used once values
/// of different types (or partial errors) arrive.  Each group's state can
/// have its own type.  A group with both string and numeric values becomes
/// an error.  Nulls, errors, and values of other types are ignored.
///
/// Unlike Go's, a min or max returns the extreme value by numeric value,
/// converted to the promoted type if it fits (an unsigned value too large
/// for int64 stays a uint64), whatever the order of the values.  A sum of
/// integers adds them with the wrapping arithmetic of the binary +
/// operator, signed and unsigned ones in two's complement when they
/// promote to a signed type, which doesn't depend on their order either.
/// A sum with floats depends on the order of its values, as Go's does:
/// it adds them in order of arrival, and the integers that arrive before
/// its first float are added (wrapping) before they're converted.  So a
/// sum with floats can also depend on how parallel paths split the input
/// (e.g., an integer-only partial sum that wraps), as float rounding
/// already makes it.
pub(crate) struct SlowMath {
    op: Op,
    vals: Vec<Option<SlowVal>>,
    mixed: Vec<bool>,
    builder: Builder,
}

impl SlowMath {
    pub(crate) fn new(op: Op, n: u32) -> SlowMath {
        let mut s = SlowMath {
            op,
            vals: Vec::new(),
            mixed: Vec::new(),
            builder: Builder::new(),
        };
        s.resize(n);
        s
    }

    pub(crate) fn resize(&mut self, n: u32) {
        extend(&mut self.vals, n);
        extend(&mut self.mixed, n);
    }

    /// Go's `load`: consumes the result of a fast path, a vector with one
    /// slot per group in which a null means the group has no value.
    pub(crate) fn load(&mut self, vec: &Any) {
        let groups: Vec<u32> = (0..vec.len()).collect();
        self.consume(&groups, vec);
    }

    pub(crate) fn consume(&mut self, groups: &[u32], vec: &Any) {
        for (slot, &g) in groups.iter().enumerate() {
            if !self.mixed[g as usize] {
                let val = TypedBytes::at(&mut self.builder, vec, slot as u32);
                self.consume_value(g, val);
            }
        }
    }

    fn consume_value(&mut self, g: u32, val: TypedBytes) {
        let Some(val) = val.under() else {
            return;
        };
        if val.typ == Type::NULL {
            return;
        }
        let g = g as usize;
        if val.typ.id() == Primitive::String.id() {
            match self.vals[g].take() {
                None => self.vals[g] = Some(SlowVal::Str(val.body)),
                Some(SlowVal::Num(n)) => {
                    self.mixed[g] = true;
                    self.vals[g] = Some(SlowVal::Num(n));
                }
                Some(SlowVal::Str(cur)) => {
                    let keep_new = match self.op {
                        Op::Sum => false,
                        Op::Min => val.body < cur,
                        Op::Max => val.body > cur,
                    };
                    self.vals[g] = Some(SlowVal::Str(if keep_new { val.body } else { cur }));
                }
            }
            return;
        }
        let Some(typ) = numeric_state_type(&val.typ) else {
            // Ignore errors and non-numeric types.
            return;
        };
        let Some(num) = number(&val) else {
            return;
        };
        match self.vals[g].as_mut() {
            None => {
                let acc = match self.op {
                    Op::Sum => {
                        let mut acc = Acc::Sum {
                            ints: None,
                            uints: None,
                            float: None,
                        };
                        add(&mut acc, num);
                        acc
                    }
                    _ => Acc::Best(num),
                };
                self.vals[g] = Some(SlowVal::Num(NumState { typ, acc }));
            }
            Some(SlowVal::Str(_)) => self.mixed[g] = true,
            Some(SlowVal::Num(state)) => {
                if state.typ != typ {
                    state.typ = state_type_of_id(promote(state.typ.id(), typ.id()));
                }
                match &mut state.acc {
                    acc @ Acc::Sum { .. } => add(acc, num),
                    Acc::Best(best) => {
                        let sign = if self.op == Op::Min { -1 } else { 1 };
                        if num.compare(*best) == sign {
                            *best = num;
                        }
                    }
                }
            }
        }
    }

    /// Go's `markMixed`: marks groups as having mixed types, e.g., because
    /// a partial result for them is an error.
    pub(crate) fn mark_mixed(&mut self, groups: &[u32]) {
        for &g in groups {
            self.mixed[g as usize] = true;
        }
    }

    /// Go's `result`: the state of each group.  Groups with no values are
    /// null and string states are null unless `keep_strings`.
    pub(crate) fn result(&self, rctx: &Context, keep_strings: bool) -> Any {
        let sctx = &rctx.sctx;
        let mut b = DynamicValueBuilder::new();
        for (g, val) in self.vals.iter().enumerate() {
            match val {
                _ if self.mixed[g] => {
                    let msg = "mixture of string and numeric values";
                    b.write(&sctx.lookup_type_error(&Type::STRING), msg.as_bytes());
                }
                None => b.write(&Type::NULL, &[]),
                Some(SlowVal::Str(_)) if !keep_strings => b.write(&Type::NULL, &[]),
                Some(SlowVal::Str(s)) => b.write(&Type::STRING, s),
                Some(SlowVal::Num(state)) => {
                    let (typ, body) = state.result();
                    b.write(&typ, &body);
                }
            }
        }
        if self.vals.is_empty() {
            return superdb_vector::Null::new(0).into();
        }
        b.build(sctx)
    }
}

/// Adds `num` to a sum.
fn add(acc: &mut Acc, num: Num) {
    let Acc::Sum { ints, uints, float } = acc else {
        return;
    };
    if let Some(f) = float {
        *f += num.f64();
        return;
    }
    match num {
        Num::I(v) => *ints = Some(ints.unwrap_or(0).wrapping_add(v)),
        Num::U(v) => *uints = Some(uints.unwrap_or(0).wrapping_add(v)),
        Num::F(v) => {
            // The integers so far become a float (Go's toStateType).
            let f = int_sum(*ints, *uints).map_or(v, |n| n.f64() + v);
            *ints = None;
            *uints = None;
            *float = Some(f);
        }
    }
}

/// The sum of a sum's signed and unsigned integers: in two's complement
/// if there are both.
fn int_sum(ints: Option<i64>, uints: Option<u64>) -> Option<Num> {
    match (ints, uints) {
        (None, None) => None,
        (Some(i), None) => Some(Num::I(i)),
        (None, Some(u)) => Some(Num::U(u)),
        (Some(i), Some(u)) => Some(Num::I(i.wrapping_add(u as i64))),
    }
}

impl NumState {
    /// The result's type and body.
    fn result(&self) -> (Type, Vec<u8>) {
        let id = self.typ.id();
        let num = match self.acc {
            Acc::Sum { ints, uints, float } => {
                if let Some(f) = float {
                    Num::F(f)
                } else if is_float(id) {
                    Num::F(int_sum(ints, uints).map_or(0.0, Num::f64))
                } else if is_signed(id) {
                    let u = uints.unwrap_or(0) as i64;
                    Num::I(ints.unwrap_or(0).wrapping_add(u))
                } else {
                    Num::U(uints.unwrap_or(0))
                }
            }
            Acc::Best(best) => best,
        };
        // Convert to the promoted type (Go's `toStateType`).
        let (typ, num) = match num {
            _ if is_float(id) => (self.typ.clone(), Num::F(num.f64())),
            Num::U(v) if is_signed(id) => match i64::try_from(v) {
                Ok(i) => (self.typ.clone(), Num::I(i)),
                // The real extreme, which int64 can't hold.
                Err(_) => (Type::UINT64, Num::U(v)),
            },
            Num::I(v) if !is_signed(id) => (self.typ.clone(), Num::U(v as u64)),
            num => (self.typ.clone(), num),
        };
        let body = match num {
            Num::I(v) => scode::encode_int(v).to_vec(),
            Num::U(v) => scode::encode_uint(v).to_vec(),
            Num::F(v) => scode::encode_float64(v).to_vec(),
        };
        (typ, body)
    }
}

/// The number of numeric value `val`, which is under any named type.
fn number(val: &TypedBytes) -> Option<Num> {
    let id = val.typ.id();
    if !is_number(id) || val.typ.primitive().is_none() {
        return None;
    }
    Some(if is_float(id) {
        Num::F(scode::decode_float(&val.body))
    } else if is_signed(id) {
        Num::I(scode::decode_int(&val.body))
    } else {
        Num::U(scode::decode_uint(&val.body))
    })
}

/// The state type of the primitive type with ID `id`.
fn state_type_of_id(id: u32) -> Type {
    match Primitive::from_id(id) {
        Some(p) => numeric_state_type(&Type::Primitive(p)).unwrap_or(Type::FLOAT64),
        None => Type::FLOAT64,
    }
}

/// Go's `coerce.Promote` for the IDs of two state types, without its
/// check for an unsigned value too large for int64 (see [`SlowMath`]).
fn promote(mut aid: u32, mut bid: u32) -> u32 {
    if aid == bid {
        return aid;
    }
    if is_float(aid) {
        if !is_float(bid) {
            bid = promote_float(bid);
        }
    } else if is_float(bid) {
        aid = promote_float(aid);
    } else if is_signed(aid) {
        if is_unsigned(bid) {
            bid = promote_int(bid);
        }
    } else if is_signed(bid) && is_unsigned(aid) {
        aid = promote_int(aid);
    }
    aid.max(bid)
}

/// Go's `promoteFloat`.
fn promote_float(id: u32) -> u32 {
    use Primitive::*;
    if [Uint8.id(), Uint16.id(), Int8.id(), Int16.id()].contains(&id) {
        Float16.id()
    } else if [Uint32.id(), Int32.id()].contains(&id) {
        Float32.id()
    } else {
        Float64.id()
    }
}

/// Go's `promoteInt`.
fn promote_int(id: u32) -> u32 {
    use Primitive::*;
    match Primitive::from_id(id) {
        Some(Uint8) => Int8.id(),
        Some(Uint16) => Int16.id(),
        Some(Uint32) => Int32.id(),
        Some(Uint64) => Int64.id(),
        Some(Uint128) => Int128.id(),
        _ => id,
    }
}

fn ord(o: Ordering) -> i32 {
    match o {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use superdb_vector::{Float, Int, Uint, to_values};

    use super::*;

    fn int(v: i64) -> Any {
        Int::new(Type::INT64, vec![v]).into()
    }

    fn uint(v: u64) -> Any {
        Uint::new(Type::UINT64, vec![v]).into()
    }

    fn float(v: f64) -> Any {
        Float::new(Type::FLOAT64, vec![v]).into()
    }

    fn run(rctx: &Arc<Context>, op: Op, vecs: &[Any]) -> String {
        let mut s = SlowMath::new(op, 1);
        for v in vecs {
            s.consume(&[0], v);
        }
        let vals = to_values(&s.result(rctx, op != Op::Sum)).unwrap();
        superdb::sup::Formatter::new().format(&vals[0])
    }

    /// Checks `op` over `vecs` in every order gives `want`.
    fn check(op: Op, vecs: &[Any], want: &str) {
        let rctx = Context::new(superdb::Context::new());
        let mut vecs = vecs.to_vec();
        for _ in 0..vecs.len() {
            assert_eq!(run(&rctx, op, &vecs), want);
            let mut rev = vecs.clone();
            rev.reverse();
            assert_eq!(run(&rctx, op, &rev), want);
            vecs.rotate_left(1);
        }
    }

    const BIG: u64 = u64::MAX;

    #[test]
    fn min_max_signed_unsigned() {
        check(
            Op::Max,
            &[int(-1), uint(BIG)],
            "18446744073709551615::uint64",
        );
        check(Op::Min, &[int(-1), uint(BIG)], "-1");
        check(Op::Max, &[int(-1), uint(5)], "5");
        check(Op::Min, &[int(7), uint(5)], "5");
        check(
            Op::Max,
            &[int(i64::MAX), uint(i64::MAX as u64 + 1)],
            "9223372036854775808::uint64",
        );
        check(
            Op::Max,
            &[int(-1), uint(BIG), float(1.5)],
            "1.8446744073709552e+19",
        );
        check(Op::Min, &[int(-1), uint(BIG), float(1.5)], "-1.");
    }

    #[test]
    fn sum_signed_unsigned() {
        // Two's complement, as the binary + operator wraps.
        check(Op::Sum, &[int(1), uint(BIG)], "0");
        check(Op::Sum, &[int(-1), uint(BIG), uint(1)], "-1");
        check(
            Op::Sum,
            &[int(i64::MAX), int(1), uint(BIG), uint(1)],
            "-9223372036854775808",
        );
        check(Op::Sum, &[uint(BIG), uint(2)], "1::uint64");
        check(Op::Sum, &[int(-1), uint(5), float(0.5)], "4.5");
    }

    fn string(v: &str) -> Any {
        let mut s = superdb_vector::StringVec::new_empty(1);
        s.append(v);
        s.into()
    }

    #[test]
    fn strings() {
        check(Op::Min, &[string("b"), string("a"), string("c")], "\"a\"");
        check(Op::Max, &[string("b"), string("a"), string("c")], "\"c\"");
        check(Op::Sum, &[string("b"), string("a")], "null");
        let mixed = "error(\"mixture of string and numeric values\")";
        check(Op::Sum, &[int(1), string("a"), uint(1)], mixed);
        check(Op::Min, &[int(1), string("a")], mixed);
    }
}

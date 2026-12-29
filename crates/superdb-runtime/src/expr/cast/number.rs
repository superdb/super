//! Casting to the number types: integers, floats, durations and
//! timestamps (Go's `runtime/expr/cast/number.go`).

use superdb::{Primitive, Type, Value};
use superdb_vector::{Any, Float, Int, Uint, scode};

use super::dateparse::{Parsed, parse_any};
use super::{Res, length_of, slot, strconv};
use crate::context::Context;
use crate::expr::coerce::{is_float, is_integer, is_number, is_signed, is_unsigned};

/// Go's `castToNumber`.
pub fn cast_to_number(rctx: &Context, vec: &Any, typ: &Type, index: Option<&[u32]>) -> Res {
    let from = vec.typ();
    let id = from.id();
    if id == Primitive::String.id() {
        return cast_string_to_number(rctx, vec, typ, index);
    }
    if !is_number(id) && id != Primitive::Bool.id() {
        return Res::fail();
    }
    let toid = typ.id();
    if is_signed(toid) {
        let (vals, errs) = to_numeric(vec, typ, index, Num::to_i64);
        Res::with_errs(Int::new(typ.clone(), vals).into(), errs)
    } else if is_unsigned(toid) {
        let (vals, errs) = to_numeric(vec, typ, index, Num::to_u64);
        Res::with_errs(Uint::new(typ.clone(), vals).into(), errs)
    } else if is_float(toid) {
        let (mut vals, errs) = to_numeric(vec, typ, index, Num::to_f64);
        adjust_float_precision(&mut vals, toid);
        Res::with_errs(Float::new(typ.clone(), vals).into(), errs)
    } else {
        Res::fail()
    }
}

/// A number of one of the vector types (Go's `numeric` type parameter).
#[derive(Clone, Copy)]
pub(super) enum Num {
    I(i64),
    U(u64),
    F(f64),
}

impl Num {
    /// The integer or float at `slot` of `vec`, or `None` if `vec` is of
    /// another type (a duration or time, say).
    pub(super) fn at(vec: &Any, slot: u32) -> Option<Num> {
        let slot = slot as usize;
        match vec {
            Any::Int(v) if is_integer(v.typ.id()) => Some(Num::I(v.values[slot])),
            Any::Uint(v) if is_integer(v.typ.id()) => Some(Num::U(v.values[slot])),
            Any::Float(v) => Some(Num::F(v.values[slot])),
            _ => None,
        }
    }

    /// The number, truncated if it's a float.
    pub(super) fn to_i128(self) -> i128 {
        match self {
            Num::I(v) => v.into(),
            Num::U(v) => v.into(),
            Num::F(v) => v as i128,
        }
    }

    /// Go's conversion `int64(v)`.  (A float out of the range of an
    /// int64 has been checked for, as has NaN.)
    fn to_i64(self) -> i64 {
        match self {
            Num::I(v) => v,
            Num::U(v) => v as i64,
            Num::F(v) => v as i64,
        }
    }

    /// Go's conversion `uint64(v)`.
    fn to_u64(self) -> u64 {
        match self {
            Num::I(v) => v as u64,
            Num::U(v) => v,
            Num::F(v) => v as u64,
        }
    }

    /// Go's conversion `float64(v)`.
    fn to_f64(self) -> f64 {
        match self {
            Num::I(v) => v as f64,
            Num::U(v) => v as f64,
            Num::F(v) => v,
        }
    }
}

/// Go's `toNumeric`: the values of `vec` converted by `conv` (Go's `T(v)`)
/// and the slots of those out of the range of `typ`.
fn to_numeric<T>(
    vec: &Any,
    typ: &Type,
    index: Option<&[u32]>,
    conv: impl Fn(Num) -> T,
) -> (Vec<T>, Vec<u32>) {
    let n = length_of(vec, index);
    let mut out = Vec::with_capacity(n as usize);
    let mut errs = Vec::new();
    let mut push = |i: u32, v: Num, ok: bool| {
        if ok {
            out.push(conv(v));
        } else {
            errs.push(i);
        }
    };
    match vec {
        Any::Uint(v) => {
            let check = from_uint_overflow_check(&v.typ, typ);
            for i in 0..n {
                let x = v.values[slot(index, i) as usize];
                push(i, Num::U(x), check.is_none_or(|max| x <= max));
            }
        }
        Any::Int(v) => {
            let check = from_int_overflow_check(&v.typ, typ);
            for i in 0..n {
                let x = v.values[slot(index, i) as usize];
                push(
                    i,
                    Num::I(x),
                    check.is_none_or(|(min, max)| min <= x && x <= max),
                );
            }
        }
        Any::Float(v) => {
            let check = from_float_overflow_check(typ);
            for i in 0..n {
                let x = v.values[slot(index, i) as usize];
                push(i, Num::F(x), check.is_none_or(|r| in_float_range(x, r)));
            }
        }
        Any::Bool(v) => {
            for i in 0..n {
                let x = v.bits.is_set(slot(index, i));
                push(i, Num::U(u64::from(x)), true);
            }
        }
        _ => unreachable!("to_numeric of a vector that isn't a number"),
    }
    (out, errs)
}

/// The range of the integer type a float is cast to.
#[derive(Clone, Copy)]
struct FloatRange {
    min: f64,
    max: f64,
    /// Whether `max` is past the range (for a 64-bit integer, whose
    /// greatest value rounds up to a power of two as a float).
    exclusive: bool,
}

/// Returns true if `x` can be converted to the integer type of `r`.  Go
/// checks `x < min || x > max` with `max` rounded to a float, which lets
/// through NaN and 2^63 for an int64 (and 2^64 for a uint64), whose
/// conversions Go leaves to the platform.  Those are errors here.
fn in_float_range(x: f64, r: FloatRange) -> bool {
    x >= r.min && (x < r.max || !r.exclusive && x == r.max)
}

/// Go's `coerce.FromUintOverflowCheck`: the greatest value of type `from`
/// that `to` can hold, if it needs checking.
fn from_uint_overflow_check(from: &Type, to: &Type) -> Option<u64> {
    let (fromid, toid) = (from.id(), to.id());
    let id = |p: Primitive| p.id();
    if is_unsigned(toid) {
        let check = fromid > toid;
        let max = match Primitive::from_id(toid)? {
            Primitive::Uint8 => u64::from(u8::MAX),
            Primitive::Uint16 => u64::from(u16::MAX),
            Primitive::Uint32 => u64::from(u32::MAX),
            _ => return None,
        };
        return check.then_some(max);
    }
    if is_signed(toid) {
        let (max, check) = match Primitive::from_id(toid)? {
            Primitive::Int8 => (i8::MAX as u64, true),
            Primitive::Int16 => (i16::MAX as u64, fromid >= id(Primitive::Uint16)),
            Primitive::Int32 => (i32::MAX as u64, fromid >= id(Primitive::Uint32)),
            _ => (i64::MAX as u64, fromid == id(Primitive::Uint64)),
        };
        return check.then_some(max);
    }
    // A float holds any uint64 (Go checks against the greatest).
    None
}

/// Go's `coerce.FromIntOverflowCheck`.
fn from_int_overflow_check(from: &Type, to: &Type) -> Option<(i64, i64)> {
    let (fromid, toid) = (from.id(), to.id());
    if is_signed(toid) {
        let check = fromid > toid;
        let (min, max) = match Primitive::from_id(toid)? {
            Primitive::Int8 => (i64::from(i8::MIN), i64::from(i8::MAX)),
            Primitive::Int16 => (i64::from(i16::MIN), i64::from(i16::MAX)),
            Primitive::Int32 => (i64::from(i32::MIN), i64::from(i32::MAX)),
            _ => return None,
        };
        return check.then_some((min, max));
    }
    if is_unsigned(toid) {
        // A negative value must be checked whatever the types.
        return Some(match Primitive::from_id(toid)? {
            Primitive::Uint8 => (0, i64::from(u8::MAX)),
            Primitive::Uint16 => (0, i64::from(u16::MAX)),
            Primitive::Uint32 => (0, i64::from(u32::MAX)),
            _ => (0, i64::MAX),
        });
    }
    None
}

/// Go's `coerce.FromFloatOverflowCheck`.
fn from_float_overflow_check(to: &Type) -> Option<FloatRange> {
    let r = |min: f64, max: f64| {
        Some(FloatRange {
            min,
            max,
            exclusive: false,
        })
    };
    let r64 = |min: f64| {
        Some(FloatRange {
            min,
            max: 2f64.powi(if min == 0.0 { 64 } else { 63 }),
            exclusive: true,
        })
    };
    match Primitive::from_id(to.id())? {
        Primitive::Uint8 => r(0.0, f64::from(u8::MAX)),
        Primitive::Uint16 => r(0.0, f64::from(u16::MAX)),
        Primitive::Uint32 => r(0.0, f64::from(u32::MAX)),
        Primitive::Uint64 => r64(0.0),
        Primitive::Int8 => r(f64::from(i8::MIN), f64::from(i8::MAX)),
        Primitive::Int16 => r(f64::from(i16::MIN), f64::from(i16::MAX)),
        Primitive::Int32 => r(f64::from(i32::MIN), f64::from(i32::MAX)),
        Primitive::Int64 | Primitive::Timestamp | Primitive::Duration => r64(i64::MIN as f64),
        _ => None,
    }
}

/// Go's `castStringToNumber`.  A string in a time format not yet ported
/// makes the cast unsupported, except when `rctx` is probing a union's
/// members (see [`Context::probe`]), where only that string fails.
fn cast_string_to_number(rctx: &Context, vec: &Any, typ: &Type, index: Option<&[u32]>) -> Res {
    let Any::String(svec) = vec else {
        return Res::fail();
    };
    let n = length_of(vec, index);
    let bytes = |i: u32| svec.table().bytes(slot(index, i));
    let id = typ.id();
    let mut errs = Vec::new();
    if is_signed(id) {
        let mut vals = Vec::new();
        let mut parsed = |i: u32, v: Option<i64>| match v {
            Some(v) => vals.push(v),
            None => errs.push(i),
        };
        if id == Primitive::Duration.id() {
            // Go's stringToDuration.
            for i in 0..n {
                let b = bytes(i);
                let d = match std::str::from_utf8(b)
                    .ok()
                    .and_then(|s| superdb::sup::parse_primitive("duration", s).ok())
                {
                    Some(Value::Duration(d)) => Some(d),
                    _ => float_to_int64(b),
                };
                parsed(i, d);
            }
        } else if id == Primitive::Timestamp.id() {
            // Go's stringToTime.
            for i in 0..n {
                let b = bytes(i);
                let ts = match parse_any(b) {
                    Parsed::Time(ts) => Some(ts),
                    Parsed::Fail => float_to_int64(b),
                    Parsed::Overflow => None,
                    Parsed::Unsupported if rctx.probing() => None,
                    Parsed::Unsupported => {
                        return Res::unsupported("casting a string in this format to a timestamp");
                    }
                };
                parsed(i, ts);
            }
        } else {
            // Go's stringToInt.
            let bits = crate::expr::coerce::int_bits(typ).unwrap_or(64);
            for i in 0..n {
                parsed(i, strconv::parse_int(bytes(i), bits));
            }
        }
        return Res::with_errs(Int::new(typ.clone(), vals).into(), errs);
    }
    if is_unsigned(id) {
        // Go's stringToUint.
        let bits = crate::expr::coerce::uint_bits(typ).unwrap_or(64);
        let mut vals = Vec::new();
        for i in 0..n {
            match strconv::parse_uint(bytes(i), bits) {
                Some(v) => vals.push(v),
                None => errs.push(i),
            }
        }
        return Res::with_errs(Uint::new(typ.clone(), vals).into(), errs);
    }
    if is_float(id) {
        // Go's stringToFloat.
        let mut vals = Vec::new();
        for i in 0..n {
            match strconv::parse_float(bytes(i)) {
                Some(v) => vals.push(v),
                None => errs.push(i),
            }
        }
        adjust_float_precision(&mut vals, id);
        return Res::with_errs(Float::new(typ.clone(), vals).into(), errs);
    }
    Res::fail()
}

/// The float in `b` converted to an int64 as Go's `nano.Duration(f)` and
/// `int64(f)` do, or `None` if it isn't a float.  A float out of the
/// range of an int64 (or NaN), whose conversion Go leaves to the
/// platform, is `None` too.
fn float_to_int64(b: &[u8]) -> Option<i64> {
    let f = strconv::parse_float(b)?;
    let r = from_float_overflow_check(&Type::INT64)?;
    in_float_range(f, r).then_some(f as i64)
}

/// Go's `adjustFloatPrecision`.
pub(crate) fn adjust_float_precision(vals: &mut [f64], id: u32) {
    if id == Primitive::Float16.id() {
        for v in vals.iter_mut() {
            *v = to_float16(*v);
        }
    } else if id == Primitive::Float32.id() {
        for v in vals.iter_mut() {
            *v = f64::from(*v as f32);
        }
    }
}

/// Go's `float64(float16.Fromfloat32(float32(v)).Float32())`.
pub(super) fn to_float16(v: f64) -> f64 {
    scode::decode_float(&scode::encode_float16(v as f32))
}

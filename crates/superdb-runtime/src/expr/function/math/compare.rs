//! `compare`, which Go implements as a `samFunc` wrapper (in
//! `runtime/expr/function/function.go`) of the sam package's `Compare`
//! (`runtime/sam/expr/function/compare.go`), which compares values with
//! `CompareValues` (`runtime/sam/expr/sort.go`) as a sort does.

use std::cmp::Ordering;
use std::net::IpAddr;
use std::sync::Arc;

use superdb_vector::scode::{
    self, Builder, Iter, decode_bool, decode_float, decode_int, decode_uint, untag,
};
use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::{Any, Error as ErrorVec, Int, Kind, bool_value, under, value_at};

use crate::context::Context;
use crate::expr::coerce::{is_float, is_number, is_signed, is_unsigned};
use crate::expr::function::Function;

/// Go's `Compare`.
pub struct Compare {
    rctx: Arc<Context>,
}

impl Compare {
    pub(super) fn new(rctx: &Arc<Context>) -> Compare {
        Compare { rctx: rctx.clone() }
    }
}

impl Function for Compare {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        // Go checks each row's values; each argument here holds values of
        // one type, so the checks of types are made once.
        if let Some(nulls_max) = args.get(2)
            && nulls_max.typ().under() != &Type::BOOL
        {
            let msg = "compare: nullsMax arg is not bool";
            return ErrorVec::new_wrapped(sctx, msg, nulls_max).into();
        }
        for arg in &args[..2] {
            if under(arg).kind() == Kind::Error {
                return arg.clone();
            }
        }
        let (mut ba, mut bb) = (Builder::new(), Builder::new());
        let mut vals = Vec::with_capacity(args[0].len() as usize);
        for i in 0..args[0].len() {
            let nulls_max = args.get(2).is_none_or(|v| bool_value(v, i));
            let (ta, a) = value_at(&mut ba, &args[0], i);
            let (tb, b) = value_at(&mut bb, &args[1], i);
            vals.push(compare_values((&ta, a), (&tb, b), nulls_max) as i64);
        }
        Int::new(Type::INT64, vals).into()
    }
}

/// A value: its type and body.
pub type Val<'a> = (&'a Type, &'a [u8]);

/// Go's `Value.Under`: `v` with its named, ref, union and super types
/// removed.  A value of a super type is its value in the fused type (Go's
/// `DerefSuper`).
fn under_value(mut v: Val<'_>) -> Val<'_> {
    loop {
        let typ = v.0.under();
        match view(typ) {
            TypeView::Union(types) => {
                let (tag, body) = untag(v.1);
                v = (&types[tag], body);
            }
            TypeView::Super(fused) => v = (fused, Iter::new(v.1).next_body()),
            _ => return (typ, v.1),
        }
    }
}

/// Go's `CompareValues`.
pub fn compare_values(a: Val, b: Val, nulls_max: bool) -> i32 {
    // Recursive through the elements of arrays and sets, which may nest
    // deeply.
    superdb_vector::stack::grow(|| {
        let a = under_value(a);
        let b = under_value(b);
        let (aid, bid) = (a.0.id(), b.0.id());
        let null = Type::NULL.id();
        match (aid == null, bid == null) {
            (true, true) => return 0,
            (true, false) => return if nulls_max { 1 } else { -1 },
            (false, true) => return if nulls_max { -1 } else { 1 },
            (false, false) => {}
        }
        if is_number(aid) && is_number(bid) {
            return compare_numbers(a, b);
        }
        // Compare the types, not their IDs, which mean different types in
        // different contexts.
        if a.0 != b.0 {
            return ord(superdb::compare_types(a.0, b.0));
        }
        if aid == Type::BOOL.id() {
            return ord(decode_bool(a.1).cmp(&decode_bool(b.1)));
        }
        if aid == Type::BYTES.id() || aid == Type::STRING.id() {
            return ord(a.1.cmp(b.1));
        }
        if aid == Type::IP.id() {
            return ord(ip_key(a.1).cmp(&ip_key(b.1)));
        }
        if aid == Type::NET.id() {
            // As comparisons order them: by address family (IPv4 first),
            // then prefix length, then address.
            let (na, nb) = (scode::decode_net(a.1), scode::decode_net(b.1));
            return ord(crate::expr::order::compare_nets(&na, &nb));
        }
        if aid == Type::TYPE.id() {
            return ord(compare_type_values(a.1, b.1));
        }
        if let TypeView::Array(inner) | TypeView::Set(inner) = view(a.0) {
            let (mut ait, mut bit) = (Iter::new(a.1), Iter::new(b.1));
            loop {
                if ait.done() {
                    return if bit.done() { 0 } else { -1 };
                }
                if bit.done() {
                    return 1;
                }
                let (aa, bb) = ((inner, ait.next_body()), (inner, bit.next_body()));
                let v = compare_values(aa, bb, nulls_max);
                if v != 0 {
                    return v;
                }
            }
        }
        ord(a.1.cmp(b.1))
    })
}

fn compare_type_values(a: &[u8], b: &[u8]) -> Ordering {
    thread_local! {
        /// The types of the type values compared, kept since decoding them
        /// is slow, above all if they're in scopes.
        static TYPES: superdb::Context = superdb::Context::new();
    }
    if a == b {
        return Ordering::Equal;
    }
    let compare = |tctx: &superdb::Context| {
        let a = superdb::decode_type_value(tctx, a).ok()?;
        let b = superdb::decode_type_value(tctx, b).ok()?;
        Some(superdb::compare_types(&a, &b))
    };
    // Global types of earlier comparisons may conflict with these, so if it
    // fails the types are decoded into a new context, as Go does for all.
    TYPES
        .with(|tctx| {
            if tctx.n_types() > 10_000 {
                tctx.reset();
            }
            compare(tctx)
        })
        .or_else(|| compare(&superdb::Context::new()))
        .unwrap_or_else(|| a.cmp(b))
}

fn ord(o: Ordering) -> i32 {
    o as i32
}

/// The order of an IP address as Go's `netip.Addr.Compare` gives it: by
/// bit length (Go's zero address, an empty body, first), then address.
fn ip_key(b: &[u8]) -> (u32, Vec<u8>) {
    match scode::decode_ip(b) {
        Ok(IpAddr::V4(a)) => (32, a.octets().to_vec()),
        Ok(IpAddr::V6(a)) => (128, a.octets().to_vec()),
        Err(_) => (0, Vec::new()),
    }
}

/// Go's `compareNumbers`.
fn compare_numbers(a: Val, b: Val) -> i32 {
    let (aid, bid) = (a.0.id(), b.0.id());
    if is_float(aid) {
        return compare_floats(decode_float(a.1), to_float(b));
    }
    if is_float(bid) {
        return compare_floats(to_float(a), decode_float(b.1));
    }
    if is_signed(aid) {
        let av = decode_int(a.1);
        if is_unsigned(bid) {
            if av < 0 {
                return -1;
            }
            return ord((av as u64).cmp(&decode_uint(b.1)));
        }
        return ord(av.cmp(&decode_int(b.1)));
    }
    if is_signed(bid) {
        let bv = decode_int(b.1);
        if is_unsigned(aid) {
            if bv < 0 {
                return 1;
            }
            return ord(decode_uint(a.1).cmp(&(bv as u64)));
        }
        return ord(decode_int(a.1).cmp(&bv));
    }
    ord(decode_uint(a.1).cmp(&decode_uint(b.1)))
}

/// Go's `toFloat` (`coerce.ToNumeric[float64]`).
fn to_float(v: Val) -> f64 {
    let id = v.0.id();
    if is_float(id) {
        decode_float(v.1)
    } else if is_signed(id) {
        decode_int(v.1) as f64
    } else {
        decode_uint(v.1) as f64
    }
}

/// Go's `coerce.CompareFloats`: NaN is greater than any other number.
fn compare_floats(a: f64, b: f64) -> i32 {
    match (a.is_nan(), b.is_nan()) {
        (false, false) => ord(a.partial_cmp(&b).unwrap_or(Ordering::Equal)),
        (an, bn) => ord(an.cmp(&bn)),
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use superdb::{Context, Type};

    /// Sorting type values isn't affected by others compared before, on the
    /// same thread, that define a name differently.
    #[test]
    fn conflicting_type_values() {
        let p = |def: &Type| {
            let sctx = Context::new();
            let p = sctx.lookup_type_named("p", def).unwrap();
            // Named types come first, though not in the order of the bytes.
            let types = [p.clone(), Type::STRING, sctx.lookup_type_array(&p)];
            let tvs = types.map(|t| sctx.lookup_type_value(&t).unwrap());
            assert!(tvs[0] > tvs[1]);
            tvs
        };
        for def in [Type::INT64, Type::STRING, Type::BOOL, Type::INT64] {
            let want = p(&def);
            for i in 0..want.len() {
                let mut got = want.clone();
                got.rotate_left(i);
                got.sort_by(|a, b| super::compare_type_values(a, b));
                assert_eq!(got, want, "{def}");
            }
        }
    }

    /// Types of different contexts may have the same ID, and the same type
    /// may have different IDs.
    #[test]
    fn compare_types_of_different_contexts() {
        let (a, b) = (rctx(), rctx());
        let arrays = vec_of(&a, &["[2]", "[1]"]);
        let err = vec_of(&b, &["error(\"x\")", "error(\"x\")"]);
        assert_eq!(arrays.typ().id(), err.typ().id());
        assert_eq!(
            call(&a, "compare", vec![arrays.clone(), err]),
            ["error(\"x\")", "error(\"x\")"]
        );
        let sets = vec_of(&b, &["set[1]", "set[1]"]);
        assert_ne!(arrays.typ().id(), sets.typ().id());
        assert_eq!(
            call(&a, "compare", vec![arrays.clone(), sets]),
            ["-1", "-1"]
        );
        let same = vec_of(&b, &["[1]", "[2]"]);
        assert_ne!(arrays.typ().id(), same.typ().id());
        assert_eq!(call(&a, "compare", vec![arrays, same]), ["1", "-1"]);
    }

    #[test]
    fn compare() {
        let r = rctx();
        let a = vec_of(
            &r,
            &[
                "2", "null", "0", "NaN", "[1,2]", "\"a\"", "1.1.1.1", "<int64>", "1::uint8",
            ],
        );
        let b = vec_of(
            &r,
            &[
                "\"1\"", "2", "0.", "+Inf", "[1,2,3]", "\"b\"", "::1", "<string>", "-1",
            ],
        );
        assert_eq!(
            call(&r, "compare", vec![a.clone(), b.clone()]),
            ["-1", "1", "0", "1", "-1", "-1", "-1", "-1", "1"]
        );
        let f = const_of(&r, "false", 9);
        assert_eq!(call(&r, "compare", vec![a.clone(), b.clone(), f])[1], "-1");
        let s = const_of(&r, "\"x\"", 9);
        assert_eq!(
            call(&r, "compare", vec![a.clone(), b, s])[0],
            "error({message:\"compare: nullsMax arg is not bool\",on:\"x\"})"
        );
        let e = vec_of(&r, &["error(1)"; 9]);
        assert_eq!(call(&r, "compare", vec![a, e])[0], "error(1)");
    }
}

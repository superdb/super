//! Casting to bool (Go's `runtime/expr/cast/bool.go`).

use superdb_vector::bitvec::Bits;
use superdb_vector::{Any, Bool, pick};

use super::{Res, length_of, slot, strconv};
use crate::context::Context;

/// Go's `castToBool`.
pub fn cast_to_bool(_rctx: &Context, vec: &Any, index: Option<&[u32]>) -> Res {
    match vec {
        Any::Int(v) => Res::ok(number_to_bool(&v.values, index, |v| v != 0).into()),
        Any::Uint(v) => Res::ok(number_to_bool(&v.values, index, |v| v != 0).into()),
        Any::Float(v) => Res::ok(number_to_bool(&v.values, index, |v| v != 0.0).into()),
        Any::Bool(_) => Res::ok(match index {
            Some(index) => pick(vec, index),
            None => vec.clone(),
        }),
        Any::String(v) => {
            let n = length_of(vec, index);
            let mut bools = Bits::new_false(n);
            let mut errs = Vec::new();
            let mut boollen = 0;
            for i in 0..n {
                match strconv::parse_bool(v.table().bytes(slot(index, i))) {
                    Some(b) => {
                        if b {
                            bools.set(boollen);
                        }
                        boollen += 1;
                    }
                    None => errs.push(i),
                }
            }
            bools.shorten(boollen);
            Res::with_errs(Bool::new(bools).into(), errs)
        }
        _ => Res::fail(),
    }
}

/// Go's `numberToBool`.
fn number_to_bool<E: Copy>(s: &[E], index: Option<&[u32]>, nonzero: impl Fn(E) -> bool) -> Bool {
    let n = match index {
        Some(index) => index.len() as u32,
        None => s.len() as u32,
    };
    let mut out = Bits::new_false(n);
    for i in 0..n {
        if nonzero(s[slot(index, i) as usize]) {
            out.set(i);
        }
    }
    Bool::new(out)
}

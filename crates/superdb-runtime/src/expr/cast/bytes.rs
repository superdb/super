//! Casting to bytes (Go's `runtime/expr/cast/bytes.go`).

use superdb_vector::{Any, Bytes, BytesTable, pick};

use super::{Res, length_of, slot};
use crate::context::Context;

/// Go's `castToBytes`.
pub fn cast_to_bytes(_rctx: &Context, vec: &Any, index: Option<&[u32]>) -> Res {
    let out: Any = match vec {
        Any::Bytes(_) => vec.clone(),
        Any::String(v) => Bytes::new(v.table().clone()).into(),
        Any::Uuid(v) => {
            let n = length_of(vec, index);
            let mut bytes = Vec::with_capacity(16 * n as usize);
            let mut offs = Vec::with_capacity(n as usize + 1);
            offs.push(0);
            for i in 0..n {
                bytes.extend_from_slice(&v.values[slot(index, i) as usize]);
                offs.push(bytes.len() as u32);
            }
            return Res::ok(Bytes::new(BytesTable::new(offs, bytes)).into());
        }
        _ => return Res::fail(),
    };
    Res::ok(match index {
        Some(index) => pick(&out, index),
        None => out,
    })
}

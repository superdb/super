//! Casting to uuid (Go's `runtime/expr/cast/uuid.go`).

use superdb_vector::{Any, Uuid};

use super::ip::pick_index;
use super::{Res, length_of, slot};
use crate::context::Context;

/// Go's `castToUUID`: casts strings in the forms `uuid::Uuid::try_parse`
/// accepts and 16-byte bytes values to uuid.
pub fn cast_to_uuid(_rctx: &Context, vec: &Any, index: Option<&[u32]>) -> Res {
    let parse: Box<dyn Fn(u32) -> Option<[u8; 16]>> = match vec {
        Any::Uuid(_) => return Res::ok(pick_index(vec, index)),
        Any::String(v) => Box::new(move |idx| {
            uuid::Uuid::try_parse_ascii(v.table().bytes(idx))
                .ok()
                .map(uuid::Uuid::into_bytes)
        }),
        Any::Bytes(v) => Box::new(move |idx| v.value(idx).try_into().ok()),
        _ => return Res::fail(),
    };
    let n = length_of(vec, index);
    let mut vals = Vec::new();
    let mut errs = Vec::new();
    for i in 0..n {
        match parse(slot(index, i)) {
            Some(u) => vals.push(u),
            None => errs.push(i),
        }
    }
    Res::with_errs(Uuid::new(vals).into(), errs)
}

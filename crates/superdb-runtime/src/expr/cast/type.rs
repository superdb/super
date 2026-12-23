//! Casting to type (Go's `runtime/expr/cast/type.go`).

use superdb::Value;
use superdb_vector::{Any, TypeValue};

use super::ip::pick_index;
use super::{Res, length_of, slot};
use crate::context::Context;

/// Go's `castToType`: casts the SUP text of a type value to the type.
pub fn cast_to_type(rctx: &Context, vec: &Any, index: Option<&[u32]>) -> Res {
    let sctx = &rctx.sctx;
    match vec {
        // Go returns the vector without applying index, which is wrong
        // for a view.
        Any::TypeValue(_) => Res::ok(pick_index(vec, index)),
        Any::String(v) => {
            let n = length_of(vec, index);
            let mut out = TypeValue::new_empty(sctx);
            let mut errs = Vec::new();
            for i in 0..n {
                match superdb::sup::parse_value(sctx, &v.value(slot(index, i))) {
                    Ok(Value::Type(ref typ)) => match sctx.translate_type(typ) {
                        Ok(typ) => out.append(&typ),
                        Err(_) => errs.push(i),
                    },
                    _ => errs.push(i),
                }
            }
            Res::with_errs(out.into(), errs)
        }
        _ => Res::fail(),
    }
}

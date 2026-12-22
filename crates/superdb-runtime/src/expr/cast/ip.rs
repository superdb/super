//! Casting to ip and net (Go's `runtime/expr/cast/ip.go`).

use superdb_vector::{Any, Ip, Net, pick};

use super::{Res, length_of, slot, strconv};
use crate::context::Context;

/// Go's `castToIP`.
pub fn cast_to_ip(_rctx: &Context, vec: &Any, index: Option<&[u32]>) -> Res {
    match vec {
        // Go returns the vector without applying index, which is wrong
        // for a view.
        Any::Ip(_) => Res::ok(pick_index(vec, index)),
        Any::String(v) => {
            let n = length_of(vec, index);
            let mut ips = Vec::new();
            let mut errs = Vec::new();
            for i in 0..n {
                match strconv::parse_ip(v.table().bytes(slot(index, i))) {
                    Some(ip) => ips.push(Some(ip)),
                    None => errs.push(i),
                }
            }
            Res::with_errs(Ip::new(ips).into(), errs)
        }
        _ => Res::fail(),
    }
}

/// Go's `castToNet`.
pub fn cast_to_net(_rctx: &Context, vec: &Any, index: Option<&[u32]>) -> Res {
    match vec {
        // As for an IP, Go ignores index.
        Any::Net(_) => Res::ok(pick_index(vec, index)),
        Any::String(v) => {
            let n = length_of(vec, index);
            let mut nets = Vec::new();
            let mut errs = Vec::new();
            for i in 0..n {
                match strconv::parse_prefix(v.table().bytes(slot(index, i))) {
                    Some(net) => nets.push(net),
                    None => errs.push(i),
                }
            }
            Res::with_errs(Net::new(nets).into(), errs)
        }
        _ => Res::fail(),
    }
}

/// The values of `vec` at the slots in `index`, if any.
pub(super) fn pick_index(vec: &Any, index: Option<&[u32]>) -> Any {
    match index {
        Some(index) => pick(vec, index),
        None => vec.clone(),
    }
}

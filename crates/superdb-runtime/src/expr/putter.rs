//! The put operator's evaluator (Go's `runtime/expr/putter.go`).

use std::sync::Arc;

use superdb_vector::{APPLY_NONE, Any, Dynamic, Error as ErrorVec, Kind, pick, stitch_vec};

use super::mapspread::{as_union, string_keyed_map};
use super::{BoxEval, Evaluator, SuperDefuse, apply_all};
use crate::context::Context;

/// Wraps the put operator's record expression (see
/// [`RecordExpr::new_put`](super::RecordExpr::new_put)) to give an error
/// for an input value that isn't a record or a map with string keys (Go's
/// `putter`).  An error passes through unchanged, and each member of a
/// union is handled as a value of its own type.
pub struct Putter {
    rctx: Arc<Context>,
    e: BoxEval,
    defuse: SuperDefuse,
}

impl Putter {
    /// Go's `NewPutter`.
    pub fn new(rctx: &Arc<Context>, e: BoxEval) -> Putter {
        Putter {
            rctx: rctx.clone(),
            e,
            defuse: SuperDefuse::new(rctx),
        }
    }
}

impl Evaluator for Putter {
    fn eval(&mut self, this: &Any) -> Any {
        // As in Go, defuse super values first so that a put on fused
        // records keeps the records' original shapes.
        let vec = self.defuse.eval(this);
        let sctx = &self.rctx.sctx;
        let e = &mut self.e;
        apply_all(
            APPLY_NONE,
            |vecs| {
                let vec = &vecs[0];
                let Some(u) = as_union(vec) else {
                    return put(sctx, e, vec, vec);
                };
                // Go's put fails on every value of a union, even a record
                // (DIVERGENCES.md).  Here each member is put into as a
                // value of its own type, and an error wraps the value of
                // the union.
                let d = u.dynamic();
                let rev = d.reverse_tag_map();
                let outs = d
                    .values
                    .iter()
                    .enumerate()
                    .map(|(tag, member)| put(sctx, e, member, &pick(vec, &rev[tag])))
                    .collect();
                // A member's result may itself be a Dynamic (e.g., a put
                // into a field of a union), which is flattened, as apply
                // does, since a Dynamic's vectors aren't Dynamics.
                stitch_vec(&Dynamic::new(d.tags.clone(), outs).into())
            },
            vec![vec],
        )
    }
}

/// Go's `putter.eval`: puts the fields of `e` into `vec`, whose values have
/// one type, or gives an error wrapping `on` (the values of `vec`, or of
/// the union whose member `vec` is) if they aren't records or maps with
/// string keys.  An error passes through.
fn put(sctx: &superdb::Context, e: &mut BoxEval, vec: &Any, on: &Any) -> Any {
    match vec.kind() {
        Kind::Record => e.eval(vec),
        // The fields are put into the map as keys (see RecordExpr::new_put).
        Kind::Map if string_keyed_map(vec).is_some() => e.eval(vec),
        Kind::Map => {
            ErrorVec::new_wrapped(sctx, "put: not a record or map with string keys", on).into()
        }
        Kind::Error => vec.clone(),
        _ => ErrorVec::new_wrapped(sctx, "put: not a record", on).into(),
    }
}

//! The values operator (Go's `runtime/op/values.go`).

use superdb_vector::{Any, Dynamic, stitch_vec};

use super::nones::{drop_plain_nones, drop_plain_nones_from};
use super::vsubquery::{Mapped, compose};
use crate::error::Result;
use crate::expr::BoxEval;
use crate::vio::{BoxPuller, Puller};

/// Outputs the values of `exprs` for each input value, interleaved (Go's
/// `Values`).  Plain none values are dropped.
pub struct Values {
    parent: BoxPuller,
    exprs: Vec<BoxEval>,
}

impl Values {
    /// Go's `NewValues`.
    pub fn new(parent: BoxPuller, exprs: Vec<BoxEval>) -> Values {
        Values { parent, exprs }
    }
}

impl Puller for Values {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        loop {
            let Some(val) = self.parent.pull(done)? else {
                return Ok(None);
            };
            if let Some(out) = eval_exprs(&mut self.exprs, &val).and_then(drop_plain_nones) {
                return Ok(Some(out));
            }
        }
    }
}

/// The values of `exprs` for each value of `this`, interleaved, or `None`
/// if there are no expressions.
fn eval_exprs(exprs: &mut [BoxEval], this: &Any) -> Option<Any> {
    let mut vals: Vec<Any> = exprs.iter_mut().map(|e| e.eval(this)).collect();
    if vals.len() > 1 {
        return Some(interleave(vals));
    }
    vals.pop()
}

/// What a [`Values`] of `exprs` outputs for `this` and the slots of `this`
/// it came from (Go's `Values.Map`), or `None` if it outputs nothing.
pub(super) fn map_values(exprs: &mut [BoxEval], this: &Any) -> Option<Mapped> {
    let out = drop_plain_nones_from(eval_exprs(exprs, this)?)?;
    let k = exprs.len() as u32;
    if k == 1 {
        return Some(out);
    }
    let from = (0..this.len() * k).map(|slot| slot / k).collect();
    Some(Mapped {
        vec: out.vec,
        from: compose(Some(from), out.from),
    })
}

/// Go's `interleave`: the values of `vals`, two or more vectors of the
/// same length, slot by slot.
fn interleave(vals: Vec<Any>) -> Any {
    let n = vals[0].len();
    let nvals = vals.len() as u32;
    let tags = (0..n * nvals).map(|k| k % nvals).collect();
    stitch_vec(&Dynamic::new(tags, vals).into())
}

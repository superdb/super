//! The values operator (Go's `runtime/op/values.go`).

use superdb_vector::{Any, Dynamic, stitch_vec};

use super::nones::drop_plain_nones;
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
            let mut vals: Vec<Any> = self.exprs.iter_mut().map(|e| e.eval(&val)).collect();
            let out = match vals.len() {
                0 => continue,
                1 => vals.pop().expect("one value"),
                _ => interleave(vals),
            };
            if let Some(out) = drop_plain_nones(out) {
                return Ok(Some(out));
            }
        }
    }
}

/// Go's `interleave`: the values of `vals`, two or more vectors of the
/// same length, slot by slot.
fn interleave(vals: Vec<Any>) -> Any {
    let n = vals[0].len();
    let nvals = vals.len() as u32;
    let tags = (0..n * nvals).map(|k| k % nvals).collect();
    stitch_vec(&Dynamic::new(tags, vals).into())
}

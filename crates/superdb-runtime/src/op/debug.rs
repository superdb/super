//! The debug operator (Go's `runtime/op/debug.go`).

use std::sync::Arc;

use superdb_vector::Any;

use super::filter::apply_mask;
use super::mux::Outputs;
use super::nones::drop_plain_nones;
use crate::context::Context;
use crate::error::Result;
use crate::expr::BoxEval;
use crate::vio::{BoxPuller, Puller};

/// The label of the output that debug values go to.  The `super` command
/// writes it to standard error.
pub const DEBUG_LABEL: &str = "debug";

/// Passes its input through unchanged and sends the values of `expr` on
/// it to the query's outputs labeled [`DEBUG_LABEL`] (Go's `Debug`).  With
/// a `filter`, `expr` sees only the values for which the filter is true.
/// As for the values operator, plain none values of `expr` are dropped.
/// If `outputs` is `None` (e.g., when an expression is evaluated at
/// compile time), the debug values are discarded.
pub struct Debug {
    rctx: Arc<Context>,
    parent: BoxPuller,
    expr: BoxEval,
    filter: Option<BoxEval>,
    outputs: Option<Arc<Outputs>>,
}

impl Debug {
    /// Go's `NewDebug`.
    pub fn new(
        rctx: &Arc<Context>,
        expr: BoxEval,
        filter: Option<BoxEval>,
        outputs: Option<Arc<Outputs>>,
        parent: BoxPuller,
    ) -> Debug {
        Debug {
            rctx: rctx.clone(),
            parent,
            expr,
            filter,
            outputs,
        }
    }
}

impl Puller for Debug {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            // Nothing downstream wants what the parent returns, so don't
            // debug it.  (Go debugs whatever its parent returns on a done
            // pull, but its parents return none there.)
            self.parent.pull(true)?;
            return Ok(None);
        }
        let Some(vec) = self.parent.pull(false)? else {
            return Ok(None);
        };
        let Some(outputs) = &self.outputs else {
            return Ok(Some(vec));
        };
        let filtered = match &mut self.filter {
            // Go evaluates expr on a nil vector when the filter is false
            // for every value, which panics for most expressions (see
            // port/DIVERGENCES.md).  Here there's nothing to debug.
            Some(filter) => apply_mask(&vec, &filter.eval(&vec)),
            None => Some(vec.clone()),
        };
        if let Some(filtered) = filtered
            && let Some(e) = drop_plain_nones(self.expr.eval(&filtered))
            && !e.is_empty()
        {
            outputs.send(&self.rctx, DEBUG_LABEL, e)?;
        }
        Ok(Some(vec))
    }
}

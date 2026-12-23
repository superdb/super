//! The output operator (Go's `runtime/op/output.go`).

use std::sync::Arc;

use superdb_vector::Any;

use super::mux::Outputs;
use super::nones::drop_plain_nones;
use crate::context::Context;
use crate::error::Result;
use crate::vio::{BoxPuller, Puller};

/// Sends each vector from its parent to the query's outputs, labeled with
/// the output's name, and as a leaf returns no values (Go's `Output`).
/// It's pulled by the mux (see [`super::Mux`]).  It drops plain none
/// values (see [`drop_plain_nones`]).  If `outputs` is `None` (e.g., when
/// an expression is evaluated at compile time), the values are discarded.
pub struct Output {
    rctx: Arc<Context>,
    parent: BoxPuller,
    outputs: Option<Arc<Outputs>>,
    label: String,
}

impl Output {
    /// Go's `NewOutput`.
    pub fn new(
        rctx: &Arc<Context>,
        parent: BoxPuller,
        outputs: Option<Arc<Outputs>>,
        label: &str,
    ) -> Output {
        if let Some(o) = &outputs {
            o.add_label(label);
        }
        Output {
            rctx: rctx.clone(),
            parent,
            outputs,
            label: label.to_string(),
        }
    }

    /// Sends the next vector from the parent to the outputs, and returns
    /// false at end of stream.
    fn send_next(&mut self) -> Result<bool> {
        let Some(vec) = self.parent.pull(false)? else {
            return Ok(false);
        };
        if let Some(vec) = drop_plain_nones(vec)
            && let Some(outputs) = &self.outputs
        {
            outputs.send(&self.rctx, &self.label, vec)?;
        }
        Ok(true)
    }
}

impl Puller for Output {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            return self.parent.pull(true);
        }
        while self.send_next()? {}
        Ok(None)
    }

    /// Sends one vector, so the mux can return it before this pulls the
    /// next.  Otherwise a query's whole output would wait in memory.
    #[cfg(feature = "single-thread")]
    fn pump(&mut self) -> Result<bool> {
        self.send_next()
    }
}

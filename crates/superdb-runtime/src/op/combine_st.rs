//! The combine operator, which joins parallel paths into one (Go's
//! `runtime/op/combine.go`), on one thread (the `single-thread` feature;
//! see combine.rs for the threaded one, whose behavior this follows).
//!
//! The combine pulls its parents itself, in turn, one vector from each,
//! so that parents that are branches of one fork take turns and none
//! gets far ahead of the others (what a branch is sent and hasn't taken
//! is queued in the fork's router).  A parent at end of stream waits
//! until every parent is; then the combine returns end of stream.

use std::sync::Arc;

use superdb_vector::Any;

use crate::context::Context;
use crate::error::{Error, Result};
use crate::op::router::DeepDrop;
use crate::vio::{BoxPuller, Puller};

/// Returns the vectors of its parents (Go's `Combine`).  A stream ends
/// when every parent's has ended.
pub struct Combine {
    rctx: Arc<Context>,
    parents: DeepDrop<Vec<BoxPuller>>,
    /// The parents at end of stream.
    eos: Vec<bool>,
    /// The parent to pull next.
    next: usize,
    /// An error from passing done upstream, for the next pull.
    pending_err: Option<Error>,
}

impl Combine {
    /// Go's `NewCombine`.
    pub fn new(rctx: &Arc<Context>, parents: Vec<BoxPuller>) -> Combine {
        Combine {
            rctx: rctx.clone(),
            eos: vec![false; parents.len()],
            parents: DeepDrop::new(parents),
            next: 0,
            pending_err: None,
        }
    }
}

impl Puller for Combine {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        self.rctx.err()?;
        let n = self.parents.len();
        if done {
            // Every parent whose stream hasn't ended passes done
            // upstream, and the next pull starts a new stream.
            for i in 0..n {
                if !self.eos[i]
                    && let Err(err) = self.parents[i].pull(true)
                {
                    self.pending_err.get_or_insert(err);
                }
                self.eos[i] = false;
            }
            return Ok(None);
        }
        if let Some(err) = self.pending_err.take() {
            return Err(err);
        }
        loop {
            let Some(i) = (0..n).map(|k| (self.next + k) % n).find(|&i| !self.eos[i]) else {
                // Every parent is at end of stream (or there are none).
                self.eos.iter_mut().for_each(|e| *e = false);
                return Ok(None);
            };
            self.next = (i + 1) % n;
            match self.parents[i].pull(false)? {
                Some(vec) => return Ok(Some(vec)),
                None => self.eos[i] = true,
            }
        }
    }
}

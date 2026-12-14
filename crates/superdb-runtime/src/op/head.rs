//! The head operator (Go's `runtime/op/head.go`).

use superdb_vector::{Any, pick};

use crate::error::Result;
use crate::vio::{BoxPuller, Puller};

/// Passes the first `limit` values of each stream (Go's `Head`).
pub struct Head {
    parent: BoxPuller,
    limit: i64,
    count: i64,
}

impl Head {
    /// Go's `NewHead`.
    pub fn new(parent: BoxPuller, limit: i64) -> Head {
        Head {
            parent,
            limit,
            count: 0,
        }
    }
}

impl Puller for Head {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if self.limit <= 0 {
            // Tell the parent at once that nothing's wanted.  (Go's head
            // returns EOS without pulling, which hangs a fork's router
            // that waits for this route.)
            self.parent.pull(true)?;
            return Ok(None);
        }
        if self.count >= self.limit {
            // At the limit, done was already sent upstream, so for either
            // sense of done, return EOS and reset.
            self.count = 0;
            return Ok(None);
        }
        if done {
            self.parent.pull(true)?;
            self.count = 0;
            return Ok(None);
        }
        loop {
            let vec = match self.parent.pull(false) {
                Ok(Some(vec)) => vec,
                res => {
                    self.count = 0;
                    return res;
                }
            };
            let remaining = self.limit - self.count;
            if remaining <= 0 {
                continue;
            }
            let n = i64::from(vec.len());
            if n < remaining {
                // This vector has fewer than the needed values.
                self.count += n;
                return Ok(Some(vec));
            }
            // This vector has at least the needed values, so tell the
            // parent we're done.
            self.parent.pull(true)?;
            self.count = self.limit;
            let index: Vec<u32> = (0..remaining as u32).collect();
            return Ok(Some(pick(&vec, &index)));
        }
    }
}

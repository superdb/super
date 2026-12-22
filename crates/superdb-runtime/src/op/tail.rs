//! The tail operator (Go's `runtime/op/tail.go`).

use std::collections::VecDeque;

use superdb_vector::{Any, pick};

use crate::error::Result;
use crate::vio::{BoxPuller, Puller};

/// Passes the last `limit` values of each stream (Go's `Tail`).
pub struct Tail {
    parent: BoxPuller,
    limit: i64,
    vecs: VecDeque<Any>,
    eos: bool,
}

impl Tail {
    /// Go's `NewTail`.
    pub fn new(parent: BoxPuller, limit: i64) -> Tail {
        Tail {
            parent,
            limit,
            vecs: VecDeque::new(),
            eos: false,
        }
    }

    /// Pulls the parent until EOS and returns vectors holding its last
    /// `limit` values.
    fn tail(&mut self) -> Result<VecDeque<Any>> {
        let mut vecs: VecDeque<Any> = VecDeque::new();
        let mut n: i64 = 0;
        while let Some(vec) = self.parent.pull(false)? {
            n += i64::from(vec.len());
            vecs.push_back(vec);
            while let Some(first) = vecs.front() {
                if n - i64::from(first.len()) < self.limit {
                    break;
                }
                // There are enough values without the first vector.
                n -= i64::from(first.len());
                vecs.pop_front();
            }
        }
        if n > self.limit
            && let Some(first) = vecs.front_mut()
        {
            // Too many values, so remove some from the first vector.
            let extra = (n - self.limit) as u32;
            let index: Vec<u32> = (extra..first.len()).collect();
            *first = pick(first, &index);
        }
        Ok(vecs)
    }
}

impl Puller for Tail {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if self.eos {
            // Done isn't checked here: after EOS, done isn't propagated.
            self.vecs.clear();
            self.eos = false;
            return Ok(None);
        }
        if done {
            self.vecs.clear();
            self.eos = false;
            return self.parent.pull(true);
        }
        if self.vecs.is_empty() {
            let vecs = self.tail()?;
            if vecs.is_empty() {
                return Ok(None);
            }
            self.vecs = vecs;
        }
        let vec = self.vecs.pop_front();
        if self.vecs.is_empty() {
            self.eos = true;
        }
        Ok(vec)
    }
}

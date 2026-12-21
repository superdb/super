//! Materialized queries (Go's `runtime/op/materialized.go`).
//!
//! A `let` (or a CTE) the compiler materializes is a query computed once
//! and read by each of its [`MaterializedScan`](superdb_dag::MaterializedScan)s.
//! The first scan to pull a vector the query hasn't produced yet pulls it
//! from the query, and every scan reads the vectors kept so far.

use std::sync::{Arc, Mutex};

use superdb_vector::Any;

use crate::error::{Error, Result};
use crate::vio::{BoxPuller, Puller};

/// The results of a materialized query, shared by its scans (Go's
/// `Materialized`).
pub struct Materialized {
    state: Mutex<State>,
}

struct State {
    parent: BoxPuller,
    eos: bool,
    err: Option<Error>,
    vecs: Vec<Any>,
}

impl Materialized {
    /// Go's `NewMaterialized`.
    pub fn new(parent: BoxPuller) -> Arc<Materialized> {
        Arc::new(Materialized {
            state: Mutex::new(State {
                parent,
                eos: false,
                err: None,
                vecs: Vec::new(),
            }),
        })
    }

    /// A new scan of the query's results (Go's `NewPuller`).
    pub fn new_puller(self: &Arc<Self>) -> MaterializedPuller {
        MaterializedPuller {
            m: self.clone(),
            next: 0,
        }
    }

    /// The `i`th vector of the query's results, pulling the query as
    /// needed, `None` past the end, or the query's error.
    fn pull(&self, i: usize) -> Result<Option<Any>> {
        // A panic while the lock is held is a bug that has already ended
        // the query, so a poisoned lock is taken as is.
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while i >= s.vecs.len() && !s.eos && s.err.is_none() {
            match s.parent.pull(false) {
                Err(err) => s.err = Some(err),
                Ok(None) => s.eos = true,
                Ok(Some(vec)) => s.vecs.push(vec),
            }
        }
        if let Some(vec) = s.vecs.get(i) {
            return Ok(Some(vec.clone()));
        }
        match &s.err {
            Some(err) => Err(err.clone()),
            None => Ok(None),
        }
    }
}

/// A scan of a materialized query's results (Go's `materializedPuller`).
/// Each stream it returns is all of the results, from the start.
pub struct MaterializedPuller {
    m: Arc<Materialized>,
    next: usize,
}

impl Puller for MaterializedPuller {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.next = 0;
            return Ok(None);
        }
        let res = self.m.pull(self.next);
        match &res {
            Ok(Some(_)) => self.next += 1,
            _ => self.next = 0,
        }
        res
    }
}

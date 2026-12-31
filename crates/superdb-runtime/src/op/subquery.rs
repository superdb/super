//! Subqueries as expressions (Go's `runtime/op/subquery.go` and
//! `runtime/op/cachedsubquery.go`).
//!
//! A correlated subquery, like `values (unnest a | sum(this))` or the
//! subquery that `unnest e into (query)` compiles to, runs its body once
//! per input value: the [`Subquery`] evaluator hands each value to the
//! body's first operator, a [`SubqueryInput`], as a stream of one vector
//! of length one, and pulls the body to the end of that stream.  An
//! uncorrelated subquery (the compiler marks it materialized) runs once,
//! in a [`CachedSubquery`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossbeam_channel::{Receiver, Sender, select};
use superdb_vector::{Any, Dynamic, Error as ErrorVec, NoneVec, Null, pick, stitch_vec};

use crate::context::{Context, canceled};
use crate::error::Result;
use crate::expr::Evaluator;
use crate::expr::merge::merge_same_types;
use crate::vio::{BoxPuller, Puller};

/// A correlated subquery (Go's `Subquery`), with an `eval` method to act as
/// an expression.  For each slot of `this`, it sends a one-slot vector to
/// the body's [`SubqueryInput`], pulls the body until end of stream, and
/// takes the one value the body produced as the slot's result.  If the
/// body produces no values, the result is null if `sql` is true (as in
/// SQL) and otherwise none.
///
/// Go compiles a fresh copy of a subquery when a recursive function
/// re-enters it.  Here `eval` takes `&mut self`, so a subquery can't be
/// re-entered: each level of a recursion has its own copy of the
/// function's body, subqueries included (see
/// [`Udf`](crate::expr::udf::Udf)).
pub struct Subquery {
    rctx: Arc<Context>,
    sql: bool,
    body: Option<BoxPuller>,
    tx: Sender<Any>,
    /// The input's receiver, for draining a value the body didn't take.
    rx: Receiver<Any>,
    /// Shared with the input: it has returned this slot's value, so its
    /// next pull returns end of stream (Go's `eos`).
    eos: Arc<AtomicBool>,
}

/// The first operator of a subquery's body (Go's `Subquery.Pull`): for
/// each value the subquery evaluates, it returns that value and then end
/// of stream.  It may be pulled from another thread (e.g., by a fork's
/// router in the body), which then blocks until the next value or the
/// end of the query.
pub struct SubqueryInput {
    rctx: Arc<Context>,
    rx: Receiver<Any>,
    eos: Arc<AtomicBool>,
}

impl Subquery {
    /// Go's `NewSubquery`.  It returns the subquery and the input that
    /// rungen makes the parent of the body.  Set the body with
    /// [`Subquery::set_body`] before evaluating.
    pub fn new(rctx: &Arc<Context>, sql: bool) -> (Subquery, SubqueryInput) {
        // Go's channel has a buffer of one, so eval can send before the
        // body pulls.
        let (tx, rx) = crossbeam_channel::bounded(1);
        let eos = Arc::new(AtomicBool::new(false));
        let input = SubqueryInput {
            rctx: rctx.clone(),
            rx: rx.clone(),
            eos: eos.clone(),
        };
        let sub = Subquery {
            rctx: rctx.clone(),
            sql,
            body: None,
            tx,
            rx,
            eos,
        };
        (sub, input)
    }

    /// Go's `SetBody`.
    pub fn set_body(&mut self, body: Option<BoxPuller>) {
        self.body = body;
    }

    /// Go's `bodyErr`: returns `err` as an error value after resetting the
    /// body so that it's ready for the next value.  The body stopped at
    /// the error, so it may not have pulled this subquery to end of
    /// stream and its operators may hold partial state.
    fn body_err(&mut self, msg: &str) -> Any {
        if let Some(body) = &mut self.body {
            // Go ignores this error too: the first one is reported.
            let _ = body.pull(true);
        }
        self.eos.store(false, Ordering::SeqCst);
        let _ = self.rx.try_recv();
        ErrorVec::new_string(&self.rctx.sctx, msg, 1).into()
    }
}

/// The number of rows' values a subquery merges at a time.
const MERGE_ROWS: usize = 256;

impl Evaluator for Subquery {
    fn eval(&mut self, this: &Any) -> Any {
        let rctx = self.rctx.clone();
        let sctx = &rctx.sctx;
        let mut vecs = Vec::with_capacity((this.len() as usize).min(MERGE_ROWS));
        let mut merged = Vec::new();
        for i in 0..this.len() {
            if let Err(err) = self.rctx.err() {
                return ErrorVec::new_string(sctx, err.message(), this.len()).into();
            }
            // A value the body didn't pull for the last slot (e.g., one
            // whose body passed done before pulling it) must not become
            // this slot's input.  Go leaves it in the channel, where it
            // blocks this send (see port/DIVERGENCES.md).
            let _ = self.rx.try_recv();
            self.tx
                .try_send(pick(this, &[i]))
                .expect("the subquery is the only sender, and it drained the channel");
            let Some(body) = &mut self.body else {
                // Go's compiler always gives a body; a nil one crashes.
                return ErrorVec::new_string(sctx, "internal error: subquery has no body", 1)
                    .into();
            };
            let vec = match subquery_body_pull(&self.rctx, body, self.sql) {
                Ok(vec) => vec,
                Err(err) => self.body_err(err.message()),
            };
            vecs.push(vec);
            // Merge the rows' values as they come, so a long vector's
            // one-row vectors aren't all held until the end.
            if vecs.len() == MERGE_ROWS && (i as usize + 1) < this.len() as usize {
                let n = vecs.len() as u32;
                merged.push(build_dynamic(std::mem::take(&mut vecs), n));
            }
        }
        if merged.is_empty() {
            return build_dynamic(vecs, this.len());
        }
        if !vecs.is_empty() {
            let n = vecs.len() as u32;
            merged.push(build_dynamic(vecs, n));
        }
        crate::expr::chunked::concat(merged)
    }
}

impl Puller for SubqueryInput {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            // The body is done with the current value whether or not it
            // pulled it, so don't block waiting for another.
            self.eos.store(false, Ordering::SeqCst);
            return Ok(None);
        }
        if self.eos.swap(false, Ordering::SeqCst) {
            return Ok(None);
        }
        self.eos.store(true, Ordering::SeqCst);
        select! {
            recv(self.rx) -> msg => match msg {
                Ok(vec) => Ok(Some(vec)),
                // The subquery is gone, so there are no more values.
                Err(_) => Ok(None),
            },
            recv(self.rctx.done()) -> _ => Err(canceled()),
        }
    }
}

/// An uncorrelated subquery, which is evaluated once (Go's
/// `cachedSubquery`).  If it produces no values, its value is null if
/// `sql` is true (as in SQL) and otherwise none.
pub struct CachedSubquery {
    rctx: Arc<Context>,
    body: BoxPuller,
    sql: bool,
    cached: Option<Any>,
}

impl CachedSubquery {
    /// Go's `NewCachedSubquery`.
    pub fn new(rctx: &Arc<Context>, body: BoxPuller, sql: bool) -> CachedSubquery {
        CachedSubquery {
            rctx: rctx.clone(),
            body,
            sql,
            cached: None,
        }
    }
}

impl Evaluator for CachedSubquery {
    fn eval(&mut self, this: &Any) -> Any {
        let cached = self.cached.get_or_insert_with(|| {
            subquery_body_pull(&self.rctx, &mut self.body, self.sql).unwrap_or_else(|err| {
                ErrorVec::new_string(&self.rctx.sctx, err.message(), 1).into()
            })
        });
        let index = vec![0u32; this.len() as usize];
        pick(cached, &index)
    }
}

/// The error of a subquery whose body outputs more than one value.
pub(super) const MULTIPLE_VALUES: &str =
    "query expression produced multiple values (consider [subquery])";

/// Go's `subqueryBodyPull`: pulls the result of one subquery evaluation
/// from `p`.  An error from `p` is returned as an error so the caller can
/// reset the body.
///
/// Unlike Go, it skips empty vectors, which hold no values.  (Go takes an
/// empty vector as the result, which shortens the subquery's result.)
fn subquery_body_pull(rctx: &Context, p: &mut BoxPuller, sql: bool) -> Result<Any> {
    let Some(vec) = pull_nonempty(p)? else {
        return Ok(if sql {
            Null::new(1).into()
        } else {
            NoneVec::new(1).into()
        });
    };
    let vec2 = pull_nonempty(p)?;
    if vec2.is_some() {
        p.pull(true)?;
    }
    if vec2.is_some() || vec.len() > 1 {
        return Ok(ErrorVec::new_string(&rctx.sctx, MULTIPLE_VALUES, 1).into());
    }
    Ok(vec)
}

/// Pulls `p` until it returns a vector with values or end of stream.
fn pull_nonempty(p: &mut BoxPuller) -> Result<Option<Any>> {
    loop {
        match p.pull(false)? {
            Some(vec) if vec.is_empty() => continue,
            other => return Ok(other),
        }
    }
}

/// Go's `vbuild.DynamicBuilder` as `Subquery.Eval` uses it: the
/// one-value vectors `vecs`, in order, as one vector, which is a Dynamic
/// if their types differ.
pub(super) fn build_dynamic(vecs: Vec<Any>, n: u32) -> Any {
    if vecs.len() == 1 {
        return vecs.into_iter().next().expect("one vector");
    }
    let d: Any = Dynamic::new((0..n).collect(), vecs).into();
    // A body's result may itself be a Dynamic (of one value), so flatten
    // those before merging the vectors of each type.
    merge_same_types(&stitch_vec(&d))
}

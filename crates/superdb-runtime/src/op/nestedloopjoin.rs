//! The nested loop join operator (Go's `runtime/op/nestedloopjoin.go`).
//!
//! Like the hash join, it reads both parents at once until one ends
//! ([`pull_race`]).  That side, wholly in memory (it doesn't spill, as in
//! Go), is the inner loop, and the other side, streamed, is the outer
//! loop.  Go runs the loops in a coroutine (`iter.Pull2`); this one keeps
//! their positions in a [`Run`] and returns a vector at a time.
//!
//! Go's full join emits no unmatched rows; this one emits both sides'
//! (port/DIVERGENCES.md).

use std::sync::Arc;

use superdb_vector::{Any, pick};

use crate::context::Context;
use crate::error::Result;
use crate::expr::BoxEval;
use crate::op::filter::bool_mask;
use crate::op::hashjoin::{BufPuller, Style, make_records, pull_race};
use crate::vio::{BoxPuller, Puller};

/// Joins its parents' pairs of rows for which a condition is true, or
/// every pair for a cross join (Go's `nestedLoopJoin`).
pub struct NestedLoopJoin {
    rctx: Arc<Context>,
    left: BoxPuller,
    right: BoxPuller,
    style: Style,
    left_alias: String,
    right_alias: String,
    /// The condition, absent only for a cross join.
    cond: Option<BoxEval>,
    run: Option<Run>,
}

/// The state of the loops.
struct Run {
    /// The outer loop's side, buffered by pull_race.
    outer: BufPuller,
    /// The inner loop's side, all of it.
    inner: Vec<Any>,
    inner_is_left: bool,
    /// Which rows of each inner vector matched, when the inner side's
    /// unmatched rows are emitted.
    inner_hits: Option<Vec<Vec<bool>>>,
    /// Which rows of the outer vector matched, when the outer side's
    /// unmatched rows are emitted.
    outer_hits: Option<Vec<bool>>,
    /// The outer vector, its row `i` and the inner vector `j` to join next.
    outer_vec: Option<Any>,
    i: u32,
    j: usize,
    /// The next inner vector whose unmatched rows to emit, once the outer
    /// side ends.
    drain: Option<usize>,
}

impl NestedLoopJoin {
    /// Go's `NewNestedLoopJoin`.
    pub fn new(
        rctx: &Arc<Context>,
        left: BoxPuller,
        right: BoxPuller,
        style: Style,
        left_alias: &str,
        right_alias: &str,
        cond: Option<BoxEval>,
    ) -> NestedLoopJoin {
        NestedLoopJoin {
            rctx: rctx.clone(),
            left,
            right,
            style,
            left_alias: left_alias.to_string(),
            right_alias: right_alias.to_string(),
            cond,
            run: None,
        }
    }

    /// Starts a run: races the parents and sets up the loops.
    fn start(&mut self) -> Result<()> {
        let (left, right) = pull_race(&self.rctx, &mut self.left, &mut self.right)?;
        // The side at EOS is the inner loop.
        let inner_is_left = left.eos;
        let (outer, inner) = if inner_is_left {
            (right, left)
        } else {
            (left, right)
        };
        let (keeps_inner, keeps_outer) = if inner_is_left {
            (self.style.keeps_left(), self.style.keeps_right())
        } else {
            (self.style.keeps_right(), self.style.keeps_left())
        };
        let inner: Vec<Any> = inner.vecs.into();
        let inner_hits = keeps_inner.then(|| {
            inner
                .iter()
                .map(|vec| vec![false; vec.len() as usize])
                .collect()
        });
        self.run = Some(Run {
            outer,
            inner,
            inner_is_left,
            inner_hits,
            outer_hits: keeps_outer.then(Vec::new),
            outer_vec: None,
            i: 0,
            j: 0,
            drain: None,
        });
        Ok(())
    }

    /// Returns the next vector of the join, or `None` when it's done (the
    /// body of Go's `join`).
    fn next(&mut self) -> Result<Option<Any>> {
        loop {
            // The loops can run long without output (a condition that
            // rarely holds), so they check for cancellation each turn.
            self.rctx.err()?;
            let run = self.run.as_mut().expect("join run");
            if let Some(k) = run.drain {
                let Some(hits) = &run.inner_hits else {
                    return Ok(None);
                };
                if k >= hits.len() {
                    return Ok(None);
                }
                run.drain = Some(k + 1);
                let alias = alias(&self.left_alias, &self.right_alias, run.inner_is_left);
                if let Some(vec) = misses(&self.rctx, &run.inner[k], &hits[k], alias)? {
                    return Ok(Some(vec));
                }
                continue;
            }
            let Some(outer_vec) = run.outer_vec.clone() else {
                let parent = if run.inner_is_left {
                    &mut self.right
                } else {
                    &mut self.left
                };
                match run.outer.pull(parent, false)? {
                    Some(vec) => {
                        if let Some(hits) = &mut run.outer_hits {
                            hits.clear();
                            hits.resize(vec.len() as usize, false);
                        }
                        run.outer_vec = Some(vec);
                        run.i = 0;
                        run.j = 0;
                    }
                    None => run.drain = Some(0),
                }
                continue;
            };
            if run.i >= outer_vec.len() {
                run.outer_vec = None;
                if let Some(hits) = &run.outer_hits {
                    let alias = alias(&self.left_alias, &self.right_alias, !run.inner_is_left);
                    if let Some(vec) = misses(&self.rctx, &outer_vec, hits, alias)? {
                        return Ok(Some(vec));
                    }
                }
                continue;
            }
            if run.j >= run.inner.len() {
                run.i += 1;
                run.j = 0;
                continue;
            }
            let (i, j) = (run.i, run.j);
            run.j += 1;
            let inner_vec = run.inner[j].clone();
            let slot = vec![i; inner_vec.len() as usize];
            let outer_slot = pick(&outer_vec, &slot);
            let (left, right) = if run.inner_is_left {
                (inner_vec, outer_slot)
            } else {
                (outer_slot, inner_vec)
            };
            let names = [self.left_alias.as_str(), self.right_alias.as_str()];
            let joined = make_records(&self.rctx, &names, vec![left, right])?;
            let Some(cond) = &mut self.cond else {
                // A cross join.
                return Ok(Some(joined));
            };
            // Condition errors are ignored.
            let hits = bool_mask(&cond.eval(&joined));
            let run = self.run.as_mut().expect("join run");
            if let Some(inner_hits) = &mut run.inner_hits {
                for &h in &hits {
                    inner_hits[j][h as usize] = true;
                }
            }
            if let Some(outer_hits) = &mut run.outer_hits
                && !hits.is_empty()
            {
                outer_hits[i as usize] = true;
            }
            if self.style == Style::Anti || hits.is_empty() {
                continue;
            }
            if hits.len() < joined.len() as usize {
                return Ok(Some(pick(&joined, &hits)));
            }
            return Ok(Some(joined));
        }
    }
}

fn alias<'a>(left_alias: &'a str, right_alias: &'a str, left: bool) -> &'a str {
    if left { left_alias } else { right_alias }
}

/// Returns records with field `alias` holding the rows of `vec` that
/// `hits` doesn't mark, if any (Go's `makeHitsResult`).
fn misses(rctx: &Context, vec: &Any, hits: &[bool], alias: &str) -> Result<Option<Any>> {
    let index: Vec<u32> = (0..vec.len()).filter(|&k| !hits[k as usize]).collect();
    if index.is_empty() {
        return Ok(None);
    }
    make_records(rctx, &[alias], vec![pick(vec, &index)]).map(Some)
}

impl Puller for NestedLoopJoin {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.run = None;
            self.left.pull(true)?;
            self.right.pull(true)?;
            return Ok(None);
        }
        if self.run.is_none() {
            self.start()?;
        }
        let res = self.next();
        if !matches!(res, Ok(Some(_))) {
            self.run = None;
        }
        res
    }
}

//! Correlated subqueries evaluated a vector at a time (Go's
//! `runtime/op/vsubquery.go`).
//!
//! A [`Subquery`](super::Subquery) runs its body once for each input value.
//! If the body has only operators that keep no state between values (filter,
//! values, put, drop, rename and unnest) and aggregates without keys, a
//! [`VectorSubquery`] evaluates it for many values at once instead,
//! following which input value (its *rid*) each value came from.
//!
//! The results are those of a [`Subquery`](super::Subquery).  Where that
//! isn't sure, the subquery evaluates one input value at a time, with the
//! same steps.

use std::collections::HashMap;
use std::mem::size_of_val;
use std::sync::Arc;

use superdb_vector::{
    Any, Dynamic, Error as ErrorVec, Kind, NoneVec, Null, merge, pick, stitch_vec, under,
};

use super::aggregate::{OneRow, Segmented};
use super::filter::map_filter;
use super::subquery::{MULTIPLE_VALUES, build_dynamic};
use super::unnest::Unnester;
use super::values::map_values;
use crate::context::Context;
use crate::expr::merge::merge_same_types;
use crate::expr::{BoxEval, Evaluator};

/// The number of input values evaluated first.  Later runs have more
/// values, if what they hold is small (see [`VectorSubquery::next_run`]).
const FIRST_RUN: u32 = 8;
/// The most input values in the first run of a vector after the first, whose
/// values may be larger than those of the vectors before it.
const MAX_FIRST_RUN: u32 = 512;
/// How many times larger a run may be than the one before.
const GROWTH: u32 = 8;
/// The bytes of values a step of a run should output at most.
const RUN_BYTES: usize = 1 << 20;
/// The number of values in one input value's evaluation from which it's best
/// done alone: what evaluating many at once saves is a cost per input value,
/// which is small next to that of this many values.
const ALONE_VALUES: usize = 512;
/// The values an unnest outputs at most at once, unless they come from one
/// input value.
const RUN_VALUES: usize = 1 << 16;

/// The values an operator outputs for a vector and the slots of that vector
/// they came from, in increasing order.
pub(crate) struct Mapped {
    pub(crate) vec: Any,
    /// `None` if each slot of `vec` came from the same slot of the input or
    /// if the slots don't matter.
    pub(crate) from: Option<Vec<u32>>,
}

/// The slots `a[b[k]]`, where `None` stands for the slots 0, 1, 2, ...
pub(crate) fn compose(a: Option<Vec<u32>>, b: Option<Vec<u32>>) -> Option<Vec<u32>> {
    match (a, b) {
        (Some(a), Some(b)) => Some(b.iter().map(|&k| a[k as usize]).collect()),
        (a, b) => a.or(b),
    }
}

/// An operator in the body of a [`VectorSubquery`].
pub(crate) enum Step {
    Filter(BoxEval),
    Values(Vec<BoxEval>),
    Unnest(Unnester),
    Aggregate(Segmented),
}

/// A correlated subquery whose body is a sequence of [`Step`]s (Go's
/// `VectorSubquery`).
///
/// It evaluates its input in runs so that it doesn't hold all of the body's
/// intermediate values at once, which can be many times larger than the
/// input.
pub(crate) struct VectorSubquery {
    rctx: Arc<Context>,
    sql: bool,
    steps: Vec<Step>,
    /// Whether the steps output just one vector for one input value, and not
    /// a Dynamic that may have empty vectors.
    ordered: bool,
    /// How many copies of this subquery's body may be evaluating at once,
    /// each holding a run, because a function calls itself.
    depth: usize,
    /// Whether to evaluate one input value at a time.
    one_row: bool,
    /// The number of input values to evaluate next.
    rows: u32,
    /// The bytes that the largest output of a step held in this run.
    peak: usize,
    /// The number of values in the longest output of a step in this run.
    longest: usize,
}

impl VectorSubquery {
    pub(crate) fn new(
        rctx: &Arc<Context>,
        sql: bool,
        steps: Vec<Step>,
        ordered: bool,
        depth: usize,
        one_row: bool,
    ) -> VectorSubquery {
        VectorSubquery {
            rctx: rctx.clone(),
            sql,
            steps,
            ordered,
            depth: depth.max(1),
            one_row,
            rows: FIRST_RUN,
            peak: 0,
            longest: 0,
        }
    }

    /// The number of input values to evaluate after a run of `n`.
    fn next_run(&self, n: u32) -> u32 {
        if self.longest >= n as usize * ALONE_VALUES {
            return 1;
        }
        let fit = n as usize * (RUN_BYTES / self.depth) / self.peak.max(1);
        let most = (RUN_VALUES / self.depth).min(self.rows.saturating_mul(GROWTH) as usize);
        fit.min(most).max(1) as u32
    }

    /// Evaluates the steps from `first` on the values `vec`, which came from
    /// the input values `rids` of the `n` in this run, and adds a vector of
    /// the results of some of the `n`, in order, to `outs` until it has them
    /// all.
    fn run(
        &mut self,
        first: usize,
        mut vec: Option<Any>,
        mut rids: Option<Vec<u32>>,
        n: u32,
        outs: &mut Vec<Any>,
    ) -> Result<(), OneRow> {
        for k in first..self.steps.len() {
            let mapped = match (&mut self.steps[k], vec.take()) {
                (Step::Aggregate(agg), vec) => {
                    let vec = agg.eval(vec.as_ref(), rids.take(), n)?;
                    Some(Mapped { vec, from: None })
                }
                (_, None) => None,
                (Step::Filter(e), Some(vec)) => map_filter(e, vec),
                (Step::Values(exprs), Some(vec)) => map_values(exprs, &vec),
                (Step::Unnest(u), Some(vec)) => {
                    let lists = u.eval(&vec);
                    drop(vec);
                    if n > 1 {
                        let lengths = u.lengths(&lists);
                        let parts = split(&lengths, rids.as_deref(), n, RUN_VALUES / self.depth);
                        if parts.len() > 1 {
                            let total: usize = lengths.iter().map(|&len| len as usize).sum();
                            self.peak = self.peak.max(total * size_of::<u64>());
                            self.longest = self.longest.max(total);
                            return self.run_parts(k, &lists, rids, parts, outs);
                        }
                    }
                    u.map(&lists, n > 1)
                }
            };
            let Some(mapped) = mapped else {
                rids = None;
                continue;
            };
            if !self.one_row {
                // What an aggregation outputs is new, even in a view.
                let new = matches!(self.steps[k], Step::Aggregate(_));
                self.peak = self.peak.max(owned_size(&mapped.vec, new));
                self.longest = self.longest.max(mapped.vec.len() as usize);
            }
            // The slots of just one input value don't matter.
            rids = if n > 1 {
                compose(rids, mapped.from)
            } else {
                None
            };
            vec = Some(mapped.vec);
        }
        if n > 1 && !self.ordered && vec.as_ref().is_some_and(has_types) {
            // A Subquery's result has its vectors in the order of their first
            // values, but counting the empty vectors that, e.g., a union
            // leaves in the result for one input value.
            return Err(OneRow);
        }
        outs.push(self.results(vec, rids, n));
        Ok(())
    }

    /// Finishes a run from step `k`, an unnest, whose values to unnest are
    /// `lists`, one part at a time.
    fn run_parts(
        &mut self,
        k: usize,
        lists: &Any,
        rids: Option<Vec<u32>>,
        parts: Vec<Part>,
        outs: &mut Vec<Any>,
    ) -> Result<(), OneRow> {
        for part in parts {
            let n = part.rids.end - part.rids.start;
            let slots: Vec<u32> = part.slots.clone().collect();
            let Step::Unnest(u) = &mut self.steps[k] else {
                unreachable!("only an unnest is split");
            };
            let mapped = if slots.is_empty() {
                None
            } else {
                u.map(&pick(lists, &slots), n > 1)
            };
            let (vec, rids) = match mapped {
                Some(m) if n == 1 => (Some(m.vec), None),
                Some(m) => {
                    let rids = slots
                        .iter()
                        .map(|&s| rids.as_ref().map_or(s, |r| r[s as usize]) - part.rids.start)
                        .collect();
                    (Some(m.vec), compose(Some(rids), m.from))
                }
                None => (None, None),
            };
            self.run(k + 1, vec, rids, n, outs)?;
        }
        Ok(())
    }

    /// The result for each of `n` input values, given the values the body
    /// output, `vec`, and the input values they came from, `rids` (Go's
    /// `assemble`).
    fn results(&self, vec: Option<Any>, rids: Option<Vec<u32>>, n: u32) -> Any {
        let Some(vec) = vec else {
            return self.empty(n);
        };
        if n == 1 && vec.len() > 1 {
            return ErrorVec::new_string(&self.rctx.sctx, MULTIPLE_VALUES, 1).into();
        }
        let Some(rids) = rids else {
            return vec;
        };
        const VALUE: u32 = 0;
        const EMPTY: u32 = 1;
        const MULTIPLE: u32 = 2;
        let mut tags = vec![EMPTY; n as usize];
        let mut index = Vec::with_capacity(n as usize);
        let mut multiple = 0;
        let mut slot = 0;
        for run in rids.chunk_by(|a, b| a == b) {
            tags[run[0] as usize] = if run.len() == 1 {
                index.push(slot);
                VALUE
            } else {
                multiple += 1;
                MULTIPLE
            };
            slot += run.len() as u32;
        }
        if index.len() == n as usize {
            return if index.len() == vec.len() as usize {
                vec
            } else {
                pick(&vec, &index)
            };
        }
        let empty = n - index.len() as u32 - multiple;
        let error = ErrorVec::new_string(&self.rctx.sctx, MULTIPLE_VALUES, multiple);
        if multiple == n {
            return error.into();
        }
        let vals = vec![pick(&vec, &index), self.empty(empty), error.into()];
        stitch_vec(&Dynamic::new(tags, vals).into())
    }

    /// The results for `n` input values for which the body output nothing.
    fn empty(&self, n: u32) -> Any {
        if self.sql {
            Null::new(n).into()
        } else {
            NoneVec::new(n).into()
        }
    }
}

impl Evaluator for VectorSubquery {
    fn eval(&mut self, this: &Any) -> Any {
        let n = this.len();
        let mut outs = Vec::new();
        let mut start = 0;
        self.rows = self.rows.min(MAX_FIRST_RUN);
        while start < n {
            if let Err(err) = self.rctx.err() {
                return ErrorVec::new_string(&self.rctx.sctx, err.message(), n).into();
            }
            let len = if self.one_row {
                1
            } else {
                self.rows.min(n - start)
            };
            let input = if len == n {
                this.clone()
            } else {
                pick(this, &(start..start + len).collect::<Vec<_>>())
            };
            (self.peak, self.longest) = (0, 0);
            let done = outs.len();
            if let Err(OneRow) = self.run(0, Some(input), None, len, &mut outs) {
                // Later vectors most likely have such values too, so don't
                // try them all twice.
                self.one_row = true;
                outs.truncate(done);
                continue;
            }
            self.rctx.count_subquery_run(len);
            start += len;
            if !self.one_row {
                self.rows = self.next_run(len);
            }
        }
        join(outs, n)
    }
}

/// The results `vecs` for `n` input values, in order, as one vector with
/// just the structure that a [`Subquery`](super::Subquery) gives it: what
/// reads it may, e.g., add floats in the order of the vectors of a Dynamic.
fn join(mut vecs: Vec<Any>, n: u32) -> Any {
    if n <= 1 || vecs.len() == n as usize {
        return build_dynamic(vecs, n);
    }
    if vecs.len() == 1 && !matches!(vecs[0], Any::Dynamic(_)) {
        return rebuild_numbers(vecs.remove(0));
    }
    let tags = vecs
        .iter()
        .enumerate()
        .flat_map(|(k, v)| std::iter::repeat_n(k as u32, v.len() as usize))
        .collect();
    let Any::Dynamic(d) = stitch_vec(&Dynamic::new(tags, vecs).into()) else {
        unreachable!("a stitched Dynamic is a Dynamic");
    };
    // Put the vectors in the order of their first values, leaving out empty
    // ones.
    let mut order = vec![u32::MAX; d.values.len()];
    let mut values = Vec::new();
    let tags = d
        .tags
        .iter()
        .map(|&tag| {
            let to = &mut order[tag as usize];
            if *to == u32::MAX {
                *to = values.len() as u32;
                values.push(d.values[tag as usize].clone());
            }
            *to
        })
        .collect();
    #[allow(clippy::mutable_key_type)]
    let mut counts = HashMap::new();
    for v in &values {
        *counts.entry(v.typ()).or_insert(0) += 1;
    }
    let values = values
        .into_iter()
        .map(|v| match counts[&v.typ()] {
            1 => rebuild_numbers(v),
            _ => v,
        })
        .collect();
    merge_same_types(&Dynamic::new(tags, values).into())
}

/// `vec`, whose numbers in constants or dictionaries, if any, are in the
/// ones that merging a vector for each value gives.  Sums of those multiply
/// instead of adding each value, which can change the last digits of a
/// float.
fn rebuild_numbers(vec: Any) -> Any {
    if !has_shared_numbers(&vec) {
        return vec;
    }
    merge(&vec![0; vec.len() as usize], &[vec])
}

/// Whether `vec` has constants or dictionaries of numbers or of values that
/// may hold numbers.
fn has_shared_numbers(vec: &Any) -> bool {
    use Kind::{Array, Error, Float, Int, Map, Option, Record, Set, Super, Uint, Union};
    let mut todo = vec![vec];
    while let Some(vec) = todo.pop() {
        match vec {
            Any::Const(_) | Any::Dict(_) => {
                if matches!(
                    under(vec).kind(),
                    Int | Uint
                        | Float
                        | Record
                        | Array
                        | Set
                        | Map
                        | Union
                        | Error
                        | Super
                        | Option
                ) {
                    return true;
                }
            }
            vec => push_parts(vec, &mut todo),
        }
    }
    false
}

/// Whether `vec` is a Dynamic with vectors of more than one type, which may
/// be empty, not counting the empty vectors that empty arrays leave: they
/// have no type but null or none, whose place in a Dynamic doesn't matter.
fn has_types(vec: &Any) -> bool {
    let Any::Dynamic(d) = vec else {
        return false;
    };
    let mut typ = None;
    d.values.iter().any(|v| {
        if matches!(v, Any::Dynamic(_)) {
            return true;
        }
        if v.is_empty() && matches!(v.kind(), Kind::Null | Kind::None) {
            return false;
        }
        let t = v.typ();
        typ.get_or_insert_with(|| t.clone()) != &t
    })
}

/// Pushes the vectors that `vec` is made of on `todo`.
fn push_parts<'a>(vec: &'a Any, todo: &mut Vec<&'a Any>) {
    match vec {
        Any::Record(v) => todo.extend(&v.fields),
        Any::Array(v) => todo.push(&v.values),
        Any::Set(v) => todo.push(&v.values),
        Any::Map(v) => todo.extend([&v.keys, &v.values]),
        Any::Union(v) => todo.extend(v.values()),
        Any::Dynamic(v) => todo.extend(&v.values),
        Any::Error(v) => todo.push(&v.vals),
        Any::Named(v) => todo.push(&v.any),
        Any::Super(v) => todo.push(&v.values),
        Any::Option(v) => todo.push(&v.any),
        Any::View(v) => todo.push(&v.any),
        Any::NoRip(v) => todo.push(&v.any),
        _ => {}
    }
}

/// An estimate of the bytes `vec` holds, not counting the values that a
/// constant or dictionary or, unless `views`, a view refers to, which it
/// usually shares with the input.
fn owned_size(vec: &Any, views: bool) -> usize {
    let mut size = 0;
    let mut todo = vec![vec];
    while let Some(vec) = todo.pop() {
        size += match vec {
            Any::View(v) => size_of_val(&v.index[..]),
            Any::Dict(v) => v.index.len(),
            Any::Const(_) => 0,
            Any::Array(v) => size_of_val(&v.offsets[..]),
            Any::Set(v) => size_of_val(&v.offsets[..]),
            Any::Map(v) => size_of_val(&v.offsets[..]),
            Any::Dynamic(v) => size_of_val(&v.tags[..]),
            Any::Union(v) => v.len() as usize * size_of::<u32>(),
            Any::Record(_) | Any::Error(_) | Any::Named(_) => 0,
            Any::Super(_) | Any::Option(_) | Any::NoRip(_) => 0,
            vec => vec.heap_size(),
        };
        if views || !matches!(vec, Any::View(_)) {
            push_parts(vec, &mut todo);
        }
    }
    size
}

/// Adjacent input values of a run and the slots of a vector that came from
/// them.
struct Part {
    rids: std::ops::Range<u32>,
    slots: std::ops::Range<u32>,
}

/// Splits the `n` input values of a run into parts that unnest to at most
/// `limit` values each or that have one input value, where slot k, from input
/// value `rids[k]`, unnests to `lengths[k]` values.
fn split(lengths: &[u32], rids: Option<&[u32]>, n: u32, limit: usize) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut part = Part {
        rids: 0..n,
        slots: 0..0,
    };
    // The values of the part so far, and of its last input value.
    let (mut size, mut last_size) = (0, 0);
    let mut last_start = 0;
    let rid = |slot: usize| rids.map_or(slot as u32, |r| r[slot]);
    for (slot, &len) in lengths.iter().enumerate() {
        if slot == 0 || rid(slot) != rid(slot - 1) {
            last_start = slot as u32;
            last_size = 0;
        }
        size += len as usize;
        last_size += len as usize;
        if size > limit && last_start > part.slots.start {
            // Start a new part at this slot's input value.
            let start = rid(slot);
            parts.push(Part {
                rids: part.rids.start..start,
                slots: part.slots.start..last_start,
            });
            part = Part {
                rids: start..n,
                slots: last_start..last_start,
            };
            size = last_size;
        }
    }
    part.slots.end = lengths.len() as u32;
    parts.push(part);
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The input values and slots of each part of [`split`].
    fn parts(lengths: &[u32], rids: Option<&[u32]>, n: u32) -> Vec<[u32; 4]> {
        split(lengths, rids, n, 10)
            .iter()
            .map(|p| [p.rids.start, p.rids.end, p.slots.start, p.slots.end])
            .collect()
    }

    #[test]
    fn split_between_input_values() {
        assert_eq!(parts(&[4, 6], None, 2), [[0, 2, 0, 2]]);
        assert_eq!(parts(&[4, 7, 3], None, 3), [[0, 1, 0, 1], [1, 3, 1, 3]]);
        // One input value isn't split, however many values it has.
        assert_eq!(
            parts(&[1, 20, 20, 1], Some(&[0, 1, 1, 2]), 3),
            [[0, 1, 0, 1], [1, 2, 1, 3], [2, 3, 3, 4]]
        );
        // Input values with no slots are in some part.
        assert_eq!(
            parts(&[9, 9], Some(&[1, 3]), 6),
            [[0, 3, 0, 1], [3, 6, 1, 2]]
        );
        assert_eq!(parts(&[], Some(&[]), 4), [[0, 4, 0, 0]]);
    }

    #[test]
    fn compose_slots() {
        let (a, b) = (Some(vec![0, 2, 5]), Some(vec![1, 1, 2]));
        assert_eq!(compose(a.clone(), b.clone()), Some(vec![2, 2, 5]));
        assert_eq!(compose(a.clone(), None), a);
        assert_eq!(compose(None, b.clone()), b);
    }
}

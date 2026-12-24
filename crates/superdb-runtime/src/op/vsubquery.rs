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
use crate::expr::mapspread::shared_map_types;
use crate::expr::merge::merge_same_types;
use crate::expr::{BoxEval, Evaluator};

/// The most bytes of values from more than one input value that a step gets
/// at once (see [`Any::value_size`]).
const RUN_BYTES: usize = 1 << 18;
/// The number of values from which one input value's unnest is done alone:
/// what evaluating many at once saves is a cost per input value, which is
/// small next to that of this many values.
const ALONE_VALUES: usize = 512;
/// How many times more input values a run may have than the one before.
const GROWTH: usize = 8;
/// The most input values in the first run of a vector, whose values may give
/// more than those of the vectors before it.
const MAX_FIRST_RUN: usize = 512;
/// How many times larger than all before it an input value may be without
/// being evaluated alone, to see how much larger what the steps make of it
/// is.
const LARGER: usize = 4;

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
    /// A put, drop or rename.
    Reshape(BoxEval),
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
    /// The most input values to evaluate next.
    rows: usize,
    /// The size of the largest input value so far.
    largest: usize,
    /// How many times larger than the input values the values between steps
    /// lately were, at least 1.
    expansion: f64,
    /// The size of the values between two steps of this run where they were
    /// largest, if it's needed.
    peak: Option<usize>,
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
            rows: 1,
            largest: 0,
            expansion: 1.0,
            peak: None,
        }
    }

    /// How many of the next input values, whose sizes are `sizes`, to evaluate
    /// at once, and their total size.
    fn next_run(&self, sizes: &[usize]) -> (usize, usize) {
        let most = (RUN_BYTES / self.depth) as f64 / self.expansion;
        let (mut n, mut total) = (0, 0);
        for &size in sizes.iter().take(self.rows) {
            if n > 0 && ((total + size) as f64 > most || size > self.largest * LARGER) {
                break;
            }
            n += 1;
            total += size;
        }
        (n, total)
    }

    /// Notes what a run of input values of total size `size`, the largest of
    /// size `largest`, showed.
    fn learn(&mut self, size: usize, largest: usize) {
        let expansion = self.peak.unwrap_or(0) as f64 / size.max(1) as f64;
        self.expansion = expansion.max(self.expansion / 2.0).max(1.0);
        self.largest = self.largest.max(largest);
        self.rows = self.rows.saturating_mul(GROWTH);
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
            if let Some(v) = &vec {
                let limit = RUN_BYTES / self.depth;
                let size = self.measure(v, n);
                if n > 1 && size > limit {
                    let parts = split(&v.value_sizes(), rids.as_deref(), n, limit, usize::MAX);
                    if parts.len() > 1 {
                        let vec = vec.take().expect("a vector");
                        return self.run_parts(parts, |s, part| {
                            let vec = part.pick(&vec);
                            s.run(k, vec, part.rids_of(rids.as_deref()), part.len(), outs)
                        });
                    }
                }
                self.rctx.count_subquery_bytes(n, size);
            }
            let mapped = match (&mut self.steps[k], vec.take()) {
                (Step::Aggregate(agg), vec) => {
                    let vec = agg.eval(vec.as_ref(), rids.take(), n)?;
                    Some(Mapped { vec, from: None })
                }
                (_, None) => None,
                (Step::Filter(e), Some(vec)) => map_filter(e, vec),
                (Step::Values(exprs), Some(vec)) => map_values(exprs, &vec),
                (Step::Reshape(e), Some(vec)) => {
                    let before = shared_map_types();
                    let mapped = map_values(std::slice::from_mut(e), &vec);
                    if n > 1 && shared_map_types() != before {
                        return Err(OneRow);
                    }
                    mapped
                }
                (Step::Unnest(u), Some(vec)) => {
                    let lists = u.eval(&vec);
                    drop(vec);
                    if n > 1 {
                        let lengths = u.lengths(&lists);
                        let parts = split(&lengths, rids.as_deref(), n, usize::MAX, ALONE_VALUES);
                        if parts.len() > 1 {
                            return self.run_parts(parts, |s, part| {
                                s.run_unnested(k, &lists, rids.as_deref(), part, outs)
                            });
                        }
                    }
                    u.map(&lists, n > 1)
                }
            };
            let Some(mapped) = mapped else {
                rids = None;
                continue;
            };
            // The slots of just one input value don't matter.
            rids = if n > 1 {
                compose(rids, mapped.from)
            } else {
                None
            };
            vec = Some(mapped.vec);
        }
        if let Some(vec) = &vec {
            let size = self.measure(vec, n);
            self.rctx.count_subquery_bytes(n, size);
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

    /// Runs the steps after step `k`, an unnest, on the values that those of
    /// `lists` in `part` unnest to.
    fn run_unnested(
        &mut self,
        k: usize,
        lists: &Any,
        rids: Option<&[u32]>,
        part: &Part,
        outs: &mut Vec<Any>,
    ) -> Result<(), OneRow> {
        let Step::Unnest(u) = &mut self.steps[k] else {
            unreachable!("step {k} is an unnest");
        };
        let n = part.len();
        let mapped = part.pick(lists).and_then(|lists| u.map(&lists, n > 1));
        let (vec, rids) = match mapped {
            Some(m) if n == 1 => (Some(m.vec), None),
            Some(m) => (Some(m.vec), compose(part.rids_of(rids), m.from)),
            None => (None, None),
        };
        self.run(k + 1, vec, rids, n, outs)
    }

    /// Runs each of `parts`, whose values are between the same steps in all.
    fn run_parts(
        &mut self,
        parts: Vec<Part>,
        mut run: impl FnMut(&mut VectorSubquery, &Part) -> Result<(), OneRow>,
    ) -> Result<(), OneRow> {
        let before = self.peak;
        let mut total = 0;
        for part in &parts {
            self.peak = before.map(|_| 0);
            run(self, part)?;
            total += self.peak.unwrap_or(0);
        }
        self.peak = before.map(|peak| peak.max(total));
        Ok(())
    }

    /// The size of `vec`, values between two steps that came from `n` input
    /// values, or 0 if it isn't needed.
    fn measure(&mut self, vec: &Any, n: u32) -> usize {
        let Some(peak) = &mut self.peak else {
            return 0;
        };
        if n == 1 && *peak >= RUN_BYTES {
            // It's clear that values like this one are best alone.
            return 0;
        }
        let size = vec.value_size(0..vec.len());
        *peak = size.max(*peak);
        size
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
        let sizes = if n > 1 && !self.one_row {
            this.value_sizes()
        } else {
            Vec::new()
        };
        while start < n {
            if let Err(err) = self.rctx.err() {
                return ErrorVec::new_string(&self.rctx.sctx, err.message(), n).into();
            }
            let sizes = sizes.get(start as usize..).unwrap_or_default();
            let (len, size) = if self.one_row || n == 1 {
                (1, 0)
            } else {
                self.next_run(sizes)
            };
            let input = if len as u32 == n {
                this.clone()
            } else {
                pick(this, &(start..start + len as u32).collect::<Vec<_>>())
            };
            self.peak = (size > 0).then_some(0);
            let done = outs.len();
            if let Err(OneRow) = self.run(0, Some(input), None, len as u32, &mut outs) {
                // Later vectors most likely have such values too, so don't
                // try them all twice.
                self.one_row = true;
                outs.truncate(done);
                continue;
            }
            self.rctx.count_subquery_run(len as u32);
            start += len as u32;
            if self.peak.is_some() {
                self.learn(size, sizes[..len].iter().copied().max().unwrap_or(0));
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

/// Adjacent input values of a run and the slots of a vector that came from
/// them.
struct Part {
    rids: std::ops::Range<u32>,
    slots: std::ops::Range<u32>,
}

impl Part {
    /// The number of input values.
    fn len(&self) -> u32 {
        self.rids.end - self.rids.start
    }

    /// The values of `vec` in this part, if any.
    fn pick(&self, vec: &Any) -> Option<Any> {
        let slots: Vec<u32> = self.slots.clone().collect();
        (!slots.is_empty()).then(|| pick(vec, &slots))
    }

    /// The input values, counting from the part's first, that the values in
    /// this part came from, or `None` if there's just one.
    fn rids_of(&self, rids: Option<&[u32]>) -> Option<Vec<u32>> {
        (self.len() > 1).then(|| {
            let rid = |s: u32| rids.map_or(s, |r| r[s as usize]);
            self.slots
                .clone()
                .map(|s| rid(s) - self.rids.start)
                .collect()
        })
    }
}

/// Splits the `n` input values of a run into parts of total size `limit` at
/// most or that have one input value, as one of size `alone` or more does,
/// where slot k, from input value `rids[k]`, has size `sizes[k]`.
fn split(sizes: &[usize], rids: Option<&[u32]>, n: u32, limit: usize, alone: usize) -> Vec<Part> {
    let rid = |slot: usize| rids.map_or(slot as u32, |r| r[slot]);
    let mut parts = Vec::new();
    let (mut first, mut first_slot) = (0, 0);
    // The size of the part so far, and of its last input value.
    let (mut total, mut last) = (0, 0);
    let mut slot = 0;
    while slot < sizes.len() {
        let (this, start) = (rid(slot), slot);
        let mut size = 0;
        while slot < sizes.len() && rid(slot) == this {
            size += sizes[slot];
            slot += 1;
        }
        if start > first_slot && (total + size > limit || size >= alone || last >= alone) {
            parts.push(Part {
                rids: first..this,
                slots: first_slot as u32..start as u32,
            });
            (first, first_slot, total) = (this, start, 0);
        }
        total += size;
        last = size;
    }
    parts.push(Part {
        rids: first..n,
        slots: first_slot as u32..sizes.len() as u32,
    });
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The input values and slots of each part of [`split`].
    fn parts(sizes: &[usize], rids: Option<&[u32]>, n: u32) -> Vec<[u32; 4]> {
        split(sizes, rids, n, 10, 15)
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
        // An input value with enough values is alone, as is what's between
        // two of them.
        assert_eq!(
            parts(&[1, 15, 1, 1, 16], None, 5),
            [[0, 1, 0, 1], [1, 2, 1, 2], [2, 4, 2, 4], [4, 5, 4, 5]]
        );
    }

    #[test]
    fn compose_slots() {
        let (a, b) = (Some(vec![0, 2, 5]), Some(vec![1, 1, 2]));
        assert_eq!(compose(a.clone(), b.clone()), Some(vec![2, 2, 5]));
        assert_eq!(compose(a.clone(), None), a);
        assert_eq!(compose(None, b.clone()), b);
    }
}

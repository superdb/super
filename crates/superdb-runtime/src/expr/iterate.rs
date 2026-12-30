//! The `iterate` function, which applies a function to its own result
//! until the result stops changing.  (Not in Go: an extension of this
//! engine.)
//!
//! `iterate(x, &f, max)` starts from the value of `x` and applies `f`
//! round after round, a vector at a time: each round calls `f` once on the
//! values of all the rows that haven't stopped.  A row stops
//!
//! * when its value is an error, a null or missing (`x`'s value too, so
//!   `f` isn't called on it), which is the row's result;
//! * when `f` returns its argument unchanged: the same type and the same
//!   bytes, as [`equal_values`] compares them (Go's `super.Value.Equal`),
//!   not as `==` does, so `1` and `1.` differ and so do `0.` and `-0.`,
//!   while two NaNs with the same bits are equal.  Its result is that
//!   value.  A value that oscillates never stops;
//! * with `iterate(x, &f, max, &done)`, instead of the equality test, when
//!   `done` of its value is true, tested on `x`'s value before the first
//!   round (so a row whose `x` is done costs no call of `f`) and then after
//!   each round.  An error returned by `done` stops the row with that
//!   error; a null or any other value that isn't true doesn't stop it;
//! * after `max` rounds without stopping, with the error
//!   `{message:"iterate: not converged after <max> rounds",on:<value>}`,
//!   where `<value>` is the value after the last round.
//!
//! The results are copied into a builder as rows stop, so a query holds
//! the values of the rows still running (two per row during a round) and
//! the results, whatever the number of rounds.

use std::sync::Arc;

use superdb_vector::vbuild::DynamicBuilder;
use superdb_vector::{
    APPLY_NONE, Any, Error as ErrorVec, Kind, equal_values, kind_of, pick, type_at,
    type_at_is_dynamic,
};

use super::{BoxEval, Evaluator, apply_all};
use crate::context::Context;
use crate::op::filter::bool_mask_with_errors;

/// `iterate(expr, &f, max)` or `iterate(expr, &f, max, &done)` (see the
/// module comment).  `lambda` and `done` are calls of `f` and `done` on
/// `this`, which is the current value.
pub struct IterateCall {
    rctx: Arc<Context>,
    expr: BoxEval,
    lambda: BoxEval,
    max: u64,
    done: Option<BoxEval>,
}

impl IterateCall {
    pub fn new(
        rctx: &Arc<Context>,
        expr: BoxEval,
        lambda: BoxEval,
        max: u64,
        done: Option<BoxEval>,
    ) -> IterateCall {
        IterateCall {
            rctx: rctx.clone(),
            expr,
            lambda,
            max,
            done,
        }
    }

    /// Tests `done` on the values of `vec` at the slots not set in `stop`,
    /// adds the results of the rows it stops to `res` (the value if it's
    /// done, or `done`'s error), and sets their slots in `stop`.
    fn stop_done(&mut self, vec: &Any, stop: &mut [bool], rows: &[u32], res: &mut Results) {
        let keep = clear_slots(stop);
        if keep.is_empty() {
            return;
        }
        let live = pick_all(vec, &keep);
        let done = self.done.as_mut().expect("done function");
        let d = done.eval(&live);
        let (trues, errs) = bool_mask_with_errors(&d);
        let t: Vec<u32> = trues.iter().map(|&s| keep[s as usize]).collect();
        res.add(vec, &t, rows);
        let e: Vec<u32> = errs.iter().map(|&s| keep[s as usize]).collect();
        let ids: Vec<u32> = e.iter().map(|&s| rows[s as usize]).collect();
        res.add_rows(&pick_all(&d, &errs), &ids);
        for &s in t.iter().chain(&e) {
            stop[s as usize] = true;
        }
    }
}

/// The rows' results as they stop: the values in a builder, in the order
/// they stop, and the position in the builder of each row's result.
struct Results {
    out: DynamicBuilder,
    pos: Vec<u32>,
}

impl Results {
    /// Adds the values of `vec` at `slots` (sorted), the results of the
    /// rows `rows[slot]`.
    fn add(&mut self, vec: &Any, slots: &[u32], rows: &[u32]) {
        if slots.is_empty() {
            return;
        }
        let ids: Vec<u32> = slots.iter().map(|&s| rows[s as usize]).collect();
        self.add_rows(&pick_all(vec, slots), &ids);
    }

    /// Adds the values of `vec`, the results of the rows `ids`.
    fn add_rows(&mut self, vec: &Any, ids: &[u32]) {
        if ids.is_empty() {
            return;
        }
        let base = self.out.len();
        self.out.write(vec);
        for (k, &row) in ids.iter().enumerate() {
            self.pos[row as usize] = base + k as u32;
        }
    }

    fn finish(mut self) -> Any {
        let vec = self.out.build();
        if self.pos.iter().enumerate().all(|(k, &p)| p == k as u32) {
            return vec;
        }
        pick(&vec, &self.pos)
    }
}

/// Whether a value of kind `k` stops its row.
fn stops(k: Kind) -> bool {
    matches!(k, Kind::Error | Kind::Null | Kind::Missing)
}

/// The slots of `vec` whose values are errors, nulls or missing.
fn stopped_slots(vec: &Any) -> Vec<u32> {
    let n = vec.len();
    if !type_at_is_dynamic(vec) {
        return if stops(vec.kind()) {
            (0..n).collect()
        } else {
            Vec::new()
        };
    }
    if let Any::Dynamic(d) = vec
        && d.values.iter().all(|v| !type_at_is_dynamic(v))
    {
        let flags: Vec<bool> = d.values.iter().map(|v| stops(v.kind())).collect();
        return (0..n)
            .filter(|&s| flags[d.tags[s as usize] as usize])
            .collect();
    }
    (0..n)
        .filter(|&s| stops(kind_of(&type_at(vec, s))))
        .collect()
}

/// For each slot, whether the values of `a` and `b` are equal, as
/// [`equal_values`] compares them, for the common case of numbers,
/// Booleans, strings and records of them, without its index vectors, or
/// `None` for other vectors.
fn fast_equal(a: &Any, b: &Any) -> Option<Vec<bool>> {
    if type_at_is_dynamic(a) || type_at_is_dynamic(b) {
        return None;
    }
    let n = a.len() as usize;
    if a.typ() != b.typ() {
        return Some(vec![false; n]);
    }
    let mut out = vec![true; n];
    fast_eq(a, None, b, None, &mut out).then_some(out)
}

/// Clears `out[k]` where the value at slot `ai[k]` of `a` (or `k` if `ai`
/// is `None`) differs from the value at slot `bi[k]` of `b`.  `a` and `b`
/// have the same type.  Returns false if it can't compare them.
fn fast_eq(a: &Any, ai: Option<&[u32]>, b: &Any, bi: Option<&[u32]>, out: &mut [bool]) -> bool {
    fn through(index: Option<&[u32]>, inner: &[u32]) -> Vec<u32> {
        match index {
            None => inner.to_vec(),
            Some(ix) => ix.iter().map(|&k| inner[k as usize]).collect(),
        }
    }
    // A vector compared with itself at the same slots (e.g., a field that
    // `f` copies, as `a` in `{a:s.a,...}`) is equal.
    if same_vec(a, b) && ai == bi {
        return true;
    }
    match (a, b) {
        (Any::View(v), _) => {
            let ix = through(ai, &v.index);
            return fast_eq(&v.any, Some(&ix), b, bi, out);
        }
        (_, Any::View(v)) => {
            let ix = through(bi, &v.index);
            return fast_eq(a, ai, &v.any, Some(&ix), out);
        }
        (Any::Const(c), _) => {
            let ix = vec![0; out.len()];
            return fast_eq(&c.any, Some(&ix), b, bi, out);
        }
        (_, Any::Const(c)) => {
            let ix = vec![0; out.len()];
            return fast_eq(a, ai, &c.any, Some(&ix), out);
        }
        _ => {}
    }
    // A loop per kind of indexes, so the common ones are tight loops.
    macro_rules! cmp {
        ($eq:expr) => {{
            match (ai, bi) {
                (None, None) => {
                    for (k, o) in out.iter_mut().enumerate() {
                        *o &= $eq(k, k);
                    }
                }
                (Some(ai), None) => {
                    for (k, o) in out.iter_mut().enumerate() {
                        *o &= $eq(ai[k] as usize, k);
                    }
                }
                (None, Some(bi)) => {
                    for (k, o) in out.iter_mut().enumerate() {
                        *o &= $eq(k, bi[k] as usize);
                    }
                }
                (Some(ai), Some(bi)) => {
                    for (k, o) in out.iter_mut().enumerate() {
                        *o &= $eq(ai[k] as usize, bi[k] as usize);
                    }
                }
            }
            true
        }};
    }
    // Slices of numbers compare without indexes in a loop the compiler
    // can vectorize.
    macro_rules! cmp_values {
        ($x:expr, $y:expr, $eq:expr) => {{
            let (x, y) = (&$x[..], &$y[..]);
            match (ai, bi) {
                (None, None) if x.len() == out.len() && y.len() == out.len() => {
                    for ((o, u), v) in out.iter_mut().zip(x).zip(y) {
                        *o &= $eq(*u, *v);
                    }
                    true
                }
                _ => cmp!(|i: usize, j: usize| $eq(x[i], y[j])),
            }
        }};
    }
    match (a, b) {
        (Any::Float(x), Any::Float(y)) => {
            cmp_values!(x.values, y.values, |u: f64, v: f64| u.to_bits()
                == v.to_bits())
        }
        (Any::Int(x), Any::Int(y)) => cmp_values!(x.values, y.values, |u: i64, v: i64| u == v),
        (Any::Uint(x), Any::Uint(y)) => cmp_values!(x.values, y.values, |u: u64, v: u64| u == v),
        (Any::Bool(x), Any::Bool(y)) => {
            cmp!(|i: usize, j: usize| x.bits.is_set(i as u32) == y.bits.is_set(j as u32))
        }
        (Any::String(x), Any::String(y)) => {
            cmp!(|i: usize, j: usize| x.table().bytes(i as u32) == y.table().bytes(j as u32))
        }
        (Any::Named(x), Any::Named(y)) => fast_eq(&x.any, ai, &y.any, bi, out),
        (Any::Record(x), Any::Record(y)) => x
            .fields
            .iter()
            .zip(&y.fields)
            .all(|(fa, fb)| fast_eq(fa, ai, fb, bi, out)),
        _ => false,
    }
}

/// Whether `a` and `b` are the same vector.
fn same_vec(a: &Any, b: &Any) -> bool {
    match (a, b) {
        (Any::Int(x), Any::Int(y)) => Arc::ptr_eq(x, y),
        (Any::Uint(x), Any::Uint(y)) => Arc::ptr_eq(x, y),
        (Any::Float(x), Any::Float(y)) => Arc::ptr_eq(x, y),
        (Any::Bool(x), Any::Bool(y)) => Arc::ptr_eq(x, y),
        (Any::String(x), Any::String(y)) => Arc::ptr_eq(x, y),
        (Any::Record(x), Any::Record(y)) => Arc::ptr_eq(x, y),
        (Any::Named(x), Any::Named(y)) => Arc::ptr_eq(x, y),
        (Any::View(x), Any::View(y)) => Arc::ptr_eq(x, y),
        (Any::Const(x), Any::Const(y)) => Arc::ptr_eq(x, y),
        _ => false,
    }
}

/// The slots of `mask` that are set (sorted).
fn set_slots(mask: &[bool]) -> Vec<u32> {
    (0..mask.len() as u32)
        .filter(|&s| mask[s as usize])
        .collect()
}

/// A mask of `n` slots with `slots` set.
fn mask_of(n: u32, slots: &[u32]) -> Vec<bool> {
    let mut mask = vec![false; n as usize];
    for &s in slots {
        mask[s as usize] = true;
    }
    mask
}

/// The slots of `mask` that aren't set (sorted).
fn clear_slots(mask: &[bool]) -> Vec<u32> {
    (0..mask.len() as u32)
        .filter(|&s| !mask[s as usize])
        .collect()
}

/// The values of `vec` at `slots`, without a view if that's all of them.
fn pick_all(vec: &Any, slots: &[u32]) -> Any {
    if slots.len() == vec.len() as usize {
        vec.clone()
    } else {
        pick(vec, slots)
    }
}

impl Evaluator for IterateCall {
    fn eval(&mut self, this: &Any) -> Any {
        let x = self.expr.eval(this);
        let n = x.len();
        if n == 0 {
            return x;
        }
        let mut res = Results {
            out: DynamicBuilder::new(),
            pos: vec![0; n as usize],
        };
        // The rows still running, and their values.
        let mut rows: Vec<u32> = (0..n).collect();
        let mut cur = x;

        // Errors and nulls stop at once, and with done, so do the rows
        // whose value is done.
        let mut stop = mask_of(n, &stopped_slots(&cur));
        res.add(&cur, &set_slots(&stop), &rows);
        if self.done.is_some() {
            self.stop_done(&cur, &mut stop, &rows, &mut res);
        }
        let keep = clear_slots(&stop);
        cur = pick_all(&cur, &keep);
        rows = keep.iter().map(|&s| rows[s as usize]).collect();

        let mut round = 0;
        while !rows.is_empty() && round < self.max {
            round += 1;
            let next = self.lambda.eval(&cur);
            let m = next.len();
            let halted = stopped_slots(&next);
            res.add(&next, &halted, &rows);
            let mut stop = mask_of(m, &halted);
            if self.done.is_some() {
                self.stop_done(&next, &mut stop, &rows, &mut res);
            } else {
                let mut same = fast_equal(&cur, &next).unwrap_or_else(|| {
                    let all: Vec<u32> = (0..m).collect();
                    equal_values(&cur, &all, &next, &all)
                });
                for (s, h) in same.iter_mut().zip(&stop) {
                    *s &= !h;
                }
                if halted.is_empty() && !same.contains(&true) {
                    // No row stopped: all go on.
                    cur = next;
                    continue;
                }
                res.add(&next, &set_slots(&same), &rows);
                for (h, s) in stop.iter_mut().zip(&same) {
                    *h |= s;
                }
            }
            let keep = clear_slots(&stop);
            cur = pick_all(&next, &keep);
            rows = keep.iter().map(|&s| rows[s as usize]).collect();
        }
        if !rows.is_empty() {
            let msg = format!("iterate: not converged after {} rounds", self.max);
            let sctx = &self.rctx.sctx;
            let err = apply_all(
                APPLY_NONE,
                |vecs| ErrorVec::new_wrapped(sctx, &msg, &vecs[0]).into(),
                vec![cur],
            );
            let all: Vec<u32> = (0..err.len()).collect();
            res.add(&err, &all, &rows);
        }
        res.finish()
    }
}

//! The min and max aggregate functions (Go's
//! `runtime/expr/agg/minmax.go`).

use superdb_vector::types::{Primitive, Type};
use superdb_vector::{Any, BytesTable, Kind, Null, StringVec, under};

use super::slow::{Op, SlowMath};
use super::{AggFunc, Num, Nums, combine_nulls, extend, flatten_nums, numeric_state_type};
use crate::context::Context;
use crate::error::Result;
use crate::expr::coerce::{is_float, is_signed};

/// Computes the min (`sign` < 0) or max (`sign` > 0) of the numeric or
/// string values of each group (Go's `minMax`).  The fast path handles
/// values that all have the same state type (a string or see
/// [`numeric_state_type`]).  Mixed types switch to the slow path.
/// Errors and values of other types are ignored.
pub struct MinMax {
    sign: i32,
    n: u32,
    /// None until the first value.
    state: Option<State>,
    slow: Option<SlowMath>,
}

enum State {
    I(NumericMinMax<i64>),
    U(NumericMinMax<u64>),
    F(NumericMinMax<f64>),
    S(StringMinMax),
}

impl State {
    fn typ(&self) -> Type {
        match self {
            State::I(s) => s.t.clone(),
            State::U(s) => s.t.clone(),
            State::F(s) => s.t.clone(),
            State::S(_) => Type::STRING,
        }
    }

    fn resize(&mut self, n: u32) {
        match self {
            State::I(s) => s.resize(n),
            State::U(s) => s.resize(n),
            State::F(s) => s.resize(n),
            State::S(s) => s.resize(n),
        }
    }

    fn consume(&mut self, groups: &[u32], vec: &Any) {
        match self {
            State::I(s) => s.consume(groups, vec),
            State::U(s) => s.consume(groups, vec),
            State::F(s) => s.consume(groups, vec),
            State::S(s) => s.consume(groups, vec),
        }
    }

    fn consume_all(&mut self, g: usize, vec: &Any) {
        match self {
            State::I(s) => s.consume_all(g, vec),
            State::U(s) => s.consume_all(g, vec),
            State::F(s) => s.consume_all(g, vec),
            State::S(s) => s.consume_all(g, vec),
        }
    }

    fn result(&self) -> Any {
        match self {
            State::I(s) => s.result(),
            State::U(s) => s.result(),
            State::F(s) => s.result(),
            State::S(s) => s.result(),
        }
    }
}

impl MinMax {
    /// Go's `newMin` (`sign` -1) and `newMax` (`sign` 1).
    pub fn new(sign: i32) -> MinMax {
        MinMax {
            sign,
            n: 0,
            state: None,
            slow: None,
        }
    }

    fn consume_any(&mut self, groups: &[u32], vec: &Any, all: Option<u32>) {
        let vec = under(vec);
        if matches!(vec, Any::Dynamic(_)) || vec.kind() == Kind::Error {
            return;
        }
        let same;
        let groups = if let Some(g) = all {
            same = vec![g; vec.len() as usize];
            &same[..]
        } else {
            groups
        };
        if let Some(slow) = &mut self.slow {
            slow.consume(groups, vec);
            return;
        }
        let mut typ = vec.typ();
        if typ.id() != Primitive::String.id() {
            match numeric_state_type(&typ) {
                Some(t) => typ = t,
                None => return,
            }
        }
        match &self.state {
            None => {
                let mut state = self.new_state(&typ);
                state.resize(self.n);
                self.state = Some(state);
            }
            Some(s) if s.typ() != typ => {
                self.switch_to_slow().consume(groups, vec);
                return;
            }
            _ => {}
        }
        let state = self.state.as_mut().unwrap();
        if let Some(g) = all {
            state.consume_all(g as usize, vec);
        } else {
            state.consume(groups, vec);
        }
    }

    fn new_state(&self, typ: &Type) -> State {
        let id = typ.id();
        let sign = self.sign;
        if id == Primitive::String.id() {
            State::S(StringMinMax {
                sign,
                vals: Vec::new(),
                set: Vec::new(),
            })
        } else if is_float(id) {
            State::F(NumericMinMax::new(typ, sign))
        } else if is_signed(id) {
            State::I(NumericMinMax::new(typ, sign))
        } else {
            State::U(NumericMinMax::new(typ, sign))
        }
    }

    /// Go's `toSlow`.
    fn switch_to_slow(&mut self) -> &mut SlowMath {
        if self.slow.is_none() {
            let op = if self.sign < 0 { Op::Min } else { Op::Max };
            let mut slow = SlowMath::new(op, self.n);
            if let Some(state) = self.state.take() {
                slow.load(&state.result());
            }
            self.slow = Some(slow);
        }
        self.slow.as_mut().unwrap()
    }
}

impl AggFunc for MinMax {
    fn resize(&mut self, n: u32) {
        self.n = n;
        if let Some(slow) = &mut self.slow {
            slow.resize(n);
        } else if let Some(state) = &mut self.state {
            state.resize(n);
        }
    }

    fn consume(&mut self, groups: &[u32], vec: &Any) {
        self.consume_any(groups, vec, None);
    }

    fn consume_all(&mut self, g: u32, vec: &Any) -> bool {
        self.consume_any(&[], vec, Some(g));
        true
    }

    fn consume_as_partial(&mut self, groups: &[u32], vec: &Any) -> Result<()> {
        if under(vec).kind() == Kind::Error {
            // An error partial is a mixture of strings and numbers.
            self.switch_to_slow().mark_mixed(groups);
            return Ok(());
        }
        self.consume(groups, vec);
        Ok(())
    }

    fn result(&mut self, rctx: &Context) -> Any {
        if let Some(slow) = &self.slow {
            return slow.result(rctx, true);
        }
        match &self.state {
            None => Null::new(self.n).into(),
            Some(state) => state.result(),
        }
    }

    fn result_as_partial(&mut self, rctx: &Context) -> Any {
        self.result(rctx)
    }
}

/// Go's `numericMinMax`.
struct NumericMinMax<T> {
    t: Type,
    sign: i32,
    vals: Vec<T>,
    set: Vec<bool>,
}

impl<T: Num> NumericMinMax<T> {
    fn new(t: &Type, sign: i32) -> NumericMinMax<T> {
        NumericMinMax {
            t: t.clone(),
            sign,
            vals: Vec::new(),
            set: Vec::new(),
        }
    }

    fn resize(&mut self, n: u32) {
        extend(&mut self.vals, n);
        extend(&mut self.set, n);
    }

    fn consume(&mut self, groups: &[u32], vec: &Any) {
        // Go panics on a numeric vector that isn't a number vector of the
        // state's Go type; it's skipped here.
        let Some((flat, index)) = flatten_nums(vec) else {
            return;
        };
        let Some(vals) = T::values(&flat) else {
            return;
        };
        for (slot, &g) in groups.iter().enumerate() {
            let i = index.as_ref().map_or(slot, |index| index[slot] as usize);
            let g = g as usize;
            if !self.set[g] {
                self.vals[g] = vals[i];
                self.set[g] = true;
                continue;
            }
            let v = vals[i];
            if compare_nan_last(v, self.vals[g]) == self.sign {
                self.vals[g] = v;
                self.set[g] = true;
            }
        }
    }

    fn consume_all(&mut self, g: usize, vec: &Any) {
        let vec = under(vec);
        let first = match flatten_nums(vec) {
            Some((flat, index)) => match T::values(&flat) {
                Some(vals) if !vals.is_empty() => {
                    vals[index.as_ref().map_or(0, |index| index[0] as usize)]
                }
                _ => return,
            },
            None => return,
        };
        if !self.set[g] {
            self.vals[g] = first;
            self.set[g] = true;
        }
        let mut best = self.vals[g];
        match vec {
            Any::Const(c) => {
                if let Some(vals) = values_of::<T>(&c.any) {
                    best = self.better(vals[0], best);
                }
            }
            Any::Dict(d) => {
                if let Some(vals) = values_of::<T>(&d.any) {
                    for (k, &count) in d.counts.iter().enumerate() {
                        if count > 0 {
                            best = self.better(vals[k], best);
                        }
                    }
                }
            }
            Any::View(v) => {
                if let Some(vals) = values_of::<T>(&v.any) {
                    for &i in &v.index {
                        best = self.better(vals[i as usize], best);
                    }
                }
            }
            vec => {
                if let Some(vals) = values_of::<T>(vec) {
                    for &v in vals.iter().take(vec.len() as usize) {
                        best = self.better(v, best);
                    }
                }
            }
        }
        self.vals[g] = best;
    }

    /// Go's `better`: `v` if `compare_nan_last(v, best) == sign` and
    /// `best` otherwise.
    fn better(&self, v: T, best: T) -> T {
        if self.sign < 0 {
            if v < best || (best.is_nan() && !v.is_nan()) {
                return v;
            }
        } else if v > best || v.is_nan() {
            return v;
        }
        best
    }

    fn result(&self) -> Any {
        let mut vals = Vec::with_capacity(self.vals.len());
        let mut nulls = Vec::new();
        for (g, &set) in self.set.iter().enumerate() {
            if set {
                vals.push(self.vals[g]);
            } else {
                nulls.push(g as u32);
            }
        }
        combine_nulls(
            T::to_vec(self.t.clone(), vals),
            &nulls,
            self.vals.len() as u32,
        )
    }
}

/// The values of flat numeric vector `vec` if they're of type `T`.
fn values_of<T: Num>(vec: &Any) -> Option<&[T]> {
    let nums = match under(vec) {
        Any::Int(v) => Nums::I(&v.values),
        Any::Uint(v) => Nums::U(&v.values),
        Any::Float(v) => Nums::F(&v.values),
        _ => return None,
    };
    T::values(&nums)
}

/// Go's `compareNaNLast` for any of the state's number types.
fn compare_nan_last<T: Num>(a: T, b: T) -> i32 {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => 0,
        (true, false) => 1,
        (false, true) => -1,
        _ => {
            if a < b {
                -1
            } else if a > b {
                1
            } else {
                0
            }
        }
    }
}

/// Go's `stringMinMax`.
struct StringMinMax {
    sign: i32,
    vals: Vec<Vec<u8>>,
    set: Vec<bool>,
}

/// The string table of the flat string vector under `vec` and the index
/// of each slot of `vec` in it.
fn flatten_strings(vec: &Any) -> Option<(&BytesTable, Option<Vec<u32>>)> {
    // The inner vector may be a view, dictionary or constant too.
    let compose = |any, index: Vec<u32>| {
        let (table, inner) = flatten_strings(any)?;
        let index = match inner {
            Some(inner) => index.iter().map(|&i| inner[i as usize]).collect(),
            None => index,
        };
        Some((table, Some(index)))
    };
    match under(vec) {
        Any::String(s) => Some((s.table(), None)),
        Any::View(v) => compose(&v.any, v.index.clone()),
        Any::Dict(d) => compose(&d.any, d.index.iter().map(|&i| u32::from(i)).collect()),
        Any::Const(c) => compose(&c.any, vec![0; vec.len() as usize]),
        _ => None,
    }
}

fn sign_of(o: std::cmp::Ordering) -> i32 {
    o as i32
}

impl StringMinMax {
    fn resize(&mut self, n: u32) {
        extend(&mut self.vals, n);
        extend(&mut self.set, n);
    }

    fn consume(&mut self, groups: &[u32], vec: &Any) {
        let Some((table, index)) = flatten_strings(vec) else {
            return;
        };
        for (slot, &g) in groups.iter().enumerate() {
            let i = index.as_ref().map_or(slot as u32, |index| index[slot]);
            let b = table.bytes(i);
            let g = g as usize;
            if !self.set[g] || sign_of(b.cmp(&self.vals[g])) == self.sign {
                self.vals[g] = b.to_vec();
                self.set[g] = true;
            }
        }
    }

    fn consume_all(&mut self, g: usize, vec: &Any) {
        let Some((table, index)) = flatten_strings(vec) else {
            return;
        };
        if vec.is_empty() {
            return;
        }
        let at = |slot: u32| index.as_ref().map_or(slot, |index| index[slot as usize]);
        if !self.set[g] {
            self.vals[g] = table.bytes(at(0)).to_vec();
            self.set[g] = true;
        }
        let cur = self.vals[g].clone();
        let mut best: &[u8] = &cur;
        match under(vec) {
            Any::Dict(d) if matches!(under(&d.any), Any::String(_)) => {
                for (k, &count) in d.counts.iter().enumerate() {
                    let b = table.bytes(k as u32);
                    if count > 0 && sign_of(b.cmp(best)) == self.sign {
                        best = b;
                    }
                }
            }
            _ => {
                for slot in 0..vec.len() {
                    let b = table.bytes(at(slot));
                    if sign_of(b.cmp(best)) == self.sign {
                        best = b;
                    }
                }
            }
        }
        if best != cur.as_slice() {
            self.vals[g] = best.to_vec();
        }
    }

    fn result(&self) -> Any {
        let mut table = BytesTable::new_empty(self.vals.len() as u32);
        let mut nulls = Vec::new();
        for (g, &set) in self.set.iter().enumerate() {
            if set {
                table.append(&self.vals[g]);
            } else {
                nulls.push(g as u32);
            }
        }
        combine_nulls(StringVec::new(table).into(), &nulls, self.vals.len() as u32)
    }
}

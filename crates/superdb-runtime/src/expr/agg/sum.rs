//! The sum aggregate function (Go's `runtime/expr/agg/sum.go`).

use superdb_vector::types::Type;
use superdb_vector::{Any, Kind, Null, under};

use super::slow::{Op, SlowMath};
use super::{AggFunc, Num, combine_nulls, extend, flatten_nums, numeric_state_type, sum_vec};
use crate::context::Context;
use crate::error::Result;
use crate::expr::coerce::{is_float, is_signed};

/// The fast path's sums, of the state type's Go type.
enum Sums {
    I(Vec<i64>),
    U(Vec<u64>),
    F(Vec<f64>),
}

/// Adds up the numeric values of each group (Go's `sum`).  The fast path
/// handles values that all have the same state type (see
/// [`numeric_state_type`]).  Anything else (strings or mixed types)
/// switches to the slow path.  Errors and values of other types are
/// ignored.
#[derive(Default)]
pub struct Sum {
    n: u32,
    /// None until the first numeric value.
    typ: Option<Type>,
    sums: Option<Sums>,
    set: Vec<bool>,
    slow: Option<SlowMath>,
}

impl Sum {
    /// Go's `consume`: `Consume` or, if `all` is a group, `ConsumeAll`.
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
        let Some(typ) = numeric_state_type(&vec.typ()) else {
            if vec.kind() == Kind::String {
                // Strings don't sum but must be tracked to detect a mix
                // of strings and numbers.
                self.switch_to_slow().consume(groups, vec);
            }
            return;
        };
        match &self.typ {
            None => {
                let n = self.n as usize;
                let id = typ.id();
                self.sums = Some(if is_float(id) {
                    Sums::F(vec![0.0; n])
                } else if is_signed(id) {
                    Sums::I(vec![0; n])
                } else {
                    Sums::U(vec![0; n])
                });
                self.set = vec![false; n];
                self.typ = Some(typ);
            }
            Some(t) if *t != typ => {
                self.switch_to_slow().consume(groups, vec);
                return;
            }
            _ => {}
        }
        let Some(sums) = &mut self.sums else {
            return;
        };
        if let Some(g) = all {
            let g = g as usize;
            let ok = match sums {
                Sums::I(s) => sum_vec(s[g], vec).map(|v| s[g] = v),
                Sums::U(s) => sum_vec(s[g], vec).map(|v| s[g] = v),
                Sums::F(s) => sum_vec(s[g], vec).map(|v| s[g] = v),
            };
            if ok.is_some() {
                self.set[g] = true;
            }
            return;
        }
        match sums {
            Sums::I(s) => add_to(s, &mut self.set, groups, vec),
            Sums::U(s) => add_to(s, &mut self.set, groups, vec),
            Sums::F(s) => add_to(s, &mut self.set, groups, vec),
        }
    }

    /// Go's `toSlow`: switches to the slow path.
    fn switch_to_slow(&mut self) -> &mut SlowMath {
        if self.slow.is_none() {
            let mut slow = SlowMath::new(Op::Sum, self.n);
            if self.typ.is_some() {
                slow.load(&self.fast_result());
            }
            self.slow = Some(slow);
            self.sums = None;
            self.set = Vec::new();
        }
        self.slow.as_mut().unwrap()
    }

    fn fast_result(&self) -> Any {
        let (Some(typ), Some(sums)) = (&self.typ, &self.sums) else {
            return Null::new(self.n).into();
        };
        let nulls: Vec<u32> = (0..self.set.len() as u32)
            .filter(|&g| !self.set[g as usize])
            .collect();
        let out = match sums {
            Sums::I(s) => i64::to_vec(typ.clone(), compact(s, &self.set)),
            Sums::U(s) => u64::to_vec(typ.clone(), compact(s, &self.set)),
            Sums::F(s) => f64::to_vec(typ.clone(), compact(s, &self.set)),
        };
        combine_nulls(out, &nulls, self.n)
    }
}

/// Go's `addTo`.
fn add_to<S: Num>(sums: &mut [S], set: &mut [bool], groups: &[u32], vec: &Any) {
    // Go panics on a numeric vector that isn't a number vector; it's
    // skipped here.
    let Some((vals, index)) = flatten_nums(vec) else {
        return;
    };
    for (slot, &g) in groups.iter().enumerate() {
        let i = index.as_ref().map_or(slot, |index| index[slot] as usize);
        sums[g as usize] = sums[g as usize].add(vals.get(i));
        set[g as usize] = true;
    }
}

/// Go's `compact`: the elements of `vals` for which `set` is true.
pub(crate) fn compact<T: Copy>(vals: &[T], set: &[bool]) -> Vec<T> {
    vals.iter()
        .zip(set)
        .filter(|(_, ok)| **ok)
        .map(|(v, _)| *v)
        .collect()
}

impl AggFunc for Sum {
    fn resize(&mut self, n: u32) {
        self.n = n;
        if let Some(slow) = &mut self.slow {
            slow.resize(n);
            return;
        }
        if self.typ.is_none() {
            return;
        }
        extend(&mut self.set, n);
        match &mut self.sums {
            Some(Sums::I(s)) => extend(s, n),
            Some(Sums::U(s)) => extend(s, n),
            Some(Sums::F(s)) => extend(s, n),
            None => {}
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
            return slow.result(rctx, false);
        }
        self.fast_result()
    }

    /// Unlike Go's, a group whose values are all strings gives a string
    /// (not null), so that combining it with a partial of numbers gives
    /// the error for a mixture, as one aggregate over all the values
    /// does.
    fn result_as_partial(&mut self, rctx: &Context) -> Any {
        if let Some(slow) = &self.slow {
            return slow.result(rctx, true);
        }
        self.fast_result()
    }
}

//! The quantile and median aggregate functions (Go's
//! `runtime/expr/agg/quantile.go`).

use superdb::Value;
use superdb_vector::types::Type;
use superdb_vector::{Any, Array, Float, under};

use super::{AggFunc, combine_nulls, expand_container, extend, float64s};
use crate::context::Context;
use crate::error::{Error, Result};
use crate::expr::coerce::is_number;

/// Computes the exact q-quantile of the numeric values of each group by
/// keeping every value, interpolating linearly between the two nearest
/// values as DuckDB's quantile_cont and numpy's default method do (Go's
/// `quantile`).  median is quantile with q of 0.5.
pub struct Quantile {
    q: f64,
    vals: Vec<Vec<f64>>,
}

impl Quantile {
    /// Go's `newQuantile`.
    pub fn new(q: f64) -> Quantile {
        Quantile {
            q,
            vals: Vec::new(),
        }
    }
}

/// Go's `quantileParam`: the quantile given by `val`, which must be a
/// number from 0 to 1.
pub fn quantile_param(val: &Value) -> Result<f64> {
    let err = || Error::new("quantile: second argument must be a number from 0 to 1");
    let q = match val.under() {
        Value::Uint8(v) => f64::from(*v),
        Value::Uint16(v) => f64::from(*v),
        Value::Uint32(v) => f64::from(*v),
        Value::Uint64(v) => *v as f64,
        Value::Int8(v) => f64::from(*v),
        Value::Int16(v) => f64::from(*v),
        Value::Int32(v) => f64::from(*v),
        Value::Int64(v) => *v as f64,
        Value::Float16(v) | Value::Float32(v) => f64::from(*v),
        Value::Float64(v) => *v,
        _ => return Err(err()),
    };
    if q.is_nan() || !(0.0..=1.0).contains(&q) {
        return Err(err());
    }
    Ok(q)
}

impl AggFunc for Quantile {
    fn resize(&mut self, n: u32) {
        extend(&mut self.vals, n);
    }

    fn consume(&mut self, groups: &[u32], vec: &Any) {
        let vec = under(vec);
        if matches!(vec, Any::Dynamic(_)) || !is_number(vec.typ().id()) {
            return;
        }
        // Go panics on a numeric vector that isn't a number vector; it's
        // skipped here.
        let Some(vals) = float64s(vec) else {
            return;
        };
        for (slot, &g) in groups.iter().enumerate() {
            self.vals[g as usize].push(vals[slot]);
        }
    }

    fn consume_as_partial(&mut self, groups: &[u32], partial: &Any) -> Result<()> {
        if partial.kind() == superdb_vector::Kind::Null {
            return Ok(());
        }
        let (groups, vals) = expand_container(groups, partial)?;
        self.consume(&groups, &vals);
        Ok(())
    }

    fn result(&mut self, _: &Context) -> Any {
        let mut out = Vec::with_capacity(self.vals.len());
        let mut nulls = Vec::new();
        for (g, vals) in self.vals.iter_mut().enumerate() {
            if vals.is_empty() {
                nulls.push(g as u32);
                continue;
            }
            out.push(quantile_of(vals, self.q));
        }
        combine_nulls(
            Float::new(Type::FLOAT64, out).into(),
            &nulls,
            self.vals.len() as u32,
        )
    }

    /// Go's `ResultAsPartial`: an array of each group's values since an
    /// exact quantile can't be computed from a summary of each partition.
    fn result_as_partial(&mut self, rctx: &Context) -> Any {
        let mut offsets = vec![0u32];
        let mut vals = Vec::new();
        for v in &self.vals {
            vals.extend_from_slice(v);
            offsets.push(vals.len() as u32);
        }
        let typ = rctx.sctx.lookup_type_array(&Type::FLOAT64);
        Array::new(typ, offsets, Float::new(Type::FLOAT64, vals).into()).into()
    }
}

/// Go's `quantileOf`: sorts `vals` and returns their q-quantile.
fn quantile_of(vals: &mut [f64], q: f64) -> f64 {
    // Order NaN last so it affects only the top quantiles.
    vals.sort_by(|a, b| match (a.is_nan(), b.is_nan()) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
        _ => a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal),
    });
    let pos = q * (vals.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    if lo == hi || vals[lo] == vals[hi] {
        // Checking equality avoids Inf-Inf yielding NaN for two infinite
        // values.
        return vals[lo];
    }
    vals[lo] + (pos - lo as f64) * (vals[hi] - vals[lo])
}

//! The avg aggregate function (Go's `runtime/expr/agg/avg.go`).

use superdb_vector::types::{Field, Type};
use superdb_vector::{Any, Float, Record, Uint, push_view_or_const, under, unwrap_view};

use super::{AggFunc, combine_nulls, extend, float64s, sum_vec};
use crate::context::Context;
use crate::error::{Error, Result};
use crate::expr::coerce::is_number;

const SUM_NAME: &str = "sum";
const COUNT_NAME: &str = "count";

/// The average of the numbers of each group (Go's `avg`).
#[derive(Default)]
pub struct Avg {
    sums: Vec<f64>,
    counts: Vec<u64>,
}

fn is_number_vec(vec: &Any) -> bool {
    !matches!(vec, Any::Dynamic(_)) && is_number(vec.typ().id())
}

impl AggFunc for Avg {
    fn resize(&mut self, n: u32) {
        extend(&mut self.sums, n);
        extend(&mut self.counts, n);
    }

    fn consume(&mut self, groups: &[u32], vec: &Any) {
        let vec = under(vec);
        if !is_number_vec(vec) {
            return;
        }
        // Go panics on a numeric vector that isn't a number vector; it's
        // skipped here.
        let Some(vals) = float64s(vec) else {
            return;
        };
        for &g in groups {
            self.counts[g as usize] += 1;
        }
        for (slot, &g) in groups.iter().enumerate() {
            self.sums[g as usize] += vals[slot];
        }
    }

    fn consume_as_partial(&mut self, groups: &[u32], partial: &Any) -> Result<()> {
        let bad = || Error::new("avg: invalid partial");
        let pushed = push_view_or_const(partial);
        let Any::Record(rec) = &pushed else {
            return Err(bad());
        };
        let rec: &Record = rec;
        let fields = superdb_vector::types::record_fields(rec.typ.under());
        let si = fields
            .iter()
            .position(|f| f.name == SUM_NAME)
            .ok_or_else(bad)?;
        let ci = fields
            .iter()
            .position(|f| f.name == COUNT_NAME)
            .ok_or_else(bad)?;
        let (sum, sindex) = unwrap_view(&rec.fields[si]);
        let (count, cindex) = unwrap_view(&rec.fields[ci]);
        let (Any::Float(sum), Any::Uint(count)) = (sum, count) else {
            return Err(bad());
        };
        for (i, &g) in groups.iter().enumerate() {
            let k = sindex.map_or(i, |index| index[i] as usize);
            self.sums[g as usize] += *sum.values.get(k).ok_or_else(bad)?;
        }
        for (i, &g) in groups.iter().enumerate() {
            let k = cindex.map_or(i, |index| index[i] as usize);
            self.counts[g as usize] += *count.values.get(k).ok_or_else(bad)?;
        }
        Ok(())
    }

    fn result(&mut self, _: &Context) -> Any {
        let mut avgs = Vec::with_capacity(self.counts.len());
        let mut nulls = Vec::new();
        for (g, &count) in self.counts.iter().enumerate() {
            if count == 0 {
                nulls.push(g as u32);
                continue;
            }
            avgs.push(self.sums[g] / count as f64);
        }
        let out = Float::new(Type::FLOAT64, avgs).into();
        combine_nulls(out, &nulls, self.counts.len() as u32)
    }

    fn result_as_partial(&mut self, rctx: &Context) -> Any {
        let sum = Float::new(Type::FLOAT64, self.sums.clone()).into();
        let count = Uint::new(Type::UINT64, self.counts.clone()).into();
        let typ = rctx.sctx.must_lookup_type_record(vec![
            Field {
                name: SUM_NAME.into(),
                ty: Type::FLOAT64,
            },
            Field {
                name: COUNT_NAME.into(),
                ty: Type::UINT64,
            },
        ]);
        Record::new(typ, vec![sum, count], self.sums.len() as u32).into()
    }

    fn consume_all(&mut self, g: u32, vec: &Any) -> bool {
        let vec = under(vec);
        if is_number_vec(vec)
            && let Some(sum) = sum_vec(self.sums[g as usize], vec)
        {
            self.sums[g as usize] = sum;
            self.counts[g as usize] += u64::from(vec.len());
        }
        true
    }
}

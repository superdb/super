//! The dcount aggregate function (Go's `runtime/expr/agg/dcount.go`).

use superdb_vector::scode::{self, Builder};
use superdb_vector::types::Type;
use superdb_vector::{Any, Bytes, BytesTable, Int, Kind, under_option, unwrap_view};

use super::hll::Sketch;
use super::{AggFunc, pick_slice};
use crate::context::Context;
use crate::error::{Error, Result};

/// Approximates the number of distinct values of each group with a
/// HyperLogLog sketch (Go's `dcount`).
#[derive(Default)]
pub struct DCount {
    sketches: Vec<Sketch>,
}

impl AggFunc for DCount {
    fn resize(&mut self, n: u32) {
        while (self.sketches.len() as u32) < n {
            self.sketches.push(Sketch::new());
        }
    }

    fn consume(&mut self, groups: &[u32], vec: &Any) {
        superdb_vector::stack::grow(|| self.consume_here(groups, vec))
    }

    fn consume_as_partial(&mut self, groups: &[u32], partial: &Any) -> Result<()> {
        let bad = || Error::new("dcount: invalid partial");
        let (vec, index) = unwrap_view(partial);
        let Any::Bytes(bytes) = vec else {
            return Err(bad());
        };
        for (slot, &g) in groups.iter().enumerate() {
            let slot = index.map_or(slot as u32, |index| index[slot]);
            if slot >= bytes.len() {
                return Err(bad());
            }
            let s = Sketch::unmarshal(bytes.value(slot)).ok_or_else(bad)?;
            self.sketches[g as usize].merge(&s);
        }
        Ok(())
    }

    fn result(&mut self, _: &Context) -> Any {
        let counts = self
            .sketches
            .iter_mut()
            .map(|s| s.estimate() as i64)
            .collect();
        Int::new(Type::INT64, counts).into()
    }

    fn result_as_partial(&mut self, _: &Context) -> Any {
        let mut table = BytesTable::new_empty(self.sketches.len() as u32);
        for s in &self.sketches {
            table.append(&s.marshal());
        }
        Bytes::new(table).into()
    }
}

impl DCount {
    fn consume_here(&mut self, groups: &[u32], vec: &Any) {
        match vec.kind() {
            // Nulls aren't counted, and nones are skipped as by other
            // aggregate functions (e.g., those a filter clause gives).
            Kind::Null | Kind::None => return,
            Kind::Option => {
                // An option counts as its payload, as == compares them
                // (and as group keys are), so some(1) and 1 are one
                // distinct value, and its none is skipped like any none.
                let opt = under_option(vec);
                self.consume(groups, &opt.any);
                return;
            }
            _ => {}
        }
        let vec = match vec {
            // An option's payload can be a union, which is counted by its
            // elemental values, as other unions are.
            Any::Union(u) => Any::Dynamic(u.dynamic().clone()),
            vec => vec.clone(),
        };
        if let Any::Dynamic(d) = &vec {
            // An option's payload can mix somes with its none.
            for (tag, slots) in d.reverse_tag_map().iter().enumerate() {
                if !slots.is_empty() {
                    self.consume(&pick_slice(groups, slots), &d.values[tag]);
                }
            }
            return;
        }
        // The type ID goes in front of each value so that values with the
        // same bytes and different types count as different.
        let mut scratch = scode::encode_int(i64::from(vec.typ().id())).to_vec();
        let n = scratch.len();
        let mut b = Builder::new();
        for (slot, &g) in groups.iter().enumerate() {
            b.truncate();
            vec.serialize(&mut b, slot as u32);
            scratch.truncate(n);
            scratch.extend_from_slice(scode::body(b.bytes()));
            self.sketches[g as usize].insert(&scratch);
        }
    }
}

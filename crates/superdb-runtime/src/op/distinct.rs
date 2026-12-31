//! The distinct operator (Go's `runtime/op/distinct.go`).

use std::collections::HashMap;
use std::sync::Arc;

use superdb_vector::types::Type;
use superdb_vector::{Any, pick};

use super::aggregate::{rip_unions, unwrap_options};
use crate::context::Context;
use crate::error::Result;
use crate::expr::{BoxEval, Evaluator, SuperDefuse};
use crate::vhash;
use crate::vio::{BoxPuller, Puller};

/// Passes each value whose key, the value of `expr`, hasn't been seen
/// earlier in the stream, and drops the rest (Go's `Distinct`).  Values
/// keep their input order.
///
/// Keys are compared by their encodings after defusing super values,
/// unwrapping options and taking values out of unions, so an option matches
/// a value equal to its payload and `null::(string|null)` matches `null`, as
/// the keys of an aggregate do.  Keys of different types are otherwise
/// different, and the keys of each type are kept in a hash table of
/// their own.  As in [`vhash`], every NaN is one key, and -0 and +0 are
/// different keys.
pub struct Distinct {
    parent: BoxPuller,
    expr: BoxEval,
    defuse: SuperDefuse,
    tables: HashMap<Type, vhash::Table>,
    /// Scratch: the slots of the current vector whose keys are new.
    index: Vec<u32>,
}

impl Distinct {
    /// Go's `NewDistinct`.
    pub fn new(rctx: &Arc<Context>, parent: BoxPuller, expr: BoxEval) -> Distinct {
        Distinct {
            parent,
            expr,
            defuse: SuperDefuse::new(rctx),
            tables: HashMap::new(),
            index: Vec::new(),
        }
    }

    /// Inserts the keys of `vec` into their tables, adding to `index` the
    /// slot of the first row with each key not seen before (Go's
    /// `insert`).  A Dynamic's keys are inserted a vector at a time, and
    /// two of its vectors may have the same type (e.g., two null vectors),
    /// so the first row with a new key is found across them all, not the
    /// first inserted (Go passes the row inserted first; see
    /// port/DIVERGENCES.md).
    #[allow(clippy::mutable_key_type)]
    fn insert(&mut self, vec: &Any) -> Result<()> {
        let mut before = HashMap::new();
        let mut first = HashMap::new();
        self.insert_rows(vec, None, &mut before, &mut first)?;
        self.index.extend(first.into_values());
        Ok(())
    }

    /// Inserts the keys of `vec`, whose slots are the rows `rows` (or the
    /// same rows if `None`), keeping in `first` the first row of each key
    /// new to its table, whose size before this vector is in `before`.
    // A Type's interior mutability is its interned representation's, which
    // doesn't change its hash or equality.
    #[allow(clippy::mutable_key_type)]
    fn insert_rows(
        &mut self,
        vec: &Any,
        rows: Option<&[u32]>,
        before: &mut HashMap<Type, u32>,
        first: &mut HashMap<(Type, u32), u32>,
    ) -> Result<()> {
        if let Any::Dynamic(d) = vec {
            for (tag, slots) in d.reverse_tag_map().iter().enumerate() {
                if !slots.is_empty() {
                    let rows: Vec<u32> = match rows {
                        Some(rows) => slots.iter().map(|&s| rows[s as usize]).collect(),
                        None => slots.clone(),
                    };
                    self.insert_rows(&d.values[tag], Some(&rows), before, first)?;
                }
            }
            return Ok(());
        }
        if vec.is_empty() {
            return Ok(());
        }
        let typ = vec.typ();
        let table = self
            .tables
            .entry(typ.clone())
            .or_insert_with(|| vhash::Table::new(vec![typ.clone()]));
        let start = *before.entry(typ.clone()).or_insert(table.len());
        let (ids, _) = table.find_or_insert(std::slice::from_ref(vec))?;
        // A key is new if its ID is one the table created for this
        // vector.  IDs are in creation order, which isn't always row order
        // (a row whose probe hits a salt collision gets its ID in a later
        // pass), so the first row with each new ID passes.
        for (slot, id) in ids.into_iter().enumerate() {
            if id >= start {
                let row = rows.map_or(slot as u32, |rows| rows[slot]);
                first
                    .entry((typ.clone(), id))
                    .and_modify(|r: &mut u32| *r = (*r).min(row))
                    .or_insert(row);
            }
        }
        Ok(())
    }
}

impl Puller for Distinct {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        loop {
            let vec = match self.parent.pull(done) {
                Ok(Some(vec)) => vec,
                res => {
                    // EOS or an error ends the stream, and the next one
                    // starts with no keys.
                    self.tables.clear();
                    return res;
                }
            };
            let key = rip_unions(&unwrap_options(&self.defuse.eval(&self.expr.eval(&vec))));
            self.index.clear();
            self.insert(&key)?;
            if !self.index.is_empty() {
                // Restore the input order.
                self.index.sort_unstable();
                if self.index.len() == vec.len() as usize {
                    return Ok(Some(vec));
                }
                return Ok(Some(pick(&vec, &self.index)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expr::This;
    use crate::op::testing::*;

    /// The first two keys share a home slot and a salt, so the second is
    /// resolved in a later pass and gets a higher key ID than the third,
    /// which is new too.  Every new key passes, in input order.
    #[test]
    fn salt_collision() {
        let rctx = rctx();
        let keys = [5199367407169901427, 2715988884944412479, 7];
        let src = Streams::boxed(vec![vec![ints(&keys)]]);
        let mut d = Distinct::new(&rctx, src, Box::new(This));
        assert_eq!(drain(&mut d).unwrap(), keys);
    }
}

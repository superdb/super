//! The table that the vectorized table replaced, a test oracle: a
//! `HashMap` keyed by each tuple's serialized form, normalized so that
//! every NaN is one value at any depth.  The vectorized table must find the
//! same groups.  Key IDs are assigned in order of first appearance.

use std::collections::HashMap;

use superdb_vector::scode::{self, Builder};
use superdb_vector::types::Type;
use superdb_vector::{Any, value_at};

use super::MISS;
use super::scode::{Plan, append_normalized};
use crate::error::{Error, Result};

/// A table of distinct key tuples.
pub(super) struct Oracle {
    types: Vec<Type>,
    /// How to normalize the values of each key type.
    plans: Vec<Plan>,
    /// The normalized, serialized tuple of each key, by key ID.
    ids: HashMap<Vec<u8>, u32>,
    /// The normalized body of each stored key, by key position and key ID.
    keys: Vec<Vec<Vec<u8>>>,
    /// Per-call scratch.
    b: Builder,
    tuple: Vec<u8>,
}

impl Oracle {
    /// Returns an empty table for keys of `types` (Go's `NewTable`).
    pub(super) fn new(types: Vec<Type>) -> Oracle {
        let keys = vec![Vec::new(); types.len()];
        let plans = types.iter().map(Plan::new).collect();
        Oracle {
            types,
            plans,
            ids: HashMap::new(),
            keys,
            b: Builder::new(),
            tuple: Vec::new(),
        }
    }

    /// Returns the number of distinct keys in the table (Go's `Len`).
    pub(super) fn len(&self) -> u32 {
        self.keys.first().map_or(0, |k| k.len() as u32)
    }

    /// Looks up each row of `vecs`, one vector per key type and of that
    /// type, inserting the keys not already present.  Returns the key ID
    /// of each row and the number of keys created (Go's `FindOrInsert`).
    pub(super) fn find_or_insert(&mut self, vecs: &[Any]) -> Result<(Vec<u32>, usize)> {
        let n = self.check(vecs)?;
        let before = self.len();
        let mut ids = Vec::with_capacity(n as usize);
        for row in 0..n {
            self.load_tuple(vecs, row);
            let id = match self.ids.get(&self.tuple) {
                Some(&id) => id,
                None => {
                    let id = self.len();
                    if id == MISS {
                        return Err(Error::new("vhash: too many keys"));
                    }
                    self.ids.insert(self.tuple.clone(), id);
                    // Split the tuple back into its bodies.
                    let mut it = scode::Iter::new(&self.tuple);
                    for k in self.keys.iter_mut() {
                        k.push(it.next_body().to_vec());
                    }
                    id
                }
            };
            ids.push(id);
        }
        Ok((ids, (self.len() - before) as usize))
    }

    /// Looks up each row of `vecs`, as for [`Oracle::find_or_insert`], and
    /// returns its key ID, or [`MISS`] if the key isn't in the table (Go's
    /// `Find`).
    pub(super) fn find(&mut self, vecs: &[Any]) -> Result<Vec<u32>> {
        let n = self.check(vecs)?;
        let mut ids = Vec::with_capacity(n as usize);
        for row in 0..n {
            self.load_tuple(vecs, row);
            ids.push(self.ids.get(&self.tuple).copied().unwrap_or(MISS));
        }
        Ok(ids)
    }

    /// Checks that `vecs` fit the table's key types and returns their
    /// length.
    fn check(&self, vecs: &[Any]) -> Result<u32> {
        if vecs.len() != self.types.len() {
            return Err(Error::new(format!(
                "internal error: vhash: got {} key vectors, table expects {}",
                vecs.len(),
                self.types.len()
            )));
        }
        let n = vecs.first().map_or(0, Any::len);
        for (i, vec) in vecs.iter().enumerate() {
            if vec.len() != n {
                return Err(Error::new(
                    "internal error: vhash: key vectors have different lengths",
                ));
            }
            if matches!(vec, Any::Dynamic(_)) || vec.typ() != self.types[i] {
                return Err(Error::new(format!(
                    "internal error: vhash: key {i} doesn't have type {}",
                    self.types[i]
                )));
            }
        }
        Ok(n)
    }

    /// Sets `self.tuple` to the normalized, serialized key of `row`.
    fn load_tuple(&mut self, vecs: &[Any], row: u32) {
        self.tuple.clear();
        for (vec, plan) in vecs.iter().zip(&self.plans) {
            let (_, body) = value_at(&mut self.b, vec, row);
            append_normalized(plan, body, &mut self.tuple);
        }
    }
}

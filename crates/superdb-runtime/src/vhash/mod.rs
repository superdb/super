//! A vectorized hash table that maps tuples of key values to dense key IDs
//! (Go's `vector/vhash`), the core of aggregation, distinct, distinct
//! aggregates and hash joins.
//!
//! As in Go, each key position has a key of its own type (see
//! [`key::new_key`]) that stores its keys as a typed column: integers,
//! floats, strings, records (a key per field) and so on, with the bodies
//! of other types (arrays, unions, ...) as the fallback.  A batch is
//! looked up a column at a time: each key hashes its column into the
//! rows' hashes, view, dict and const vectors are resolved to their base
//! vector and an index rather than expanded, and the rows probe a salted
//! open-addressing table in passes.  A row whose slot's salt matches its
//! hash is a candidate, and the candidates' keys are compared to the
//! stored keys a key position at a time; a mismatch (a salt collision)
//! probes on in the next pass.
//!
//! It differs from Go's in that:
//!
//! * Every NaN of a float type is equal to every other at any depth.
//!   Go's float keys key them all by Go's `math.NaN()` at the top level, in
//!   the fields of records and under named types, but its fallback keys
//!   values (in arrays, unions, ...) by their bodies, so that NaNs with
//!   different bits make different groups there (a Go bug; see
//!   DIVERGENCES.md).  The fallback here normalizes them.
//! * The hash of bytes is wyhash with a fixed seed rather than Go's
//!   `maphash` with a random one, so key IDs are deterministic.  Key IDs
//!   are assigned in creation order, which is first appearance except when
//!   a probe hits a salt collision, whose row is resolved in a later pass.

mod bytes;
mod fixed;
mod hash;
mod key;
mod scode;

#[cfg(test)]
mod oracle;
#[cfg(test)]
pub(crate) mod tests;

use superdb_vector::Any;
use superdb_vector::types::{Context, Type};

use crate::error::{Error, Result};
use key::{BoxKey, new_key};

/// The key ID that [`Table::find`] reports for a key not in the table
/// (Go's `Miss`).  No key has it, since a table holds fewer keys.
pub const MISS: u32 = u32::MAX;

// When set, a test's lookups on this thread keep only one salt bit and
// two offset bits of each hash, so keys collide constantly.
#[cfg(test)]
thread_local! {
    pub(crate) static WEAK_HASH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

const SALT_MASK: u64 = 0xffff_ffff << 32;
const KEY_ID_MASK: u64 = (1 << 32) - 1;
const MIN_SLOTS: usize = 256;

/// A table of distinct key tuples (Go's `vhash.Table`).
pub struct Table {
    types: Vec<Type>,
    keys: Vec<BoxKey>,
    /// salt | (key ID + 1) by slot; 0 means empty.
    slots: Vec<u64>,
    mask: u64,
    /// The hash of each stored key, by key ID.
    hashes: Vec<u64>,

    // Per-call scratch.
    h: Vec<u64>,
    offsets: Vec<u64>,
    remaining: Vec<u32>,
    new_rows: Vec<u32>,
    cand_rows: Vec<u32>,
    cand_key_ids: Vec<u32>,
    eq: Vec<bool>,
}

impl Table {
    /// Returns an empty table for keys of `types` (Go's `NewTable`).
    pub fn new(types: Vec<Type>) -> Table {
        let keys = types.iter().map(new_key).collect();
        let mut t = Table {
            types,
            keys,
            slots: Vec::new(),
            mask: 0,
            hashes: Vec::new(),
            h: Vec::new(),
            offsets: Vec::new(),
            remaining: Vec::new(),
            new_rows: Vec::new(),
            cand_rows: Vec::new(),
            cand_key_ids: Vec::new(),
            eq: Vec::new(),
        };
        t.resize_table(MIN_SLOTS);
        t
    }

    /// Returns the number of distinct keys in the table (Go's `Len`).
    pub fn len(&self) -> u32 {
        self.hashes.len() as u32
    }

    /// Returns true if the table has no keys.
    pub fn is_empty(&self) -> bool {
        self.hashes.is_empty()
    }

    /// Looks up each row of `vecs`, one vector per key type and of that
    /// type, inserting the keys not already present.  Returns the key ID
    /// of each row and the number of keys created (Go's `FindOrInsert`).
    /// Key IDs are assigned densely in creation order.
    pub fn find_or_insert(&mut self, vecs: &[Any]) -> Result<(Vec<u32>, usize)> {
        let before = self.hashes.len();
        let ids = self.lookup(vecs, true)?;
        Ok((ids, self.hashes.len() - before))
    }

    /// Looks up each row of `vecs`, as for [`Table::find_or_insert`], and
    /// returns its key ID, or [`MISS`] if the key isn't in the table (Go's
    /// `Find`).
    pub fn find(&mut self, vecs: &[Any]) -> Result<Vec<u32>> {
        self.lookup(vecs, false)
    }

    /// Returns a vector of the stored keys at each key position, in key ID
    /// order (Go's `Keys`).
    pub fn keys(&self, sctx: &Context) -> Vec<Any> {
        self.keys.iter().map(|k| k.vector(sctx)).collect()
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

    fn lookup(&mut self, vecs: &[Any], insert: bool) -> Result<Vec<u32>> {
        let n = self.check(vecs)? as usize;
        let mut key_ids = vec![0; n];
        if n == 0 {
            return Ok(key_ids);
        }
        if insert {
            self.reserve(self.hashes.len() as u64 + n as u64)?;
        }
        let Table {
            keys,
            slots,
            mask,
            hashes,
            h,
            offsets,
            remaining,
            new_rows,
            cand_rows,
            cand_key_ids,
            eq,
            ..
        } = self;
        let mask = *mask;
        for (k, vec) in keys.iter_mut().zip(vecs) {
            k.bind(vec, None);
        }
        h.clear();
        h.resize(n, 0);
        for (i, k) in keys.iter_mut().enumerate() {
            k.hash(h, i == 0);
        }
        #[cfg(test)]
        if WEAK_HASH.with(|w| w.get()) {
            for x in h.iter_mut() {
                *x &= 0x1_0000_0003;
            }
        }
        offsets.clear();
        offsets.extend(h.iter().map(|h| h & mask));
        remaining.clear();
        remaining.extend(0..n as u32);
        while !remaining.is_empty() {
            new_rows.clear();
            cand_rows.clear();
            cand_key_ids.clear();
            // Probe each remaining row until it finds an empty slot or a
            // slot with a matching salt.
            for &row in remaining.iter() {
                let hash = h[row as usize];
                let salt = hash & SALT_MASK;
                let mut off = offsets[row as usize];
                loop {
                    let e = slots[off as usize];
                    if e == 0 {
                        if insert {
                            let id = hashes.len() as u32;
                            slots[off as usize] = salt | (u64::from(id) + 1);
                            hashes.push(hash);
                            key_ids[row as usize] = id;
                            new_rows.push(row);
                        } else {
                            key_ids[row as usize] = MISS;
                        }
                        break;
                    }
                    if e & SALT_MASK == salt {
                        cand_rows.push(row);
                        cand_key_ids.push((e & KEY_ID_MASK) as u32 - 1);
                        break;
                    }
                    // Occupied by another key; try the next slot, wrapping
                    // at the end.
                    off = (off + 1) & mask;
                }
                offsets[row as usize] = off;
            }
            // Store the new keys before comparing candidates since a
            // candidate may be a later duplicate of a new key in this
            // same batch.
            if !new_rows.is_empty() {
                for k in keys.iter_mut() {
                    k.append(new_rows);
                }
            }
            // Compare the candidates' keys.  Matches are resolved;
            // mismatches (salt collisions) probe on at the next slot.
            remaining.clear();
            if !cand_rows.is_empty() {
                eq.clear();
                eq.resize(cand_rows.len(), true);
                for k in keys.iter() {
                    k.equal(cand_rows, cand_key_ids, eq);
                }
                for ((&row, &id), &eq) in cand_rows.iter().zip(cand_key_ids.iter()).zip(eq.iter()) {
                    if eq {
                        key_ids[row as usize] = id;
                    } else {
                        let off = &mut offsets[row as usize];
                        *off = (*off + 1) & mask;
                        remaining.push(row);
                    }
                }
            }
        }
        for k in keys.iter_mut() {
            k.unbind();
        }
        Ok(key_ids)
    }

    /// Grows the slots if need be so that they can hold `n` keys at a load
    /// factor of at most 3/4.
    fn reserve(&mut self, n: u64) -> Result<()> {
        // Key IDs are u32 and MISS is reserved, so there can be at most
        // MISS keys (IDs 0 through MISS-1).
        if n > u64::from(MISS) {
            return Err(Error::new("vhash: too many keys"));
        }
        let mut size = self.slots.len() as u64;
        while n * 4 > size * 3 {
            size *= 2;
        }
        if size != self.slots.len() as u64 {
            self.resize_table(size as usize);
        }
        Ok(())
    }

    fn resize_table(&mut self, size: usize) {
        self.slots = vec![0; size];
        self.mask = size as u64 - 1;
        for (id, &h) in self.hashes.iter().enumerate() {
            let mut off = h & self.mask;
            while self.slots[off as usize] != 0 {
                off = (off + 1) & self.mask;
            }
            self.slots[off as usize] = (h & SALT_MASK) | (id as u64 + 1);
        }
    }
}

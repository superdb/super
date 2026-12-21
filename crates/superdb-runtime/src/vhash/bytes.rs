//! Keys of strings and bytes (Go's `vector/vhash/bytes.go`).

use superdb_vector::types::Context;
use superdb_vector::{Any, Bytes, BytesTable, StringVec};

use super::hash::hash_bytes;
use super::key::{Key, bad_vector, hash_rows, resolve};

pub(super) struct BytesKey {
    string: bool,
    vals: BytesTable,

    // The bound input.
    base: Option<Any>,
    index: Vec<u32>,
    indexed: bool,
    base_h: Vec<u64>,
}

impl BytesKey {
    pub(super) fn new(string: bool) -> BytesKey {
        BytesKey {
            string,
            vals: BytesTable::new_empty(0),
            base: None,
            index: Vec::new(),
            indexed: false,
            base_h: Vec::new(),
        }
    }

    /// The input values, by slot of the base, as their offsets and bytes.
    fn input(&self) -> (&[u32], &[u8]) {
        match self.base.as_ref().expect("bound") {
            Any::String(v) => v.table().slices(),
            Any::Bytes(v) => v.table().slices(),
            vec => bad_vector(vec),
        }
    }
}

#[inline(always)]
fn at<'a>(offsets: &[u32], bytes: &'a [u8], slot: usize) -> &'a [u8] {
    &bytes[offsets[slot] as usize..offsets[slot + 1] as usize]
}

impl Key for BytesKey {
    fn bind(&mut self, vec: &Any, outer: Option<&[u32]>) {
        let (base, indexed) = resolve(vec, outer, &mut self.index);
        if !matches!(base, Any::String(_) | Any::Bytes(_)) {
            bad_vector(base)
        }
        self.indexed = indexed;
        self.base = Some(base.clone());
    }

    fn hash(&mut self, hashes: &mut [u64], first: bool) {
        let mut base_h = std::mem::take(&mut self.base_h);
        let (offsets, bytes) = self.input();
        hash_rows(
            hashes,
            first,
            offsets.len().saturating_sub(1),
            self.indexed.then_some(&self.index[..]),
            &mut base_h,
            |slot| hash_bytes(at(offsets, bytes, slot)),
        );
        self.base_h = base_h;
    }

    fn equal(&self, rows: &[u32], key_ids: &[u32], eq: &mut [bool]) {
        let (offsets, bytes) = self.input();
        let (val_offsets, val_bytes) = self.vals.slices();
        let it = eq.iter_mut().zip(rows).zip(key_ids);
        let index = self.indexed.then_some(&self.index[..]);
        for ((eq, &row), &id) in it {
            let slot = match index {
                Some(index) => index[row as usize],
                None => row,
            };
            *eq &= at(offsets, bytes, slot as usize) == at(val_offsets, val_bytes, id as usize);
        }
    }

    fn append(&mut self, rows: &[u32]) {
        let mut vals = std::mem::take(&mut self.vals);
        let (offsets, bytes) = self.input();
        let index = self.indexed.then_some(&self.index[..]);
        for &row in rows {
            let slot = match index {
                Some(index) => index[row as usize],
                None => row,
            };
            vals.append(at(offsets, bytes, slot as usize));
        }
        self.vals = vals;
    }

    fn unbind(&mut self) {
        self.base = None;
    }

    fn vector(&self, _: &Context) -> Any {
        if self.string {
            StringVec::new(self.vals.clone()).into()
        } else {
            Bytes::new(self.vals.clone()).into()
        }
    }
}

//! Vectors of bytes and the table of byte sequences that holds them (and
//! strings).
//!
//! Go source: `vector/bytes.go`.

use crate::{Any, format};

/// A vector of byte sequences.
#[derive(Clone, Debug, Default)]
pub struct Bytes {
    pub(crate) table: BytesTable,
}

impl Bytes {
    /// Go's `NewBytes`.
    pub fn new(table: BytesTable) -> Bytes {
        Bytes { table }
    }

    /// Go's `NewBytesEmpty`: an empty vector with capacity for `cap` values.
    pub fn new_empty(cap: u32) -> Bytes {
        Bytes::new(BytesTable::new_empty(cap))
    }

    /// Appends `v`.
    pub fn append(&mut self, v: &[u8]) {
        self.table.append(v);
    }

    /// Returns the number of values.
    pub fn len(&self) -> u32 {
        self.table.len()
    }

    /// Returns true if there are no values.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the value at `slot`.
    pub fn value(&self, slot: u32) -> &[u8] {
        self.table.bytes(slot)
    }

    /// Returns the table of values.
    pub fn table(&self) -> &BytesTable {
        &self.table
    }
}

/// Go's `BytesValue`: the value at `slot` of `val`, which must be of kind
/// [`Kind::Bytes`](crate::Kind::Bytes) (or a super vector's values of type
/// `all`).
pub fn bytes_value(val: &Any, slot: u32) -> &[u8] {
    match val {
        Any::Bytes(v) => v.value(slot),
        Any::Const(v) => bytes_value(&v.any, 0),
        Any::Dict(v) => match &v.any {
            Any::Bytes(b) => b.value(u32::from(v.index[slot as usize])),
            _ => panic!("bytes_value: {}", format(val)),
        },
        Any::View(v) => bytes_value(&v.any, v.index[slot as usize]),
        _ => panic!("bytes_value: {}", format(val)),
    }
}

/// A sequence of byte sequences stored as one buffer and the offsets of the
/// sequences in it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BytesTable {
    offsets: Vec<u32>,
    bytes: Vec<u8>,
}

impl BytesTable {
    /// The bytes of the table's buffers.
    pub(crate) fn heap_size(&self) -> usize {
        size_of_val(&self.offsets[..]) + self.bytes.len()
    }

    /// The number of bytes in the values at `slots`.
    pub(crate) fn byte_count(&self, slots: std::ops::Range<u32>) -> usize {
        (self.offsets[slots.end as usize] - self.offsets[slots.start as usize]) as usize
    }

    /// Go's `NewBytesTable`: `offsets` has one more element than the table
    /// has values.
    pub fn new(offsets: Vec<u32>, bytes: Vec<u8>) -> BytesTable {
        BytesTable { offsets, bytes }
    }

    /// Go's `NewBytesTableEmpty`.
    pub fn new_empty(cap: u32) -> BytesTable {
        let mut offsets = Vec::with_capacity(cap as usize + 1);
        offsets.push(0);
        BytesTable {
            offsets,
            bytes: Vec::new(),
        }
    }

    /// Returns a table of one value.
    pub(crate) fn with_value(b: &[u8]) -> BytesTable {
        BytesTable::new(vec![0, b.len() as u32], b.to_vec())
    }

    /// Returns the buffer.
    pub fn raw_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the offsets.
    pub fn raw_offsets(&self) -> &[u32] {
        &self.offsets
    }

    /// Returns the value at `slot`.
    pub fn bytes(&self, slot: u32) -> &[u8] {
        let slot = slot as usize;
        &self.bytes[self.offsets[slot] as usize..self.offsets[slot + 1] as usize]
    }

    /// Returns the value at `slot` as a string, replacing invalid UTF-8 (Go
    /// converts the bytes as they are).
    pub fn string(&self, slot: u32) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(self.bytes(slot))
    }

    /// Go's `Slices`: the offsets and the buffer.
    pub fn slices(&self) -> (&[u32], &[u8]) {
        (&self.offsets, &self.bytes)
    }

    /// Appends `b`.
    pub fn append(&mut self, b: &[u8]) {
        if self.offsets.is_empty() {
            self.offsets.push(0);
        }
        self.bytes.extend_from_slice(b);
        self.offsets.push(self.bytes.len() as u32);
    }

    /// Appends the values of the table whose offsets and bytes are
    /// `offsets` and `bytes`, in one copy.
    pub fn extend(&mut self, offsets: &[u32], bytes: &[u8]) {
        if offsets.len() < 2 {
            return;
        }
        if self.offsets.is_empty() {
            self.offsets.push(0);
        }
        let (first, last) = (offsets[0], offsets[offsets.len() - 1]);
        let base = self.bytes.len() as u32;
        self.bytes
            .extend_from_slice(&bytes[first as usize..last as usize]);
        self.offsets
            .extend(offsets[1..].iter().map(|&o| o - first + base));
    }

    /// Returns the number of values.
    pub fn len(&self) -> u32 {
        if self.offsets.is_empty() {
            return 0;
        }
        self.offsets.len() as u32 - 1
    }

    /// Returns true if there are no values.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Empties the table, retaining its storage.
    pub fn reset(&mut self) {
        self.offsets.clear();
        self.offsets.push(0);
        self.bytes.clear();
    }
}

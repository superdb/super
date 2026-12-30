//! Vectors of strings.
//!
//! Go source: `vector/string.go`.

use std::borrow::Cow;

use crate::{Any, BytesTable, format};

/// A vector of strings (Go's `String`, renamed so as not to shadow Rust's).
#[derive(Clone, Debug, Default)]
pub struct StringVec {
    pub(crate) table: BytesTable,
}

impl StringVec {
    /// Go's `NewString`.
    pub fn new(table: BytesTable) -> StringVec {
        StringVec { table }
    }

    /// Go's `NewStringEmpty`: an empty vector with capacity for `cap`
    /// values.
    pub fn new_empty(cap: u32) -> StringVec {
        StringVec::new(BytesTable::new_empty(cap))
    }

    /// Appends `v`.
    pub fn append(&mut self, v: &str) {
        self.table.append(v.as_bytes());
    }

    /// Appends a value given as its bytes (which the caller keeps valid
    /// UTF-8, e.g. a concatenation of values of a string vector).
    pub fn append_bytes(&mut self, v: &[u8]) {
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
    pub fn value(&self, slot: u32) -> Cow<'_, str> {
        self.table.string(slot)
    }

    /// Returns the table of values.
    pub fn table(&self) -> &BytesTable {
        &self.table
    }
}

/// Go's `StringValue`: the value at `slot` of `val`, which must be of kind
/// [`Kind::String`](crate::Kind::String).
pub fn string_value(val: &Any, slot: u32) -> Cow<'_, str> {
    match val {
        Any::String(v) => v.value(slot),
        Any::Const(v) => string_value(&v.any, 0),
        Any::Dict(v) => string_value(&v.any, u32::from(v.index[slot as usize])),
        Any::View(v) => string_value(&v.any, v.index[slot as usize]),
        _ => panic!("string_value: {}", format(val)),
    }
}

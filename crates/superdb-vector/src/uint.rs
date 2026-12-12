//! Vectors of unsigned integers.
//!
//! Go source: `vector/uint.go`.

use crate::types::Type;
use crate::{Any, format, under};

/// A vector of unsigned integers of type `typ`.
#[derive(Clone, Debug)]
pub struct Uint {
    /// The type of the values (uint8 through uint64).
    pub typ: Type,
    /// The values.
    pub values: Vec<u64>,
}

impl Uint {
    /// Go's `NewUint`.
    pub fn new(typ: Type, values: Vec<u64>) -> Uint {
        Uint { typ, values }
    }

    /// Go's `NewUintEmpty`: an empty vector with capacity `length`.
    pub fn new_empty(typ: Type, length: u32) -> Uint {
        Uint::new(typ, Vec::with_capacity(length as usize))
    }

    /// Appends `v`.
    pub fn append(&mut self, v: u64) {
        self.values.push(v);
    }

    /// Returns the number of values.
    pub fn len(&self) -> u32 {
        self.values.len() as u32
    }

    /// Returns true if there are no values.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Returns the value at `slot`.
    pub fn value(&self, slot: u32) -> u64 {
        self.values[slot as usize]
    }
}

/// Go's `UintValue`: the value at `slot` of `vec`, which must be of kind
/// [`Kind::Uint`](crate::Kind::Uint).
pub fn uint_value(vec: &Any, slot: u32) -> u64 {
    match under(vec) {
        Any::Uint(v) => v.value(slot),
        Any::Const(v) => uint_value(&v.any, 0),
        Any::Dict(v) => uint_value(&v.any, u32::from(v.index[slot as usize])),
        Any::Dynamic(v) => uint_value(
            &v.values[v.tags[slot as usize] as usize],
            v.forward_tag_map()[slot as usize],
        ),
        Any::View(v) => uint_value(&v.any, v.index[slot as usize]),
        vec => panic!("uint_value: {}", format(vec)),
    }
}

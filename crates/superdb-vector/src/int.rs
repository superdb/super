//! Vectors of signed integers (and durations and timestamps).
//!
//! Go source: `vector/int.go`.

use crate::types::Type;
use crate::{Any, format, under};

/// A vector of signed integers of type `typ`.
#[derive(Clone, Debug)]
pub struct Int {
    /// The type of the values (int8 through int64, duration or timestamp).
    pub typ: Type,
    /// The values.
    pub values: Vec<i64>,
}

impl Int {
    /// Go's `NewInt`.
    pub fn new(typ: Type, values: Vec<i64>) -> Int {
        Int { typ, values }
    }

    /// Go's `NewIntEmpty`: an empty vector with capacity `length`.
    pub fn new_empty(typ: Type, length: u32) -> Int {
        Int::new(typ, Vec::with_capacity(length as usize))
    }

    /// Appends `v`.
    pub fn append(&mut self, v: i64) {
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
    pub fn value(&self, slot: u32) -> i64 {
        self.values[slot as usize]
    }
}

/// Go's `IntValue`: the value at `slot` of `vec`, which must be of kind
/// [`Kind::Int`](crate::Kind::Int).
pub fn int_value(vec: &Any, slot: u32) -> i64 {
    match under(vec) {
        Any::Int(v) => v.value(slot),
        Any::Const(v) => int_value(&v.any, 0),
        Any::Dict(v) => int_value(&v.any, u32::from(v.index[slot as usize])),
        Any::Dynamic(v) => int_value(
            &v.values[v.tags[slot as usize] as usize],
            v.forward_tag_map()[slot as usize],
        ),
        Any::View(v) => int_value(&v.any, v.index[slot as usize]),
        vec => panic!("int_value: {}", format(vec)),
    }
}

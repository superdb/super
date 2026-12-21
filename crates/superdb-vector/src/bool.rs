//! Vectors of Booleans.
//!
//! Go source: `vector/bool.go`.

use crate::bitvec::{self, Bits};
use crate::{Any, format, under};

/// A vector of Booleans (Go's `Bool`, which embeds `bitvec.Bits`).
#[derive(Clone, Debug)]
pub struct Bool {
    /// The values.
    pub bits: Bits,
}

impl Bool {
    /// Go's `NewBool`.
    pub fn new(bits: Bits) -> Bool {
        Bool { bits }
    }

    /// Go's `NewFalse`.
    pub fn new_false(length: u32) -> Bool {
        Bool::new(Bits::new_false(length))
    }

    /// Go's `NewTrue`.
    pub fn new_true(length: u32) -> Bool {
        Bool::new(Bits::new_true(length))
    }

    /// Go's `CopyWithBits`.
    pub fn copy_with_bits(&self, bits: Bits) -> Bool {
        Bool { bits }
    }

    /// Returns the value at `slot`.
    pub fn is_set(&self, slot: u32) -> bool {
        self.bits.is_set(slot)
    }
}

/// Go's `Or`.
pub fn or(a: &Bool, b: &Bool) -> Bool {
    Bool::new(bitvec::or(&a.bits, &b.bits))
}

/// Go's `Not`.
pub fn not(vec: &Bool) -> Bool {
    Bool::new(bitvec::not(&vec.bits))
}

/// Go's `BoolValue`: the value at `slot` of `vec`, which must be of kind
/// [`Kind::Bool`](crate::Kind::Bool).
pub fn bool_value(vec: &Any, slot: u32) -> bool {
    match under(vec) {
        Any::Bool(v) => v.bits.is_set(slot),
        Any::Const(v) => bool_value(&v.any, 0),
        Any::Dict(v) => bool_value(&v.any, u32::from(v.index[slot as usize])),
        Any::Dynamic(v) => bool_value(
            &v.values[v.tags[slot as usize] as usize],
            v.forward_tag_map()[slot as usize],
        ),
        Any::View(v) => bool_value(&v.any, v.index[slot as usize]),
        vec => panic!("bool_value: {}", format(vec)),
    }
}

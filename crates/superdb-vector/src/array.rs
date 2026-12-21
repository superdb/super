//! Vectors of arrays, and the helpers for lists shared with sets and maps.
//!
//! Go source: `vector/array.go`.

use crate::scode::Builder;
use crate::types::Type;
use crate::{Any, format};

/// A vector of arrays of type `typ`: array `k` holds the values of `values`
/// from `offsets[k]` to `offsets[k+1]`.
#[derive(Clone)]
pub struct Array {
    /// The array type.
    pub typ: Type,
    /// The offsets of the arrays, one more than the number of arrays.
    pub offsets: Vec<u32>,
    /// The elements.
    pub values: Any,
}

impl Array {
    /// Go's `NewArray`.
    pub fn new(typ: Type, offsets: Vec<u32>, values: Any) -> Array {
        Array {
            typ,
            offsets,
            values,
        }
    }

    /// Returns the number of arrays.
    pub fn len(&self) -> u32 {
        self.offsets.len() as u32 - 1
    }

    /// Returns true if there are no arrays.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn serialize(&self, b: &mut Builder, slot: u32) {
        let (start, end) = (self.offsets[slot as usize], self.offsets[slot as usize + 1]);
        b.begin_container();
        for off in start..end {
            self.values.serialize(b, off);
        }
        b.end_container();
    }
}

/// Go's `ContainerOffset`: the start and end in the elements of the list at
/// `slot` of an array, set or map vector.
pub fn container_offset(val: &Any, slot: u32) -> (u32, u32) {
    let s = slot as usize;
    match val {
        Any::Array(v) => (v.offsets[s], v.offsets[s + 1]),
        Any::Set(v) => (v.offsets[s], v.offsets[s + 1]),
        Any::Map(v) => (v.offsets[s], v.offsets[s + 1]),
        Any::View(v) => container_offset(&v.any, v.index[s]),
        Any::Const(v) => container_offset(&v.any, 0),
        _ => panic!("container_offset: {}", format(val)),
    }
}

/// Go's `Inner`: the elements of an array or set vector.
pub fn inner(val: &Any) -> &Any {
    match val {
        Any::Array(v) => &v.values,
        Any::Set(v) => &v.values,
        Any::Dict(v) => inner(&v.any),
        Any::View(v) => inner(&v.any),
        Any::Const(v) => inner(&v.any),
        _ => panic!("inner: {}", format(val)),
    }
}

impl Drop for Array {
    /// Drops a deeply nested vector without overflowing the stack.
    fn drop(&mut self) {
        crate::stack::drop_parts(|| {
            std::mem::replace(&mut self.values, crate::stack::placeholder())
        });
    }
}

//! Vectors of maps.
//!
//! Go source: `vector/map.go`.

use crate::Any;
use crate::scode::{self, Builder};
use crate::types::Type;

/// A vector of maps of type `typ`: map `k` holds the entries of `keys` and
/// `values` from `offsets[k]` to `offsets[k+1]`.
#[derive(Clone)]
pub struct Map {
    /// The map type.
    pub typ: Type,
    /// The offsets of the maps, one more than the number of maps.
    pub offsets: Vec<u32>,
    /// The keys.
    pub keys: Any,
    /// The values.
    pub values: Any,
}

impl Map {
    /// Go's `NewMap`.
    pub fn new(typ: Type, offsets: Vec<u32>, keys: Any, values: Any) -> Map {
        Map {
            typ,
            offsets,
            keys,
            values,
        }
    }

    /// Returns the number of maps.
    pub fn len(&self) -> u32 {
        self.offsets.len() as u32 - 1
    }

    /// Returns true if there are no maps.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn serialize(&self, b: &mut Builder, slot: u32) {
        let (start, end) = (self.offsets[slot as usize], self.offsets[slot as usize + 1]);
        b.begin_container();
        for off in start..end {
            self.keys.serialize(b, off);
            self.values.serialize(b, off);
        }
        b.transform_container(scode::normalize_map);
        b.end_container();
    }
}

impl Drop for Map {
    /// Drops a deeply nested vector without overflowing the stack.
    fn drop(&mut self) {
        crate::stack::drop_parts(|| {
            (
                std::mem::replace(&mut self.keys, crate::stack::placeholder()),
                std::mem::replace(&mut self.values, crate::stack::placeholder()),
            )
        });
    }
}

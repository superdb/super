//! Dynamic vectors: values of different types.
//!
//! Go source: `vector/dynamic.go`.

use std::sync::{Arc, OnceLock};

use crate::Any;
use crate::scode::Builder;
use crate::types::Type;

/// An ordered sequence of values taken from one or more vectors of
/// different types.  Slot `k` holds the next value of `values[tags[k]]`.
pub struct Dynamic {
    /// The vector of each slot.
    pub tags: Vec<u32>,
    /// The vectors.
    pub values: Vec<Any>,
    // The tag maps map slots between a Dynamic and its values in both
    // directions.  We need them because vectors are dense: each vector holds
    // only the values of its type.  They depend only on the tags, so
    // Dynamics with the same tags can share them (see Apply).
    forward: OnceLock<Arc<[u32]>>,
    reverse: OnceLock<Arc<[Vec<u32>]>>,
}

impl Dynamic {
    /// Go's `NewDynamic`.
    pub fn new(tags: Vec<u32>, values: Vec<Any>) -> Dynamic {
        Dynamic {
            tags,
            values,
            forward: OnceLock::new(),
            reverse: OnceLock::new(),
        }
    }

    /// Returns the type of the value at `slot`.
    pub fn type_of(&self, slot: u32) -> Type {
        self.values[self.tags[slot as usize] as usize].typ()
    }

    /// Returns the number of values.
    pub fn len(&self) -> u32 {
        self.tags.len() as u32
    }

    /// Returns true if there are no values.
    pub fn is_empty(&self) -> bool {
        self.tags.is_empty()
    }

    pub(crate) fn serialize(&self, b: &mut Builder, slot: u32) {
        let tag = self.tags[slot as usize];
        self.values[tag as usize].serialize(b, self.forward_tag_map()[slot as usize]);
    }

    /// Returns the slot in `values[tags[k]]` of each slot `k`.
    pub fn forward_tag_map(&self) -> &[u32] {
        self.forward.get_or_init(|| {
            let mut counts = vec![0u32; self.values.len()];
            self.tags
                .iter()
                .map(|&tag| {
                    let c = &mut counts[tag as usize];
                    *c += 1;
                    *c - 1
                })
                .collect()
        })
    }

    /// Returns the slots of the values of each vector in `values`.
    pub fn reverse_tag_map(&self) -> &[Vec<u32>] {
        self.reverse.get_or_init(|| {
            let mut reverse: Vec<Vec<u32>> = self
                .values
                .iter()
                .map(|v| Vec::with_capacity(v.len() as usize))
                .collect();
            for (slot, &tag) in self.tags.iter().enumerate() {
                reverse[tag as usize].push(slot as u32);
            }
            reverse.into()
        })
    }

    /// Shares the tag maps `other` has computed, which must have the same
    /// tags.
    pub(crate) fn share_tag_maps(&self, other: &Dynamic) {
        if let Some(f) = other.forward.get() {
            let _ = self.forward.set(f.clone());
        }
        if let Some(r) = other.reverse.get() {
            let _ = self.reverse.set(r.clone());
        }
    }

    #[cfg(test)]
    pub(crate) fn has_tag_maps(&self) -> (bool, bool) {
        (self.forward.get().is_some(), self.reverse.get().is_some())
    }

    #[cfg(test)]
    pub(crate) fn shares_forward_tag_map(&self, other: &Dynamic) -> bool {
        match (self.forward.get(), other.forward.get()) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// Go's `IsDynamic`.
pub fn is_dynamic(vec: &Any) -> bool {
    matches!(vec, Any::Dynamic(_))
}

impl Drop for Dynamic {
    /// Drops a deeply nested vector without overflowing the stack.
    fn drop(&mut self) {
        crate::stack::drop_parts(|| std::mem::take(&mut self.values));
    }
}

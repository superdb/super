//! Vectors of UUIDs.
//!
//! Go source: `vector/uuid.go`.

use crate::{Any, format};

/// A vector of UUIDs (Go's `UUID`).
#[derive(Clone, Debug, Default)]
pub struct Uuid {
    /// The values.
    pub values: Vec<[u8; 16]>,
}

impl Uuid {
    /// Go's `NewUUID`.
    pub fn new(values: Vec<[u8; 16]>) -> Uuid {
        Uuid { values }
    }

    /// Returns the number of values.
    pub fn len(&self) -> u32 {
        self.values.len() as u32
    }

    /// Returns true if there are no values.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// Go's `UUIDValue`: the value at `slot` of `val`, which must be of kind
/// [`Kind::Uuid`](crate::Kind::Uuid).
pub fn uuid_value(val: &Any, slot: u32) -> [u8; 16] {
    match val {
        Any::Uuid(v) => v.values[slot as usize],
        Any::Const(v) => uuid_value(&v.any, 0),
        Any::Dict(v) => match &v.any {
            Any::Uuid(u) => u.values[v.index[slot as usize] as usize],
            _ => panic!("uuid_value: {}", format(val)),
        },
        Any::View(v) => uuid_value(&v.any, v.index[slot as usize]),
        _ => panic!("uuid_value: {}", format(val)),
    }
}

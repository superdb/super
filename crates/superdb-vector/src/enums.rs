//! Vectors of enum values.
//!
//! Go source: `vector/enum.go`.

use crate::Uint;
use crate::types::Type;

/// A vector of enum values of type `typ`, held as their symbol indexes (Go's
/// `Enum`, which embeds a `*Uint`).
#[derive(Clone, Debug)]
pub struct Enum {
    /// The symbol indexes.
    pub uint: Uint,
    /// The enum type.
    pub typ: Type,
}

impl Enum {
    /// Go's `NewEnum`.
    pub fn new(typ: Type, vals: Vec<u64>) -> Enum {
        Enum {
            uint: Uint::new(Type::UINT64, vals),
            typ,
        }
    }
}

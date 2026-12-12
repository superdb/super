//! Vectors with a type but no data.
//!
//! Go source: `vector/typeonly.go`.

use crate::types::Type;

/// A stand-in for a vector whose type is needed but whose data is not,
/// e.g., when the BSUP loader projects a path whose values are referenced
/// only as the argument to typeof or kind.  Only its type, kind and length
/// (and picking it) may be used.  It's a fatal bug for its data to be
/// accessed, which would mean that the optimizer's demand analysis was
/// wrong.
#[derive(Clone, Debug)]
pub struct TypeOnly {
    pub(crate) typ: Type,
    pub(crate) len: u32,
}

impl TypeOnly {
    /// Go's `NewTypeOnly`.
    pub fn new(typ: Type, len: u32) -> TypeOnly {
        TypeOnly { typ, len }
    }

    pub(crate) fn serialize(&self) {
        panic!(
            "data of type-only vector of type {} accessed: bad demand analysis",
            self.typ
        );
    }
}

//! Vectors of named types.
//!
//! Go source: `vector/named.go` and `vector/ref.go`.  Go's `Ref`, the
//! vector of a ref type (the keys of the rows of a table), is a [`Named`]
//! whose type is the ref type: Go handles both alike (as a type around the
//! vector of the underlying type, in `Pick`, `Under` and `Apply`), and the
//! type itself tells them apart.

use crate::Any;
use crate::types::Type;

/// A vector of the named type `typ` (Go's `Named`, which embeds the vector
/// of the underlying type), or of the ref type `typ` (Go's `Ref`, which
/// embeds the vector of the keys).
#[derive(Clone)]
pub struct Named {
    /// The named type.
    pub typ: Type,
    /// The vector of the underlying type.
    pub any: Any,
}

impl Named {
    /// Go's `NewNamed`.
    pub fn new(typ: Type, v: Any) -> Named {
        Named { typ, any: v }
    }
}

/// Go's `Under`: `v` with any named vectors around it removed.
pub fn under(mut v: &Any) -> &Any {
    while let Any::Named(n) = v {
        v = &n.any;
    }
    v
}

impl Drop for Named {
    /// Drops a deeply nested vector without overflowing the stack.
    fn drop(&mut self) {
        crate::stack::drop_parts(|| std::mem::replace(&mut self.any, crate::stack::placeholder()));
    }
}

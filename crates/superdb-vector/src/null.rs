//! Vectors of null values.
//!
//! Go source: `vector/null.go`.

/// A vector of `len` null values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Null {
    pub(crate) len: u32,
}

impl Null {
    /// Go's `NewNull`.
    pub fn new(len: u32) -> Null {
        Null { len }
    }
}

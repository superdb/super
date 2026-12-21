//! Vectors of none values.
//!
//! Go source: `vector/none.go`.

/// A vector of `len` none values (Go's `None`, renamed so as not to shadow
/// Rust's).  A none value has no use other than being cast to an option
/// type, which yields that option's none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoneVec {
    pub(crate) len: u32,
}

impl NoneVec {
    /// Go's `NewNone`.
    pub fn new(len: u32) -> NoneVec {
        NoneVec { len }
    }

    /// Returns the number of values.
    pub fn len(&self) -> u32 {
        self.len
    }

    /// Returns true if there are no values.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

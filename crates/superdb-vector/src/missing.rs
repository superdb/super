//! Vectors of missing values.
//!
//! Go source: `vector/missing.go`.

/// A vector of `len` missing values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Missing {
    pub(crate) len: u32,
}

impl Missing {
    /// Go's `NewMissing`.
    pub fn new(len: u32) -> Missing {
        Missing { len }
    }
}

//! Labeled and control vectors, which the runtime passes between
//! operators.
//!
//! Go source: `vector/labeled.go`.

use crate::Any;

/// A vector with a label (Go's `Labeled`, which embeds the vector).  End of
/// stream is a labeled `None`.
#[derive(Clone)]
pub struct Labeled {
    /// The vector, or `None` for end of stream.
    pub any: Option<Any>,
    /// The label.
    pub label: String,
}

impl Labeled {
    /// Returns a labeled vector.
    pub fn new(any: Option<Any>, label: impl Into<String>) -> Labeled {
        Labeled {
            any,
            label: label.into(),
        }
    }

    /// Returns the length of the vector, which is zero at end of stream.
    pub fn len(&self) -> u32 {
        self.any.as_ref().map_or(0, Any::len)
    }

    /// Returns true if the length is zero.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Go's `Unlabel`: the vector inside a labeled vector and its label, or
/// `vec` and an empty label.
pub fn unlabel(vec: &Any) -> (Option<&Any>, &str) {
    match vec {
        Any::Labeled(l) => (l.any.as_ref(), &l.label),
        _ => (Some(vec), ""),
    }
}

/// A control message (Go's `Control`, which embeds a vector).
#[derive(Clone)]
pub struct Control {
    /// The message.
    pub any: Any,
}

impl Drop for Labeled {
    /// Drops a deeply nested vector without overflowing the stack.
    fn drop(&mut self) {
        crate::stack::drop_parts(|| self.any.take());
    }
}

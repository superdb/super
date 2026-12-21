//! Handling DAGs of any depth.
//!
//! A DAG nests through the enums for Go's interfaces (see `go_interface!`
//! in `marshal.rs`), so a derived `Clone`, `PartialEq`, `Debug` or `Drop`,
//! or `Marshal`, recurses once or more per level of a tree, and a tree as
//! deep as the parser allows overflows a thread's stack that way.  So each
//! enum's `Clone`, `PartialEq`, `Debug`, `Marshal` and `Deserialize` run
//! with stack to spare, moving to a new stack segment when the stack runs
//! low, and its `Drop` then moves a value to a new segment to drop it
//! there.  (The compiler's AST does the same; see its `ast/deep.rs`.)

use crate::expr::{BadExpr, Expr, RecordElem, Spread, VectorElem};
use crate::op::{Op, PassOp};

/// When less stack than this remains, handling an enum moves to a new
/// segment.
const RED_ZONE: usize = 64 << 10;
/// The size of a new stack segment.
const SEGMENT: usize = 8 << 20;

/// Runs `f` with at least [`RED_ZONE`] of stack.
pub(crate) fn grow<R>(f: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(RED_ZONE, SEGMENT, f)
}

/// Whether less than [`RED_ZONE`] of stack remains.
pub(crate) fn low() -> bool {
    stacker::remaining_stack().is_none_or(|r| r < RED_ZONE)
}

/// Drops `v` on a new stack segment.
pub(crate) fn drop_on_new_stack<T>(v: T) {
    stacker::grow(SEGMENT, move || drop(v));
}

/// A cheap value of an enum, which `Drop` leaves in place of the value it
/// moves to a new stack.
pub(crate) trait Placeholder {
    fn placeholder() -> Self;
}

impl Placeholder for Expr {
    fn placeholder() -> Self {
        BadExpr {}.into()
    }
}

impl Placeholder for Op {
    fn placeholder() -> Self {
        PassOp {}.into()
    }
}

impl Placeholder for RecordElem {
    fn placeholder() -> Self {
        Spread { expr: None }.into()
    }
}

impl Placeholder for VectorElem {
    fn placeholder() -> Self {
        Spread { expr: None }.into()
    }
}

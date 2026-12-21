//! Stack growth for recursive walks of values and types, which can be
//! nested more deeply than a thread's stack allows.

/// Runs `f`, first moving to a new stack segment if less than `RED_ZONE`
/// bytes of the stack remain.
#[inline]
pub(crate) fn grow<R>(f: impl FnOnce() -> R) -> R {
    const RED_ZONE: usize = 128 * 1024;
    const SEGMENT: usize = 2 * 1024 * 1024;
    stacker::maybe_grow(RED_ZONE, SEGMENT, f)
}

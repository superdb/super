//! Stack growth for recursive walks of vectors and types, which can be
//! nested as deeply as the values read (e.g., 10000 levels of SUP).

/// Runs `f`, first moving to a new stack segment if less than `RED_ZONE`
/// bytes of the stack remain (as `superdb`'s `stack::grow`).
#[inline]
pub fn grow<R>(f: impl FnOnce() -> R) -> R {
    const RED_ZONE: usize = 128 * 1024;
    const SEGMENT: usize = 2 * 1024 * 1024;
    stacker::maybe_grow(RED_ZONE, SEGMENT, f)
}

/// Whether less than `RED_ZONE` bytes of the stack remain.
#[inline]
fn low() -> bool {
    const RED_ZONE: usize = 128 * 1024;
    stacker::remaining_stack().is_some_and(|r| r < RED_ZONE)
}

/// Drops the parts of a vector that `take` moves out of it on a new stack
/// segment if the stack is low.  Nested vectors drop recursively, through
/// their `Arc`s, so a vector's `Drop` calls this to keep a deeply nested
/// one from overflowing the stack.  When the stack isn't low, it does
/// nothing and the parts drop as usual.
#[inline]
pub(crate) fn drop_parts<T>(take: impl FnOnce() -> T) {
    if low() {
        let parts = take();
        grow(|| drop(parts))
    }
}

/// An empty vector to put in place of a part being dropped.
pub(crate) fn placeholder() -> crate::Any {
    crate::Null::new(0).into()
}

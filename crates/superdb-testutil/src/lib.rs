//! Helpers shared by the port's tests.

/// The environment variable that sets the scale of the randomized
/// differential tests (the ones that check the port against Go's `super`
/// on random queries or inputs).
///
/// Unset, the tests run a small number of random cases: enough to catch
/// most regressions in a few minutes, as CI and everyday `cargo test`
/// runs want.  Set to `full`, they run every random case they have,
/// which deep reviews do.  Hand-written cases always run in full.
pub const SCALE_VAR: &str = "SUPER_TEST_SCALE";

/// Whether the randomized tests run at full scale (see [`SCALE_VAR`]).
///
/// # Panics
///
/// If [`SCALE_VAR`] is set to anything but `full` (or empty), so that a
/// typo doesn't silently run the small scale.
pub fn full_scale() -> bool {
    match std::env::var(SCALE_VAR) {
        Err(std::env::VarError::NotPresent) => false,
        Ok(v) if v.is_empty() => false,
        Ok(v) if v == "full" => true,
        Ok(v) => panic!("{SCALE_VAR}={v}: want full or nothing"),
        Err(e) => panic!("{SCALE_VAR}: {e}"),
    }
}

/// `small` normally and `full` at full scale (see [`SCALE_VAR`]): a count
/// of random cases, seeds or values.
pub fn scaled<T>(small: T, full: T) -> T {
    if full_scale() { full } else { small }
}
pub mod cputime;
pub mod rustfs;

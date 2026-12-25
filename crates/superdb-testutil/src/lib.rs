//! Helpers shared by the port's tests.

/// The environment variable that sets the scale of the randomized
/// differential tests (the ones that check the port against Go's `super`
/// on random queries or inputs) and of the few others that take minutes.
///
/// * Unset, the tests run a small number of random cases, as everyday
///   `cargo test` and `make test-ci` runs want.
/// * `quick`, the slowest tests run fewer still, or a sample of a corpus
///   ([`scaled3`], [`sample`]), and the rest run as when it's unset: for
///   `make test-quick`, which runs on each pull request.
/// * `full`, they run every random case they have, as the nightly run and
///   deep reviews do.
///
/// Hand-written queries run at every scale, though some on fewer or smaller
/// inputs at the quick one.
pub const SCALE_VAR: &str = "SUPER_TEST_SCALE";

/// The scale of the tests (see [`SCALE_VAR`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scale {
    Quick,
    Small,
    Full,
}

/// The scale that [`SCALE_VAR`] sets.
///
/// # Panics
///
/// If it's set to anything else, so that a typo doesn't silently run the
/// small scale.
pub fn scale() -> Scale {
    match std::env::var(SCALE_VAR).as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("") => Scale::Small,
        Ok("quick") => Scale::Quick,
        Ok("full") => Scale::Full,
        Ok(v) => panic!("{SCALE_VAR}={v}: want quick, full or nothing"),
        Err(e) => panic!("{SCALE_VAR}: {e}"),
    }
}

/// `full` at full scale and `small` otherwise (see [`SCALE_VAR`]): a count
/// of random cases, seeds or values.
pub fn scaled<T>(small: T, full: T) -> T {
    match scale() {
        Scale::Quick | Scale::Small => small,
        Scale::Full => full,
    }
}

/// [`scaled`] with a count of its own for the quick scale, for a test that
/// takes too long there with its small one.
pub fn scaled3<T>(quick: T, small: T, full: T) -> T {
    match scale() {
        Scale::Quick => quick,
        _ => scaled(small, full),
    }
}

/// At the quick scale, about one in `n` of `items`, and otherwise all of
/// them: for a test over the corpus of ztests.
///
/// It keeps the first item of each directory of the items' paths, so that
/// each kind of ztest is still there.  Which others it keeps depends on
/// their paths and not on their places, so that adding a ztest doesn't
/// change which of the others run.
pub fn sample<T>(items: &mut Vec<T>, n: u64, path: impl Fn(&T) -> String) {
    if scale() == Scale::Quick {
        let mut dirs = std::collections::HashSet::new();
        items.retain(|item| {
            let path = path(item);
            let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
            dirs.insert(dir.to_string()) || fnv(path.as_bytes()).is_multiple_of(n)
        });
    }
}

/// The FNV-1a hash of `bytes`, folded so that its low bits depend on all of
/// them.
fn fnv(bytes: &[u8]) -> u64 {
    let h = bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h: u64, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    h ^ (h >> 32)
}

pub mod cputime;
pub mod rustfs;

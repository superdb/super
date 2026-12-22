//! The deepest nesting of a shape that the parser accepts.

use superdb_compiler::parser;

/// The largest `n` up to `parser::MAX_DEPTH` for which `nested(n)` parses
/// (parsing deeper fails for all larger `n`), or 0 if none does.
pub fn deepest(nested: impl Fn(usize) -> String) -> usize {
    let parses = |n: usize| {
        let text = nested(n);
        std::thread::Builder::new()
            .stack_size(256 << 20)
            .spawn(move || parser::parse_text(&text).is_ok())
            .unwrap()
            .join()
            .unwrap()
    };
    if parses(parser::MAX_DEPTH) {
        return parser::MAX_DEPTH;
    }
    // Invariant: lo parses (or is 0) and hi doesn't.
    let (mut lo, mut hi) = (0, parser::MAX_DEPTH);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if parses(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    lo
}

//! The parser's bounds on time and stack, which Go's parser lacks (see
//! port/DIVERGENCES.md): it must never overflow the stack, whatever
//! thread it runs on, it must stop at [`parser::MAX_DEPTH`] levels of
//! nesting with an error, and its time must not grow exponentially, or
//! quadratically, with the nesting.  And an AST as deep as it returns
//! must clone and drop on any thread.

use std::sync::mpsc;
use std::time::Duration;

use superdb_testutil::cputime::thread_cpu_time;

use superdb_compiler::parser;

/// The parts of a query that nests `shape`: a prefix, then the opening
/// text of each level, the innermost text, and the closing text of each
/// level.  For a chain, which nests in the AST, the opening text is empty.
fn parts(shape: &str) -> (&str, &str, &str, &str) {
    match shape {
        "parens" => ("values ", "(", "1", ")"),
        "arrays" => ("values ", "[", "1", "]"),
        "parenthesized arrays" => ("values ", "([", "1", "])"),
        "records" => ("values ", "{a:", "1", "}"),
        "calls" => ("values ", "f(", "1", ")"),
        "subqueries" => ("values ", "(select ", "1", ")"),
        "from" => ("", "from (", "values 1", ")"),
        "not" => ("values ", "!", "x", ""),
        "minus" => ("values ", "- ", "x", ""),
        "fstrings" => ("values ", "f\"{", "1", "}\""),
        "pipes" => ("values 1 | ", "(", "pass", ")"),
        "array types" => ("values <", "[", "int64", "]"),
        "record types" => ("values <", "{a:", "int64", "}"),
        "derefs" => ("values ", "", "a", ".b"),
        "sums" => ("values ", "", "1", "+1"),
        "ors" => ("values ", "", "x", " or x"),
        "joins" => ("", "", "select * from t", " join t on x"),
        "unions" => ("", "", "select 1", " union select 1"),
        "casts" => ("values ", "cast(", "x", ", <int64>)"),
        "distinct counts" => ("aggregate ", "count(distinct ", "x", ")"),
        "lambda calls" => ("values ", "(lambda x: ", "x", ")(1)"),
        // Unclosed, so that each level backtracks through those inside.
        "unclosed parens" => ("values ", "(", "1", ""),
        "unclosed pipes" => ("values 1 | ", "(", "pass", ""),
        "unclosed tables" => ("select * from ", "(", "select 1", ""),
        "unclosed subqueries" => ("select * from ", "(select * from (", "select 1", ""),
        _ => panic!("unknown shape {shape}"),
    }
}

/// The text of a query nesting `shape` `n` times.
fn nested(shape: &str, n: usize) -> String {
    let (prefix, open, mid, close) = parts(shape);
    let suffix = if prefix.ends_with('<') { ">" } else { "" };
    format!("{prefix}{}{mid}{}{suffix}", open.repeat(n), close.repeat(n))
}

/// Parses `text` on a new thread with a 2 MB stack (the default of
/// `std::thread::spawn` and of tokio's workers) and returns the error, if
/// any, or panics after `limit`.  The thread also clones, compares,
/// prints and drops the AST, which recurse through the tree.
fn parse_on_small_stack(text: String, limit: Duration) -> Option<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let r = match parser::parse_text(&text) {
                Ok(ast) => {
                    let seq = ast.parsed();
                    let copy = seq.clone();
                    assert!(*seq == copy);
                    assert!(!format!("{seq:?}").is_empty());
                    drop(copy);
                    drop(ast);
                    None
                }
                Err(e) => Some(e.to_string()),
            };
            let _ = tx.send(r);
        })
        .unwrap();
    match rx.recv_timeout(limit) {
        Ok(r) => r,
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("parse took longer than {limit:?}"),
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!("parser thread panicked"),
    }
}

const SHAPES: &[&str] = &[
    "parens",
    "arrays",
    "records",
    "calls",
    "subqueries",
    "from",
    "not",
    "minus",
    "derefs",
    "sums",
    "ors",
    "joins",
    "unions",
];

/// The column of the depth error for `text`.
fn depth_error_column(shape: &str, text: &str) -> usize {
    let err = parse_on_small_stack(text.to_string(), Duration::from_secs(60))
        .unwrap_or_else(|| panic!("{shape}: no error"));
    let first = err.lines().next().unwrap();
    let prefix = format!("{} at line 1, column ", parser::DEPTH_ERROR);
    first
        .strip_prefix(&prefix)
        .and_then(|s| s.strip_suffix(':'))
        .unwrap_or_else(|| panic!("{shape}: {first}"))
        .parse()
        .unwrap()
}

#[test]
fn deep_nesting_parses_on_a_small_stack() {
    // Without growing the stack, a debug build on a 2 MB stack overflows
    // (and aborts the process) at a few hundred levels.  `from (` is a
    // parse error in Go and Rust alike.
    for shape in SHAPES {
        let err = parse_on_small_stack(nested(shape, 3000), Duration::from_secs(60));
        match *shape {
            "from" => assert!(err.unwrap().starts_with("parse error"), "{shape}"),
            _ => assert_eq!(err, None, "{shape}"),
        }
    }
}

#[test]
fn nesting_beyond_the_limit_is_an_error() {
    for shape in SHAPES {
        let text = nested(shape, 2 * parser::MAX_DEPTH);
        let col = depth_error_column(shape, &text);
        // The error is where the limit was exceeded, part way into the
        // nesting.
        assert!(
            col > parser::MAX_DEPTH && col < text.len(),
            "{shape}: {col}"
        );
    }
}

#[test]
fn deepest_asts_clone_and_drop_on_a_small_stack() {
    // The AST's derived `Clone` and `Drop` would recurse through the
    // tree: in a debug build, a few thousand levels of most shapes
    // overflow a 2 MB stack.  Find the deepest nesting of each shape the
    // parser accepts, from where it reports the depth error, and parse
    // it (which clones and drops it) on a 2 MB stack.
    let shapes = SHAPES.iter().filter(|s| **s != "from").chain(&[
        "parenthesized arrays",
        "fstrings",
        "pipes",
        "array types",
        "record types",
    ]);
    for shape in shapes {
        let text = nested(shape, parser::MAX_DEPTH + 1);
        let col = depth_error_column(shape, &text);
        // The levels before the error.
        let (prefix, open, mid, close) = parts(shape);
        let deepest = match open {
            "" => (col - 1 - prefix.len() - mid.len()) / close.len(),
            _ => (col - 1 - prefix.len()) / open.len(),
        };
        // A parse that backtracks may nest deeper than the one that
        // reached the error (a subquery, which is an expression holding a
        // query, nests twice on one path and once on another): if so,
        // bisect for the deepest nesting that parses.
        let parses = |n| {
            let err = parse_on_small_stack(nested(shape, n), Duration::from_secs(60));
            match err {
                Some(e) if e.starts_with(parser::DEPTH_ERROR) => false,
                err => {
                    assert_eq!(err, None, "{shape}: {n} levels");
                    true
                }
            }
        };
        let (mut lo, mut hi) = (deepest / 4, deepest - 1);
        if !parses(hi) {
            assert!(parses(lo), "{shape}: {lo} levels");
            while lo + 1 < hi {
                let mid = (lo + hi) / 2;
                if parses(mid) { lo = mid } else { hi = mid }
            }
            hi = lo;
        }
        assert!(hi > parser::MAX_DEPTH / 3, "{shape}: only {hi} levels");
    }
}

/// The best of three CPU times to parse `shape` nested `n` times, timing the
/// parse alone (not building the text, starting the thread or dropping
/// the AST).
fn time(shape: &str, n: usize) -> Duration {
    (0..3)
        .map(|_| {
            let text = nested(shape, n);
            std::thread::Builder::new()
                .stack_size(2 << 20)
                .spawn(move || {
                    let t = thread_cpu_time();
                    let r = parser::parse_text(&text);
                    let elapsed = thread_cpu_time() - t;
                    drop(r);
                    elapsed
                })
                .unwrap()
                .join()
                .unwrap()
        })
        .min()
        .unwrap()
}

#[test]
fn backtracking_is_not_exponential() {
    // In Go, and in a faithful translation, each level of these takes two
    // to four times as long as the one inside it: 30 levels would take
    // days.
    for shape in ["fstrings", "pipes", "array types", "record types"] {
        let err = parse_on_small_stack(nested(shape, 30), Duration::from_secs(10));
        assert_eq!(err, None, "{shape}");
    }
}

#[test]
fn time_is_linear_in_nesting() {
    // Quadratic time (as when each level copies the levels inside it)
    // would make eight times the nesting take 64 times as long.
    for shape in [
        "parens",
        "arrays",
        "parenthesized arrays",
        "records",
        "calls",
        "subqueries",
        "derefs",
        "fstrings",
        "pipes",
        "array types",
        "record types",
        "casts",
        "distinct counts",
        "lambda calls",
        "unclosed parens",
        "unclosed pipes",
        "unclosed tables",
        "unclosed subqueries",
    ] {
        // A loaded machine can slow either measurement, so a shape fails
        // only if three tries in a row look quadratic.
        let mut tries = Vec::new();
        let linear = (0..3).any(|_| {
            let (small, big) = (time(shape, 500), time(shape, 4000));
            tries.push((small, big));
            big < small * 24 + Duration::from_millis(20)
        });
        assert!(linear, "{shape}: 500 and 4000 levels take {tries:?}");
    }
}

#[test]
fn chains_nest_only_their_left_operand() {
    // A chain's links nest its first element, not the elements of its
    // links: here a sum of 5,000 terms whose last is 5,000 parentheses
    // deep, and an index 5,000 parentheses deep at the end of 5,000
    // dereferences, nest about 5,000 levels in the AST.
    let deep = format!("{}1{}", "(".repeat(5000), ")".repeat(5000));
    for text in [
        format!("values {}{deep}", "1+".repeat(5000)),
        format!("values a{}[{deep}]", ".b".repeat(5000)),
    ] {
        assert_eq!(parse_on_small_stack(text, Duration::from_secs(60)), None);
    }
    // With the deep element first, they nest about 10,000 levels.
    for text in [
        format!("values {deep}{}", "+1".repeat(5000)),
        format!("values {deep}{}", ".b".repeat(5000)),
    ] {
        let err = parse_on_small_stack(text, Duration::from_secs(60)).unwrap();
        assert!(err.starts_with(parser::DEPTH_ERROR), "{err}");
    }
}

//! The optimizer on the deepest and longest queries the parser accepts:
//! it must not overflow the stack on a thread with a 2 MB stack, and its
//! time must grow no faster than the query (see semantic_limits.rs for
//! the semantic pass alone).

mod depth;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::mpsc;
use std::time::Duration;

use superdb_testutil::cputime::thread_cpu_time;

use superdb_compiler::{compiler, parser};

/// A query nesting `shape` `n` times.  The innermost text refers to the
/// input, so constant evaluation doesn't fold it.
fn nested(shape: &str, n: usize) -> String {
    const PIPE: &str = "from 'x.json' | values ";
    const SCAN: &str = "from 'x.json' | where ";
    let (prefix, open, mid, close, suffix) = match shape {
        "sql subqueries" => ("select ", "(select ", "1", ")", ""),
        "joins" => (
            "select * from (values {a:1}) as t0 ",
            "join (values {a:1}) as t on true ",
            "",
            "",
            "",
        ),
        "file joins" => (
            "from 'a.json' ",
            "| join (from 'b.json') on left.x=right.y | values {x:left.x} ",
            "",
            "",
            "| where x==1",
        ),
        "pipeline" => ("from 'x.json' ", "| where a==1 ", "", "", "| values b"),
        "values pipeline" => ("from 'x.json' ", "| values {a:a.b,b:a} ", "", "", ""),
        "sorts" => ("from 'x.json' ", "| sort a | head 1 ", "", "", ""),
        "forks" => (
            "from 'x.json' | ",
            "fork (",
            "where a==1",
            ") (where b==2)",
            "",
        ),
        "subquery pipes" => ("values ", "(values 1 | values ", "this", ")", ""),
        "scan ands" => (SCAN, "", "a==1", " and b.c>2", ""),
        "scan ors" => (SCAN, "", "a==1", " or a<2", ""),
        "scan parens" => (SCAN, "(", "a like 'x%'", ")", ""),
        "scan nots" => (SCAN, "!", "a==1", "", ""),
        "scan derefs" => (SCAN, "", "a", ".r", "==1"),
        "scan records" => ("from 'x.json' | values ", "{a:", "a", "}", ""),
        "scan calls" => (SCAN, "upper(", "s", ")=='A'", ""),
        _ => {
            let (open, mid, close) = shape_parts(shape);
            (PIPE, open, mid, close, "")
        }
    };
    format!("{prefix}{}{mid}{}{suffix}", open.repeat(n), close.repeat(n))
}

/// The parts of a pipe query nesting `shape`: the opening text of each
/// level, the innermost text and the closing text of each level.
fn shape_parts(shape: &str) -> (&'static str, &'static str, &'static str) {
    match shape {
        "arrays" => ("[", "x", "]"),
        "records" => ("{a:", "x", "}"),
        "spreads" => ("{...", "r", "}"),
        "calls" => ("upper(", "s", ")"),
        "not" => ("!", "b", ""),
        "derefs" => ("", "r", ".r"),
        "sums" => ("", "x", "+x"),
        "ors" => ("", "b", " or b"),
        "conds" => ("b ? x : (", "x", ")"),
        "subqueries" => ("(values ", "x", ")"),
        "lambdas" => ("map([1], lambda y:", "y", ")"),
        _ => panic!("unknown shape {shape}"),
    }
}

const SHAPES: &[&str] = &[
    "arrays",
    "records",
    "spreads",
    "calls",
    "not",
    "derefs",
    "sums",
    "ors",
    "conds",
    "subqueries",
    "lambdas",
    "sql subqueries",
    "joins",
    "file joins",
    "pipeline",
    "values pipeline",
    "sorts",
    "forks",
    "subquery pipes",
    "scan ands",
    "scan ors",
    "scan parens",
    "scan nots",
    "scan derefs",
    "scan records",
    "scan calls",
];

/// The shapes whose optimization takes time quadratic in their depth, in
/// Go as in Rust: the dead-field pass runs once per level of nested SQL
/// subqueries, the demand for a chain of joins nests a level per join
/// and merging a chain of values operators composes their expressions.
const QUADRATIC: &[&str] = &["sql subqueries", "joins", "file joins", "values pipeline"];

/// Counts the allocations made on each thread, so a test can tell how many
/// the optimizer makes regardless of other tests running at the same time.
struct CountingAlloc;

thread_local! {
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

fn allocations() -> u64 {
    ALLOCATIONS.with(Cell::get)
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.with(|n| n.set(n.get() + 1));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        ALLOCATIONS.with(|n| n.set(n.get() + 1));
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

/// Compiles and optimizes `text` on a thread with a 2 MB stack, with
/// `parallel` paths if it's more than 1, and drops the DAG there.
/// Returns the CPU time optimizing took, or None if `text` doesn't parse or
/// analyze.
fn optimize_on_small_stack(text: String, parallel: usize) -> Option<Duration> {
    optimize_on_stack(text, parallel, 2 << 20)
}

/// optimize_on_small_stack on a stack of `size` bytes.
fn optimize_on_stack(text: String, parallel: usize, size: usize) -> Option<Duration> {
    measure_on_stack(text, parallel, size).map(|(time, _)| time)
}

/// Compiles and optimizes `text` without parallelizing on a thread with a
/// 2 MB stack.  Returns the number of allocations optimizing made, or None
/// if `text` doesn't parse or analyze.
fn optimizer_allocations(text: String) -> Option<u64> {
    measure_on_stack(text, 1, 2 << 20).map(|(_, n)| n)
}

/// optimize_on_stack, returning the CPU time and the number of allocations
/// optimizing took.
fn measure_on_stack(text: String, parallel: usize, size: usize) -> Option<(Duration, u64)> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .stack_size(size)
        .spawn(move || {
            let Ok(ast) = parser::parse_text(&text) else {
                tx.send(None).unwrap();
                return;
            };
            let env = compiler::Environment {
                dynamic: true,
                ..Default::default()
            };
            let Ok(mut main) = compiler::analyze(&ast, &env, false) else {
                tx.send(None).unwrap();
                return;
            };
            let (start, allocs) = (thread_cpu_time(), allocations());
            // An error is fine: no panic and no overflow is the test.
            let _ = compiler::optimize(&mut main, &env, parallel);
            let elapsed = (thread_cpu_time() - start, allocations() - allocs);
            drop(main);
            tx.send(Some(elapsed)).unwrap();
        })
        .unwrap();
    rx.recv_timeout(Duration::from_secs(300))
        .expect("optimizing took too long")
}

#[test]
fn deepest_queries_optimize_on_a_small_stack() {
    for shape in SHAPES.iter().filter(|s| !QUADRATIC.contains(s)) {
        // The deepest nesting the parser accepts for the shape.
        let n = depth::deepest(|n| nested(shape, n));
        assert!(
            n >= parser::MAX_DEPTH / 16,
            "{shape}: only {n} levels parse"
        );
        assert!(
            optimize_on_small_stack(nested(shape, n), 1).is_some(),
            "{shape}: {n} levels don't analyze"
        );
    }
}

/// The quadratic shapes are too slow to optimize at the deepest nesting,
/// so they're optimized less deep on a stack small enough to overflow
/// without the optimizer's stack growth.
#[test]
fn quadratic_queries_optimize_on_a_tiny_stack() {
    for shape in QUADRATIC {
        assert!(
            optimize_on_stack(nested(shape, 500), 1, 128 << 10).is_some(),
            "{shape}: doesn't analyze"
        );
    }
}

#[test]
fn deep_queries_parallelize_on_a_small_stack() {
    for shape in [
        "pipeline",
        "values pipeline",
        "sorts",
        "forks",
        "file joins",
    ] {
        assert!(
            optimize_on_small_stack(nested(shape, 1000), 4).is_some(),
            "{shape}: doesn't analyze"
        );
    }
}

/// Optimizing a query eight times as deep takes about eight times as long,
/// not 64, except for the shapes that are quadratic in Go too and those
/// whose time depends on the machine's caches (see MEMORY_BOUND).
#[test]
fn optimizer_time_is_linear() {
    let best = |shape: &str, n| {
        (0..3)
            .map(|_| optimize_on_small_stack(nested(shape, n), 1))
            .min()
            .flatten()
    };
    for shape in SHAPES
        .iter()
        .filter(|s| !QUADRATIC.contains(s) && !MEMORY_BOUND.contains(s))
    {
        // As deep as the shape analyzes (a pipeline isn't limited by the
        // parser's nesting limit), so that a quadratic term shows over the
        // fixed costs.  A linear shape takes at most about 12x the time for
        // 8x the depth (memory grows faster than the caches).
        let large = deepest(shape);
        let small = large / 8;
        // A loaded machine can slow either measurement, so a shape fails
        // only if three tries in a row look quadratic.
        let mut tries = Vec::new();
        let linear = (0..3).any(|_| {
            let (s, l) = (best(shape, small).unwrap(), best(shape, large).unwrap());
            tries.push((s, l));
            l <= s * 16 + Duration::from_millis(1)
        });
        assert!(linear, "{shape}: {small} and {large} levels take {tries:?}");
    }
}

/// The shapes that take time linear in their depth but whose data at the
/// deepest nesting outgrows a CPU's caches, so that 8x the depth can take
/// over 20x the time on a machine with small caches (as in CI).  Their
/// allocations are checked instead (see optimizer_allocations_are_linear).
/// Scan derefs needs about 7 KB a level, 54 MB at 8000 levels.  Plain
/// derefs is the same shape without the scan: about 13x on an M-series
/// laptop, but a steady 22-23x on CI's runners since 2026-12-16.  Scan
/// calls takes about 21x on CI's Windows runners (2.6 ms for 1000 levels,
/// 55 ms for 8000) and about 8x elsewhere.  Forks often takes 17-24x on
/// those Windows runners and also takes about 8x elsewhere.
const MEMORY_BOUND: &[&str] = if cfg!(windows) {
    &["scan derefs", "derefs", "scan calls", "forks"]
} else {
    &["scan derefs", "derefs"]
};

/// Optimizing a query eight times as deep makes about eight times as many
/// allocations, except for the shapes that are quadratic in Go too.  Unlike
/// time, this doesn't depend on the machine, so the bound is tight.  It
/// doesn't catch quadratic copying that doesn't allocate (e.g., removing
/// from a Vec in a loop), which optimizer_time_is_linear catches.
#[test]
fn optimizer_allocations_are_linear() {
    for shape in SHAPES.iter().filter(|s| !QUADRATIC.contains(s)) {
        let large = deepest(shape);
        let small = large / 8;
        let (s, l) = (
            optimizer_allocations(nested(shape, small)).unwrap(),
            optimizer_allocations(nested(shape, large)).unwrap(),
        );
        assert!(
            l <= s * 9 + 1000,
            "{shape}: {small} and {large} levels make {s} and {l} allocations"
        );
    }
}

/// The deepest of 16000, 8000 and 4000 levels at which `shape` analyzes.
fn deepest(shape: &str) -> usize {
    [16000, 8000, 4000]
        .into_iter()
        .find(|&n| optimize_on_small_stack(nested(shape, n), 1).is_some())
        .unwrap_or_else(|| panic!("{shape}: doesn't analyze"))
}

//! The semantic pass on the deepest queries the parser accepts: it must
//! not overflow the stack on a thread with a 2 MB stack, and the DAG it
//! returns must clone, compare, marshal and drop there too.

mod depth;

use std::sync::mpsc;
use std::time::Duration;

use superdb_testutil::cputime::thread_cpu_time;

use superdb_compiler::{compiler, parser};

/// A query nesting `shape` `n` times.  The innermost text refers to the
/// input, so constant evaluation doesn't fold it.
fn nested(shape: &str, n: usize) -> String {
    const JOIN_FROM: &str = "select * from (values {a:1}) as t0 ";
    const PIPE: &str = "values {x:1,s:'a',b:true,r:{r:null}} | values ";
    let (prefix, open, mid, close, suffix) = match shape {
        "sql subqueries" => ("select ", "(select ", "1", ")", ""),
        "exists" => ("select ", "exists (select ", "1", ")", ""),
        "in subqueries" => ("select ", "1 in (select ", "1", ")", ""),
        "correlated subqueries" => ("select ", "(select ", "a", ")", " from (values {a:1})"),
        // A chain of joins, which the AST nests to the left.
        "joins" => (JOIN_FROM, "join (values {a:1}) as t on true ", "", "", ""),
        "cross joins" => (JOIN_FROM, "cross join (values {a:1}) as t ", "", "", ""),
        "comma joins" => (JOIN_FROM, ", (values {a:1}) as t ", "", "", ""),
        "using joins" => (JOIN_FROM, "join (values {a:1}) as t using (a) ", "", "", ""),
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
        "parens" => ("(", "x", ")"),
        "arrays" => ("[", "x", "]"),
        "records" => ("{a:", "x", "}"),
        "calls" => ("upper(", "s", ")"),
        "not" => ("!", "b", ""),
        "minus" => ("-", "x", ""),
        "derefs" => ("", "r", ".r"),
        "sums" => ("", "x", "+x"),
        "ors" => ("", "b", " or b"),
        "casts" => ("cast(", "x", ", <int64>)"),
        "conds" => ("b ? x : (", "x", ")"),
        "subqueries" => ("(values ", "x", ")"),
        "fstrings" => ("f\"{", "x", "}\""),
        // Not in SHAPES: quadratic (see deepest_lambdas_compile_on_a_tiny_stack).
        "lambdas" => ("map([1], lambda y:", "y", ")"),
        _ => panic!("unknown shape {shape}"),
    }
}

const SHAPES: &[&str] = &[
    "parens",
    "arrays",
    "records",
    "calls",
    "not",
    "minus",
    "derefs",
    "sums",
    "ors",
    "casts",
    "conds",
    "subqueries",
    "fstrings",
    "sql subqueries",
    "exists",
    "in subqueries",
    "correlated subqueries",
    "joins",
    "cross joins",
    "comma joins",
    "using joins",
];

/// Compiles `text` on a thread with a 2 MB stack, and clones, compares,
/// drops and, if `marshal`, marshals its DAG there.  Returns false if it
/// doesn't parse.
fn compile_on_small_stack(text: String, marshal: bool) -> bool {
    compile_on_stack(text, marshal, 2 << 20)
}

/// compile_on_small_stack on a stack of `size` bytes.
fn compile_on_stack(text: String, marshal: bool, size: usize) -> bool {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .stack_size(size)
        .spawn(move || {
            let Ok(ast) = parser::parse_text(&text) else {
                tx.send(false).unwrap();
                return;
            };
            let env = compiler::Environment {
                dynamic: true,
                ..Default::default()
            };
            if let Ok(main) = compiler::analyze(&ast, &env, false) {
                let copy = main.clone();
                assert!(copy == main);
                if marshal {
                    main.to_value().unwrap();
                }
            }
            tx.send(true).unwrap();
        })
        .unwrap();
    rx.recv_timeout(Duration::from_secs(300))
        .expect("compiling took too long")
}

/// The shapes whose semantic pass takes time quadratic in their depth, in
/// Go as in Rust: each level of an SQL subquery or a join looks names up
/// through the scopes of the levels around it.
const QUADRATIC: &[&str] = &[
    "sql subqueries",
    "exists",
    "in subqueries",
    "correlated subqueries",
    "joins",
    "cross joins",
    "comma joins",
    "using joins",
];

#[test]
fn deepest_queries_compile_on_a_small_stack() {
    for shape in SHAPES.iter().filter(|s| !QUADRATIC.contains(s)) {
        // The deepest nesting the parser accepts for the shape: dropping
        // a scope chain (lambdas) recursively overflows only near it.
        let n = depth::deepest(|n| nested(shape, n));
        assert!(n >= parser::MAX_DEPTH / 8, "{shape}: only {n} levels parse");
        assert!(compile_on_small_stack(nested(shape, n), true));
    }
}

/// The quadratic shapes are too slow to compile at the deepest nesting, so
/// they're compiled less deep on a stack just bigger than the semantic
/// pass's red zone, which they overflow without its stack growth.  (A
/// chain of joins nests its scopes and forks two levels a join.)
#[test]
fn quadratic_queries_compile_on_a_tiny_stack() {
    for shape in QUADRATIC {
        assert!(
            compile_on_stack(nested(shape, 400), true, 256 << 10),
            "{shape}: doesn't parse"
        );
    }
}

/// Each lambda nests a scope in the one around it.  Looking names up
/// through them makes the semantic pass quadratic in their depth (in Go
/// too), so they're tested apart, at the deepest nesting the parser
/// accepts on a stack just bigger than the semantic pass's red zone,
/// where dropping the chain of scopes recursively would overflow.
#[test]
fn deepest_lambdas_compile_on_a_tiny_stack() {
    let n = depth::deepest(|n| nested("lambdas", n));
    assert!(n >= parser::MAX_DEPTH / 2, "lambdas: only {n} levels parse");
    assert!(compile_on_stack(nested("lambdas", n), true, 256 << 10));
}

/// The best of three CPU times to marshal the DAG of `shape` nested `n` times.
fn marshal_time(shape: &str, n: usize) -> Duration {
    let ast = parser::parse_text(&nested(shape, n)).unwrap();
    let env = compiler::Environment {
        dynamic: true,
        ..Default::default()
    };
    let main = compiler::analyze(&ast, &env, false).unwrap();
    (0..3)
        .map(|_| {
            let t = thread_cpu_time();
            main.to_value().unwrap();
            thread_cpu_time() - t
        })
        .min()
        .unwrap()
}

/// Marshaling a DAG eight times as deep takes about eight times as long,
/// not 64: each level's type is computed once, not once per level above
/// it.
#[test]
fn marshal_time_is_linear() {
    for shape in ["not", "arrays", "subqueries"] {
        // A loaded machine can slow either measurement, so a shape fails
        // only if three tries in a row look quadratic.
        let mut tries = Vec::new();
        let linear = (0..3).any(|_| {
            let (small, big) = (marshal_time(shape, 250), marshal_time(shape, 2000));
            tries.push((small, big));
            big < small * 24 + Duration::from_millis(20)
        });
        assert!(linear, "{shape}: 250 and 2000 levels take {tries:?}");
    }
}

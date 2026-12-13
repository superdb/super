//! The semantic pass on the deepest queries the parser accepts: it must
//! not overflow the stack on a thread with a 2 MB stack, and the DAG it
//! returns must clone, compare and drop there too, and marshal.  (Marshaling
//! is tested less deep: the marshaled DAG's type nests as deep as the DAG,
//! so typing it takes time quadratic in the depth.)

use std::sync::mpsc;
use std::time::Duration;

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

#[test]
fn deepest_queries_compile_on_a_small_stack() {
    for shape in SHAPES {
        // The deepest nesting the parser accepts for the shape, within a
        // factor of two.
        let mut n = parser::MAX_DEPTH;
        while !compile_on_small_stack(nested(shape, n), false) {
            n /= 2;
            assert!(n > 0, "{shape}: no depth parses");
        }
        assert!(n >= parser::MAX_DEPTH / 8, "{shape}: only {n} levels parse");
    }
}

/// A chain of joins nests its scopes and forks two levels a join, which a
/// release build's small frames recurse through on 2 MB, so they're
/// compiled on a stack small enough to overflow in either build.
#[test]
fn join_chains_compile_on_a_tiny_stack() {
    for shape in ["joins", "cross joins", "comma joins", "using joins"] {
        let mut n = parser::MAX_DEPTH;
        while !compile_on_stack(nested(shape, n), false, 256 << 10) {
            n /= 2;
            assert!(n > 0, "{shape}: no depth parses");
        }
        assert!(n >= parser::MAX_DEPTH / 2, "{shape}: only {n} levels parse");
    }
}

#[test]
fn deep_dags_marshal_on_a_small_stack() {
    for shape in SHAPES {
        assert!(
            compile_on_small_stack(nested(shape, 1000), true),
            "{shape}: doesn't parse"
        );
    }
}

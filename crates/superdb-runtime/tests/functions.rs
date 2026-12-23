//! Function calls on DAGs built here: the framework's errors (no such
//! function, argument counts, functions not ported yet), type literals,
//! and calls nested as deeply as the parser allows.  The functions
//! themselves are tested in their modules and by the ztests.

use std::sync::Arc;

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_vector::{to_values, unlabel};

const STACK: usize = 2 << 20;

fn file_scan() -> dag::Op {
    dag::FileScan {
        paths: vec!["stdio:stdin".into()],
        formats: vec!["auto".into()],
        delim: String::new(),
        pushdown: dag::Pushdown {
            has_projection: false,
            projection: vec![],
            type_projection: vec![],
            assert_projection: vec![],
            guard_projection: Vec::new(),
            type_paths: Vec::new(),
            data_filter: None,
            meta_filter: None,
            search_filter: None,
            unordered: false,
        },
        r#type: String::new(),
    }
    .into()
}

fn this() -> dag::Expr {
    dag::ThisExpr { chain: vec![] }.into()
}

fn prim(value: &str) -> dag::Expr {
    dag::PrimitiveExpr {
        value: value.into(),
    }
    .into()
}

fn call(tag: &str, args: Vec<dag::Expr>) -> dag::Expr {
    dag::CallExpr {
        tag: tag.into(),
        args,
    }
    .into()
}

/// The DAG of `from stdin | values <e>`.
fn values(e: dag::Expr) -> dag::Main {
    dag::Main {
        types: dag::TypeDefs(vec![]),
        funcs: vec![],
        materialized_defs: vec![],
        body: vec![
            file_scan(),
            dag::ValuesOp { exprs: vec![e] }.into(),
            dag::OutputOp {
                name: "main".into(),
            }
            .into(),
        ],
        ref_commits: Vec::new(),
    }
}

/// Runs `main` on `input` and returns its output as SUP, one value per
/// line, or its error.
fn run(main: &dag::Main, input: &str) -> Result<String, String> {
    let mut env = Environment::new();
    env.add_source("stdio:stdin", input.as_bytes().to_vec());
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let mut q = Query::new(&rctx, Arc::new(env), main).map_err(|e| e.to_string())?;
    let mut f = superdb::sup::Formatter::new();
    let mut out = String::new();
    while let Some(vec) = q.pull(false).map_err(|e| e.to_string())? {
        if let (Some(vec), _) = unlabel(&vec) {
            for v in to_values(vec).map_err(|e| e.to_string())? {
                out.push_str(&f.format(&v));
                out.push('\n');
            }
        }
    }
    Ok(out)
}

#[test]
fn no_such_function() {
    let err = run(&values(call("nosuch", vec![this()])), "1").unwrap_err();
    assert_eq!(err, "nosuch: no such function");
}

#[test]
fn argument_counts() {
    let err = run(&values(call("some", vec![])), "1").unwrap_err();
    assert_eq!(err, "some: too few arguments");
    let err = run(&values(call("some", vec![this(), this()])), "1").unwrap_err();
    assert_eq!(err, "some: too many arguments");
}

/// Get, put and deref are table functions, which check their arguments
/// (as Go's rungen does) and, for get and put, need a database.
#[test]
fn table_functions_without_database() {
    for tag in ["get", "put"] {
        let err = run(&values(call(tag, vec![this()])), "1").unwrap_err();
        assert_eq!(
            err,
            format!("internal error: {tag} requires table, ref, commit, and value arguments")
        );
    }
    let err = run(&values(call("deref", vec![])), "1").unwrap_err();
    assert_eq!(err, "internal error: deref requires one argument");
}

#[test]
fn call_on_union_and_errors() {
    let main = values(call("is_error", vec![this()]));
    let out = run(&main, "1 error(\"x\") \"a\" 1::(int64|string)").unwrap();
    assert_eq!(out, "false\ntrue\nfalse\nfalse\n");
    let main = values(call("ok", vec![this()]));
    // Values drops the none that ok makes of an error, as Go does.
    let out = run(&main, "1 error(\"x\")").unwrap();
    assert_eq!(out, "1\n");
}

#[test]
fn call_on_empty_input() {
    let main = values(call("some", vec![this()]));
    assert_eq!(run(&main, "").unwrap(), "");
}

#[test]
fn type_expr() {
    // A primitive type's ID needs no types table.
    let int64 = superdb::Primitive::Int64.id();
    let main = values(dag::TypeExpr { id: int64.into() }.into());
    assert_eq!(run(&main, "1").unwrap(), "<int64>\n");
    // A complex type's ID does.
    let main = values(dag::TypeExpr { id: 100 }.into());
    assert_eq!(
        run(&main, "1").unwrap_err(),
        "internal error: type ID 100 not resolved due to missing types table"
    );
    let main = values(dag::TypeExpr { id: -1 }.into());
    assert!(run(&main, "1").is_err());
}

#[test]
fn bad_typedefs() {
    let mut main = values(this());
    main.types = dag::TypeDefs(vec![0xff]);
    assert!(run(&main, "1").unwrap_err().starts_with("bad typedefs: "));
}

/// `values some(some(...(ok(this))...))` nested as deeply as the parser
/// allows, built and run on a thread with a default-sized stack.
#[test]
fn deep_calls() {
    std::thread::Builder::new()
        .stack_size(512 << 20)
        .spawn(|| {
            let mut e = call("ok", vec![prim("1")]);
            for _ in 0..10_000 {
                e = call("is_error", vec![e]);
            }
            let main = Arc::new(values(e));
            let m = main.clone();
            let out = std::thread::Builder::new()
                .stack_size(STACK)
                .spawn(move || run(&m, "1"))
                .unwrap()
                .join()
                .unwrap();
            assert_eq!(out.unwrap(), "false\n");
        })
        .unwrap()
        .join()
        .unwrap();
}

/// Union members that defuse to the same type are merged, so no value is
/// lost and no union with duplicate members is built (Go keeps them apart;
/// see DIVERGENCES.md).  A cast or downcast to the defused type, which
/// panics in Go, then succeeds.
#[test]
fn defuse_union_members_of_one_type() {
    let cases = [
        (
            "[{a:1}::({a:int64}|string),{a:5::(int64|string)}]",
            "[{a:1},{a:5}]",
        ),
        ("[[1]::([int64]|string),[5::(int64|[int64])]]", "[[1],[5]]"),
        (
            "map{\"a\":{a:1}::({a:int64}|string),\"b\":{a:5::(int64|string)}}",
            "map{\"a\":{a:1},\"b\":{a:5}}",
        ),
        (
            "set[{a:1}::({a:int64}|string),{a:5::(int64|string)}]",
            "set[{a:1},{a:5}]",
        ),
        (
            "{x:[{a:1}::({a:int64}|string),{a:5::(int64|string)},\"s\"::({a:int64}|string)]}",
            "{x:[{a:1},{a:5},\"s\"]}",
        ),
        (
            "[[{a:1}::({a:int64}|string)],[{a:5::(int64|string)}],[]::[{a:int64}]]",
            "[[{a:1}],[{a:5}],[]::[{a:int64}]]",
        ),
    ];
    let defused = || call("defuse", vec![this()]);
    for (input, want) in cases {
        let main = values(defused());
        assert_eq!(run(&main, input).unwrap(), format!("{want}\n"), "{input}");
        for f in ["cast", "downcast"] {
            // As in Go, downcasting {a:int64|string} to the union
            // string|{a:int64} isn't a subtype, so it's an error.
            if f == "downcast" && input.starts_with("{x:") {
                continue;
            }
            let to = call("typeof", vec![defused()]);
            let main = values(call(f, vec![this(), to]));
            assert_eq!(
                run(&main, input).unwrap(),
                format!("{want}\n"),
                "{f} of {input}"
            );
        }
    }
}

/// A named type with an empty name is an error, where Go makes one that
/// SUP can't read back (see DIVERGENCES.md).
#[test]
fn empty_type_name() {
    let main = values(call("cast", vec![this(), prim("\"\"")]));
    assert_eq!(run(&main, "1").unwrap(), "error(\"empty type name\")\n");
    // The same, when the name isn't a literal.
    let main = values(call("cast", vec![prim("1"), this()]));
    assert_eq!(run(&main, "\"\"").unwrap(), "error(\"empty type name\")\n");
    let main = values(call("named_type", vec![prim("\"\""), this()]));
    assert_eq!(
        run(&main, "<int64>").unwrap(),
        "error({message:\"named_type: empty type name\",on:<int64>})\n"
    );
    let main = values(call("sum_type", vec![this()]));
    assert_eq!(
        run(&main, "map{\"\":<int64>,\"b\":<string>}").unwrap(),
        "error({message:\"sum_type: empty type name\",on:map{\"\":<int64>,\"b\":<string>}})\n"
    );
}

fn field(name: &str) -> dag::Expr {
    dag::ThisExpr {
        chain: vec![dag::ChainElem {
            id: name.into(),
            noneish: false,
            nullish: false,
        }],
    }
    .into()
}

/// A downcast to an option type that fails is an error, not an option
/// holding one (Go puts the error inside the option and prints garbage;
/// see DIVERGENCES.md).
#[test]
fn downcast_option_error() {
    let main = values(call("downcast", vec![field("v"), field("t")]));
    let input =
        "{v:{x?:\"a\"::(int64|string)},t:<{x?:int64}>} {v:{x?:1::(int64|string)},t:<{x?:int64}>}";
    assert_eq!(
        run(&main, input).unwrap(),
        "error({message:\"downcast: type mismatch to int64\",on:\"a\"})\n{x?:1}\n"
    );
}

/// Downcasts to map types that Go panics on (Go's toMap tests its keys
/// where it means its values; see DIVERGENCES.md).
#[test]
fn downcast_maps() {
    let main = values(call("downcast", vec![field("v"), field("t")]));
    let cases = [
        (
            "{v:map{\"a\":\"x\"::(int64|string)},t:<map{string:int64}>}",
            "error({message:\"downcast: type mismatch to int64\",on:\"x\"})",
        ),
        (
            "{v:map{}::map{int64|string:int64|string},t:<map{int64:int64}>}",
            "map{}::map{int64:int64}",
        ),
        (
            "{v:map{\"x\"::(int64|string):1::(int64|string)},t:<map{int64:int64}>}",
            "error({message:\"downcast: type mismatch to int64\",on:\"x\"})",
        ),
        (
            "{v:map{\"z\":{a:1}},t:<map{string:{a:int64|string}|[none]}>}",
            "error({message:\"downcast: invalid subtype {a:int64|string}|[none]\",on:{a:1}})",
        ),
    ];
    for (input, want) in cases {
        assert_eq!(run(&main, input).unwrap(), format!("{want}\n"), "{input}");
    }
}

/// The DAG of `from stdin | where len(this) <op> <n> | values <e>`, so
/// `e` sees a view of the input.
fn filtered_values(op: &str, n: &str, e: dag::Expr) -> dag::Main {
    let mut main = values(e);
    let pred = dag::BinaryExpr {
        op: op.into(),
        lhs: Some(call("len", vec![this()])),
        rhs: Some(prim(n)),
    };
    main.body.insert(
        1,
        dag::FilterOp {
            expr: Some(pred.into()),
        }
        .into(),
    );
    main
}

/// Defuse removes the unions in the type of an empty container too,
/// leaving none for the element types they were in, whatever the other
/// rows hold and whether or not the vector is a view.  (Go's result
/// depends on the other rows, and Go panics on a vector of only such
/// containers; see DIVERGENCES.md.)
#[test]
fn defuse_empty_containers() {
    let typeof_defuse = || call("typeof", vec![call("defuse", vec![this()])]);
    let cases = [
        (
            "[{a:1::(int64|string)}] []::[{a:int64|string}]",
            "==",
            "0",
            "<[none]>",
        ),
        (
            "[{a:\"x\"::(int64|string)},{a:1::(int64|string)}] []::[{a:int64|string}]",
            "==",
            "0",
            "<[none]>",
        ),
        (
            "[map{{a:0::(int64|string)}:\"z\",{a:\"y\"::(int64|string)}:\"z\"}] \
             [map{}::map{{a:int64|string}:string},map{}::map{{a:int64|string}:string}]",
            ">",
            "1",
            "<[map{none:none}]>",
        ),
    ];
    for (input, op, n, want) in cases {
        let main = filtered_values(op, n, typeof_defuse());
        assert_eq!(run(&main, input).unwrap(), format!("{want}\n"), "{input}");
    }
    let cases = [
        ("[]::[{a:int64|string}]", "<[none]>"),
        ("set[]::set[{a:int64|string}]", "<set[none]>"),
        ("{x:[]::[{a:int64|string}]}", "<{x:[none]}>"),
        ("map{}::map{string:int64|string}", "<map{none:none}>"),
        ("[]::[int64]", "<[int64]>"),
        // As in Go, and as the type of the literal [[],[1]] is.
        (
            "[[]::[int64|string],[1::(int64|string)]]",
            "<[[int64]|[none]]>",
        ),
        // The other rows' element types don't change an empty list's.
        (
            "[1::(int64|string)] []::[int64|string]",
            "<[int64]>\n<[none]>",
        ),
        (
            "[{a:1::(int64|string)}] []::[{a:int64|string}]",
            "<[{a:int64}]>\n<[none]>",
        ),
        (
            "[{a:\"x\"::(int64|string)}] []::[{a:int64|string}]",
            "<[{a:string}]>\n<[none]>",
        ),
        (
            "set[1::(int64|string)] set[]::set[int64|string]",
            "<set[int64]>\n<set[none]>",
        ),
        (
            "map{{a:0::(int64|string)}:\"z\"} map{}::map{{a:int64|string}:string}",
            "<map{{a:int64}:string}>\n<map{none:none}>",
        ),
        (
            "[map{{a:0::(int64|string)}:\"z\"}] [map{}::map{{a:int64|string}:string}]",
            "<[map{{a:int64}:string}]>\n<[map{none:none}]>",
        ),
        // Without a union, an empty list keeps its element type.
        ("[1] []::[int64]", "<[int64]>\n<[int64]>"),
    ];
    for (input, want) in cases {
        let main = values(typeof_defuse());
        assert_eq!(run(&main, input).unwrap(), format!("{want}\n"), "{input}");
    }
    let main = values(call("defuse", vec![this()]));
    assert_eq!(
        run(&main, "{x:[]::[{a:int64|string}],y:[1::(int64|string)]}").unwrap(),
        "{x:[],y:[1]}\n"
    );
}

/// Superdefuse of super values with union subtypes among other values
/// in lists, maps and records: each value keeps its own, and an element
/// type is the union of the subtypes' members.  (Go panics on all of
/// these; see DIVERGENCES.md.)
#[test]
fn superdefuse_union_subtypes() {
    let one = "super(1::(int64|string|bool),<int64|string>)";
    let two = "super(2::(int64|string|bool),<int64>)";
    let tru = "super(true::(int64|string|bool),<bool>)";
    let mu = "(map{bool|float64:bool}|map{float64:bool})";
    let mk = format!("super(map{{2.::(bool|float64):false}}::{mu},<map{{float64:bool}}>)");
    let mj = format!("super(map{{1.:true}}::{mu},<map{{float64:bool}}>)");
    let me = format!("super(map{{}}::map{{float64:bool}}::{mu},<map{{float64:bool}}>)");
    let cases = [
        (format!("[{one}]\n[{two}]"), "[1]::[int64|string]\n[2]"),
        (format!("[{one}]\n[{tru}]"), "[1]::[int64|string]\n[true]"),
        (format!("[{one},{two}]"), "[1,2]::[int64|string]"),
        (format!("[{one},{tru}]"), "[1,true]::[int64|bool|string]"),
        (
            format!("map{{\"k\":{one}}}\nmap{{\"k\":{two}}}"),
            "map{\"k\":1}::map{string:int64|string}\nmap{\"k\":2}",
        ),
        (
            format!("map{{{one}:1}}\nmap{{{two}:1}}"),
            "map{1:1}::map{int64|string:int64}\nmap{2:1}",
        ),
        (
            format!("map{{\"k\":{one},\"j\":{two}}}"),
            "map{\"j\":2,\"k\":1}::map{string:int64|string}",
        ),
        (
            format!("[{{a:{one}}}]\n[{{a:{two}}}]"),
            "[{a:1::(int64|string)}]\n[{a:2}]",
        ),
        (
            format!("[{{a:{one}}},{{a:{two}}}]"),
            "[{a:1::(int64|string)},{a:2}]",
        ),
        // Map values and keys downcast from different unions to one type
        // stay apart.
        (
            format!("map{{\"k\":{mk},\"j\":{mj}}}"),
            "map{\"j\":map{1.:true},\"k\":map{2.:false}}",
        ),
        (
            format!("map{{\"k\":{mk},\"j\":{me}}}"),
            "map{\"j\":map{}::map{float64:bool},\"k\":map{2.:false}}",
        ),
        (
            format!("map{{{mk}:\"k\",{mj}:\"j\"}}"),
            "map{map{2.:false}:\"k\",map{1.:true}:\"j\"}",
        ),
    ];
    let main = values(call("superdefuse", vec![this()]));
    for (input, want) in cases {
        assert_eq!(run(&main, &input).unwrap(), format!("{want}\n"), "{input}");
    }
}

/// Superdefuse gives an empty list, set or map the type it gives the
/// empty one alone, whatever its neighbors are, in other rows or in one
/// value: its super types become none, and its other element, key and
/// value types are kept.  Non-empty ones come out as alone too.  (Go's
/// result for an empty one depends on its neighbors; see DIVERGENCES.md.)
#[test]
fn superdefuse_empty_containers() {
    let typeof_sd = || call("typeof", vec![call("superdefuse", vec![this()])]);
    let one = "super(1::(bool|int64),<int64>)";
    let tru = "super(true::(bool|string),<bool|string>)";
    let cases = [
        // Alone, as in Go.
        (
            "map{}::map{string:super(bool|int64)}".to_string(),
            "<map{string:none}>",
        ),
        (
            "map{}::map{super(bool|int64):int64}".to_string(),
            "<map{none:int64}>",
        ),
        (
            "{a:map{}::map{string:super(bool|int64)}}".to_string(),
            "<{a:map{string:none}}>",
        ),
        ("[]::[super(bool|float64|int64)]".to_string(), "<[none]>"),
        ("set[]::set[super(bool|int64)]".to_string(), "<set[none]>"),
        // After other rows.
        (
            format!("[{one}]\n[]::[super(bool|int64)]"),
            "<[int64]>\n<[none]>",
        ),
        (
            format!("[{tru}]\n[]::[super(bool|string)]"),
            "<[bool|string]>\n<[none]>",
        ),
        (
            format!("set[{one}]\nset[]::set[super(bool|int64)]"),
            "<set[int64]>\n<set[none]>",
        ),
        (
            format!("map{{\"a\":{one}}}\nmap{{}}::map{{string:super(bool|int64)}}"),
            "<map{string:int64}>\n<map{string:none}>",
        ),
        (
            format!("map{{\"a\":{tru}}}\nmap{{}}::map{{string:super(bool|string)}}"),
            "<map{string:bool|string}>\n<map{string:none}>",
        ),
        (
            format!("map{{{one}:1}}\nmap{{}}::map{{super(bool|int64):int64}}"),
            "<map{int64:int64}>\n<map{none:int64}>",
        ),
        (
            format!("{{a:map{{\"a\":{one}}}}}\n{{a:map{{}}::map{{string:super(bool|int64)}}}}"),
            "<{a:map{string:int64}}>\n<{a:map{string:none}}>",
        ),
        // In one value, as the literal [[],[1]] is typed.
        (
            format!("[[]::[super(bool|string)],[{tru}]]"),
            "<[[none]|[bool|string]]>",
        ),
        (
            format!("[[{one}],[]::[super(bool|int64)]]"),
            "<[[int64]|[none]]>",
        ),
    ];
    for (input, want) in &cases {
        let main = values(typeof_sd());
        assert_eq!(run(&main, input).unwrap(), format!("{want}\n"), "{input}");
    }
    // Filtered, so the vectors are views.
    let main = filtered_values("<", "2", typeof_sd());
    let input = format!("[{one},{one}] [{one}] []::[super(bool|int64)] [{tru}] [{tru},{tru}]");
    assert_eq!(
        run(&main, &input).unwrap(),
        "<[int64]>\n<[none]>\n<[bool|string]>\n"
    );
    let main = values(call("superdefuse", vec![this()]));
    assert_eq!(
        run(&main, &format!("[{tru}]\n[]::[super(bool|string)]")).unwrap(),
        "[true]::[bool|string]\n[]\n"
    );
}

/// Superdefuse of a union of a named record and a named union (which
/// overflowed the stack on a view of an empty vector of a union type).
#[test]
fn superdefuse_named_union_members() {
    let main = values(call("superdefuse", vec![this()]));
    let hdr = "type nu=int64|string\ntype nr={x:int64|string}";
    let nr = "{x:1::(int64|string)}::nr";
    for (input, want) in [
        (
            format!("[super({nr}::(nr|nu),<nr|nu>),super({nr}::(nr|nu),<nr>)]"),
            "[{x:1}::nr,{x:1}::nr]::[nr|nu]",
        ),
        (
            format!("[super(true::(bool|nr|nu),<bool|nr|nu>),super({nr}::(bool|nr|nu),<nr>)]"),
            "[true,{x:1}::nr]::[nr|nu|bool]",
        ),
    ] {
        let out = run(&main, &format!("{hdr}\n{input}")).unwrap();
        let out: Vec<&str> = out.lines().filter(|l| !l.starts_with("type ")).collect();
        assert_eq!(out, [want], "{input}");
    }
}

/// grep puts its pattern in stream-safe NFC, as the readers put strings,
/// so a pattern made of two halves without a CGJ matches the text the
/// reader gave one.
#[test]
fn grep_pattern_stream_safe_nfc() {
    let input = format!(
        "{{p:\"a{}\",q:\"{}\",s:\"x a{} y\"}}",
        "\u{300}".repeat(20),
        "\u{300}".repeat(20),
        "\u{300}".repeat(40)
    );
    let pattern = call("concat", vec![field("p"), field("q")]);
    let main = values(call("grep", vec![pattern, field("s")]));
    assert_eq!(run(&main, &input).unwrap(), "true\n");
}

/// A surrogate in a grep pattern matches nothing, as in any other
/// pattern, where Go's grep, whose pattern is a literal here, searches for
/// U+FFFD instead (Go bug; see port/DIVERGENCES.md).
#[test]
fn grep_surrogate_matches_nothing() {
    let main = values(call("grep", vec![field("p"), field("s")]));
    for (p, want) in [
        (r"\\x{D800}", "false"),
        (r"\\x{D800}|b", "true"),
        ("b", "true"),
    ] {
        let input = format!("{{p:\"{p}\",s:\"a\u{FFFD}b\"}}");
        assert_eq!(run(&main, &input).unwrap(), format!("{want}\n"), "{p}");
    }
}

/// Defuse defuses named unions below the top level, as Go does (dropping
/// the name), and treats named records, arrays, sets and maps as
/// barriers (where Go panics).
#[test]
fn defuse_named_unions() {
    let main = values(call("defuse", vec![this()]));
    for (input, want) in [
        ("type nu=int64|string\n{a:1::nu}", "{a:1}"),
        ("type nu=int64|string\n[1::nu,\"a\"::nu]", "[1,\"a\"]"),
        ("type nu=int64|string\n1::nu", "1"),
        (
            "type n2=int64|string\ntype nn=n2\n{a:1::nn,b:[\"x\"::nn]}",
            "{a:1,b:[\"x\"]}",
        ),
        (
            "type nr=int64|{b:int64|string}\n{a:{b:1::(int64|string)}::nr}",
            "{a:{b:1}}",
        ),
        (
            "type foo=[int64|string]\n{a:[1::(int64|string)]::foo}",
            "type foo=[int64|string]\n{a:[1]::[int64|string]::foo}",
        ),
    ] {
        assert_eq!(run(&main, input).unwrap(), format!("{want}\n"), "{input}");
    }
    // A named union in an empty list's type is removed as an unnamed one
    // is, whatever the other rows hold.
    let main = values(call("typeof", vec![call("defuse", vec![this()])]));
    assert_eq!(
        run(&main, "type nu=int64|string\n[1::nu]\n[]::[nu]").unwrap(),
        "<[int64]>\n<[none]>\n"
    );
}

/// Runs `main` on `input` and returns the type of each value it outputs,
/// as written by `format_type`, which (unlike the SUP formatter) doesn't
/// defuse super types.
fn run_types(main: &dag::Main, input: &str) -> Vec<String> {
    let mut env = Environment::new();
    env.add_source("stdio:stdin", input.as_bytes().to_vec());
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let mut q = Query::new(&rctx, Arc::new(env), main).unwrap();
    let mut out = Vec::new();
    while let Some(vec) = q.pull(false).unwrap() {
        if let (Some(vec), _) = unlabel(&vec) {
            for i in 0..vec.len() {
                let typ = superdb_vector::type_at(vec, i);
                out.push(superdb_vector::types::format_type(&typ));
            }
        }
    }
    out
}

/// Super values nested in a super value's subtype are defused too, so
/// `[2::any]::any` defuses to `[2]`, not to `[2::any]`, both from
/// super(all) and from a super type with subtypes.  (Go's superdefuse
/// returns the value under a super value as it is: `echo '[2::any]::any'
/// | super -s -superfused -c 'values superdefuse(this)' -` gives
/// `[2::any]`; see port/DIVERGENCES.md.)
#[test]
fn superdefuse_nested_in_super_values() {
    let input = [
        "[2::any]::any",
        "{x:[1::any]::any}",
        "super([2::any]::([super(all)]|string),<[super(all)]>)",
        "[[3::any]::any]::any",
    ]
    .join("\n");
    let want = ["[int64]", "{x:[int64]}", "[int64]", "[[int64]]"];
    for f in ["superdefuse", "defuse"] {
        let main = values(call(f, vec![this()]));
        assert_eq!(run_types(&main, &input), want, "{f}");
        let out = run(&main, &input).unwrap();
        assert_eq!(out, "[2]\n{x:[1]}\n[2]\n[[3]]\n", "{f}");
    }
}

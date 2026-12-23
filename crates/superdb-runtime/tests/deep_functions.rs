//! Functions on values and types nested nearly as deeply as a reader takes
//! (`superdb::MAX_DEPTH`), run on a thread with a default-sized stack, as
//! the runtime's mux pump threads have.  Recursive walks of such values
//! must grow the stack rather than overflow it.

use std::sync::Arc;

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_vector::{to_values, unlabel};

const STACK: usize = 2 << 20;

/// The nesting of the inputs: with the innermost value, as deep as the SUP
/// reader takes.
const DEPTH: usize = superdb::MAX_DEPTH - 1;

fn file_scan(format: &str) -> dag::Op {
    dag::FileScan {
        paths: vec!["stdio:stdin".into()],
        formats: vec![format.into()],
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

fn call1(tag: &str, arg: dag::Expr) -> dag::Expr {
    call(tag, vec![arg])
}

/// The DAG of `from stdin (format <format>) | values <e>`.
fn values(e: dag::Expr, format: &str) -> dag::Main {
    dag::Main {
        types: dag::TypeDefs(vec![]),
        funcs: vec![],
        materialized_defs: vec![],
        body: vec![
            file_scan(format),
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

/// Runs `values <e>` on `input` on a thread with a default-sized stack.
fn run_small(e: dag::Expr, input: Arc<String>) -> Result<String, String> {
    run_small_format(e, input, "auto")
}

/// Like [`run_small`] but reads `input` in `format`.
fn run_small_format(e: dag::Expr, input: Arc<String>, format: &str) -> Result<String, String> {
    let main = values(e, format);
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(move || run(&main, &input))
        .unwrap()
        .join()
        .unwrap()
}

fn nest(open: &str, inner: &str, close: &str, n: usize) -> String {
    open.repeat(n) + inner + &close.repeat(n)
}

/// `{a:{a:(...){a:1}(...)}}`, `DEPTH` deep.
fn deep_record() -> Arc<String> {
    Arc::new(nest("{a:", "1", "}", DEPTH))
}

/// `nest_dotted` of a record whose one field's name is `x.x.(...).x`,
/// nesting the result as deeply as the name has parts.  (Go prints
/// "record" for both.  The longer name's result is deeper than a reader
/// takes, but `kind` doesn't read it.)
#[test]
fn nest_dotted() {
    for n in [DEPTH, 50_000] {
        let name = vec!["x"; n].join(".");
        let input = Arc::new(format!("{{\"{name}\":1}}\n"));
        let e = call1("kind", call1("nest_dotted", this()));
        assert_eq!(run_small(e, input).unwrap(), "\"record\"\n", "{n} parts");
    }
}

/// `optionize(typeof(this))` on a deeply nested record.
#[test]
fn optionize() {
    let e = call1("kind", call1("optionize", call1("typeof", this())));
    assert_eq!(run_small(e, deep_record()).unwrap(), "\"record\"\n");
}

/// `json_stringify(this)` on deeply nested records and arrays.
#[test]
fn json_stringify() {
    let e = || call1("len", call1("json_stringify", this()));
    assert_eq!(
        run_small(e(), deep_record()).unwrap(),
        format!("{}\n", 6 * DEPTH + 1)
    );
    let input = Arc::new(nest("[", "1", "]", DEPTH));
    assert_eq!(
        run_small(e(), input).unwrap(),
        format!("{}\n", 2 * DEPTH + 1)
    );
}

/// Other functions that walk values or types, on deeply nested records and
/// arrays, with their results as Go prints them.
#[test]
fn walks() {
    type Case = (fn() -> dag::Expr, &'static str, &'static str);
    let cases: &[Case] = &[
        (|| call1("kind", call1("typeof", this())), "record", "array"),
        (|| call1("has_error", this()), "false", "false"),
        (|| call("compare", vec![this(), this()]), "0", "0"),
        (|| call1("len", call1("flatten", this())), "1", "1"),
        (
            || call1("kind", call1("unflatten", call1("flatten", this()))),
            "record",
            "array",
        ),
        (|| call1("len", call1("paths", this())), "1", "1"),
        (|| call1("kind", call1("defuse", this())), "record", "array"),
        (
            || call1("kind", call1("superdefuse", this())),
            "record",
            "array",
        ),
        (
            || call1("kind", call("cast", vec![this(), call1("typeof", this())])),
            "record",
            "array",
        ),
        (
            || {
                call1(
                    "kind",
                    call("upcast", vec![this(), call1("typeof", this())]),
                )
            },
            "record",
            "array",
        ),
        (
            || {
                call1(
                    "kind",
                    call("downcast", vec![this(), call1("typeof", this())]),
                )
            },
            "record",
            "array",
        ),
        (
            || call1("len", call("cast", vec![this(), prim("<string>")])),
            "39997",
            "19999",
        ),
        (
            || {
                call1(
                    "kind",
                    call1("parse_sup", call("cast", vec![this(), prim("<string>")])),
                )
            },
            "record",
            "array",
        ),
        (|| call1("kind", call1("under", this())), "record", "array"),
        (|| call1("kind", call1("unwrap", this())), "record", "array"),
        (
            || call1("kind", call("coalesce", vec![this(), prim("1")])),
            "record",
            "array",
        ),
    ];
    let record = deep_record();
    let array = Arc::new(nest("[", "1", "]", DEPTH));
    for (e, want_record, want_array) in cases {
        for (input, want) in [(&record, want_record), (&array, want_array)] {
            let got = run_small(e(), input.clone()).unwrap_or_else(|err| panic!("{err}"));
            let want = if want.chars().all(|c| c.is_ascii_digit()) || *want == "false" {
                format!("{want}\n")
            } else {
                format!("\"{want}\"\n")
            };
            assert_eq!(got, want, "{:?}", e());
        }
    }
}

/// `hash(this)` on a deeply nested record and array, as Go hashes them.
#[test]
fn hash() {
    let e = || call1("hash", this());
    assert_eq!(
        run_small(e(), deep_record()).unwrap(),
        "0xa9fe857e50db970166101c172c697c1f\n"
    );
    let input = Arc::new(nest("[", "1", "]", DEPTH));
    assert_eq!(
        run_small(e(), input).unwrap(),
        "0x14bd310516b6d083ddcb3c4933f4e526\n"
    );
}

/// Casts, upcasts and downcasts of a deeply nested record to a deeply
/// nested type whose leaf differs, with their results' kinds as Go prints
/// them (an int64 leaf upcasts and downcasts to a union with int64 but
/// not to string).
#[test]
fn casts_to_deep_types() {
    // A record wrapping a union, with the innermost value, is two levels
    // deeper than its record type.
    let n = DEPTH - 2;
    for leaf in ["string", "int64|string", "int64|string|null"] {
        let input = Arc::new(format!(
            "{{v:{},t:<{}>}}\n",
            nest("{a:", "1", "}", n),
            nest("{a:", leaf, "}", n)
        ));
        for tag in ["cast", "upcast", "downcast"] {
            let e = call1("kind", call(tag, vec![field("v"), field("t")]));
            let got =
                run_small_format(e, input.clone(), "sup").unwrap_or_else(|err| panic!("{err}"));
            let want = if leaf == "string" && tag != "cast" {
                "\"error\"\n"
            } else {
                "\"record\"\n"
            };
            assert_eq!(got, want, "{tag} to {leaf}");
        }
    }
}

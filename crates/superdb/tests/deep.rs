//! Values and types nested up to `MAX_DEPTH` levels go through each part
//! of the crate (SUP, BSUP row and column frames, and the walks of values
//! and types) on a thread with a small stack, without overflowing it.

use std::time::{Duration, Instant};

use superdb::bsup::{Reader, Writer, WriterOptions};
use superdb::sup::{parse_value, Formatter};
use superdb::{Context, Field, Type, Value, MAX_DEPTH};

/// The depth of the deep values: as deep as Go's BSUP column frames
/// allow (each level is a vector, and the leaf is one more).
const DEPTH: usize = MAX_DEPTH - 2;

fn nest(open: &str, leaf: &str, close: &str, n: usize) -> String {
    open.repeat(n) + leaf + &close.repeat(n)
}

fn cases() -> Vec<(&'static str, String)> {
    vec![
        ("arrays", nest("[", "1", "]", DEPTH)),
        ("records", nest("{a:", "1", "}", DEPTH)),
        ("errors", nest("error(", "1", ")", DEPTH)),
        ("sets", nest("set[", "1", "]", DEPTH)),
        (
            "array type",
            format!("<{}>", nest("[", "int64", "]", DEPTH)),
        ),
        (
            "record type",
            format!("<{}>", nest("{a:", "int64", "}", DEPTH)),
        ),
    ]
}

fn read_all(bytes: &[u8]) -> Vec<Value> {
    let mut r = Reader::new(bytes);
    let mut out = Vec::new();
    while let Some(v) = r.next_value().unwrap() {
        out.push(v);
    }
    out
}

fn write_all(vals: &[Value], column_frames: bool) -> Vec<u8> {
    let opts = WriterOptions {
        column_frames,
        ..WriterOptions::default()
    };
    let mut w = Writer::with_options(Vec::new(), opts);
    for v in vals {
        w.write_value(v).unwrap();
    }
    w.finish().unwrap()
}

fn deep(name: &str, text: &str) {
    let sctx = Context::new();
    let v = parse_value(&sctx, text).expect(name);
    assert_eq!(Formatter::new().format(&v), text, "{name}");
    assert_eq!(v.to_string(), text, "{name}");
    let copy = v.clone();
    assert!(copy == v, "{name}");
    // Debug shows an array's element type at each level, so its output is
    // quadratic in the depth of arrays and sets.
    if !matches!(name, "arrays" | "sets") {
        assert!(!format!("{v:?}").is_empty());
    }
    let t = v.typ(&sctx);
    assert!(v.has_type(&t));
    assert!(!t.to_string().is_empty());
    assert!(v.defuse(&sctx).unwrap() == v, "{name}");
    for column_frames in [false, true] {
        let bytes = write_all(std::slice::from_ref(&v), column_frames);
        let vals = read_all(&bytes);
        assert_eq!(vals.len(), 1, "{name} in column frames: {column_frames}");
        // The values are compared as SUP, since comparing types of two
        // contexts compares their type values, which takes time quadratic
        // in the depth here.
        let got = Formatter::new().format(&vals[0]);
        assert!(got == text, "{name} in column frames: {column_frames}");
        drop(vals);
    }
    drop(copy);
    drop(t);
    drop(sctx);
    drop(v);
}

fn on_small_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn deep_values() {
    for (name, text) in cases() {
        on_small_stack(move || deep(name, &text));
    }
}

/// Deeper input is an error, not a stack overflow.
#[test]
fn too_deep() {
    on_small_stack(|| {
        let sctx = Context::new();
        let text = nest("[", "1", "]", MAX_DEPTH + 1);
        assert!(parse_value(&sctx, &text).is_err());
    });
}

/// Arrays, records, and a type value `n` levels deep, and an empty array
/// whose type is `n` levels deep, built without the parser (which stops at
/// `MAX_DEPTH`).
fn deep_parts(sctx: &Context, n: usize) -> Vec<(&'static str, Value)> {
    let (mut arr, mut at) = (Value::Int64(1), Type::INT64);
    let (mut rec, mut rt) = (Value::Int64(1), Type::INT64);
    for _ in 0..n {
        let t = sctx.lookup_type_array(&at);
        arr = Value::Array(at, vec![arr]);
        at = t;
        rec = Value::Record(vec![("a".into(), rec)]);
        rt = sctx.lookup_type_record(vec![Field::new("a", rt)]).unwrap();
    }
    // The type of the empty array is `at`.
    let elem = match &at {
        Type::Array(t) => (**t).clone(),
        _ => unreachable!(),
    };
    let empty = Value::Array(elem, Vec::new());
    vec![
        ("arrays", arr),
        ("records", rec),
        ("type value", Value::Type(rt)),
        ("empty array", empty),
    ]
}

/// A writer refuses what a reader would reject for its depth, and writes
/// what a reader accepts, in column frames as well as rows.
#[test]
fn writer_depth() {
    on_small_stack(|| {
        let sctx = Context::new();
        for n in [MAX_DEPTH - 1, MAX_DEPTH] {
            for (name, v) in deep_parts(&sctx, n) {
                let want = Formatter::new().format(&v);
                for column_frames in [false, true] {
                    let vals = read_all(&write_all(std::slice::from_ref(&v), column_frames));
                    let got = Formatter::new().format(&vals[0]);
                    assert!(got == want, "{name} {n} in column frames: {column_frames}");
                }
            }
        }
        for (name, v) in deep_parts(&sctx, MAX_DEPTH + 1) {
            for column_frames in [false, true] {
                let opts = WriterOptions {
                    column_frames,
                    ..WriterOptions::default()
                };
                let mut w = Writer::with_options(Vec::new(), opts);
                let err = match w.write_value(&v).and_then(|_| w.finish()) {
                    Ok(_) => panic!("{name} in column frames: {column_frames}: no error"),
                    Err(err) => err.to_string(),
                };
                assert!(
                    err.contains("nested more than 10000 deep"),
                    "{name} in column frames: {column_frames}: {err}"
                );
            }
        }
    });
}

fn nested_arrays(sctx: &Context, leaf: Value, n: usize) -> Value {
    let mut t = leaf.typ(sctx);
    let mut v = leaf;
    for _ in 0..n {
        let at = sctx.lookup_type_array(&t);
        v = Value::Array(t, vec![v]);
        t = at;
    }
    v
}

/// A write that succeeds is written, though the fused types in the
/// headers of its frame and super frame are deeper than its own type, and
/// a write that fails leaves the writer as it was.
#[test]
fn deep_fused_types() {
    on_small_stack(|| {
        let sctx = Context::new();
        let a = nested_arrays(&sctx, Value::Int64(1), 5000);
        let b = nested_arrays(&sctx, Value::String("s".into()), 5000);
        let deep = nested_arrays(&sctx, Value::Int64(1), MAX_DEPTH - 1);
        let too_deep = nested_arrays(&sctx, Value::Int64(1), MAX_DEPTH + 1);
        let (two, seven, eight) = (Value::Int64(2), Value::Int64(7), Value::Int64(8));
        let cases: Vec<(&str, usize, Vec<&Value>)> = vec![
            ("two arrays 5000 deep", 1000, vec![&a, &b]),
            ("an array 9999 deep and 2", 1000, vec![&deep, &two]),
            (
                "7, an array 9999 deep, and 8 in frames of 2",
                2,
                vec![&seven, &deep, &eight],
            ),
        ];
        for (name, frame_values, vals) in cases {
            for column_frames in [false, true] {
                let opts = WriterOptions {
                    column_frames,
                    frame_values,
                    ..WriterOptions::default()
                };
                let mut w = Writer::with_options(Vec::new(), opts);
                for (k, v) in vals.iter().enumerate() {
                    // A failed write in between changes nothing.
                    assert!(w.write_value(&too_deep).is_err());
                    w.write_value(v)
                        .unwrap_or_else(|e| panic!("{name}, value {k}: {e}"));
                }
                let bytes = w
                    .finish()
                    .unwrap_or_else(|e| panic!("{name} in column frames: {column_frames}: {e}"));
                let got: Vec<String> = read_all(&bytes)
                    .iter()
                    .map(|v| Formatter::new().format(v))
                    .collect();
                let want: Vec<String> = vals.iter().map(|v| Formatter::new().format(v)).collect();
                assert!(got == want, "{name} in column frames: {column_frames}");
            }
        }
    });
}

/// `{a:super({a:super(...1...)})}`, `n` levels deep: each level a record
/// whose field is a value of a super type, whose subtype is the defused
/// type below it.  (As SUP text it'd be quadratic in `n`, since each
/// subtype has all those below it.)
fn nested_supers(sctx: &Context, n: usize) -> Value {
    let mut v = Value::Int64(1);
    let mut t = Type::INT64;
    let mut sub = Type::INT64;
    for _ in 0..n {
        let s = Value::Super(t.clone(), Box::new(v), sub.clone());
        let st = sctx.lookup_type_super(&t).unwrap();
        v = Value::Record(vec![("a".into(), s)]);
        t = sctx.lookup_type_record(vec![Field::new("a", st)]).unwrap();
        sub = sctx.lookup_type_record(vec![Field::new("a", sub)]).unwrap();
    }
    v
}

/// How long defusing or formatting a deep value may take.  Each takes
/// tens of milliseconds in a debug build; when each level looked at all
/// those below it, they took seconds.
const LIMIT: Duration = Duration::from_secs(2);

fn timed<T>(what: &str, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let t = f();
    let took = start.elapsed();
    assert!(took < LIMIT, "{what} took {took:?}");
    t
}

/// Defusing and formatting values of super types deep in records, or
/// nested in each other, take time linear in the depth.
#[test]
fn deep_super_values() {
    on_small_stack(|| {
        let sctx = Context::new();
        let n = DEPTH - 10;
        let text = "{a:".repeat(n) + "super(1::(int64|string),<int64>)" + &"}".repeat(n);
        let want = "{a:".repeat(n) + "1" + &"}".repeat(n);
        let v = parse_value(&sctx, &text).unwrap();
        let d = timed("defusing records", || v.defuse(&sctx).unwrap());
        assert!(Formatter::new().format(&d) == want);
        let got = timed("formatting records", || Formatter::new().format(&v));
        assert!(got == want);

        let n = DEPTH / 2;
        let want = "{a:".repeat(n) + "1" + &"}".repeat(n);
        let v = nested_supers(&sctx, n);
        let d = timed("defusing nested supers", || v.defuse(&sctx).unwrap());
        assert!(Formatter::new().format(&d) == want);
        let got = timed("formatting nested supers", || Formatter::new().format(&v));
        assert!(got == want);
    });
}

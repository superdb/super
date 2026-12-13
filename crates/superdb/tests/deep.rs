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

/// A value the SUP parser accepts decodes from its body and goes through
/// BSUP: the value an option or union value wraps is at the level of the
/// wrapper, as the parser counts.  (See also wrappers_at_the_limit.)
#[test]
fn decode_counts_as_parser() {
    on_small_stack(|| {
        let sctx = Context::new();
        for text in [
            nest("{a?:", "1", "}", MAX_DEPTH - 1),
            // The parser counts the decoration's type too.
            nest("[", "1::(int64|string)", "]", MAX_DEPTH - 3),
        ] {
            let v = parse_value(&sctx, &text).unwrap();
            let t = v.typ(&sctx);
            let mut body = Vec::new();
            v.encode_body(&mut body).unwrap();
            let got = Value::decode(&sctx, &t, &body).unwrap();
            let mut f = Formatter::new();
            let want = f.format(&v);
            assert!(f.format(&got) == want);
            for column_frames in [false, true] {
                let vals = read_all(&write_all(std::slice::from_ref(&v), column_frames));
                assert!(f.format(&vals[0]) == want, "column frames: {column_frames}");
            }
        }
    });
}

/// The parser takes values `MAX_DEPTH` levels deep, counting the
/// innermost value, as decoding does, and deeper input is an error, not a
/// stack overflow.
#[test]
fn too_deep() {
    on_small_stack(|| {
        let sctx = Context::new();
        assert!(parse_value(&sctx, &nest("[", "1", "]", MAX_DEPTH - 1)).is_ok());
        assert!(parse_value(&sctx, &nest("[", "1", "]", MAX_DEPTH)).is_err());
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

/// The most deeply a writer nests the type of a value (or a type value).
const MAX_TYPE_DEPTH: usize = 4 * MAX_DEPTH + 4;

/// A writer refuses what a reader would reject for its depth, and writes
/// what a reader accepts, in column frames as well as rows: values
/// `MAX_DEPTH` levels deep, counting the innermost value as the parser
/// does, and types `MAX_TYPE_DEPTH` deep.
#[test]
fn writer_depth() {
    on_small_stack(|| {
        let sctx = Context::new();
        let values = |n| deep_parts(&sctx, n).into_iter().take(2);
        let types = |n| deep_parts(&sctx, n).into_iter().skip(2);
        type Parts = Vec<(&'static str, Value)>;
        let cases: Vec<(Parts, Parts, usize)> = vec![
            (
                values(MAX_DEPTH - 1).collect(),
                values(MAX_DEPTH).collect(),
                MAX_DEPTH,
            ),
            (
                types(MAX_TYPE_DEPTH).collect(),
                types(MAX_TYPE_DEPTH + 1).collect(),
                MAX_TYPE_DEPTH,
            ),
        ];
        for (ok, too_deep, max) in cases {
            for (name, v) in ok {
                let want = Formatter::new().format(&v);
                for column_frames in [false, true] {
                    let vals = read_all(&write_all(std::slice::from_ref(&v), column_frames));
                    let got = Formatter::new().format(&vals[0]);
                    assert!(got == want, "{name} in column frames: {column_frames}");
                }
            }
            for (name, v) in too_deep {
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
                        err.contains(&format!("nested more than {max} deep")),
                        "{name} in column frames: {column_frames}: {err}"
                    );
                }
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
    timed_within(what, LIMIT, f)
}

fn timed_within<T>(what: &str, limit: Duration, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let t = f();
    let took = start.elapsed();
    assert!(took < limit, "{what} took {took:?}");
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

type Wrap = fn(&Context, usize, Value, Type) -> (Value, Type);

/// A record nested so that its innermost value is at `levels`, as the
/// parser counts, with `wrap` around the value of each field (given the
/// field's level, from the innermost).
fn wrapped_records(sctx: &Context, levels: usize, wrap: Wrap) -> Value {
    let (mut v, mut t) = (Value::Int64(1), Type::INT64);
    for k in 0..levels - 1 {
        (v, t) = wrap(sctx, k, v, t);
        v = Value::Record(vec![("a".into(), v)]);
        t = sctx.lookup_type_record(vec![Field::new("a", t)]).unwrap();
    }
    v
}

fn wrap_option(sctx: &Context, _: usize, v: Value, t: Type) -> (Value, Type) {
    let o = sctx.lookup_type_option(&t);
    (Value::Option(t, Some(Box::new(v))), o)
}

fn wrap_union(sctx: &Context, _: usize, v: Value, t: Type) -> (Value, Type) {
    let u = sctx.lookup_type_union(&[t, Type::STRING]).unwrap();
    (Value::Union(u.clone(), Box::new(v)), u)
}

fn wrap_named(sctx: &Context, k: usize, v: Value, t: Type) -> (Value, Type) {
    let n = sctx.lookup_type_named(&format!("n{k}"), &t).unwrap();
    let Type::Named(nt) = &n else { unreachable!() };
    (Value::Named(nt.clone(), Box::new(v)), n)
}

/// `{a?:n1|string}` where `n1` is `{a?:n0|string}`, and so on.
fn wrap_all(sctx: &Context, k: usize, v: Value, t: Type) -> (Value, Type) {
    let (v, t) = wrap_named(sctx, k, v, t);
    let (v, t) = wrap_union(sctx, k, v, t);
    wrap_option(sctx, k, v, t)
}

fn wrap_ref(sctx: &Context, _: usize, v: Value, t: Type) -> (Value, Type) {
    let r = sctx.lookup_type_ref(&[7; 16], &t);
    let Type::Ref(rt) = &r else { unreachable!() };
    (Value::Ref(rt.clone(), Box::new(v)), r)
}

/// A super value around the innermost value only, since the body of a
/// super value holds the type value of its value.
fn wrap_super(sctx: &Context, k: usize, v: Value, t: Type) -> (Value, Type) {
    if k > 0 {
        return (v, t);
    }
    let s = sctx.lookup_type_super(&t).unwrap();
    (Value::Super(t.clone(), Box::new(v), t), s)
}

/// A value whose innermost part is at `MAX_DEPTH`, as the SUP parser
/// counts, decodes and goes through BSUP rows and column frames, with an
/// option, union, named or ref value around each record field, or a super
/// value around the innermost value: each is at the level of the value it
/// wraps.  One level more is an error.
#[test]
fn wrappers_at_the_limit() {
    let cases: [(&str, Wrap); 6] = [
        ("options", wrap_option),
        ("unions", wrap_union),
        ("named", wrap_named),
        ("named options of unions", wrap_all),
        ("refs", wrap_ref),
        ("super", wrap_super),
    ];
    for (name, wrap) in cases {
        on_small_stack(move || {
            let sctx = Context::new();
            let v = wrapped_records(&sctx, MAX_DEPTH, wrap);
            // The values are compared by their bodies, since SUP decorates
            // each union value with its type, which makes the text
            // quadratic in the depth.
            let body = |v: &Value| {
                let mut b = Vec::new();
                v.encode_body(&mut b).unwrap();
                b
            };
            let want = body(&v);
            let t = v.typ(&sctx);
            let got = Value::decode(&sctx, &t, &want).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(body(&got) == want, "{name}");
            for column_frames in [false, true] {
                let vals = read_all(&write_all(std::slice::from_ref(&v), column_frames));
                assert!(
                    body(&vals[0]) == want,
                    "{name} in column frames: {column_frames}"
                );
            }
            let v = wrapped_records(&sctx, MAX_DEPTH + 1, wrap);
            let t = v.typ(&sctx);
            assert!(Value::decode(&sctx, &t, &body(&v)).is_err(), "{name}");
            let mut w = Writer::new(Vec::new());
            let err = w.write_value(&v).unwrap_err().to_string();
            assert!(err.contains("nested more than 10000 deep"), "{name}: {err}");
        });
    }
}

/// A chain of `n` named types over int64 built in a typedef table (`n0` is
/// int64, `n1` is `n0`, and so on) and the ID of the last.
fn named_chain_table(n: usize) -> (superdb::TypeDefs, u32) {
    let mut b = superdb::TypeDefsBuilder::new();
    let mut id = superdb::Primitive::Int64.id();
    for i in 0..n {
        let (nid, patch) = b.declare_type_named(&format!("n{i}")).unwrap();
        b.bind_type_named(patch, id);
        id = nid;
    }
    (b.type_defs().clone(), id)
}

/// The limit on steps on the longest chains of types readers take, which
/// take a second or two in a debug build, and took minutes or more when
/// they took time quadratic in the length of a chain.
const LONG: Duration = Duration::from_secs(30);

/// A chain of named types as deep as readers take goes through the
/// mapping of a typedef table, a type value, and translation in time
/// linear in its length, and so does a chain built in a context.
#[test]
fn long_named_chains() {
    on_small_stack(|| {
        let n = 4 * MAX_TYPE_DEPTH + 4;
        let (defs, top) = named_chain_table(n);
        let sctx = Context::new();
        let mut m = superdb::TypeDefsMapper::new(&sctx, std::sync::Arc::new(defs));
        let t = timed_within("mapping", LONG, || m.lookup_type(top)).expect("a type");
        let tv = superdb::encode_type_value(&t).unwrap();
        let other = Context::new();
        let decoded = timed_within("decoding the type value", LONG, || {
            superdb::decode_type_value(&other, &tv)
        })
        .unwrap();
        assert!(decoded.to_string() == format!("n{}", n - 1));
        let third = Context::new();
        timed_within("translating", LONG, || third.translate_type(&t)).unwrap();
        let fourth = Context::new();
        timed_within("building", LONG, || {
            let mut t = Type::INT64;
            for i in 0..n {
                t = fourth.lookup_type_named(&format!("n{i}"), &t).unwrap();
            }
        });
    });
}

/// Typedef tables whose types share their parts at each level, `r1` =
/// `{a:r0,b:r0}`, `r2` = `{a:r1,b:r1}`, and so on, under a named type or
/// with a named type at each level, map in time linear in their size, not
/// in the number of paths through them.  (A named type reached twice
/// through shared parts isn't in a loop.)
#[test]
fn shared_parts() {
    for (levels, named_levels) in [(40, false), (20_000, true)] {
        let mut b = superdb::TypeDefsBuilder::new();
        let mut id = superdb::Primitive::Int64.id();
        for i in 0..levels {
            id = b.bind_type_record(&["a", "b"], &[id, id]);
            if named_levels || i == levels - 1 {
                let (nid, patch) = b.declare_type_named(&format!("n{i}")).unwrap();
                b.bind_type_named(patch, id);
                id = nid;
            }
        }
        let defs = std::sync::Arc::new(b.type_defs().clone());
        on_small_stack(move || {
            let sctx = Context::new();
            let mut m = superdb::TypeDefsMapper::new(&sctx, defs);
            let t = timed_within("mapping", LONG, || m.lookup_type(id)).expect("a type");
            assert!(t.to_string() == format!("n{}", levels - 1));
        });
    }
}

/// A value whose type is as deep as a writer takes, written in a frame
/// with a value of another type, makes a fused type in the frame's header
/// deeper than that (a union of the two types), which readers take.
#[test]
fn fused_deeper_than_values() {
    on_small_stack(|| {
        let sctx = Context::new();
        let (mut v, mut t) = (Value::Int64(1), Type::INT64);
        for i in 0..MAX_TYPE_DEPTH {
            t = sctx.lookup_type_named(&format!("n{i}"), &t).unwrap();
            let Type::Named(n) = &t else { unreachable!() };
            v = Value::Named(n.clone(), Box::new(v));
        }
        let vals = [v, Value::String("s".into())];
        let want: Vec<String> = vals.iter().map(|v| Formatter::new().format(v)).collect();
        for column_frames in [false, true] {
            let got: Vec<String> = read_all(&write_all(&vals, column_frames))
                .iter()
                .map(|v| Formatter::new().format(v))
                .collect();
            assert!(got == want, "column frames: {column_frames}");
        }
    });
}

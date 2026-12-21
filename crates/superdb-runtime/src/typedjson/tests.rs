//! Unit tests of the typed JSON readers.  Each case checks that the
//! matcher's reader ([`TypedBuilder`]) and the fuse-and-cast reader
//! ([`FuseCastBuilder`]) agree, and, for a type the cast's best fit agrees
//! with (see `check::agree`), that their values are the slow path's (the
//! fused reader, defuse and cast).  It checks how many values were built
//! directly.

use std::sync::Arc;

use superdb::sup::{format_value, parse_type};
use superdb_sio::jsonio::{Batch, Stream};
use superdb_vector::scode::Builder;
use superdb_vector::{Any, to_value, value_at};

use super::{FuseCastBuilder, Reader, Stats, TypedBuilder, cast_agrees, read_slow};
use crate::context::Context;

pub(super) fn rctx() -> Arc<Context> {
    Context::new(superdb::Context::new())
}

/// The batches of `json` with at most `cap` values each.
pub(super) fn batches(json: &str, cap: usize) -> Vec<Batch> {
    Stream::new(json.as_bytes(), cap, 1 << 20).collect()
}

/// Each value of `vec` as its type and body.
pub(super) fn values(vec: &Any) -> Vec<(superdb::Type, Vec<u8>)> {
    let mut b = Builder::new();
    (0..vec.len())
        .map(|i| {
            let (t, body) = value_at(&mut b, vec, i);
            (t, body.to_vec())
        })
        .collect()
}

pub(super) fn sups(vec: &Any) -> Vec<String> {
    (0..vec.len())
        .map(|i| format_value(&to_value(vec, i).unwrap()))
        .collect()
}

/// What reading `json` gives: its values' SUP, types and bodies, and the
/// error, if any.
pub(super) struct Out {
    pub sup: Vec<String>,
    pub vals: Vec<(superdb::Type, Vec<u8>)>,
    pub err: Option<String>,
}

fn collect(results: impl Iterator<Item = (Option<Any>, Option<superdb_sio::Error>)>) -> Out {
    let mut out = Out {
        sup: Vec::new(),
        vals: Vec::new(),
        err: None,
    };
    for (vec, err) in results {
        if let Some(vec) = vec {
            out.sup.extend(sups(&vec));
            out.vals.extend(values(&vec));
        }
        if let Some(err) = err {
            out.err = Some(err.to_string());
            break;
        }
    }
    out
}

/// Reads `json` as `typ` with the typed reader and the slow path, in
/// batches of `cap` values, checks that they agree, and returns the
/// typed reader's output and stats.  The named types `typ` uses must be
/// defined in `rctx`.
///
/// A string in a timestamp format whose cast isn't ported makes the cast
/// of its whole vector unsupported (every value an error, and the query
/// fails), so then the values depend on how they're batched: the check is
/// only that both readers report it.
pub(super) fn check_cap(rctx: &Arc<Context>, json: &str, typ: &str, cap: usize) -> (Out, Stats) {
    let t = parse_type(&rctx.sctx, typ).unwrap();
    check_type(rctx, json, &t, cap)
}

pub(super) fn check_type(
    rctx: &Arc<Context>,
    json: &str,
    t: &superdb::Type,
    cap: usize,
) -> (Out, Stats) {
    let bs = batches(json, cap);
    // The slow path runs in a context of its own (whose types compare
    // with the other's by their encodings), to see what it reports.
    let slow_rctx = Context::new(rctx.sctx.clone());
    let fused_rctx = Context::new(rctx.sctx.clone());
    let mut tb = TypedBuilder::new(rctx, t).unwrap_or_else(|e| panic!("type {t}: {e}"));
    let typed = collect(bs.iter().map(|b| tb.build(b)));
    // The matcher's candidates differ by kind, so where two members of a
    // union differ only in their strings' forms (e.g., an `ip` field and a
    // `duration` field), it leaves the value to the slow path, as
    // ambiguous.
    // The fuse-and-cast reader rejects a type with a map and a record at
    // one path.
    let fb = FuseCastBuilder::new(&fused_rctx, t);
    if let Err(e) = &fb {
        assert!(
            e.to_string()
                .contains("a map and a record at the same path"),
            "{e}"
        );
        FUSED_REJECTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    if let Ok(mut fb) = fb {
        let fused = collect(bs.iter().map(|b| fb.build(b)));
        assert_eq!(fb.stats().ambiguous, 0, "fused, type {t}, input:\n{json}");
        compare_fused(rctx, &fused_rctx, t, json, &typed, &tb, &fused, &fb);
    }
    if !cast_agrees(rctx, t) {
        // The cast's best fit may differ from the readers' fit.
        return (typed, tb.stats());
    }
    let mut vb = superdb_sio::jsonio::VectorBuilder::new(&rctx.sctx);
    let slow = collect(bs.iter().map(|b| read_slow(&slow_rctx, &mut vb, b, t)));
    if slow_rctx.check_unsupported().is_err() {
        assert!(
            rctx.check_unsupported().is_err(),
            "unsupported in the slow path only, type {t}, input:\n{json}"
        );
        return (typed, tb.stats());
    }
    assert!(
        rctx.check_unsupported().is_ok(),
        "unsupported in the typed reader only, type {t}, input:\n{json}"
    );
    assert_eq!(
        typed.sup, slow.sup,
        "typed vs slow, type {t}, input:\n{json}"
    );
    assert_eq!(
        typed.vals, slow.vals,
        "typed vs slow (types and bodies), type {t}, input:\n{json}"
    );
    assert_eq!(typed.err, slow.err, "errors, type {t}, input:\n{json}");
    (typed, tb.stats())
}

/// The types the fuse-and-cast reader rejects (for a map and a record at
/// one path) that the matcher reads.
pub(super) static FUSED_REJECTED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The checks of the fuse-and-cast reader's values against the matcher's
/// skipped since the matcher left values that fit to the slow path.
pub(super) static SKIPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Checks the fuse-and-cast reader's output `fused` against the matcher's,
/// `typed`.
#[allow(clippy::too_many_arguments)]
fn compare_fused(
    rctx: &Arc<Context>,
    fused_rctx: &Arc<Context>,
    t: &superdb::Type,
    json: &str,
    typed: &Out,
    tb: &TypedBuilder,
    fused: &Out,
    fb: &FuseCastBuilder,
) {
    let unsupported = rctx.check_unsupported().is_err();
    assert_eq!(
        unsupported,
        fused_rctx.check_unsupported().is_err(),
        "unsupported in one of the readers, type {t}, input:\n{json}"
    );
    // The fused reader types the values the matcher does, and those the
    // matcher leaves to the slow path when two members of a union take a
    // string (e.g., `duration|ip`): the matcher's candidates differ by
    // kind, so it tries the first such member, or calls the value
    // ambiguous.
    assert!(
        fb.stats().typed >= tb.stats().typed,
        "values typed by fused {} < matcher {}, type {t}, input:\n{json}",
        fb.stats().typed,
        tb.stats().typed,
    );
    if unsupported || fb.stats().typed > tb.stats().typed {
        // The values the matcher left to the slow path are the cast's,
        // which may not be the fit's.
        SKIPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return;
    }
    assert_eq!(
        fused.sup, typed.sup,
        "fused vs matcher, type {t}, input:\n{json}"
    );
    assert_eq!(
        fused.vals, typed.vals,
        "fused vs matcher (types and bodies), type {t}, input:\n{json}"
    );
    assert_eq!(fused.err, typed.err, "errors, type {t}, input:\n{json}");
}

/// Defines the named type `name` as `inner`, which may refer to it.
pub(super) fn named(rctx: &Context, name: &str, inner: &str) {
    let sctx = &rctx.sctx;
    let (_, patch) = sctx.declare_type_named(name).unwrap();
    let inner = parse_type(sctx, inner).unwrap();
    sctx.bind_type_named(patch.unwrap(), &inner).unwrap();
}

/// The error that rejects `typ` (in `rctx`).
pub(super) fn rejection(rctx: &Arc<Context>, typ: &str) -> Option<String> {
    let t = parse_type(&rctx.sctx, typ).unwrap();
    let err = TypedBuilder::new(rctx, &t).err().map(|e| e.to_string());
    let err2 = FuseCastBuilder::new(rctx, &t).err().map(|e| e.to_string());
    if !err2
        .as_ref()
        .is_some_and(|e| e.contains("a map and a record at the same path"))
    {
        assert_eq!(err, err2, "the readers' rejections of {typ}");
    }
    err
}

/// Checks that `typ` is rejected with an error that has `want` in it.
pub(super) fn rejects(typ: &str, want: &str) {
    let err = rejection(&rctx(), typ).unwrap_or_else(|| panic!("{typ} is accepted"));
    assert!(err.contains(want), "{typ}: {err}");
}

pub(super) fn check(json: &str, typ: &str) -> (Out, Stats) {
    check_cap(&rctx(), json, typ, 1000)
}

/// Checks `json` as `typ` and that `typed` values were built directly and
/// the rest read the slow way.
fn expect(json: &str, typ: &str, typed: u64, sup: &[&str]) {
    let (out, stats) = check(json, typ);
    assert_eq!(out.sup, sup, "input:\n{json}");
    assert_eq!(
        stats.typed, typed,
        "typed values of {json} as {typ}: {stats:?}"
    );
}

#[test]
fn records() {
    // A record with a key that isn't a field doesn't fit, and the cast
    // drops the field.
    expect(
        r#"{"a":1,"b":"x"} {"b":"y","a":2} {"a":3,"b":"z","c":[1,{"d":null}]}"#,
        "{a:int64,b:string}",
        2,
        &["{a:1,b:\"x\"}", "{a:2,b:\"y\"}", "{a:3,b:\"z\"}"],
    );
    // An absent field that isn't optional is an error, from the slow path.
    expect(
        r#"{"a":1} {"a":2,"b":"y"}"#,
        "{a:int64,b:string}",
        1,
        &["{a:1,b:error(\"no such field b\")}", "{a:2,b:\"y\"}"],
    );
    // Not a record.
    let (out, stats) = check(r#"1 "x" [1] null {"a":1}"#, "{a:int64}");
    assert_eq!(out.sup.len(), 5);
    assert_eq!(stats.typed, 1);
}

#[test]
fn options() {
    expect(
        r#"{"a":1} {"a":2,"b":"y"} {"a":3,"b":null}"#,
        "{a:int64,b?:string}",
        3,
        &[
            "{a:1,b?:none::string}",
            "{a:2,b?:\"y\"}",
            "{a:3,b?:none::string}",
        ],
    );
    // A null is a none unless the option's type admits null.
    let (_, stats) = check(r#"{"b":null} {"b":"x"} {}"#, "{b?:string|null}");
    assert_eq!(stats.typed, 3);
    // A named option type.
    let rctx = rctx();
    named(&rctx, "o", "option(int64)");
    let (out, stats) = check_cap(&rctx, r#"{"a":1} {}"#, "{a:o}", 100);
    assert_eq!(stats.typed, 2, "{:?}", out.sup);
}

#[test]
fn nulls() {
    expect(
        r#"{"a":null} {"a":"x"}"#,
        "{a:string|null}",
        2,
        &["{a:null::(string|null)}", "{a:\"x\"::(string|null)}"],
    );
    // A null where the type doesn't admit one.
    let (_, stats) = check(r#"{"a":null} {"a":"x"} null"#, "{a:string}");
    assert_eq!(stats.typed, 1);
    let (_, stats) = check("null null 1", "null");
    assert_eq!(stats.typed, 2);
}

#[test]
fn numbers() {
    let json = "1 -1 127 128 -129 1.5 1e3 true 9223372036854775808";
    for typ in [
        "int8",
        "int16",
        "int32",
        "int64",
        "uint8",
        "uint16",
        "uint32",
        "uint64",
        "float16",
        "float32",
        "float64",
        "string",
        "bool",
        "duration",
        "timestamp",
    ] {
        check(json, typ);
    }
    let (_, stats) = check("1 2 3", "int64");
    assert_eq!(stats.typed, 3);
    // Kinds don't cross: an integer doesn't fit a float type (the slow
    // path casts it).
    let (_, stats) = check("1 1.5 -2", "float64");
    assert_eq!(stats.typed, 1);
    // 128 doesn't fit an int8.
    let (_, stats) = check("1 128 -1", "int8");
    assert_eq!(stats.typed, 2);
}

#[test]
fn strings() {
    let json = r#""1.2.3.4" "10.0.0.0/8" "2024-01-02T03:04:05Z" "1h" "x" "00000000-0000-0000-0000-000000000000" "true" "12" "1.5" "é" "e\u0301""#;
    for typ in [
        "string",
        "ip",
        "net",
        "timestamp",
        "duration",
        "uuid",
        "bool",
        "int64",
        "float64",
        "uint8",
        "bytes",
        "type",
    ] {
        check(json, typ);
    }
    let (out, stats) = check(r#""2024-01-02T03:04:05Z" "2024-01-02""#, "timestamp");
    assert_eq!(stats.typed, 2, "{:?}", out.sup);
    // Strings are in NFC.
    expect(r#""e\u0301""#, "string", 1, &["\"é\""]);
}

#[test]
fn enums_and_named() {
    check(r#""a" "b" "c""#, "enum(a,b)");
    let rctx = rctx();
    named(&rctx, "foo", "{a:int64}");
    named(&rctx, "port", "uint16");
    let (_, stats) = check_cap(&rctx, r#"{"a":1} {"a":2}"#, "foo", 100);
    assert_eq!(stats.typed, 2);
    let (_, stats) = check_cap(&rctx, r#"{"a":1} {"a":2}"#, "{a:port}", 100);
    assert_eq!(stats.typed, 2);
    let (_, stats) = check_cap(&rctx, r#"1 "a" null 70000"#, "port|null", 100);
    assert_eq!(stats.typed, 2);
    // The cast takes an integer to bool too, so it wouldn't pick port, but
    // the readers do.
    let (out, stats) = check_cap(&rctx, r#"1 true null 70000"#, "port|bool|null", 100);
    assert_eq!(stats.typed, 3);
    assert_eq!(out.sup[0], "1::port::(port|bool|null)");
}

#[test]
fn arrays_and_sets() {
    expect(
        "[1,2] [] [3]",
        "[int64]",
        3,
        &["[1,2]", "[]::[int64]", "[3]"],
    );
    let (_, stats) = check(r#"[1,"a",null] [] ["b"]"#, "[int64|string|null]");
    assert_eq!(stats.typed, 3);
    let (_, stats) = check("[3,1,3,2] [] [1]", "set[int64]");
    assert_eq!(stats.typed, 3);
    let (_, stats) = check("[[1],[2,3]] [[]]", "[[int64]]");
    assert_eq!(stats.typed, 2);
    // An element that doesn't fit.
    let (_, stats) = check(r#"[1,"a"] [2]"#, "[int64]");
    assert_eq!(stats.typed, 1);
}

#[test]
fn maps() {
    expect(
        r#"{"b":1,"a":2,"cc":3} {} {"x":4}"#,
        "map{string:int64}",
        3,
        &[
            "map{\"a\":2,\"b\":1,\"cc\":3}",
            "map{}::map{string:int64}",
            "map{\"x\":4}",
        ],
    );
    let (_, stats) = check(
        r#"{"a":{"x":1}} {"b":{"x":2,"y":"z"}}"#,
        "map{string:{x:int64}}",
    );
    assert_eq!(stats.typed, 1);
    // Keys that aren't strings.
    check(r#"{"1":2}"#, "map{int64:int64}");
}

#[test]
fn unions_of_records() {
    let typ = "{a:int64,b:string}|{a:int64,c:string}|{d:[int64]}";
    let json = r#"{"a":1,"b":"x"} {"a":2,"c":"y"} {"d":[1,2]} {"c":"y","a":3} {"d":[]} {"a":4}"#;
    let (out, stats) = check(json, typ);
    assert_eq!(stats.typed, 5, "{:?}", out.sup);
    // A record that best matches a member structurally (here, a float
    // where the member has an int64) is cast to it.
    check(r#"{"a":1.5,"b":"x"}"#, typ);
    // The member with more exactly matching leaves wins.
    let (_, stats) = check(
        r#"{"a":1,"b":2} {"a":"x","b":"y"}"#,
        "{a:int64,b:int64}|{a:string,b:string}",
    );
    assert_eq!(stats.typed, 2);
    // A record fits no member structurally (an extra field), so the cast
    // tries each member value by value: left to the slow path.
    let (_, stats) = check(r#"{"a":1,"b":"x","z":1}"#, typ);
    assert_eq!(stats.typed, 0);
}

#[test]
fn unions_of_scalars() {
    let (_, stats) = check(r#"1 "a" null true 1.5"#, "int64|string|null|bool|float64");
    assert_eq!(stats.typed, 5);
    // A float in a union without a float member is cast value by value.
    check("1 1.5", "int64|string");
    // A union of one type and null.
    let (_, stats) = check(r#"1 null"#, "int32|null");
    assert_eq!(stats.typed, 2);
    // Nested unions.
    let rctx = rctx();
    named(&rctx, "u", "int64|string");
    let (_, stats) = check_cap(&rctx, r#"1 "a" true"#, "u|bool", 100);
    assert_eq!(stats.typed, 3);
}

#[test]
fn nested_unions() {
    let typ = "{kind:string,payload:{x:int64}|{y:[string|int64]}|null}";
    let json = r#"{"kind":"a","payload":{"x":1}} {"kind":"b","payload":{"y":["s",2]}} {"kind":"c","payload":null} {"kind":"d","payload":{"y":[]}}"#;
    let (_, stats) = check(json, typ);
    assert_eq!(stats.typed, 4);
    let (_, stats) = check(
        r#"[{"x":1},{"y":"a"},{"x":2}] []"#,
        "[{x:int64}|{y:string}]",
    );
    assert_eq!(stats.typed, 2);
}

#[test]
fn recursive_types() {
    let rctx = rctx();
    named(&rctx, "list", "{v:int64,next:list|null}");
    let (_, stats) = check_cap(
        &rctx,
        r#"{"v":1,"next":{"v":2,"next":null}} {"v":3,"next":null}"#,
        "list",
        100,
    );
    assert_eq!(stats.typed, 2);
}

#[test]
fn errors() {
    // A duplicate key, even in a field that's dropped, ends the values as
    // in the fused reader.
    let (out, _) = check(
        "{\"a\":1}\n{\"a\":2,\"x\":{\"k\":1,\"k\":2}}\n{\"a\":3}",
        "{a:int64}",
    );
    assert_eq!(out.sup.len(), 1);
    assert!(out.err.unwrap().contains("duplicate field"));
    check("{\"a\":1}\n{\"a\":2,\"a\":3}", "{a:int64}");
    check("{\"a\":1}\n{\"a\":2,\"a\":3}", "{a:int64}|{b:int64}");
    // A duplicate after an object with the same key.
    check("{\"a\":{\"a\":1},\"a\":2}", "{a:{a:int64}|int64}");
    // Syntax errors.
    check("{\"a\":1}\n{\"a\":}", "{a:int64}");
    check("{\"a\":1}\n{\"a\":2} x", "{a:int64}");
    check("{\"a\":\"\\x\"}", "{b:int64}");
}

#[test]
fn forms() {
    // NDJSON and concatenated values.
    for json in [
        "{\"a\":1}\n{\"a\":2}\n",
        "{\"a\":1}{\"a\":2}",
        " {\"a\":1} \r\n\t{\"a\":2}",
    ] {
        let (out, _) = check(json, "{a:int64}");
        assert_eq!(out.sup, ["{a:1}", "{a:2}"], "{json}");
    }
    // An array is a value, as the JSON reader reads it.
    let (out, stats) = check("[{\"a\":1},{\"a\":2}]", "[{a:int64}]");
    assert_eq!(out.sup, ["[{a:1},{a:2}]"]);
    assert_eq!(stats.typed, 1);
}

#[test]
fn batches_and_reader() {
    let json: String = (0..2500)
        .map(|i| {
            if i % 7 == 0 {
                format!("{{\"a\":\"{i}\"}}\n")
            } else {
                format!("{{\"a\":{i}}}\n")
            }
        })
        .collect();
    let rctx = rctx();
    let (out, stats) = check_cap(&rctx, &json, "{a:int32}", 100);
    assert_eq!(out.sup.len(), 2500);
    // Strings of digits are cast to int32 by the slow path.
    assert_eq!(stats.typed, 2142);
    let t = parse_type(&rctx.sctx, "{a:int32}").unwrap();
    let mut r = Reader::new(&rctx, json.as_bytes(), &t).unwrap();
    let mut n = 0;
    while let Some(vec) = r.read().unwrap() {
        n += vec.len();
    }
    assert_eq!(n, 2500);
}

#[test]
fn rejections() {
    // Unions with missing: write an optional field.
    rejects("{a:int64|missing}", "optional field");
    rejects("{a:{b:string|int64|missing}}", "optional field");
    // Ambiguous types, with a value that fits both members.
    rejects("int8|int64", "the JSON value 0 fits both int8 and int64");
    rejects("[int64]|[string]", "the JSON value [] fits both");
    rejects("set[int64]|[int64]", "the JSON value [] fits both");
    rejects("{a?:int64}|{b?:string}", "the JSON value {} fits both");
    rejects(
        "{a:int64,b?:string}|{a:int64,c?:string}",
        r#"the JSON value {"a":0} fits both"#,
    );
    rejects(
        "{a:int64}|map{string:int64}",
        r#"the JSON value {"a":0} fits both"#,
    );
    rejects(
        "map{string:int64}|map{string:string}",
        "the JSON value {} fits",
    );
    rejects("string|ip", r#"the JSON value "1.2.3.4" fits both"#);
    rejects("bytes|timestamp", "the JSON value \"2024-01-02T03:04:05Z\"");
    rejects("enum(a,b)|enum(b,c)", r#"the JSON value "b" fits both"#);
    rejects("timestamp|duration", r#"the JSON value "0" fits both"#);
    rejects("timestamp|ip", "a string that may be both");
    rejects(
        "{a:[{b:int64}|{b:int32}]}",
        r#"the JSON value {"b":0} fits both"#,
    );
    let rctx = rctx();
    named(&rctx, "list", "{v:int64,next:list|null}");
    let err = rejection(&rctx, "list|{v:int64,next?:null}").unwrap();
    assert!(
        err.contains(r#"the JSON value {"v":0,"next":null} fits both"#),
        "{err}"
    );
    // Accepted: members that values of different kinds or keys fit.
    for typ in [
        "int64|float64|string|bool|null",
        "int64|string|[int64]|{a:int64}",
        "int32|null",
        "{a:int64}|{a:string}",
        "{a:int64,b?:string}|{c:int64}",
        "{a:int64,b?:string}|{a:int64,c:string}",
        "[int64|string]",
        "{a?:int64}|[string]",
        "timestamp|null",
        "ip|bool",
        // Types where the cast's best fit may not pick the member a value
        // fits, which the readers' fit does.
        "int32|float64",
        "int32|string",
        "timestamp|int64",
        "{a:int32}|{a:string}",
        "{a:int64,b?:string}|{a:string,c?:int64}",
    ] {
        assert_eq!(rejection(&rctx, typ), None, "{typ}");
    }
}

/// Where the cast's best fit differs from the readers' fit, the readers'
/// values are the fit's (and the two readers agree, which `check` checks).
#[test]
fn fit_not_cast() {
    let rctx = rctx();
    let (out, stats) = check_cap(&rctx, r#"1 "1" 1.5"#, "int32|string", 100);
    assert_eq!(stats.typed, 2);
    assert_eq!(
        out.sup[..2],
        ["1::int32::(int32|string)", "\"1\"::(int32|string)"]
    );
    let (out, stats) = check_cap(&rctx, r#"1 1.5 "x""#, "int32|float64", 100);
    assert_eq!(stats.typed, 2);
    assert_eq!(
        out.sup[..2],
        ["1::int32::(int32|float64)", "1.5::(int32|float64)"]
    );
    let (out, stats) = check_cap(
        &rctx,
        r#"{"a":1} {"a":"1"} {"a":true}"#,
        "{a:int32}|{a:string}",
        100,
    );
    assert_eq!(stats.typed, 2);
    assert_eq!(
        out.sup[..2],
        [
            "{a:1::int32}::({a:int32}|{a:string})",
            "{a:\"1\"}::({a:int32}|{a:string})"
        ]
    );
}

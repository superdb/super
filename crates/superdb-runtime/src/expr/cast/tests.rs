//! Tests of casting vectors, including a port of Go's `complex_test.go`.

use std::sync::Arc;

use superdb::Type;
use superdb::sup::{format_value, parse_type, parse_value};
use superdb_vector::{
    APPLY_RIP_UNIONS, Any, Const, Dict, DynamicValueBuilder, Kind, OptionVec, Record, Union,
    new_value_builder, pick, to_value, types::encode_value,
};

use super::{cast, to};
use crate::context::Context;
use crate::expr::apply_all;
use crate::expr::literalcast::cast_to_named;

fn rctx() -> Arc<Context> {
    Context::new(superdb::Context::new())
}

/// Go's `singleton`: a vector of `val`.
fn singleton(rctx: &Context, s: &str) -> Any {
    let sctx = &rctx.sctx;
    let val = parse_value(sctx, s).unwrap();
    let mut b = new_value_builder(&val.typ(sctx));
    b.write(&encode_value(&val));
    b.build(sctx)
}

/// Go's `castVec`.
fn cast_vec(rctx: &Context, vec: &Any, typ: &Type) -> Any {
    apply_all(
        APPLY_RIP_UNIONS,
        |vecs| {
            if vecs[0].kind() == Kind::Error {
                return vecs[0].clone();
            }
            cast(rctx, &vecs[0], typ)
        },
        vec![vec.clone()],
    )
}

fn format_at(vec: &Any, slot: u32) -> String {
    format_value(&to_value(vec, slot).unwrap())
}

fn format_all(vec: &Any) -> Vec<String> {
    (0..vec.len()).map(|i| format_at(vec, i)).collect()
}

/// Casts the value `val` to `typ` with [`cast`].
fn cast1(val: &str, typ: &str) -> String {
    let rctx = rctx();
    let typ = parse_type(&rctx.sctx, typ).unwrap();
    format_at(&cast_vec(&rctx, &singleton(&rctx, val), &typ), 0)
}

/// Casts the value `val` to `typ` with [`to`], the primitive caster.
fn to1(val: &str, typ: &str) -> String {
    let rctx = rctx();
    let typ = parse_type(&rctx.sctx, typ).unwrap();
    format_at(&to(&rctx, &singleton(&rctx, val), &typ), 0)
}

/// Go's `checkConsts`: checks that every const in `vec` has a primitive
/// type and is over a flat vector.
fn check_consts(vec: &Any) {
    match vec {
        Any::Const(c) => {
            assert!(
                c.any.typ().id() < superdb::FIRST_COMPLEX_ID,
                "const of complex type {}",
                c.any.typ()
            );
            assert!(
                !matches!(c.any, Any::View(_) | Any::Dict(_) | Any::Const(_)),
                "const over a vector that isn't flat"
            );
            check_consts(&c.any);
        }
        Any::View(v) => check_consts(&v.any),
        Any::Dynamic(d) => d.values.iter().for_each(check_consts),
        Any::Union(u) => u.values().iter().for_each(check_consts),
        Any::Record(r) => r.fields.iter().for_each(check_consts),
        Any::Array(a) => check_consts(&a.values),
        Any::Set(s) => check_consts(&s.values),
        Any::Map(m) => {
            check_consts(&m.keys);
            check_consts(&m.values);
        }
        Any::Named(n) => check_consts(&n.any),
        Any::Error(e) => check_consts(&e.vals),
        Any::Option(o) => check_consts(&o.any),
        Any::Super(s) => check_consts(&s.values),
        _ => {}
    }
}

/// Go's `TestCastVectorShapes`: the cast of a value doesn't depend on how
/// the value is represented, i.e., casting a vector of a single value
/// gives the same result as casting that value within a dynamic vector, a
/// view, a const, or a record field.
#[test]
fn vector_shapes() {
    let values = [
        r#"null"#,
        r#"none"#,
        r#"1"#,
        r#""2""#,
        r#""x""#,
        r#""a""#,
        r#"1.5"#,
        r#"true"#,
        r#"10.0.0.1"#,
        r#"<int64>"#,
        r#"{a:1}"#,
        r#"{a:"1"}"#,
        r#"{a:"x"}"#,
        r#"{a:null}"#,
        r#"{a:1,b:"x"}"#,
        r#"{b:"y",c:3}"#,
        r#"{a:{b:1}}"#,
        r#"{a:[1,2]}"#,
        r#"{a:[1,"x"]}"#,
        r#"{}"#,
        r#"{a:1,b:none::int64}"#,
        r#"{a:some(1)::option(int64)}"#,
        r#"{a:missing::(int64|missing)}"#,
        r#"{a:"1"::(string|missing)}"#,
        r#"{type:"push",ref:"main"}"#,
        r#"{type:"star",action:"x"}"#,
        r#"{type:"pr",num:1,ref:"r"}"#,
        r#"{type:"pr",num:2}"#,
        r#"{foo:1}"#,
        r#"[]"#,
        r#"[1]"#,
        r#"[1,2]"#,
        r#"["1","2"]"#,
        r#"[1,"a",2]"#,
        r#"[1,1.5]"#,
        r#"[1,"x",null]"#,
        r#"[{a:1},{a:"2"}]"#,
        r#"[[1],["2"]]"#,
        r#"[none]"#,
        r#"[1,none]"#,
        r#"set[1,2]"#,
        r#"set["1",1]"#,
        r#"set[]"#,
        r#"map{"a":1}"#,
        r#"map{"a":1,"b":"2","c":"x"}"#,
        r#"map{}"#,
        r#"map{1:"a"}"#,
        r#""a"::foo"#,
        r#"{a:1}::rec"#,
        r#"["a"::foo]"#,
        r#"error("e")"#,
        r#"error({a:1})"#,
        r#"1::(int64|string)"#,
        r#""s"::(int64|string)"#,
        r#"{a:1}::({a:int64}|string)"#,
    ];
    let types = [
        "int64",
        "string",
        "float64",
        "bool",
        "ip",
        "null",
        "type",
        "option(int64)",
        "option(string)",
        "option({a:int64})",
        "option([int64])",
        "{a:int64}",
        "{a:string}",
        "{a:option(int64)}",
        "{a:int64,b:option(string)}",
        "{a:{b:string}}",
        "{a:[string]}",
        "{}",
        "{b:string,a:int64}",
        "[int64]",
        "[string]",
        "[option(int64)]",
        "[{a:int64}]",
        "[[string]]",
        "set[int64]",
        "set[string]",
        "map{string:int64}",
        "map{string:string}",
        "int64|string",
        "string|int64",
        "int64|missing",
        "{a:int64}|missing",
        "int64|none",
        "{a:int64}|string",
        "{a:int64|missing}",
        "{a:string|missing}",
        "foo",
        "rec2",
        "rec3",
        "error(string)",
        "error({a:string})",
        "{type:string,ref:string}|{type:string,action:string,repo:option(string)}|{type:string,num:int64,ref:option(string)}",
        "{a:int64}|{a:string}",
        "{a:int64}|{b:string,c:int64}",
        // Unions of members to which a value's cast may succeed.
        "int64|ip",
        "int8|uint8",
        "int64|float64",
        "bool|ip",
        "ip|string",
        "foo|ip",
        "[int64]|ip",
        "[int64]|[string]",
        "super(all)",
        "enum(x,a)",
        "[enum(x,a)]",
    ];
    let rctx = rctx();
    let sctx = &rctx.sctx;
    // Declare the named types of the values.
    let rec_a = |t: &str| parse_type(sctx, &format!("{{a:{t}}}")).unwrap();
    sctx.lookup_type_named("foo", &Type::STRING).unwrap();
    sctx.lookup_type_named("rec", &rec_a("int64")).unwrap();
    sctx.lookup_type_named("rec2", &rec_a("string")).unwrap();
    sctx.lookup_type_named("rec3", &rec_a("int64")).unwrap();
    let vals: Vec<_> = values
        .iter()
        .map(|s| parse_value(sctx, s).unwrap_or_else(|e| panic!("{s}: {e}")))
        .collect();
    let mut b = DynamicValueBuilder::new();
    for v in &vals {
        b.write_value(sctx, v);
    }
    let vec = b.build(sctx);
    let n = vals.len() as u32;
    let reverse: Vec<u32> = (0..n).rev().collect();
    let view = pick(&vec, &reverse);
    // The record field test uses the values that can be members of a
    // union.
    let mut rec_index = Vec::new();
    let mut rb = DynamicValueBuilder::new();
    for (i, v) in vals.iter().enumerate() {
        let typ = v.typ(sctx);
        if !matches!(typ, Type::Union(_)) && !matches!(typ, Type::Error(_)) && typ != Type::MISSING
        {
            rec_index.push(i);
            rb.write_value(sctx, v);
        }
    }
    let Any::Dynamic(d) = rb.build(sctx) else {
        panic!("not a dynamic")
    };
    let field: Any = Union::from_dynamic(sctx, d).into();
    let rec_type = sctx.must_lookup_type_record(vec![superdb::Field::new("x", field.typ())]);
    let rec: Any = Record::new(rec_type, vec![field.clone()], field.len()).into();
    for s in types {
        let typ = parse_type(sctx, s).unwrap();
        let expected: Vec<String> = values
            .iter()
            .map(|v| format_at(&cast_vec(&rctx, &singleton(&rctx, v), &typ), 0))
            .collect();
        let check = |what: &str, out: &Any, slot: &dyn Fn(u32) -> u32| {
            assert_eq!(out.len(), n, "{s}");
            check_consts(out);
            for i in 0..n {
                let actual = format_at(out, i);
                let k = slot(i) as usize;
                assert_eq!(expected[k], actual, "cast({}, <{s}>) ({what})", values[k]);
            }
        };
        check("dynamic", &cast_vec(&rctx, &vec, &typ), &|i| i);
        check("view", &cast_vec(&rctx, &view, &typ), &|i| n - 1 - i);
        for (i, v) in values.iter().enumerate() {
            let single = singleton(&rctx, v);
            if single.typ().id() >= superdb::FIRST_COMPLEX_ID {
                // Only primitive values may be consts.
                continue;
            }
            let out = cast_vec(&rctx, &Const::new(single, 3).into(), &typ);
            check_consts(&out);
            for k in 0..3 {
                assert_eq!(expected[i], format_at(&out, k), "cast({v}, <{s}>) (const)");
            }
        }
        // Cast {x:val} to {x:typ} and check field x.
        if let Type::Option(_) = typ {
            continue;
        }
        let to_rec = sctx.must_lookup_type_record(vec![superdb::Field::new("x", typ.clone())]);
        let out = cast_vec(&rctx, &rec, &to_rec);
        for (k, &i) in rec_index.iter().enumerate() {
            let v = to_value(&out, k as u32).unwrap();
            let superdb::Value::Record(fields) = &v else {
                // An error.
                continue;
            };
            let val = &vals[i];
            let vt = val.typ(sctx);
            if *vt.under() == Type::NULL || *vt.under() == Type::NONE {
                // These cast differently inside a union.
                continue;
            }
            let field = format_value(&fields[0].1);
            assert_eq!(expected[i], field, "cast({{x:{}}}, <{{x:{s}}}>)", values[i]);
        }
    }
}

#[test]
fn primitives() {
    assert_eq!(to1(r#""12""#, "int8"), "12::int8");
    assert_eq!(
        to1(r#""128""#, "int8"),
        r#"error({message:"cannot cast to int8",on:"128"})"#
    );
    assert_eq!(
        to1("-1", "uint64"),
        r#"error({message:"cannot cast to uint64",on:-1})"#
    );
    assert_eq!(
        to1("300::uint16", "uint8"),
        r#"error({message:"cannot cast to uint8",on:300::uint16})"#
    );
    assert_eq!(to1("1.5", "int64"), "1");
    assert_eq!(to1("true", "float32"), "1.::float32");
    assert_eq!(to1("3.14159", "float16"), "3.140625::float16");
    assert_eq!(to1(r#""1h30m""#, "duration"), "1h30m");
    assert_eq!(to1(r#""1.5""#, "duration"), "1ns");
    assert_eq!(to1(r#""2006-01-02""#, "timestamp"), "2006-01-02T00:00:00Z");
    assert_eq!(to1("1e9", "timestamp"), "1970-01-01T00:00:01Z");
    assert_eq!(to1("1.5::float32", "string"), r#""1.5""#);
    assert_eq!(to1("1h", "string"), r#""1h""#);
    assert_eq!(to1("0x6869", "string"), r#""hi""#);
    assert_eq!(
        to1("0xff", "string"),
        r#"error({message:"cannot cast to string: invalid UTF-8",on:0xff})"#
    );
    assert_eq!(to1(r#""e2"::enum(e1,e2)"#, "string"), r#""e2""#);
    assert_eq!(to1("{a:1}", "string"), r#""{a:1}""#);
    assert_eq!(
        to1(r#""yes""#, "bool"),
        r#"error({message:"cannot cast to bool",on:"yes"})"#
    );
    assert_eq!(to1(r#""T""#, "bool"), "true");
    assert_eq!(to1(r#""1.2.3.4""#, "ip"), "1.2.3.4");
    assert_eq!(to1(r#""1.2.3.4/8""#, "net"), "1.0.0.0/8");
    assert_eq!(to1(r#""<{a:int64}>""#, "type"), "<{a:int64}>");
    assert_eq!(
        to1(r#""01a11990-01e2-7cb4-a33f-d3f97191b61a""#, "uuid"),
        "01a11990-01e2-7cb4-a33f-d3f97191b61a"
    );
    assert_eq!(to1(r#""x""#, "bytes"), "0x78");
}

/// Go bugs fixed in Rust: Go converts NaN and floats just past the range
/// of a 64-bit integer with the platform's conversion.
#[test]
fn float_overflow() {
    assert_eq!(
        to1("NaN", "int64"),
        r#"error({message:"cannot cast to int64",on:NaN})"#
    );
    assert_eq!(
        to1("9223372036854775808.", "int64"),
        r#"error({message:"cannot cast to int64",on:9.223372036854776e+18})"#
    );
    assert_eq!(to1("9223372036854774784.", "int64"), "9223372036854774784");
    assert_eq!(
        to1("-9223372036854775808.", "int64"),
        "-9223372036854775808"
    );
    assert_eq!(
        to1("18446744073709551616.", "uint64"),
        r#"error({message:"cannot cast to uint64",on:1.8446744073709552e+19})"#
    );
    assert_eq!(to1("255.", "uint8"), "255::uint8");
    assert_eq!(
        to1("-0.5", "uint8"),
        r#"error({message:"cannot cast to uint8",on:-0.5})"#
    );
    assert_eq!(
        to1(r#""1e19""#, "duration"),
        r#"error({message:"cannot cast to duration",on:"1e19"})"#
    );
    assert_eq!(
        to1(r#""300y""#, "duration"),
        r#"error({message:"cannot cast to duration",on:"300y"})"#
    );
}

#[test]
fn nulls_errors_and_mismatches() {
    assert_eq!(to1("null", "int64"), "null::(int64|null)");
    assert_eq!(cast1("null", "{a:int64}"), "null::(null|{a:int64})");
    assert_eq!(to1(r#"error("bad")"#, "int64"), r#"error("bad")"#);
    assert_eq!(
        cast1("missing", "int64"),
        r#"error("cannot cast missing (consider ??)")"#
    );
    assert_eq!(cast1("none", "int64"), "none::int64");
    // There is no option(missing), so this is an error, as in Go since
    // superdb/super#7817.
    assert_eq!(
        cast1("none", "missing"),
        r#"error({message:"cannot cast to missing",on:none})"#
    );
    assert_eq!(
        to1("[1,2]", "int64"),
        r#"error({message:"cannot cast to int64",on:[1,2]})"#
    );
    assert_eq!(
        cast1("1", "{a:int64}"),
        r#"error({message:"cannot cast to {a:int64}",on:1})"#
    );
    assert_eq!(
        cast1(r#""x""#, "enum(a,b)"),
        r#"error({message:"no such symbol in enum(a,b)",on:"x"})"#
    );
    assert_eq!(
        cast1("1", "decimal(10,2)"),
        r#"error({message:"cannot cast to decimal(10,2): type not yet implemented",on:1})"#
    );
}

#[test]
fn complex() {
    assert_eq!(cast1(r#"{a:"1",b:2}"#, "{a:int64}"), "{a:1}");
    assert_eq!(
        cast1("{b:2}", "{a:int64}"),
        r#"{a:error("no such field a")}"#
    );
    assert_eq!(cast1("{b:2}", "{a:option(int64)}"), "{a?:none::int64}");
    assert_eq!(cast1(r#"[1,"2"]"#, "[int64]"), "[1,2]");
    assert_eq!(
        cast1(r#"[1,"x"]"#, "[int64]"),
        r#"[1,error({message:"cannot cast to int64",on:"x"})]"#
    );
    assert_eq!(cast1(r#"[2,1,"1"]"#, "set[int64]"), "set[1,2]");
    assert_eq!(
        cast1(r#"map{"b":1,"a":2}"#, "map{string:string}"),
        r#"map{"a":"2","b":"1"}"#
    );
    assert_eq!(
        cast1("{a:1,b:2}", "map{string:int64}"),
        r#"map{"a":1,"b":2}"#
    );
    assert_eq!(cast1(r#"map{"a":1,"c":2}"#, "{a:int64}"), "{a:1}");
    assert_eq!(cast1("1", "int64|string"), "1::(int64|string)");
    assert_eq!(cast1(r#""1""#, "int64|missing"), "1::(int64|missing)");
    assert_eq!(
        cast1("1.5", "int64|string"),
        r#"error({message:"cannot cast to int64|string",on:1.5})"#
    );
    assert_eq!(cast1("1", "option(int64)"), "some(1)");

    assert_eq!(cast1("1", "error(string)"), r#"error("1")"#);
    assert_eq!(cast1("1", "super(all)"), "1");
}

#[test]
fn unions_in_input() {
    let rctx = rctx();
    let sctx = &rctx.sctx;
    let vals: Vec<_> = [
        r#"1::(int64|string)"#,
        r#""2"::(int64|string)"#,
        r#""x"::(int64|string)"#,
    ]
    .iter()
    .map(|s| parse_value(sctx, s).unwrap())
    .collect();
    let mut b = DynamicValueBuilder::new();
    for v in &vals {
        b.write_value(sctx, v);
    }
    let vec = b.build(sctx);
    let out = cast_vec(&rctx, &vec, &Type::INT64);
    assert_eq!(
        format_all(&out),
        [
            "1",
            "2",
            r#"error({message:"cannot cast to int64",on:"x"})"#
        ]
    );
}

#[test]
fn empty_and_shapes() {
    let rctx = rctx();
    let sctx = &rctx.sctx;
    let empty: Any = superdb_vector::Empty::new(Type::STRING).into();
    assert_eq!(to(&rctx, &empty, &Type::INT64).len(), 0);
    assert_eq!(cast(&rctx, &empty, &Type::INT64).len(), 0);
    // A dict of "1", "x" and "1".
    let strs = superdb_vector::from_values(
        sctx,
        &[
            parse_value(sctx, r#""1""#).unwrap(),
            parse_value(sctx, r#""x""#).unwrap(),
        ],
    )
    .unwrap();
    let dict: Any = Dict::new(strs.clone(), vec![0, 1, 0], vec![2, 1]).into();
    assert_eq!(
        format_all(&to(&rctx, &dict, &Type::INT64)),
        [
            "1",
            r#"error({message:"cannot cast to int64",on:"x"})"#,
            "1"
        ]
    );
    let view = pick(&strs, &[1, 0]);
    assert_eq!(
        format_all(&to(&rctx, &view, &Type::INT64)),
        [r#"error({message:"cannot cast to int64",on:"x"})"#, "1"]
    );
    let c: Any = Const::new(singleton(&rctx, r#""7""#), 2).into();
    let out = to(&rctx, &c, &Type::INT8);
    assert!(matches!(out, Any::Const(_)));
    assert_eq!(format_all(&out), ["7::int8", "7::int8"]);
    // A view of IPs (Go ignores the view's index).
    let ips = superdb_vector::from_values(
        sctx,
        &[
            parse_value(sctx, "1.1.1.1").unwrap(),
            parse_value(sctx, "2.2.2.2").unwrap(),
        ],
    )
    .unwrap();
    let view = pick(&ips, &[1, 1]);
    assert_eq!(
        format_all(&to(&rctx, &view, &Type::IP)),
        ["2.2.2.2", "2.2.2.2"]
    );
}

#[test]
fn named() {
    let rctx = rctx();
    let out = cast_to_named(&rctx, &singleton(&rctx, "1"), "foo");
    assert_eq!(format_all(&out), ["1::foo"]);
    let out = cast_to_named(&rctx, &singleton(&rctx, r#"error("e")"#), "foo");
    assert_eq!(format_all(&out), [r#"error("e")"#]);
    // A name can't be a primitive type's.
    let out = cast_to_named(&rctx, &singleton(&rctx, "1"), "int64");
    assert_eq!(out.kind(), Kind::Error);
}

#[test]
fn type_predicates() {
    let rctx = rctx();
    let sctx = &rctx.sctx;
    let t = |s: &str| parse_type(sctx, s).unwrap();
    let named = sctx
        .lookup_type_named("n", &t("{a:error(string)}"))
        .unwrap();
    assert!(super::has_error(&named));
    assert!(super::has_error(&t("[int64|error(string)]")));
    assert!(!super::has_error(&t("{a:[int64],b:map{string:int64}}")));
    assert!(super::admits_null(&t("int64|null")));
    assert!(super::admits_null(&t("null")));
    assert!(!super::admits_null(&t("int64|string")));
}

/// HasError stops at a named type it has seen, so it ends on a recursive
/// type (Go recurses forever; see DIVERGENCES.md).  Run on a thread with
/// a timeout so that a regression fails rather than hangs the tests.
#[test]
fn has_error_recursive_type() {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let sctx = superdb::Context::new();
        // list={a:int64,next:list|null}
        let (named, patch) = sctx.declare_type_named("list").unwrap();
        let list = Type::Named(named);
        let next = sctx.must_lookup_type_union(&[list.clone(), Type::NULL]);
        let rec = sctx
            .lookup_type_record(vec![
                superdb::Field::new("a", Type::INT64),
                superdb::Field::new("next", next),
            ])
            .unwrap();
        sctx.bind_type_named(patch.unwrap(), &rec).unwrap();
        let arr = sctx.lookup_type_array(&list);
        let err = sctx.lookup_type_error(&Type::STRING);
        let with_err = sctx.must_lookup_type_union(&[arr.clone(), err]);
        let _ = tx.send((super::has_error(&arr), super::has_error(&with_err)));
    });
    let got = rx.recv_timeout(std::time::Duration::from_secs(10));
    assert_eq!(got, Ok((false, true)));
}

/// With the strict option, as for a table's type, a record, array, set
/// or map fits no member but one of a complex type, so it isn't taken
/// as a string (port/DIVERGENCES.md, "cast: best fit in a union").
#[test]
fn union_best_fit_strict() {
    let strict = super::Options {
        missing_to_null: false,
        strict: true,
    };
    let cases = [
        // The book's create-super-table example: the record has a field
        // the record member doesn't, and isn't a string.
        (
            "{a:1,b:2}",
            "{a:int64}|string",
            "error({message:\"cannot cast to string|{a:int64}\",on:{a:1,b:2}})",
        ),
        (
            "[1]",
            "string|ip",
            "error({message:\"cannot cast to string|ip\",on:[1]})",
        ),
        (
            "map{1:2}",
            "string|ip",
            "error({message:\"cannot cast to string|ip\",on:map{1:2}})",
        ),
        // A record that fits the record member, and primitives, still fit.
        ("{a:\"1\"}", "{a:int64}|string", "{a:1}::(string|{a:int64})"),
        ("\"5\"", "int64|ip", "5::(int64|ip)"),
        ("5", "ip|string", "\"5\"::(string|ip)"),
        ("5", "int32|string", "5::int32::(int32|string)"),
        (
            "true",
            "int32|string",
            "error({message:\"cannot cast to int32|string\",on:true})",
        ),
    ];
    for (val, typ, want) in cases {
        let rctx = rctx();
        let t = parse_type(&rctx.sctx, typ).unwrap();
        let got = super::cast_with_options(&rctx, &singleton(&rctx, val), &t, strict);
        assert_eq!(format_at(&got, 0), want, "{val}::({typ}), strict");
    }
    // Without the strict option, [1] fits string.
    assert_eq!(cast1("[1]", "string|ip"), "\"[1]\"::(string|ip)");
}

/// A cast to a union type picks the member the value fits: the member
/// itself, or the one member to which the value's cast succeeds, or else
/// the best of several of the value's own kind (port/DIVERGENCES.md,
/// "cast: best fit in a union").
#[test]
fn union_best_fit() {
    let cases = [
        // A value of a member's type is that member.
        ("5", "int64|string", "5::(int64|string)"),
        ("\"5\"", "int64|string", "\"5\"::(int64|string)"),
        // Strings to the one member they parse as.
        ("\"5\"", "int64|ip", "5::(int64|ip)"),
        ("\"192.168.1.1\"", "int64|ip", "192.168.1.1::(int64|ip)"),
        ("\"10.0.0.0/8\"", "int64|net", "10.0.0.0/8::(int64|net)"),
        ("\"1s\"", "duration|ip", "1s::(duration|ip)"),
        ("\"true\"", "bool|ip", "true::(bool|ip)"),
        ("\"5.5\"", "int64|float64", "5.5::(int64|float64)"),
        (
            "\"2020-01-01\"",
            "timestamp|ip",
            "2020-01-01T00:00:00Z::(timestamp|ip)",
        ),
        // Numbers to the one member they're in range of, or to string.
        ("200", "int8|uint8", "200::uint8::(uint8|int8)"),
        ("-1", "int8|uint8", "-1::int8::(uint8|int8)"),
        ("300", "int8|string", "\"300\"::(int8|string)"),
        ("5", "ip|string", "\"5\"::(string|ip)"),
        ("1", "bool|ip", "true::(bool|ip)"),
        // A named member, and a member that's a named union.
        ("\"5\"", "port|ip", "5::port::(port|ip)"),
        ("\"5\"", "iu|ip", "\"5\"::iu::(iu|ip)"),
        ("0x31", "iu|ip", "\"1\"::iu::(iu|ip)"),
        // Several members of the inner union fit.
        ("5.", "iu|ip", "5::iu::(iu|ip)"),
        // A null member doesn't fit a string.
        ("\"5\"", "int64|ip|null", "5::(int64|ip|null)"),
        // A complex value that matches no member structurally.
        ("[1]", "string|ip", "\"[1]\"::(string|ip)"),
        // No member fits.
        (
            "\"x\"",
            "int64|ip",
            "error({message:\"cannot cast to int64|ip\",on:\"x\"})",
        ),
        (
            "\"300\"",
            "uint8|ip",
            "error({message:\"cannot cast to uint8|ip\",on:\"300\"})",
        ),
        // Several members fit an integer: an integer it's in range of,
        // then a float, and the first of those in type order.
        ("5", "int32|string", "5::int32::(int32|string)"),
        ("1", "int8|uint8", "1::uint8::(uint8|int8)"),
        (
            "300",
            "int8|int16|int32|string",
            "300::int16::(int8|int16|int32|string)",
        ),
        ("1", "int32|float64", "1::int32::(int32|float64)"),
        ("-1", "uint8|float64|string", "-1.::(uint8|float64|string)"),
        (
            "5",
            "duration|timestamp|float64",
            "5.::(duration|timestamp|float64)",
        ),
        ("5", "port|string", "5::port::(port|string)"),
        // Among floats, one that holds the integer exactly.
        (
            "16777216",
            "float32|float64|string",
            "16777216.::float32::(float32|float64|string)",
        ),
        (
            "16777217",
            "float32|float64|string",
            "16777217.::(float32|float64|string)",
        ),
        // Several fit a float: a float, one equal to it if there is one,
        // then an integer.
        ("1.5", "float32|bool", "1.5::float32::(float32|bool)"),
        (
            "1.5",
            "float32|int64|string",
            "1.5::float32::(int64|float32|string)",
        ),
        ("1.5", "float16|float32", "1.5::float16::(float16|float32)"),
        (
            "1.1",
            "float16|float32",
            "1.0996094::float16::(float16|float32)",
        ),
        (
            "0.5::float32",
            "float16|float64",
            "0.5::float16::(float16|float64)",
        ),
        (
            "1.1::float32",
            "float16|float64",
            "1.100000023841858::(float16|float64)",
        ),
        ("NaN", "float32|string", "NaN::float32::(float32|string)"),
        ("+Inf", "float32|string", "+Inf::float32::(float32|string)"),
        ("2.", "int64|string", "2::(int64|string)"),
        (
            "2.",
            "uint8|int64|float32",
            "2.::float32::(uint8|int64|float32)",
        ),
        // But only an integer equal to it.
        (
            "1.5",
            "int64|string",
            "error({message:\"cannot cast to int64|string\",on:1.5})",
        ),
        (
            "1.5",
            "iu|ip",
            "error({message:\"cannot cast to iu|ip\",on:1.5})",
        ),
        // Unless that's the only member it fits.
        ("1.5", "int64|ip", "1::(int64|ip)"),
        // A finite number isn't in the range of a float type that makes it
        // infinite.
        (
            "1e300",
            "float16|float32|int64|string",
            "error({message:\"cannot cast to int64|float16|float32|string\",on:1e+300})",
        ),
        (
            "100000",
            "float16|float32|string",
            "100000.::float32::(float16|float32|string)",
        ),
        (
            "100000",
            "float16|string",
            "error({message:\"cannot cast to float16|string\",on:100000})",
        ),
        ("1e10", "float16|int64", "10000000000::(int64|float16)"),
        // Unless that's the only member it fits.
        ("1e300", "float32|ip", "+Inf::float32::(float32|ip)"),
        // A member that's a union or option goes by the value inside.
        ("300", "small|int32", "300::int32::(small|int32)"),
        ("5", "small|string", "5::int8::small::(small|string)"),
        (
            "\"5\"",
            "int64|option(string)",
            "some(\"5\")::(int64|option(string))",
        ),
        (
            "5",
            "string|option(int32)",
            "some(5::int32)::(string|option(int32))",
        ),
        // No member that fits is of the value's own kind, durations and
        // times being kinds of their own.
        (
            "true",
            "int64|string",
            "error({message:\"cannot cast to int64|string\",on:true})",
        ),
        (
            "\"5\"",
            "int64|float64",
            "error({message:\"cannot cast to int64|float64\",on:\"5\"})",
        ),
        (
            "5",
            "bool|string",
            "error({message:\"cannot cast to bool|string\",on:5})",
        ),
        (
            "5",
            "duration|timestamp",
            "error({message:\"cannot cast to duration|timestamp\",on:5})",
        ),
        (
            "1s",
            "int64|float64",
            "error({message:\"cannot cast to int64|float64\",on:1s})",
        ),
        (
            "1s",
            "int64|timestamp|string",
            "error({message:\"cannot cast to int64|timestamp|string\",on:1s})",
        ),
        // A string whose cast to a timestamp isn't ported fits no
        // timestamp member, whose fit isn't known, and doesn't fail the
        // query; one that's a time fits.
        (
            "\"word1\"",
            "timestamp|ip",
            "error({message:\"cannot cast to timestamp|ip\",on:\"word1\"})",
        ),
        (
            "\"10.1.2.3\"",
            "timestamp|ip",
            "error({message:\"cannot cast to timestamp|ip\",on:\"10.1.2.3\"})",
        ),
        (
            "\"2020-01-01\"",
            "timestamp|ip",
            "2020-01-01T00:00:00Z::(timestamp|ip)",
        ),
        // A cast never fits an error member.
        (
            "\"5\"",
            "int64|ip|error({message:string,on:string})",
            "5::(int64|ip|error({message:string,on:string}))",
        ),
        (
            "\"x\"",
            "int64|ip|error({message:string,on:string})",
            "error({message:\"cannot cast to int64|ip|error({message:string,on:string})\",on:\"x\"})",
        ),
        (
            "\"x\"",
            "int64|error(string)",
            "error({message:\"cannot cast to int64|error(string)\",on:\"x\"})",
        ),
        (
            "5",
            "ip|error(int64)",
            "error({message:\"cannot cast to ip|error(int64)\",on:5})",
        ),
        // Unchanged: null, errors and a union of a type and null.
        ("null", "int64|ip", "null::(int64|ip|null)"),
        ("error(\"e\")", "int64|ip", "error(\"e\")"),
        ("\"5\"", "int64|null", "5::(int64|null)"),
        (
            "\"x\"",
            "int64|null",
            "error({message:\"cannot cast to int64\",on:\"x\"})",
        ),
    ];
    for (val, typ, want) in cases {
        let rctx = rctx();
        let sctx = &rctx.sctx;
        sctx.lookup_type_named("port", &Type::UINT16).unwrap();
        let iu = parse_type(sctx, "int64|string").unwrap();
        sctx.lookup_type_named("iu", &iu).unwrap();
        let small = parse_type(sctx, "int8|string").unwrap();
        sctx.lookup_type_named("small", &small).unwrap();
        let typ = parse_type(sctx, typ).unwrap();
        let got = format_at(&cast_vec(&rctx, &singleton(&rctx, val), &typ), 0);
        assert_eq!(got, want, "{val}::({typ})");
        assert!(rctx.check_unsupported().is_ok(), "{val}::({typ})");
    }
}

/// Casts to union types of values of mixed types in many vectors of
/// different lengths and mixes: each value's cast is the one expected,
/// and the same as when it's cast alone.
#[test]
fn union_best_fit_mixed_batches() {
    let values = [
        "\"5\"",
        "\"192.168.1.1\"",
        "\"x\"",
        "200",
        "\"2020-01-01\"",
        "\"word1\"",
        "\"1.2.3.4\"",
        "1.5",
        "null",
    ];
    let err = |t: &str, on: &str| format!("error({{message:\"cannot cast to {t}\",on:{on}}})");
    let cases: [(&str, [String; 9]); 5] = [
        // Integers, floats and strings each have members of their kind,
        // and the integers are of two members.
        (
            "int8|int32|float32|enum(x)",
            [
                err("int8|int32|float32|enum(x)", "\"5\""),
                err("int8|int32|float32|enum(x)", "\"192.168.1.1\""),
                "\"x\"::enum(x)::(int8|int32|float32|enum(x))".into(),
                "200::int32::(int8|int32|float32|enum(x))".into(),
                err("int8|int32|float32|enum(x)", "\"2020-01-01\""),
                err("int8|int32|float32|enum(x)", "\"word1\""),
                err("int8|int32|float32|enum(x)", "\"1.2.3.4\""),
                "1.5::float32::(int8|int32|float32|enum(x))".into(),
                "null::(int8|int32|float32|null|enum(x))".into(),
            ],
        ),
        (
            "int64|ip",
            [
                "5::(int64|ip)".into(),
                "192.168.1.1::(int64|ip)".into(),
                err("int64|ip", "\"x\""),
                "200::(int64|ip)".into(),
                err("int64|ip", "\"2020-01-01\""),
                err("int64|ip", "\"word1\""),
                "1.2.3.4::(int64|ip)".into(),
                "1::(int64|ip)".into(),
                "null::(int64|ip|null)".into(),
            ],
        ),
        // Strings whose cast to a timestamp isn't ported yet ("word1", and
        // the IPs, which Go's dateparse may take as times) are errors.
        (
            "timestamp|ip",
            [
                "1970-01-01T00:00:00.000000005Z::(timestamp|ip)".into(),
                err("timestamp|ip", "\"192.168.1.1\""),
                err("timestamp|ip", "\"x\""),
                "1970-01-01T00:00:00.0000002Z::(timestamp|ip)".into(),
                "2020-01-01T00:00:00Z::(timestamp|ip)".into(),
                err("timestamp|ip", "\"word1\""),
                err("timestamp|ip", "\"1.2.3.4\""),
                "1970-01-01T00:00:00.000000001Z::(timestamp|ip)".into(),
                "null::(timestamp|ip|null)".into(),
            ],
        ),
        // A cast never fits an error member.
        (
            "int64|ip|error(string)",
            [
                "5::(int64|ip|error(string))".into(),
                "192.168.1.1::(int64|ip|error(string))".into(),
                err("int64|ip|error(string)", "\"x\""),
                "200::(int64|ip|error(string))".into(),
                err("int64|ip|error(string)", "\"2020-01-01\""),
                err("int64|ip|error(string)", "\"word1\""),
                "1.2.3.4::(int64|ip|error(string))".into(),
                "1::(int64|ip|error(string))".into(),
                "null::(int64|ip|null|error(string))".into(),
            ],
        ),
        (
            "int8|uint8",
            [
                err("uint8|int8", "\"5\""),
                err("uint8|int8", "\"192.168.1.1\""),
                err("uint8|int8", "\"x\""),
                "200::uint8::(uint8|int8)".into(),
                err("uint8|int8", "\"2020-01-01\""),
                err("uint8|int8", "\"word1\""),
                err("uint8|int8", "\"1.2.3.4\""),
                err("uint8|int8", "1.5"),
                "null::(uint8|int8|null)".into(),
            ],
        ),
    ];
    let rctx = rctx();
    let sctx = &rctx.sctx;
    for (t, want) in &cases {
        let typ = parse_type(sctx, t).unwrap();
        for (v, want) in values.iter().zip(want) {
            let got = format_at(&cast_vec(&rctx, &singleton(&rctx, v), &typ), 0);
            assert_eq!(&got, want, "{v}::({t}) alone");
        }
        // Batches of different lengths, each starting at a different
        // value, so every batch mixes the types differently.
        for batch in 0..20usize {
            let n = 1 + batch * 7;
            let mut b = DynamicValueBuilder::new();
            let order: Vec<usize> = (0..n).map(|i| (i * 4 + batch) % values.len()).collect();
            for &k in &order {
                b.write_value(sctx, &parse_value(sctx, values[k]).unwrap());
            }
            let out = cast_vec(&rctx, &b.build(sctx), &typ);
            assert_eq!(out.len(), n as u32);
            for (i, &k) in order.iter().enumerate() {
                assert_eq!(format_at(&out, i as u32), want[k], "{}::({t})", values[k]);
            }
        }
    }
    assert!(
        rctx.check_unsupported().is_ok(),
        "a cast to a union refused as unsupported"
    );
}

/// A float goes in an integer member, when it fits several members and none
/// is a float, only if they're equal, whatever else is in its batch.
#[test]
fn union_best_fit_float_to_integer() {
    let ok = |v: &str| format!("{v}::(int64|string)");
    let err = |v: &str| format!("error({{message:\"cannot cast to int64|string\",on:{v}}})");
    let cases = [
        ("2.", ok("2")),
        ("1.5", err("1.5")),
        ("-2.", ok("-2")),
        ("-1.5", err("-1.5")),
        ("0.", ok("0")),
        ("-0.", ok("0")),
        ("0.5", err("0.5")),
        ("5e-324", err("5e-324")),
        // Past 2^53, where every float is an integer.
        ("4503599627370495.5", err("4.5035996273704955e+15")),
        ("9007199254740994.", ok("9007199254740994")),
        // The limits of an int64.
        ("9223372036854774784.", ok("9223372036854774784")),
        ("-9223372036854775808.", ok("-9223372036854775808")),
        ("3.::float32", ok("3")),
        ("2.5::float16", err("2.5::float16")),
        ("7::int8", ok("7")),
        ("\"2.\"", ok("\"2.\"")),
        ("true", err("true")),
    ];
    // The first cases are the float64s.
    const FLOAT64S: usize = 12;
    let rctx = rctx();
    let sctx = &rctx.sctx;
    let typ = parse_type(sctx, "int64|string").unwrap();
    for (v, want) in &cases {
        assert_eq!(&cast1(v, "int64|string"), want, "{v} alone");
        let vec = Const::new(singleton(&rctx, v), 3).into();
        assert_eq!(
            &format_at(&cast_vec(&rctx, &vec, &typ), 2),
            want,
            "{v} const"
        );
    }
    // A float past the range, a NaN or an infinity fits only the string.
    for v in [
        "9223372036854775808.",
        "-1e+19",
        "1e+300",
        "NaN",
        "+Inf",
        "-Inf",
    ] {
        let got = cast1(v, "int64|string");
        assert!(
            got.starts_with('"') && got.ends_with("::(int64|string)"),
            "{got}"
        );
    }
    // The float64s, in one vector, and then everything.
    for n in [FLOAT64S, cases.len()] {
        for start in 0..n {
            let mut b = DynamicValueBuilder::new();
            let order: Vec<usize> = (0..3 * n).map(|i| (i + start) % n).collect();
            for &k in &order {
                b.write_value(sctx, &parse_value(sctx, cases[k].0).unwrap());
            }
            let got = cast_vec(&rctx, &b.build(sctx), &typ);
            for (i, &k) in order.iter().enumerate() {
                assert_eq!(format_at(&got, i as u32), cases[k].1, "{}", cases[k].0);
            }
        }
    }
}

/// An option goes in a member by the value inside it, but only in one that
/// keeps it an option.  (Its cast to string is the text of the option.)
#[test]
fn union_best_fit_options() {
    const NAMES: [(&str, &str); 6] = [
        ("small", "int8|string"),
        ("nopt", "option(int32)"),
        // The depth of a member doesn't matter.
        ("one", "option(int32)|bytes"),
        ("two", "one|bool"),
        ("three", "two|ip"),
        ("deep", "three|net"),
    ];
    let types = [
        "option(int32|bool)|string",
        "option(int32)|string",
        "option(float32)|option(int32)",
        "option(small)|string",
        "nopt|string",
        "deep|string",
        "option(int64|bytes)|string",
    ];
    // The value and its cast to each type, or "" if it's an error.
    let cases: [(&str, [&str; 7]); 7] = [
        (
            "some(1)",
            [
                "some(1::int32::(int32|bool))",
                "some(1::int32)",
                "some(1::int32)",
                "some(1::int8::small)",
                "some(1)::nopt",
                "some(1::int32)::one::two::three::deep",
                "some(1::(int64|bytes))",
            ],
        ),
        (
            "some(1.5)",
            [
                "\"some(1.5)\"",
                "",
                "some(1.5::float32)",
                "\"some(1.5)\"",
                "",
                "",
                "",
            ],
        ),
        (
            "some(2.)",
            [
                "some(2::int32::(int32|bool))",
                "some(2::int32)",
                "some(2.::float32)",
                "some(2::int8::small)",
                "some(2)::nopt",
                "some(2::int32)::one::two::three::deep",
                "some(2::(int64|bytes))",
            ],
        ),
        // The string member would hold the text of the option.
        (
            "some(\"5\")",
            [
                "",
                "",
                "",
                "some(\"5\"::small)",
                "",
                "",
                "\"some(\\\"5\\\")\"",
            ],
        ),
        (
            "some(1::(int64|string))",
            [
                "some(1::int32::(int32|bool))",
                "some(1::int32)",
                "some(1::int32)",
                "some(1::int8::small)",
                "some(1)::nopt",
                "some(1::int32)::one::two::three::deep",
                "some(1::(int64|bytes))",
            ],
        ),
        // Not options.
        (
            "1",
            [
                "some(1::int32::(int32|bool))",
                "some(1::int32)",
                "some(1::int32)",
                "some(1::int8::small)",
                "some(1)::nopt",
                "some(1::int32)::one::two::three::deep",
                "some(1::(int64|bytes))",
            ],
        ),
        (
            "\"x\"",
            ["\"x\"", "\"x\"", "", "\"x\"", "\"x\"", "\"x\"", "\"x\""],
        ),
    ];
    let rctx = rctx();
    let sctx = &rctx.sctx;
    for (name, typ) in NAMES {
        let typ = parse_type(sctx, typ).unwrap();
        sctx.lookup_type_named(name, &typ).unwrap();
    }
    let value = |v: &str| singleton(&rctx, v);
    for (t, typ) in types.iter().enumerate() {
        let typ = parse_type(sctx, typ).unwrap();
        let alone: Vec<String> = cases
            .iter()
            .map(|(v, _)| format_at(&cast_vec(&rctx, &value(v), &typ), 0))
            .collect();
        for ((v, want), got) in cases.iter().zip(&alone) {
            if want[t].is_empty() {
                assert!(got.starts_with("error("), "{v}::({typ}): {got}");
                continue;
            }
            assert_eq!(
                got.split("::(").next(),
                want[t].split("::(").next(),
                "{v}::({typ})"
            );
        }
        // In batches, which mix the types.
        for start in 0..cases.len() {
            let mut b = DynamicValueBuilder::new();
            let order: Vec<usize> = (0..20).map(|i| (i * 3 + start) % cases.len()).collect();
            for &k in &order {
                b.write_value(sctx, &parse_value(sctx, cases[k].0).unwrap());
            }
            let got = cast_vec(&rctx, &b.build(sctx), &typ);
            for (i, &k) in order.iter().enumerate() {
                assert_eq!(
                    format_at(&got, i as u32),
                    alone[k],
                    "{}::({typ})",
                    cases[k].0
                );
            }
        }
        // An option of a constant.
        let one = Const::new(value("1"), 3).into();
        let some = OptionVec::new_some(sctx.lookup_type_option(&Type::INT64), one).into();
        assert_eq!(
            format_at(&cast_vec(&rctx, &some, &typ), 2),
            alone[0],
            "constant::({typ})"
        );
    }
    // A record's fields, with a none, which goes in the first option.
    let typ = "{o:option(int32|bool)|string}";
    assert_eq!(
        cast1("{o?:1}", typ),
        "{o:some(1::int32::(int32|bool))::(string|option(int32|bool))}"
    );
    assert_eq!(
        cast1("{o?:none::int64}", "{o:option(int32)|string}"),
        "{o:none::int32::(string|option(int32))}"
    );
    assert_eq!(
        cast1(
            "{o?:none::int64}",
            "{o:option(int32)|option(string)|string}"
        ),
        "{o:none::int32::(string|option(int32)|option(string))}"
    );
}

/// A member that holds a value with its own type comes before others of its
/// kind, however deep the value is in it.
#[test]
fn union_best_fit_own_type() {
    let rctx = rctx();
    let sctx = &rctx.sctx;
    for (name, typ) in [
        ("port", "uint16"),
        ("small", "int8|string"),
        ("big", "int64|string"),
    ] {
        let typ = parse_type(sctx, typ).unwrap();
        sctx.lookup_type_named(name, &typ).unwrap();
    }
    for (val, typ, want) in [
        (
            "some(7)",
            "option(int8|bool)|option(int64|null)",
            "some(7::(int64|null))",
        ),
        ("1", "option(int8)|option(int64)", "some(1)"),
        ("1", "int8|option(int64)", "some(1)"),
        ("1", "small|big", "1::big"),
        ("some(1)", "option(small)|option(big)", "some(1::big)"),
        ("300", "option(uint16)|option(big)", "some(300::big)"),
        (
            "1.5::float32",
            "option(float16)|option(float32)",
            "some(1.5::float32)",
        ),
        ("7::port", "option(uint8)|option(uint16)", "some(7::uint16)"),
        ("7::port", "option(uint16)|option(port)", "some(7::port)"),
        ("7::uint16", "option(uint8)|option(port)", "some(7::port)"),
        ("true", "option(int8)|option(bool)", "some(true)"),
        // A none holds no value of any type.
        (
            "none::int64",
            "option(int8|bool)|option(int64|null)",
            "none::(int8|bool)",
        ),
    ] {
        let to = parse_type(sctx, typ).unwrap();
        let member = parse_value(sctx, want).unwrap();
        let mut b = DynamicValueBuilder::new();
        b.write_value(sctx, &member);
        let want = cast_vec(&rctx, &b.build(sctx), &to);
        let mut b = DynamicValueBuilder::new();
        b.write_value(sctx, &parse_value(sctx, val).unwrap());
        let got = cast_vec(&rctx, &b.build(sctx), &to);
        assert_eq!(format_at(&got, 0), format_at(&want, 0), "{val}::({typ})");
    }
}

/// Every pair of casts of a constant gives what it does for the same value
/// in a flat vector.
#[test]
fn casts_of_constants() {
    const VALUES: &[&str] = &[
        "7",
        "300::int16",
        "1.5",
        "2.",
        "\"5\"",
        "\"x\"",
        "true",
        "1.2.3.4",
        "1s",
        "null",
        "none::int64",
        "some(7)",
        "some(\"5\")",
        "7::port",
        "7::(int64|string)",
        "7::int8::small",
        "{a:7}",
        "{a:some(\"5\")}",
        "[7,\"5\"]",
        "set[1,2]",
        "map{\"a\":7}",
        "error(\"x\")",
    ];
    const TYPES: &[&str] = &[
        "int8",
        "int64",
        "uint16",
        "float32",
        "float64",
        "string",
        "bool",
        "bytes",
        "ip",
        "duration",
        "port",
        "small",
        "nested",
        "option(int64)",
        "option(small)",
        "int32|string",
        "int32|ip",
        "float32|string",
        "option(int8)|option(int64)",
        "small|duration",
        "{a:int32|string}",
        "{a:float64}|string",
        "[int32|string]",
        "[float64]",
        "set[int8]",
        "map{string:int32|string}",
        "map{string:float64}",
        "error(string)",
    ];
    let rctx = rctx();
    let sctx = &rctx.sctx;
    for (name, typ) in [
        ("port", "uint16"),
        ("small", "int8|string"),
        ("nested", "small|bool"),
    ] {
        let typ = parse_type(sctx, typ).unwrap();
        sctx.lookup_type_named(name, &typ).unwrap();
    }
    let types: Vec<Type> = TYPES.iter().map(|t| parse_type(sctx, t).unwrap()).collect();
    for v in VALUES {
        let one = singleton(&rctx, v);
        // A literal's constant may be of a complex type, but a cast makes
        // none.
        let primitive = one.typ().id() < superdb::FIRST_COMPLEX_ID;
        let check = |vec: &Any| {
            if primitive {
                check_consts(vec);
            }
        };
        let flat = {
            let val = parse_value(sctx, v).unwrap();
            let mut b = new_value_builder(&val.typ(sctx));
            for _ in 0..3 {
                b.write(&encode_value(&val));
            }
            b.build(sctx)
        };
        let constant: Any = Const::new(one, 3).into();
        for (a, first) in TYPES.iter().zip(&types) {
            let constant = cast_vec(&rctx, &constant, first);
            let flat = cast_vec(&rctx, &flat, first);
            check(&constant);
            assert_eq!(format_all(&constant), format_all(&flat), "{v}::({a})");
            for (b, second) in TYPES.iter().zip(&types) {
                let constant = cast_vec(&rctx, &constant, second);
                check(&constant);
                assert_eq!(
                    format_all(&constant),
                    format_all(&cast_vec(&rctx, &flat, second)),
                    "{v}::({a})::({b})"
                );
            }
        }
    }
}

/// The tag of the member of a union of `types` that a cast of `val` picks,
/// by a plain statement of the rule: the value's own type; then the one
/// member its cast succeeds for; then, of several, one of the value's own
/// type, first by name, inside an option; then the first integer for an
/// integer, or else the first float equal to it, or else the first float
/// (and, for a float, floats and then the first integer equal to it), never
/// an infinity for a finite number.  A value in an option goes only in an
/// option.
fn best_fit_rule(rctx: &Context, val: &str, types: &[Type]) -> Option<usize> {
    /// Whether a number is an integer, and its value as a float and as an
    /// integer.
    fn number(typ: &Type, val: &str) -> Option<(bool, f64, i128)> {
        let val = val
            .strip_prefix("some(")
            .unwrap_or(val)
            .trim_end_matches(')');
        let digits = val.split("::").next().unwrap();
        let mut f: f64 = digits.replace("+Inf", "inf").parse().ok()?;
        if [Type::FLOAT16, Type::FLOAT32].contains(typ) {
            // The shortest digits that give the float32.
            f = f64::from(f as f32);
        }
        let int = ![Type::FLOAT16, Type::FLOAT32, Type::FLOAT64].contains(typ);
        Some((int, f, digits.parse().unwrap_or(f as i128)))
    }
    /// The type inside an option, or else the type.
    fn inside(typ: &Type) -> &Type {
        match typ.under() {
            Type::Option(inner) => inner.under(),
            t => t,
        }
    }
    let is_time = |t: &Type| [Type::DURATION, Type::TIMESTAMP].contains(t);
    let vec = singleton(rctx, val);
    let from = vec.typ();
    if let Some(tag) = types.iter().position(|t| *t == from) {
        return Some(tag);
    }
    if let Some(tag) = types.iter().position(|t| t.under() == from.under()) {
        return Some(tag);
    }
    let mut casts: Vec<(usize, String)> = types
        .iter()
        .enumerate()
        .map(|(tag, t)| (tag, format_at(&cast_vec(rctx, &vec, t.under()), 0)))
        .filter(|(_, cast)| !cast.starts_with("error"))
        .collect();
    if let [(tag, _)] = casts[..] {
        return Some(tag);
    }
    if from.is_option_type() {
        // Only an option keeps the value inside.
        casts.retain(|(tag, _)| types[*tag].is_option_type());
    }
    // The type inside an option with its name.
    let named = |t: &Type| match t.under() {
        Type::Option(inner) => (**inner).clone(),
        _ => t.clone(),
    };
    let by_name = casts
        .iter()
        .find(|(tag, _)| named(&types[*tag]) == named(&from));
    let from = inside(&from);
    let same = by_name.or(casts.iter().find(|(tag, _)| inside(&types[*tag]) == from));
    if let Some((tag, _)) = same {
        return Some(*tag);
    }
    let num = |t: &Type, s: &str| if is_time(t) { None } else { number(t, s) };
    let (from_int, f, i) = num(from, val)?;
    let nums: Vec<(usize, bool, f64, i128)> = casts
        .iter()
        .filter(|(tag, _)| {
            let t = inside(&types[*tag]);
            t.id() <= Type::FLOAT64.id() && !is_time(t)
        })
        .filter_map(|(tag, cast)| {
            let (int, f, i) = number(inside(&types[*tag]), cast)?;
            Some((*tag, int, f, i))
        })
        .filter(|n| f.is_infinite() || !n.2.is_infinite())
        .collect();
    let int = nums
        .iter()
        .find(|n| n.1 && (from_int || n.2 == f))
        .map(|n| n.0);
    let exact = nums
        .iter()
        .find(|n| {
            !n.1 && if from_int {
                n.3 == i
            } else {
                n.2 == f || f.is_nan()
            }
        })
        .map(|n| n.0);
    let float = exact.or(nums.iter().find(|n| !n.1).map(|n| n.0));
    if from_int {
        int.or(float)
    } else {
        float.or(int)
    }
}

/// Casts of numbers to random unions, in batches, checked against
/// [`best_fit_rule`].
#[test]
fn union_best_fit_random() {
    const VALUES: &[&str] = &[
        "0",
        "1",
        "-1",
        "100",
        "200",
        "-129",
        "300",
        "40000",
        "65505",
        "100000",
        "-40000",
        "16777217",
        "3000000000",
        "9007199254740993",
        "9223372036854775807",
        "5::uint8",
        "200::uint8",
        "7::int16",
        "18446744073709551615::uint64",
        "0.",
        "-0.",
        "2.",
        "-2.",
        "9007199254740994.",
        "9223372036854774784.",
        "9223372036854775808.",
        "-9223372036854775808.",
        "18446744073709551616.",
        "2.::float32",
        "-Inf",
        "1.5",
        "1.1",
        "-2.5",
        "300.",
        "100000.5",
        "1e+10",
        "1e+300",
        "NaN",
        "+Inf",
        "1.5::float32",
        "0.1::float32",
        "2.5::float16",
        "1s",
        "1970-01-01T00:00:01Z",
        "true",
        "some(1)",
        "some(300)",
        "some(16777217)",
        "some(2.)",
        "some(1.5)",
        "some(1e+300)",
        "some(\"5\")",
        "some(\"x\")",
        "some(true)",
        "some(1s)",
        "7::port",
        "some(7::port)",
        "some(1.5::float32)",
    ];
    const MEMBERS: &[&str] = &[
        "uint8",
        "uint16",
        "uint32",
        "uint64",
        "int8",
        "int16",
        "int32",
        "int64",
        "duration",
        "timestamp",
        "float16",
        "float32",
        "float64",
        "bool",
        "bytes",
        "string",
        "ip",
        "port",
        "real",
        "option(int8)",
        "option(int32)",
        "option(int64)",
        "option(uint16)",
        "option(port)",
        "option(float32)",
        "option(float64)",
        "option(string)",
        "option(bool)",
        "option(duration)",
    ];
    let mut seed = 1u64;
    let mut random = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    for _ in 0..superdb_testutil::scaled(300, 3000) {
        let rctx = rctx();
        let sctx = &rctx.sctx;
        sctx.lookup_type_named("port", &Type::UINT16).unwrap();
        sctx.lookup_type_named("real", &Type::FLOAT32).unwrap();
        let members: Vec<Type> = (0..2 + random(5))
            .map(|_| parse_type(sctx, MEMBERS[random(MEMBERS.len())]).unwrap())
            .collect();
        let typ = sctx.must_lookup_type_union(&superdb::unique_types(members));
        let Type::Union(u) = &typ else {
            continue;
        };
        let types: Vec<Type> = u.iter().cloned().collect();
        let vals: Vec<&str> = (0..1 + random(40))
            .map(|_| VALUES[random(VALUES.len())])
            .collect();
        let mut b = DynamicValueBuilder::new();
        for v in &vals {
            b.write_value(sctx, &parse_value(sctx, v).unwrap());
        }
        let got = cast_vec(&rctx, &b.build(sctx), &typ);
        for (i, v) in vals.iter().enumerate() {
            let want = match best_fit_rule(&rctx, v, &types) {
                Some(tag) => {
                    let member = cast_vec(&rctx, &singleton(&rctx, v), &types[tag]);
                    format_at(&cast_vec(&rctx, &member, &typ), 0)
                }
                None => {
                    let on = format_at(&singleton(&rctx, v), 0);
                    let on = match on.strip_prefix("some(").and_then(|s| s.strip_suffix(')')) {
                        Some(inner) => format!("on?:{inner}"),
                        None => format!("on:{on}"),
                    };
                    let typ = superdb::sup::format_type(&typ);
                    format!("error({{message:\"cannot cast to {typ}\",{on}}})")
                }
            };
            assert_eq!(format_at(&got, i as u32), want, "{v}::({typ})");
        }
    }
}

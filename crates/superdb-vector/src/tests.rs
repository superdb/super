//! Unit tests of the crate as a whole: building each kind of vector,
//! reading values back out, and converting to and from `superdb` values.
//! (Go has no tests of these; the ztests reach them through the runtime.)

use std::net::IpAddr;
use std::sync::Arc;

use superdb::Value;

use crate::types::{Context, Field, Type, encode_value};
use crate::*;

/// The context of the types of the test values, which are translated into
/// the context of each vector.
fn tx() -> &'static Context {
    static TX: std::sync::OnceLock<Context> = std::sync::OnceLock::new();
    TX.get_or_init(Context::new)
}

fn sup(v: &Value) -> String {
    superdb::sup::format_value(v)
}

fn sups(vec: &Any) -> Vec<String> {
    to_values(vec).unwrap().iter().map(sup).collect()
}

/// Returns the type and body of each value, which is how vectors and values
/// are compared (sets and maps are normalized in both).
fn encoded(values: &[Value]) -> Vec<(Type, Vec<u8>)> {
    values
        .iter()
        .map(|v| (v.typ(tx()), encode_value(v)))
        .collect()
}

fn vec_encoded(vec: &Any) -> Vec<(Type, Vec<u8>)> {
    let mut b = scode::Builder::new();
    (0..vec.len())
        .map(|slot| {
            let (t, body) = value_at(&mut b, vec, slot);
            (t, body.to_vec())
        })
        .collect()
}

/// Returns a named type in a context of its own, since tests bind a name
/// to different types.
fn named(name: &str, t: Type) -> (Type, Arc<superdb::NamedType>) {
    let t = Context::new().lookup_type_named(name, &t).unwrap();
    match &t {
        Type::Named(n) => (t.clone(), n.clone()),
        _ => unreachable!(),
    }
}

fn rec(fields: &[(&str, Value)]) -> Value {
    Value::record(fields.iter().map(|(n, v)| (*n, v.clone())))
}

fn ints(vals: &[i64]) -> Any {
    Int::new(Type::INT64, vals.to_vec()).into()
}

fn strings(vals: &[&str]) -> Any {
    let mut s = StringVec::new_empty(0);
    for v in vals {
        s.append(v);
    }
    s.into()
}

/// Groups of values of one type, with the vector kind and Go type they
/// build.
fn corpus() -> Vec<(Kind, &'static str, Vec<Value>)> {
    let (port, port_named) = named("port", Type::UINT16);
    let _ = port;
    let ip4: IpAddr = "10.0.0.1".parse().unwrap();
    let ip6: IpAddr = "fe80::1".parse().unwrap();
    let int_str = tx().must_lookup_type_union(&[Type::INT64, Type::STRING]);
    let three = tx().must_lookup_type_union(&[Type::INT64, Type::STRING, Type::BOOL]);
    let rec_t = tx().must_lookup_type_record(vec![Field::new("a", Type::INT64)]);
    let enum_t = tx().lookup_type_enum(vec!["red".to_string(), "green".to_string()]);
    vec![
        (Kind::Int, "Int", vec![Value::Int8(-3), Value::Int8(4)]),
        (Kind::Int, "Int", vec![Value::Int16(-300), Value::Int16(0)]),
        (
            Kind::Int,
            "Int",
            vec![Value::Int32(1 << 20), Value::Int32(-1)],
        ),
        (
            Kind::Int,
            "Int",
            vec![
                Value::Int64(i64::MIN),
                Value::Int64(0),
                Value::Int64(i64::MAX),
            ],
        ),
        (
            Kind::Int,
            "Int",
            vec![Value::Duration(-5), Value::Duration(1_000_000_000)],
        ),
        (
            Kind::Int,
            "Int",
            vec![
                Value::Timestamp(0),
                Value::Timestamp(1_700_000_000_000_000_000),
            ],
        ),
        (Kind::Uint, "Uint", vec![Value::Uint8(255), Value::Uint8(0)]),
        (Kind::Uint, "Uint", vec![Value::Uint16(65535)]),
        (Kind::Uint, "Uint", vec![Value::Uint32(7)]),
        (
            Kind::Uint,
            "Uint",
            vec![Value::Uint64(u64::MAX), Value::Uint64(1)],
        ),
        (
            Kind::Float,
            "Float",
            vec![Value::Float16(1.5), Value::Float16(-2.0)],
        ),
        (
            Kind::Float,
            "Float",
            vec![Value::Float32(0.25), Value::Float32(-1e10)],
        ),
        (
            Kind::Float,
            "Float",
            vec![Value::Float64(3.25), Value::Float64(f64::MIN_POSITIVE)],
        ),
        (
            Kind::Bool,
            "Bool",
            vec![Value::Bool(true), Value::Bool(false), Value::Bool(true)],
        ),
        (
            Kind::Bytes,
            "Bytes",
            vec![Value::Bytes(vec![]), Value::Bytes(vec![0, 1, 255])],
        ),
        (
            Kind::String,
            "String",
            vec![Value::String("".into()), Value::String("héllo".into())],
        ),
        (Kind::Ip, "IP", vec![Value::Ip(ip4), Value::Ip(ip6)]),
        (
            Kind::Net,
            "Net",
            vec![
                Value::Net("10.0.0.0".parse().unwrap(), 8),
                Value::Net("fe80::".parse().unwrap(), 64),
            ],
        ),
        (
            Kind::Uuid,
            "UUID",
            vec![Value::Uuid([7; 16]), Value::Uuid([0; 16])],
        ),
        (
            Kind::Type,
            "TypeValue",
            vec![
                Value::Type(Type::STRING),
                Value::Type(rec_t.clone()),
                Value::Type(tx().lookup_type_array(&rec_t)),
            ],
        ),
        (Kind::Null, "Null", vec![Value::Null, Value::Null]),
        (Kind::Missing, "Missing", vec![Value::Missing]),
        (Kind::None, "None", vec![Value::None, Value::None]),
        (
            Kind::Record,
            "Record",
            vec![
                rec(&[
                    ("a", Value::Int64(1)),
                    ("b", rec(&[("c", Value::String("x".into()))])),
                ]),
                rec(&[
                    ("a", Value::Int64(2)),
                    ("b", rec(&[("c", Value::String("y".into()))])),
                ]),
            ],
        ),
        (Kind::Record, "Record", vec![rec(&[]), rec(&[])]),
        (
            Kind::Array,
            "Array",
            vec![
                Value::Array(Type::INT64, vec![Value::Int64(1), Value::Int64(2)]),
                Value::Array(Type::INT64, vec![]),
                Value::Array(Type::INT64, vec![Value::Int64(3)]),
            ],
        ),
        (
            Kind::Array,
            "Array",
            vec![Value::Array(
                rec_t.clone(),
                vec![rec(&[("a", Value::Int64(9))])],
            )],
        ),
        (
            Kind::Set,
            "Set",
            vec![
                Value::Set(
                    Type::STRING,
                    vec![Value::String("b".into()), Value::String("a".into())],
                ),
                Value::Set(Type::STRING, vec![]),
            ],
        ),
        (
            Kind::Map,
            "Map",
            vec![
                Value::Map(
                    Type::STRING,
                    Type::INT64,
                    vec![
                        (Value::String("z".into()), Value::Int64(1)),
                        (Value::String("a".into()), Value::Int64(2)),
                    ],
                ),
                Value::Map(Type::STRING, Type::INT64, vec![]),
            ],
        ),
        (
            Kind::Union,
            "Union",
            vec![
                Value::Union(int_str.clone(), Box::new(Value::String("s".into()))),
                Value::Union(int_str.clone(), Box::new(Value::Int64(5))),
                Value::Union(int_str.clone(), Box::new(Value::Int64(6))),
            ],
        ),
        (
            Kind::Union,
            "Union",
            vec![
                Value::Union(three.clone(), Box::new(Value::Bool(true))),
                Value::Union(three.clone(), Box::new(Value::Int64(5))),
                Value::Union(three.clone(), Box::new(Value::String("t".into()))),
            ],
        ),
        (
            Kind::Enum,
            "Enum",
            vec![Value::Enum(enum_t.clone(), 1), Value::Enum(enum_t, 0)],
        ),
        (
            Kind::Error,
            "Error",
            vec![
                Value::Error(Box::new(Value::String("boom".into()))),
                Value::Error(Box::new(Value::String("bang".into()))),
            ],
        ),
        (
            Kind::Uint,
            "Named",
            vec![
                Value::Named(port_named.clone(), Box::new(Value::Uint16(80))),
                Value::Named(port_named, Box::new(Value::Uint16(443))),
            ],
        ),
        (
            Kind::Super,
            "Super",
            vec![
                Value::Super(Type::INT64, Box::new(Value::Int64(1)), Type::INT64),
                Value::Super(Type::INT64, Box::new(Value::Int64(2)), Type::INT8),
            ],
        ),
        (
            Kind::Option,
            "Option",
            vec![
                Value::Option(Type::INT64, Some(Box::new(Value::Int64(1)))),
                Value::Option(Type::INT64, None),
                Value::Option(Type::INT64, Some(Box::new(Value::Int64(3)))),
            ],
        ),
        (
            Kind::Option,
            "Option",
            vec![
                Value::Option(Type::STRING, None),
                Value::Option(Type::STRING, None),
            ],
        ),
        (
            Kind::Option,
            "Option",
            vec![Value::Option(
                Type::STRING,
                Some(Box::new(Value::String("x".into()))),
            )],
        ),
    ]
}

#[test]
fn build_and_read_back_every_kind() {
    let sctx = Context::new();
    for (kind, go_type, values) in corpus() {
        let vec = from_values(&sctx, &values).unwrap();
        let what = format!("{go_type} {}", values[0].typ(tx()));
        assert_eq!(vec.go_type(), go_type, "{what}");
        assert_eq!(vec.kind(), kind, "{what}");
        assert_eq!(vec.len(), values.len() as u32, "{what}");
        assert_eq!(vec.typ(), values[0].typ(tx()), "{what}");
        assert_eq!(vec_encoded(&vec), encoded(&values), "{what}");
        // to_values decodes the bodies back into the values (normalized
        // as their encodings are).
        let normalized: Vec<String> = values
            .iter()
            .map(|v| sup(&crate::types::decode_value(&v.typ(tx()), &encode_value(v)).unwrap()))
            .collect();
        assert_eq!(sups(&vec), normalized, "{what}");
    }
}

#[test]
fn dynamic_of_mixed_types() {
    let sctx = Context::new();
    let mut values = Vec::new();
    for (_, _, vals) in corpus() {
        values.extend(vals);
    }
    let vec = from_values(&sctx, &values).unwrap();
    let Any::Dynamic(d) = &vec else {
        panic!("not a dynamic");
    };
    for (slot, v) in values.iter().enumerate() {
        assert_eq!(d.type_of(slot as u32), v.typ(tx()));
    }
    assert_eq!(vec_encoded(&vec), encoded(&values));
    assert_eq!(vec.kind(), Kind::Invalid);
    // Picking every other slot keeps the right values.
    let index: Vec<u32> = (0..vec.len()).step_by(2).collect();
    let picked = pick(&vec, &index);
    let want: Vec<Value> = values.iter().step_by(2).cloned().collect();
    assert_eq!(vec_encoded(&picked), encoded(&want));
    assert_eq!(
        vec_encoded(&reverse_pick(&vec, &index)),
        encoded(
            &values
                .iter()
                .skip(1)
                .step_by(2)
                .cloned()
                .collect::<Vec<_>>()
        )
    );
}

#[test]
fn pick_every_kind() {
    let sctx = Context::new();
    for (_, go_type, values) in corpus() {
        let vec = from_values(&sctx, &values).unwrap();
        let n = values.len() as u32;
        let index: Vec<u32> = [n - 1, 0, n - 1].to_vec();
        let picked = pick(&vec, &index);
        let want: Vec<Value> = index.iter().map(|&i| values[i as usize].clone()).collect();
        assert_eq!(vec_encoded(&picked), encoded(&want), "{go_type}");
        // Pushing the view down gives the same values without a view.
        let pushed = push_view_or_const(&picked);
        assert!(
            !matches!(pushed, Any::View(_))
                || !matches!(
                    pushed.kind(),
                    Kind::Record
                        | Kind::Array
                        | Kind::Set
                        | Kind::Map
                        | Kind::Super
                        | Kind::Type
                        | Kind::Option
                ),
            "{go_type}"
        );
        assert_eq!(vec_encoded(&pushed), encoded(&want), "{go_type}");
        // A const of the first value.
        let c: Any = Const::from_super_value(&sctx, &values[0], 3).into();
        assert_eq!(
            vec_encoded(&c),
            encoded(&vec![values[0].clone(); 3]),
            "{go_type}"
        );
        let pushed = push_view_or_const(&c);
        assert_eq!(
            vec_encoded(&pushed),
            encoded(&vec![values[0].clone(); 3]),
            "{go_type}"
        );
        // An empty pick of a view is empty.
        assert_eq!(
            push_view_or_const(&View::new(vec.clone(), vec![]).into()).len(),
            0
        );
    }
}

#[test]
fn push_view_or_const_unwraps_containers() {
    let sctx = Context::new();
    let values = vec![
        rec(&[("a", Value::Int64(1))]),
        rec(&[("a", Value::Int64(2))]),
        rec(&[("a", Value::Int64(3))]),
    ];
    let vec = from_values(&sctx, &values).unwrap();
    let view = pick(&vec, &[2, 0]);
    assert!(matches!(view, Any::View(_)));
    let Any::Record(r) = push_view_or_const(&view) else {
        panic!("not a record");
    };
    assert_eq!(r.len(), 2);
    assert_eq!(int_value(&r.fields[0], 0), 3);
    assert_eq!(int_value(&r.fields[0], 1), 1);
    let c: Any = Const::new(vec.clone(), 4).into();
    assert!(matches!(push_view_or_const(&c), Any::Record(_)));
    // A const of a primitive isn't expanded.
    let c: Any = Const::new_int(Type::INT64, 5, 3).into();
    assert!(matches!(push_view_or_const(&c), Any::Const(_)));
    // An empty view is a vector of its type with no values.
    let empty = push_view_or_const(&View::new(vec.clone(), vec![]).into());
    assert!(matches!(empty, Any::Record(_)));
    assert_eq!(empty.typ(), vec.typ());
    assert_eq!(empty.kind(), Kind::Record);
}

#[test]
fn consts() {
    let sctx = Context::new();
    let cases: Vec<(Const, Value)> = vec![
        (Const::new_uint(Type::UINT8, 9, 2), Value::Uint8(9)),
        (Const::new_int(Type::INT32, -9, 2), Value::Int32(-9)),
        (Const::new_float(Type::FLOAT32, 0.5, 2), Value::Float32(0.5)),
        (Const::new_bool(true, 2), Value::Bool(true)),
        (Const::new_bool(false, 2), Value::Bool(false)),
        (Const::new_bytes(b"ab", 2), Value::Bytes(b"ab".to_vec())),
        (Const::new_string("ab", 2), Value::String("ab".into())),
        (
            Const::new_ip(Some("1.2.3.4".parse().unwrap()), 2),
            Value::Ip("1.2.3.4".parse().unwrap()),
        ),
        (Const::new_uuid([3; 16], 2), Value::Uuid([3; 16])),
        (
            Const::new_net(("1.2.0.0".parse().unwrap(), 16), 2),
            Value::Net("1.2.0.0".parse().unwrap(), 16),
        ),
        (
            Const::new_type(&sctx, &tx().lookup_type_array(&Type::IP), 2),
            Value::Type(tx().lookup_type_array(&Type::IP)),
        ),
    ];
    for (c, v) in cases {
        let vec: Any = c.into();
        assert_eq!(vec.len(), 2);
        assert_eq!(
            vec_encoded(&vec),
            encoded(&[v.clone(), v.clone()]),
            "{}",
            sup(&v)
        );
        // Picking a const is a const of the picked length.
        let p = pick(&vec, &[1, 1, 0]);
        assert!(matches!(&p, Any::Const(c) if c.len == 3));
    }
    let vec: Any = Const::new_int(Type::INT64, 1, 2).into();
    let err = std::panic::catch_unwind(|| {
        let mut b = scode::Builder::new();
        vec.serialize(&mut b, 2);
    });
    assert!(err.is_err(), "slot past the end of a const");
}

#[test]
fn dicts_and_views() {
    let d: Any = Dict::new(strings(&["x", "y"]), vec![1, 0, 1, 1], vec![1, 3]).into();
    assert_eq!(d.len(), 4);
    assert_eq!(d.kind(), Kind::String);
    assert_eq!(sups(&d), ["\"y\"", "\"x\"", "\"y\"", "\"y\""]);
    let p = pick(&d, &[0, 1, 1]);
    let Any::Dict(pd) = &p else {
        panic!("not a dict")
    };
    assert_eq!(pd.index, vec![1, 0, 0]);
    assert_eq!(pd.counts, vec![2, 1]);
    assert_eq!(string_value(&d, 1), "x");
    // A view of a view composes the indexes.
    let v = pick(&ints(&[10, 20, 30]), &[2, 1]);
    let vv = pick(&v, &[1, 0, 1]);
    let Any::View(view) = &vv else {
        panic!("not a view")
    };
    assert_eq!(view.index, vec![1, 2, 1]);
    assert_eq!(sups(&vv), ["20", "30", "20"]);
    let (under_view, index) = unwrap_view(&vv);
    assert_eq!(under_view.len(), 3);
    assert_eq!(index.unwrap(), &[1, 2, 1]);
    let c: Any = Const::new_int(Type::INT64, 7, 3).into();
    let (one, index) = unwrap_view_or_const(&c);
    assert_eq!(one.len(), 1);
    assert_eq!(&*index.unwrap(), &[0, 0, 0]);
    assert!(unwrap_view_or_const(&ints(&[1])).1.is_none());
}

#[test]
fn value_accessors_see_through_forms() {
    let sctx = Context::new();
    let base = ints(&[5, 6, 7]);
    let (_, named_t) = named("n", Type::INT64);
    let named: Any = Named::new(Type::Named(named_t), base.clone()).into();
    let dynamic: Any = Dynamic::new(vec![1, 0, 1], vec![strings(&["s"]), ints(&[8, 9])]).into();
    assert_eq!(int_value(&base, 2), 7);
    assert_eq!(int_value(&named, 1), 6);
    assert_eq!(int_value(&pick(&base, &[2, 0]), 1), 5);
    assert_eq!(int_value(&Const::new_int(Type::INT64, 4, 9).into(), 8), 4);
    assert_eq!(
        int_value(&Dict::new(base.clone(), vec![2], vec![0, 0, 1]).into(), 0),
        7
    );
    assert_eq!(int_value(&dynamic, 2), 9);
    assert_eq!(uint_value(&Uint::new(Type::UINT8, vec![3]).into(), 0), 3);
    assert_eq!(
        float_value(
            &pick(&Float::new(Type::FLOAT64, vec![1.0, 2.5]).into(), &[1]),
            0
        ),
        2.5
    );
    assert!(bool_value(
        &Bool::new(bitvec::Bits::new(vec![0b10], 2)).into(),
        1
    ));
    assert!(!bool_value(&Const::new_bool(false, 3).into(), 2));
    assert_eq!(bytes_value(&Const::new_bytes(b"q", 1).into(), 0), b"q");
    assert_eq!(string_value(&pick(&strings(&["a", "b"]), &[1]), 0), "b");
    let ip: IpAddr = "::1".parse().unwrap();
    assert_eq!(ip_value(&Ip::new(vec![Some(ip)]).into(), 0), Some(ip));
    assert_eq!(
        net_value(&Const::new_net((ip, 128), 1).into(), 0),
        (ip, 128)
    );
    assert_eq!(
        uuid_value(&pick(&Uuid::new(vec![[1; 16], [2; 16]]).into(), &[1]), 0),
        [2; 16]
    );
    let tv: Any = TypeValue::new(&sctx, &[Type::IP, tx().lookup_type_array(&Type::IP)]).into();
    assert_eq!(
        type_value_value(&pick(&tv, &[1]), 0),
        tx().lookup_type_array(&Type::IP)
    );
    assert!(std::panic::catch_unwind(|| int_value(&strings(&["x"]), 0)).is_err());
}

#[test]
fn bool_ops() {
    let a = Bool::new(bitvec::Bits::new(vec![0b0011], 4));
    let b = Bool::new(bitvec::Bits::new(vec![0b0101], 4));
    assert_eq!(or(&a, &b).bits.to_string(), "1110");
    assert_eq!(not(&a).bits.to_string(), "0011");
    assert_eq!(
        a.copy_with_bits(bitvec::Bits::new_true(2)).bits.to_string(),
        "11"
    );
    assert_eq!(sups(&a.into()), ["true", "true", "false", "false"]);
}

#[test]
fn bytes_table() {
    let mut t = BytesTable::new_empty(2);
    assert_eq!(t.len(), 0);
    t.append(b"ab");
    t.append(b"");
    t.append(b"c");
    assert_eq!(t.len(), 3);
    assert_eq!(t.bytes(0), b"ab");
    assert_eq!(t.bytes(1), b"");
    assert_eq!(t.string(2), "c");
    assert_eq!(t.raw_offsets(), &[0, 2, 2, 3]);
    assert_eq!(t.raw_bytes(), b"abc");
    t.reset();
    assert_eq!(t.len(), 0);
    assert_eq!(BytesTable::default().len(), 0);
}

#[test]
fn union_value_order_differs_from_type_order() {
    // The tags of a union index its vectors, which needn't be in the order
    // of the union's types.
    let sctx = Context::new();
    let d = Arc::new(Dynamic::new(
        vec![0, 1, 0],
        vec![strings(&["a", "b"]), ints(&[1])],
    ));
    let u = Union::from_dynamic(&sctx, d);
    assert_eq!(u.typ.to_string(), "int64|string");
    let vec: Any = u.into();
    assert_eq!(
        sups(&vec),
        [
            "\"a\"::(int64|string)",
            "1::(int64|string)",
            "\"b\"::(int64|string)"
        ]
    );
    let utyp = vec.typ();
    let tags: Vec<usize> = to_values(&vec)
        .unwrap()
        .iter()
        .map(|v| match v {
            Value::Union(_, inner) => crate::types::union_tag_of(&utyp, &inner.typ(tx())).unwrap(),
            _ => panic!(),
        })
        .collect();
    assert_eq!(tags, [1, 0, 1]);
    // Picking keeps the values in order.
    assert_eq!(
        sups(&pick(&vec, &[2, 1])),
        ["\"b\"::(int64|string)", "1::(int64|string)"]
    );
}

#[test]
fn union_constructors() {
    let sctx = Context::new();
    let utyp = sctx.must_lookup_type_union(&[Type::INT64, Type::STRING]);
    let u = Union::new_of_one(utyp.clone(), strings(&["x", "y"]));
    assert_eq!(u.tags(), &[1, 1]);
    assert!(u.is_normalized_option());
    assert_eq!(sups(&u.normalized()), ["\"x\"", "\"y\""]);
    assert_eq!(u.values()[0].len(), 0);
    assert_eq!(u.values()[0].typ(), Type::INT64);
    // none_rle of a plain vector: runs of 1 missing, 2 values, 1 missing.
    let u = Union::none_rle(&sctx, ints(&[1, 2]), 4, &[1, 2, 1]).unwrap();
    assert_eq!(u.typ.to_string(), "int64|missing");
    assert_eq!(u.tags(), &[1, 0, 0, 1]);
    assert!(!u.is_normalized_option());
    assert_eq!(
        sups(&u.into()),
        [
            "missing::(int64|missing)",
            "1::(int64|missing)",
            "2::(int64|missing)",
            "missing::(int64|missing)"
        ]
    );
    // none_rle of a union adds missing to its types and keeps its tags.
    let inner = Union::new(utyp, vec![1, 0], vec![ints(&[7]), strings(&["s"])]);
    let u = Union::none_rle(&sctx, inner.into(), 3, &[0, 1, 1]).unwrap();
    assert_eq!(u.typ.to_string(), "int64|string|missing");
    assert_eq!(u.tags(), &[1, 2, 0]);
    assert_eq!(
        sups(&u.into()),
        [
            "\"s\"::(int64|string|missing)",
            "missing::(int64|string|missing)",
            "7::(int64|string|missing)"
        ]
    );
    // union_missing of a union with missing is the union.
    let um = sctx.union_missing(&Type::INT64);
    assert_eq!(sctx.union_missing(&um), um);
}

#[test]
fn deunion_and_flatten() {
    let sctx = Context::new();
    let utyp = sctx.must_lookup_type_union(&[Type::INT64, Type::STRING]);
    let u: Any = Union::new(utyp, vec![1, 0, 1], vec![ints(&[5]), strings(&["a", "b"])]).into();
    let d = deunion(&u);
    assert_eq!(sups(&d), ["\"a\"", "5", "\"b\""]);
    assert!(matches!(deunion(&ints(&[1])), Any::Int(_)));
    // A dynamic of a float and the union flattens to three leaf vectors.
    let outer = Arc::new(Dynamic::new(
        vec![1, 0, 1, 1],
        vec![Float::new(Type::FLOAT64, vec![0.5]).into(), u.clone()],
    ));
    let flat = flatten_unions(&outer);
    assert_eq!(flat.values.len(), 3);
    assert_eq!(flat.tags, vec![2, 0, 1, 2]);
    assert_eq!(sups(&flat.into()), ["\"a\"", "0.5", "5", "\"b\""]);
    // Empty vectors and views of a union type are flattened too.
    let view = |index: Vec<u32>| Any::from(View::new(u.clone(), index));
    for empty in [Empty::new(u.typ()).into(), view(vec![])] {
        let outer = Arc::new(Dynamic::new(vec![1, 1], vec![empty, ints(&[1, 2])]));
        let flat = flatten_unions(&outer);
        let types: Vec<Type> = flat.values.iter().map(Any::typ).collect();
        assert_eq!(types, [Type::INT64, Type::STRING, Type::INT64]);
        assert_eq!(sups(&flat.into()), ["1", "2"]);
    }
    let outer = Arc::new(Dynamic::new(
        vec![0, 1, 0],
        vec![view(vec![2, 1]), ints(&[1])],
    ));
    let flat = flatten_unions(&outer);
    assert!(!flat.values.iter().any(|v| v.kind() == Kind::Union));
    assert_eq!(sups(&flat.into()), ["\"b\"", "1", "5"]);
    // Without unions, the dynamic is returned.
    let plain = Arc::new(Dynamic::new(vec![0], vec![ints(&[1])]));
    assert!(Arc::ptr_eq(&flatten_unions(&plain), &plain));
}

#[test]
fn dynamic_tag_maps() {
    let d = Dynamic::new(
        vec![1, 0, 1, 2, 1],
        vec![ints(&[1]), strings(&["a", "b", "c"]), Null::new(1).into()],
    );
    assert_eq!(d.forward_tag_map(), &[0, 0, 1, 0, 2]);
    assert_eq!(d.reverse_tag_map(), &[vec![1], vec![0, 2, 4], vec![3]]);
    assert_eq!(d.len(), 5);
    assert!(is_dynamic(&d.into()));
}

#[test]
fn apply_zips_operand_lengths() {
    // Unequal value lengths (2 and 3) so a zipped operand that keeps its
    // full length (5) is caught.
    let d: Any = Dynamic::new(
        vec![0, 1, 1, 0, 1],
        vec![ints(&[1, 2]), strings(&["a", "b", "c"])],
    )
    .into();
    let mut lens = Vec::new();
    let mut eval = |vecs: &[Any]| -> Option<Any> {
        lens.push(
            vecs.iter()
                .map(|v| (v.go_type(), v.len()))
                .collect::<Vec<_>>(),
        );
        Some(vecs[0].clone())
    };
    let operands = vec![
        d,
        Const::new_int(Type::INT64, 5, 5).into(),
        Missing::new(5).into(),
        Null::new(5).into(),
        NoneVec::new(5).into(),
        TypeOnly::new(Type::INT64, 5).into(),
    ];
    apply(APPLY_NONE, &mut eval, operands).unwrap();
    assert_eq!(lens.len(), 2);
    for (got, n) in lens.iter().zip([2, 3]) {
        for (go_type, len) in got {
            assert_eq!(*len, n, "{go_type}");
        }
    }
}

#[test]
fn apply_rips_and_stitches() {
    let d: Any = Dynamic::new(vec![0, 1, 0, 1], vec![ints(&[1, 2]), strings(&["a", "b"])]).into();
    let mut calls = 0;
    let mut eval = |vecs: &[Any]| -> Option<Any> {
        calls += 1;
        match &vecs[0] {
            Any::Int(v) => Some(ints(&v.values.iter().map(|x| x * 10).collect::<Vec<_>>())),
            v => Some(v.clone()),
        }
    };
    let out = apply(APPLY_NONE, &mut eval, vec![d.clone()]).unwrap();
    assert_eq!(calls, 2);
    assert_eq!(sups(&out), ["10", "\"a\"", "20", "\"b\""]);
    // A second operand that's not zippable is picked along the tags.
    let other = ints(&[100, 200, 300, 400]);
    let mut add = |vecs: &[Any]| -> Option<Any> {
        if vecs[0].kind() != Kind::Int {
            return Some(Missing::new(vecs[0].len()).into());
        }
        let sums: Vec<i64> = (0..vecs[0].len())
            .map(|k| int_value(&vecs[0], k) + int_value(&vecs[1], k))
            .collect();
        Some(ints(&sums))
    };
    let out = apply(APPLY_NONE, &mut add, vec![d.clone(), other.clone()]).unwrap();
    assert_eq!(sups(&out), ["101", "missing", "302", "missing"]);
    // A const is zipped.
    let c: Any = Const::new_int(Type::INT64, 5, 4).into();
    let out = apply(APPLY_NONE, &mut add, vec![d.clone(), c]).unwrap();
    assert_eq!(sups(&out), ["6", "missing", "7", "missing"]);
    // NoRip isn't ripped but is unwrapped.
    let mut seen = Vec::new();
    let mut record = |vecs: &[Any]| -> Option<Any> {
        seen.push(vecs.iter().map(|v| v.go_type()).collect::<Vec<_>>());
        Some(vecs[0].clone())
    };
    apply(
        APPLY_NONE,
        &mut record,
        vec![NoRip { any: d.clone() }.into(), ints(&[1, 2, 3, 4])],
    );
    assert_eq!(seen, [["Dynamic", "Int"]]);
    // A None result drops the slots of that vector.
    let mut drop_strings = |vecs: &[Any]| -> Option<Any> {
        match &vecs[0] {
            Any::String(_) => None,
            v => Some(v.clone()),
        }
    };
    let out = apply(APPLY_NONE, &mut drop_strings, vec![d.clone()]).unwrap();
    let Any::Dynamic(od) = &out else { panic!() };
    assert_eq!(od.values.len(), 1);
    // A homogeneous dynamic is replaced by its vector.
    let h: Any = Dynamic::new(vec![1, 1], vec![strings(&[]), ints(&[3, 4])]).into();
    let mut types = Vec::new();
    let mut eval = |vecs: &[Any]| -> Option<Any> {
        types.push(vecs[0].go_type());
        Some(vecs[0].clone())
    };
    let out = apply(APPLY_NONE, &mut eval, vec![h]).unwrap();
    assert_eq!(types, ["Int"]);
    assert!(matches!(out, Any::Int(_)));
}

#[test]
fn apply_shares_tag_maps() {
    let d = Arc::new(Dynamic::new(
        vec![0, 1, 0],
        vec![ints(&[1, 2]), strings(&["a"])],
    ));
    d.forward_tag_map();
    let mut id = |vecs: &[Any]| Some(vecs[0].clone());
    let out = apply(APPLY_NONE, &mut id, vec![Any::Dynamic(d.clone())]).unwrap();
    let Any::Dynamic(od) = &out else { panic!() };
    assert_eq!(od.has_tag_maps(), (true, false));
    assert!(od.shares_forward_tag_map(&d));
}

#[test]
fn apply_options() {
    let sctx = Context::new();
    // Rip unions into dynamics.
    let utyp = sctx.must_lookup_type_union(&[Type::INT64, Type::STRING]);
    let u: Any = Union::new(utyp, vec![1, 0], vec![ints(&[5]), strings(&["a"])]).into();
    let mut kinds = Vec::new();
    let mut eval = |vecs: &[Any]| {
        kinds.push(vecs[0].go_type());
        Some(vecs[0].clone())
    };
    let out = apply(APPLY_RIP_UNIONS, &mut eval, vec![u.clone()]).unwrap();
    kinds.sort();
    assert_eq!(kinds, ["Int", "String"]);
    assert_eq!(sups(&out), ["\"a\"", "5"]);
    // Rip options with somes and nones into pure options.
    let otyp = sctx.lookup_type_option(&Type::INT64);
    let o: Any = OptionVec::new(otyp, vec![0, 1, 0], ints(&[1, 2]), NoneVec::new(1)).into();
    let mut styles = Vec::new();
    let mut eval = |vecs: &[Any]| {
        let Any::Option(o) = &vecs[0] else { panic!() };
        styles.push(o.any.go_type());
        Some(vecs[0].clone())
    };
    let out = apply(APPLY_RIP_OPTIONS, &mut eval, vec![o.clone()]).unwrap();
    assert_eq!(styles, ["Int", "None"]);
    assert_eq!(sups(&out), sups(&o));
    // Rip supers into their fused values.
    let s: Any = Super::new(
        &sctx,
        sctx.must_lookup_type_super(&Type::INT64),
        ints(&[1, 2]),
        &[Type::INT64, Type::INT8],
    )
    .into();
    let mut eval = |vecs: &[Any]| {
        assert!(matches!(vecs[0], Any::Int(_)));
        Some(vecs[0].clone())
    };
    assert_eq!(
        sups(&apply(APPLY_RIP_SUPERS, &mut eval, vec![s]).unwrap()),
        ["1", "2"]
    );
    // Rip super(all) into its values of their actual types.
    let mut b = scode::Builder::new();
    b.append(&scode::encode_int(-1));
    let neg = scode::body(b.bytes()).to_vec();
    let mut all = Bytes::new_empty(2);
    all.append(&neg);
    all.append(b"hi");
    let s: Any = Super::new(
        &sctx,
        sctx.must_lookup_type_super(&Type::ALL),
        all.into(),
        &[Type::INT64, Type::STRING],
    )
    .into();
    assert!(is_super_all(&s));
    let mut eval = |vecs: &[Any]| Some(vecs[0].clone());
    assert_eq!(
        sups(&apply(APPLY_RIP_SUPERS, &mut eval, vec![s]).unwrap()),
        ["-1", "\"hi\""]
    );
    // Defuse missings out of a union with missing.
    let um: Any = Union::none_rle(&sctx, ints(&[1, 2]), 3, &[0, 1, 1])
        .unwrap()
        .into();
    let mut eval = |vecs: &[Any]| {
        // The values are picked from the union, which gives a union.
        assert!(
            matches!(vecs[0], Any::Union(_) | Any::Missing(_)),
            "{}",
            vecs[0].go_type()
        );
        Some(vecs[0].clone())
    };
    let out = apply(APPLY_DEFUSE_MISSINGS, &mut eval, vec![um]).unwrap();
    assert_eq!(
        sups(&out),
        ["1::(int64|missing)", "missing", "2::(int64|missing)"]
    );
}

#[test]
fn stitch_flattens_and_drops() {
    // Tags 0 1 2 0 2: vector 0 is dropped (its slots too), vector 1 is a
    // nested dynamic, and vector 2 is plain.
    let nested: Any = Dynamic::new(vec![1, 0], vec![ints(&[1]), strings(&["s"])]).into();
    let out = stitch(&[1, 2, 1, 2], vec![None, Some(nested), Some(ints(&[7, 8]))]);
    let Any::Dynamic(d) = &out else { panic!() };
    assert_eq!(d.values.len(), 3);
    assert_eq!(d.tags, vec![1, 2, 0, 2]);
    assert_eq!(sups(&out), ["\"s\"", "7", "1", "8"]);
    let v: Any = View::new(
        Dynamic::new(
            vec![0],
            vec![Dynamic::new(vec![0], vec![ints(&[3])]).into()],
        )
        .into(),
        vec![0],
    )
    .into();
    let s = stitch_vec(&v);
    let Any::View(view) = &s else { panic!() };
    let Any::Dynamic(d) = &view.any else { panic!() };
    assert!(matches!(d.values[0], Any::Int(_)));
    let r = add_no_rip(Some(&Dynamic::new(vec![0], vec![ints(&[1])]).into())).unwrap();
    let Any::Dynamic(d) = &r else { panic!() };
    assert!(matches!(d.values[0], Any::NoRip(_)));
    assert!(add_no_rip(None).is_none());
}

#[test]
fn combine_and_errors() {
    let sctx = Context::new();
    let base = ints(&[1, 2, 3]);
    let out = new_combined_error(
        &sctx,
        "bad",
        &base,
        &strings(&["a", "b", "c", "d", "e"]),
        &[1, 3],
    );
    assert_eq!(
        sups(&out),
        [
            "1",
            "error({message:\"bad\",on:\"b\"})",
            "2",
            "error({message:\"bad\",on:\"d\"})",
            "3"
        ]
    );
    // Combining into a dynamic base and two added vectors.
    let mut c = Combiner::new(out);
    c.add(vec![0], strings(&["first"]));
    c.add(vec![], ints(&[]));
    c.wrapped_error(&sctx, vec![6], "w", &ints(&[0, 0, 0, 0, 0, 0, 42]));
    let out = c.result();
    assert_eq!(out.len(), 7);
    let Any::Dynamic(d) = &out else { panic!() };
    assert_eq!(d.values.len(), 4);
    assert_eq!(sups(&out)[0], "\"first\"");
    assert_eq!(sups(&out)[6], "error({message:\"w\",on:42})");
    assert_eq!(sups(&Combiner::new(ints(&[9])).result()), ["9"]);
    let e: Any = Error::new_string(&sctx, "oops", 2).into();
    assert_eq!(sups(&e), ["error(\"oops\")", "error(\"oops\")"]);
    assert_eq!(e.kind(), Kind::Error);
    assert_eq!(sups(&pick(&e, &[1])), ["error(\"oops\")"]);
}

#[test]
fn options() {
    let sctx = Context::new();
    let otyp = sctx.lookup_type_option(&Type::INT64);
    let both = OptionVec::new(
        otyp.clone(),
        vec![1, 0, 0, 1],
        ints(&[2, 3]),
        NoneVec::new(2),
    );
    assert_eq!(both.some_len(), 2);
    assert_eq!(both.len(), 4);
    let defaults = ints(&[10, 20, 30, 40]);
    assert_eq!(sups(&both.coalesce(&defaults)), ["10", "2", "3", "40"]);
    let (tags, some, none) =
        both.apply(|t, s, n| (t.to_vec(), s.map(Any::len), n.map(|n| n.len())));
    assert_eq!((tags, some, none), (vec![1, 0, 0, 1], Some(2), Some(2)));
    let some = OptionVec::new_some(otyp.clone(), ints(&[4]));
    assert_eq!(some.some_len(), 1);
    assert_eq!(sups(&some.coalesce(&defaults)), ["4"]);
    let none = OptionVec::new_none(otyp.clone(), 2);
    assert_eq!(none.some_len(), 0);
    assert_eq!(sups(&none.clone().into()), ["none::int64", "none::int64"]);
    assert!(none.apply(|t, s, n| t.is_empty() && s.is_none() && n.is_some()));
    // Picking each style keeps the style.
    let both: Any = both.into();
    let Any::Option(p) = pick(&both, &[3, 2]) else {
        panic!()
    };
    assert!(matches!(p.any, Any::Dynamic(_)));
    assert_eq!(sups(&p.clone().into()), ["none::int64", "some(3)"]);
    let Any::Option(p) = pick(&none.into(), &[0]) else {
        panic!()
    };
    assert!(matches!(p.any, Any::None(_)));
    let o = under_option(&pick(&both, &[1]));
    assert_eq!(o.len(), 1);
    // from_rle: runs of 1 none, 2 somes, 1 none.
    let o = OptionVec::from_rle(&sctx, ints(&[5, 6]), 4, &[1, 2, 1]).unwrap();
    assert_eq!(o.typ, otyp);
    assert_eq!(
        sups(&o.into()),
        ["none::int64", "some(5)", "some(6)", "none::int64"]
    );
}

#[test]
fn supers() {
    let sctx = Context::new();
    let styp = sctx.must_lookup_type_super(&Type::INT64);
    let s: Any = Super::new(
        &sctx,
        styp,
        ints(&[1, 2, 3]),
        &[Type::INT64, Type::INT8, Type::INT16],
    )
    .into();
    assert_eq!(s.kind(), Kind::Super);
    assert!(!is_super_all(&s));
    assert_eq!(sups(&fused(&s)), ["1", "2", "3"]);
    let view = pick(&s, &[2, 0]);
    assert_eq!(sups(&fused(&view)), ["3", "1"]);
    let Any::Super(pushed) = push_view_or_const(&view) else {
        panic!()
    };
    assert_eq!(pushed.subtypes.types(), [Type::INT16, Type::INT64]);
    assert!(matches!(fused(&ints(&[1])), Any::Int(_)));
    // defuse_any gives each value its actual type.
    let mut all = Bytes::new_empty(0);
    all.append(&scode::encode_uint(7));
    all.append(b"x");
    all.append(&scode::encode_uint(8));
    let Any::Super(s) = Super::new(
        &sctx,
        sctx.must_lookup_type_super(&Type::ALL),
        all.into(),
        &[Type::UINT8, Type::STRING, Type::UINT8],
    )
    .into() else {
        panic!()
    };
    assert_eq!(sups(&defuse_any(&s)), ["7::uint8", "\"x\"", "8::uint8"]);
}

#[test]
fn sets_and_maps_normalize() {
    let sctx = Context::new();
    let styp = sctx.lookup_type_set(&Type::INT64);
    // Set 0 is {3,1,3}, set 1 is {2}, set 2 is {}, set 3 is {4,5}.
    let s = normalize_set(styp.clone(), vec![0, 3, 4, 4, 6], ints(&[3, 1, 3, 2, 4, 5]));
    assert_eq!(s.offsets, vec![0, 2, 3, 3, 5]);
    assert_eq!(sups(&s.values), ["1", "3", "2", "4", "5"]);
    // Already normalized sets share their offsets.
    let s2 = normalize_set(styp.clone(), vec![0, 2], ints(&[1, 2]));
    assert!(matches!(s2.values, Any::Int(_)));
    // Serializing a set or map normalizes it.
    let raw: Any = Set::new(styp, vec![0, 3], ints(&[3, 1, 3])).into();
    assert_eq!(sups(&raw), ["set[1,3]"]);
    let mtyp = sctx.lookup_type_map(&Type::STRING, &Type::INT64);
    let m: Any = Map::new(
        mtyp,
        vec![0, 3],
        strings(&["b", "a", "b"]),
        ints(&[1, 2, 3]),
    )
    .into();
    assert_eq!(sups(&m), ["map{\"a\":2,\"b\":1}"]);
    assert_eq!(container_offset(&m, 0), (0, 3));
    assert_eq!(container_offset(&pick(&m, &[0, 0]), 1), (0, 3));
}

#[test]
fn arrays() {
    let sctx = Context::new();
    let atyp = sctx.lookup_type_array(&Type::INT64);
    let a: Any = Array::new(atyp, vec![0, 2, 2, 3], ints(&[1, 2, 3])).into();
    assert_eq!(sups(&a), ["[1,2]", "[]::[int64]", "[3]"]);
    assert_eq!(container_offset(&a, 2), (2, 3));
    assert_eq!(
        container_offset(&Const::new(a.clone(), 5).into(), 4),
        (0, 2)
    );
    assert_eq!(inner(&pick(&a, &[1])).len(), 3);
    let Any::Array(p) = push_view_or_const(&pick(&a, &[2, 0])) else {
        panic!()
    };
    assert_eq!(p.offsets, vec![0, 1, 3]);
    assert_eq!(sups(&p.into()), ["[3]", "[1,2]"]);
}

#[test]
fn record_change_type() {
    let sctx = Context::new();
    let inner_t = sctx.must_lookup_type_record(vec![Field::new("x", Type::INT64)]);
    let outer_t = sctx.must_lookup_type_record(vec![Field::new("r", inner_t.clone())]);
    let inner_v = Record::new(inner_t, vec![ints(&[1, 2])], 2);
    let outer = Record::new(outer_t, vec![pick(&inner_v.into(), &[1, 0])], 2);
    let (y, _) = named(
        "Y",
        sctx.must_lookup_type_record(vec![Field::new("x", Type::INT64)]),
    );
    let _ = y;
    let new_inner = sctx.must_lookup_type_record(vec![Field::new("y", Type::INT64)]);
    let new_outer = sctx.must_lookup_type_record(vec![Field::new("s", new_inner.clone())]);
    let changed = outer.change_type(&new_outer);
    // The vector of the record field has the new record type too.
    assert_eq!(changed.fields[0].typ(), new_inner);
    assert!(matches!(changed.fields[0], Any::Record(_)));
    assert_eq!(sups(&changed.into()), ["{s:{y:2}}", "{s:{y:1}}"]);
}

#[test]
fn record_builder() {
    let sctx = Context::new();
    let p = |s: &str| s.split('.').map(String::from).collect::<Vec<_>>();
    let b = RecordBuilder::new(&sctx, &[p("a.b"), p("c"), p("a.d")]).unwrap();
    let r: Any = b
        .build(&[ints(&[1, 2]), strings(&["x", "y"]), Null::new(2).into()])
        .into();
    assert_eq!(
        sups(&r),
        ["{a:{b:1,d:null},c:\"x\"}", "{a:{b:2,d:null},c:\"y\"}"]
    );
    let err = RecordBuilder::new(&sctx, &[p("a.b"), p("a.b")])
        .err()
        .unwrap();
    assert_eq!(err.to_string(), "duplicate field: \"a.b\"");
    let err = RecordBuilder::new(&sctx, &[p("a"), p("a.b")])
        .err()
        .unwrap();
    assert_eq!(err.name, "a");
    // Leading plain-none fields are dropped.
    let mut b = RecordBuilder::new(&sctx, &[p("k"), p("v")]).unwrap();
    b.none_drops = 1;
    let r: Any = b.build(&[NoneVec::new(1).into(), ints(&[3])]).into();
    assert_eq!(sups(&r), ["{v:3}"]);
    let r: Any = b.build(&[ints(&[4]), NoneVec::new(1).into()]).into();
    assert_eq!(sups(&r), ["{k:4,v:none}"]);
}

#[test]
fn merge_type_only() {
    let int = |n| Any::from(TypeOnly::new(Type::INT64, n));
    let data = Const::new_int(Type::INT64, 5, 3).into();
    let merged = crate::merge(&[0, 1, 1, 0, 1], &[int(2), data]);
    assert_eq!(
        (merged.go_type(), merged.len(), merged.typ()),
        ("TypeOnly", 5, Type::INT64)
    );
}

#[test]
fn empty_typeonly_named_labeled() {
    let sctx = Context::new();
    let rt = sctx.must_lookup_type_record(vec![Field::new("a", Type::INT64)]);
    for (t, k) in [
        (Type::DURATION, Kind::Int),
        (Type::UINT32, Kind::Uint),
        (Type::FLOAT16, Kind::Float),
        (rt.clone(), Kind::Record),
        (sctx.lookup_type_option(&Type::IP), Kind::Option),
        (Type::Primitive(types::Primitive::Int128), Kind::Bytes),
        (named("n", Type::NET).0, Kind::Net),
    ] {
        assert_eq!(kind_of(&t), k, "{t}");
        let e: Any = Empty::new(t.clone()).into();
        assert_eq!((e.kind(), e.len(), e.typ()), (k, 0, t));
    }
    assert!(std::panic::catch_unwind(|| kind_of(&Type::ANY)).is_err());
    let t: Any = TypeOnly::new(rt.clone(), 3).into();
    assert_eq!((t.kind(), t.len()), (Kind::Record, 3));
    let p = pick(&t, &[0, 1]);
    assert_eq!((p.go_type(), p.len(), p.typ()), ("TypeOnly", 2, rt));
    assert!(std::panic::catch_unwind(|| to_values(&t)).is_err());
    let (nt, _) = named("n", Type::INT64);
    let n: Any = Named::new(nt.clone(), ints(&[1, 2])).into();
    assert_eq!(n.kind(), Kind::Int);
    let p = pick(&n, &[1]);
    assert_eq!(p.go_type(), "Named");
    assert_eq!(under(&p).go_type(), "View");
    assert_eq!(sups(&p), ["2::n"]);
    let l: Any = Labeled::new(Some(ints(&[1])), "left").into();
    assert_eq!(l.len(), 1);
    let (v, label) = unlabel(&l);
    assert_eq!((v.unwrap().len(), label), (1, "left"));
    let eos: Any = Labeled::new(None, "x").into();
    assert_eq!(eos.len(), 0);
    assert!(unlabel(&eos).0.is_none());
    assert_eq!(unlabel(&n).1, "");
    let c: Any = Control { any: ints(&[5]) }.into();
    assert_eq!((c.kind(), c.len()), (Kind::Int, 1));
}

#[test]
fn fill_empty_forms() {
    let sctx = Context::new();
    let rt = sctx.must_lookup_type_record(vec![Field::new("a", Type::INT64)]);
    let union = sctx.must_lookup_type_union(&[Type::INT64, Type::STRING]);
    for (t, form) in [
        (Type::UINT8, "Uint"),
        (Type::DURATION, "Int"),
        (Type::FLOAT16, "Float"),
        (Type::BOOL, "Bool"),
        (Type::BYTES, "Bytes"),
        (Type::STRING, "String"),
        (Type::IP, "IP"),
        (Type::NET, "Net"),
        (Type::UUID, "UUID"),
        (Type::TYPE, "TypeValue"),
        (Type::NULL, "Null"),
        (Type::NONE, "None"),
        (Type::MISSING, "Missing"),
        (rt.clone(), "Record"),
        (sctx.lookup_type_array(&rt), "Array"),
        (sctx.lookup_type_set(&rt), "Set"),
        (sctx.lookup_type_map(&Type::STRING, &rt), "Map"),
        (sctx.lookup_type_error(&rt), "Error"),
        (sctx.lookup_type_option(&rt), "Option"),
        (sctx.lookup_type_enum(vec!["a".into()]), "Enum"),
        (named("n", Type::NET).0, "Named"),
        // These stay empty.
        (union, "Empty"),
        (sctx.super_all(), "Empty"),
        (Type::Primitive(types::Primitive::Int128), "Empty"),
    ] {
        let vec = fill_empty(&Empty::new(t.clone()).into());
        assert_eq!((vec.go_type(), vec.len()), (form, 0), "{t}");
        assert_eq!(vec.typ(), t);
    }
    // A named vector of an empty one is filled too.
    let (nt, _) = named("n", Type::INT64);
    let vec = fill_empty(&Named::new(nt.clone(), Empty::new(Type::INT64).into()).into());
    assert_eq!(vec.typ(), nt);
    assert_eq!(under(&vec).go_type(), "Int");
}

#[test]
fn unimplemented_values_become_errors() {
    let sctx = Context::new();
    let t = Type::Primitive(types::Primitive::Int128);
    let mut b = new_value_builder(&t);
    b.write(&[1, 2]);
    let vec = b.build(&sctx);
    assert_eq!(vec.kind(), Kind::Error);
    assert_eq!(sups(&vec), ["error({unimplemented:<int128>,bytes:0x0102})"]);
    assert!(matches!(new_value_builder(&t).build(&sctx), Any::Empty(_)));
}

#[test]
fn forms() {
    assert_eq!(form_of(&ints(&[1])), Some(Form::Flat));
    assert_eq!(form_of(&pick(&ints(&[1]), &[0])), Some(Form::View));
    assert_eq!(
        form_of(&Const::new_int(Type::INT64, 1, 1).into()),
        Some(Form::Const)
    );
    assert_eq!(
        form_of(&Dict::new(ints(&[1]), vec![0], vec![1]).into()),
        Some(Form::Dict)
    );
    assert_eq!(form_of(&Null::new(1).into()), None);
    assert_eq!(Form::View.to_string(), "View");
}

#[test]
fn debug_format() {
    let v = pick(&ints(&[1, 2]), &[1]);
    assert_eq!(
        format(&v),
        "View type=int64 len=1 index=[1]\n   Int type=int64 len=2 values=[1 2]"
    );
    assert_eq!(format_values(&ints(&[1, 2])), "1, 2");
    let d: Any = Dynamic::new(vec![0], vec![strings(&["a"])]).into();
    assert!(format!("{d:?}").starts_with("Dynamic len=1 tags=[0]"));
}

/// A value nested more deeply than superdb decodes is an error from
/// to_values, not a panic.
#[test]
fn to_values_too_deep() {
    let mut v = Value::Int64(1);
    for _ in 0..superdb::MAX_DEPTH + 1 {
        v = Value::Record(vec![("a".into(), v)]);
    }
    let vec = crate::from_values(tx(), std::slice::from_ref(&v)).unwrap();
    let err = to_values(&vec).unwrap_err().to_string();
    assert!(err.contains("nested too deeply"), "{err}");
    crate::stack::grow(|| drop(v));
}

/// Builders nest as deeply as their types, so writing to, building with and
/// dropping one mustn't overflow a thread's stack.
#[test]
fn vbuild_deep() {
    let depth = superdb::MAX_DEPTH - 1;
    let nests: [fn(&Type) -> Type; 4] = [
        |t| tx().lookup_type_array(t),
        |t| {
            tx().lookup_type_record(vec![Field::new("a", t.clone())])
                .unwrap()
        },
        |t| tx().lookup_type_map(&Type::STRING, t),
        |t| tx().lookup_type_error(t),
    ];
    for nest in nests {
        let typ = (0..depth).fold(Type::INT64, |t, _| nest(&t));
        std::thread::Builder::new()
            .stack_size(256 << 10)
            .spawn(move || {
                drop(vbuild::new(&typ));
                let vec = vbuild::new(&typ).build();
                assert_eq!(vec.typ(), typ);
                vbuild::new(&typ).write(&vec);
            })
            .unwrap()
            .join()
            .unwrap();
    }
}

#[test]
fn vbuild_const_and_dict_of_options() {
    // A constant option, and a dict of one, which vbuild used to loop on
    // forever: push_view_or_const leaves a constant option as it is.
    let sctx = Context::new();
    let typ = sctx.lookup_type_option(&Type::INT64);
    let one: Any = OptionVec::new_some(typ.clone(), Int::new(Type::INT64, vec![7]).into()).into();
    let c: Any = Const::new(one, 3).into();
    let d: Any = Dict::new(c.clone(), vec![0, 2, 1, 0], vec![2, 1, 1]).into();
    let mut b = vbuild::DynamicBuilder::new();
    b.write(&c);
    b.write(&d);
    assert_eq!(sups(&b.build()), vec!["some(7)"; 7]);
}

#[test]
fn vbuild_keeps_negative_zero() {
    // Go's builders key floats with ==, so a -0 after a 0 in a constant
    // or dict became 0 (port/DIVERGENCES.md, "vbuild and BSUP: -0 becomes 0").
    let f = |v: f64| -> Any { Float::new(Type::FLOAT64, vec![v]).into() };
    let signs = |vec: &Any| -> Vec<bool> {
        to_values(vec)
            .unwrap()
            .iter()
            .map(|v| match v {
                Value::Float64(x) => x.is_sign_negative(),
                v => panic!("{v:?}"),
            })
            .collect()
    };
    let mut b = vbuild::new(&Type::FLOAT64);
    b.write(&Const::new(f(0.0), 2).into());
    b.write(&Const::new(f(-0.0), 1).into());
    assert_eq!(signs(&b.build()), [false, false, true]);
    let mut b = vbuild::new(&Type::FLOAT64);
    let base: Any = Float::new(Type::FLOAT64, vec![0.0, 1.0]).into();
    b.write(&Dict::new(base, vec![0, 1, 0], vec![2, 1]).into());
    let base: Any = Float::new(Type::FLOAT64, vec![-0.0]).into();
    b.write(&Dict::new(base, vec![0, 0], vec![2]).into());
    assert_eq!(signs(&b.build()), [false, false, false, true, true]);
}

#[test]
fn bsup_column_writer_keeps_negative_zero() {
    // The column encoder's dict of floats keyed 0 and -0 as one value, so
    // a flat column of both read back as two of the first
    // (port/DIVERGENCES.md, "vbuild and BSUP: -0 becomes 0").
    use superdb::bsup::{Frame, FrameIter, ReadAt, Seekable};
    for vals in [
        vec![0.0, -0.0],
        vec![-0.0, 0.0],
        vec![0.0, -0.0, f64::NAN, -0.0],
    ] {
        let vec: Any = Float::new(Type::FLOAT64, vals.clone()).into();
        let mut w = bsup::ColumnWriter::new(Vec::new());
        w.push(&vec).unwrap();
        let bytes: Arc<dyn ReadAt> = Arc::new(w.close().unwrap());
        let sctx = Context::new();
        let mut s = Seekable::new(bytes);
        let mut got = Vec::new();
        while let Some(frame) = s.next_frame().unwrap() {
            if let Frame::Column(c) = frame {
                let v = loader::FrameLoader::new(&sctx, c)
                    .unwrap()
                    .load(&projection::Projection::all())
                    .unwrap();
                for v in to_values(&v).unwrap() {
                    match v {
                        Value::Float64(x) => got.push(x.to_bits()),
                        v => panic!("{v:?}"),
                    }
                }
            }
        }
        let want: Vec<u64> = vals.iter().map(|x| x.to_bits()).collect();
        assert_eq!(got, want, "{vals:?}");
    }
}

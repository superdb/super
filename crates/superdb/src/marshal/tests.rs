//! The expected values and types come from marshaling the same Go values
//! with Go's `super.Marshal` (superdb/super at e57d93de1), except where a
//! test says it checks a static type of Rust's own (see
//! port/DIVERGENCES.md).

use std::collections::HashMap;

use super::*;

/// Go's `type Lit struct { Kind string `json:"kind"`; Value string
/// `json:"value"` }` in package main.
#[derive(Default)]
struct Lit {
    kind: String,
    value: String,
}

impl Marshal for Lit {
    fn lookup_type(m: &Marshaler) -> Result<Type> {
        m.lookup_type_record(vec![
            ("kind", m.lookup_type::<String>()?),
            ("value", m.lookup_type::<String>()?),
        ])
    }
    fn encode_any(&self, m: &Marshaler) -> Result<Value> {
        m.encode_record(vec![
            ("kind", m.encode_value(&self.kind)?),
            ("value", m.encode_value(&self.value)?),
        ])
    }
    fn go_type() -> Option<GoType> {
        Some(GoType {
            name: "Lit",
            scope: "example.com/main",
        })
    }
}

/// A Go interface (`Expr` or `any`), whose static type is `null`.
enum Iface {
    Lit(Lit),
    Int(i64),
    Str(String),
}

impl Marshal for Iface {
    fn lookup_type(_: &Marshaler) -> Result<Type> {
        Ok(Type::NULL)
    }
    fn encode_any(&self, m: &Marshaler) -> Result<Value> {
        match self {
            Iface::Lit(v) => m.encode_value(v),
            Iface::Int(v) => m.encode_value(v),
            Iface::Str(v) => m.encode_value(v),
        }
    }
}

/// Go's `netip.Addr`.  Go marshals its zero value as an `ip` value with an
/// empty body, which Rust rejects as malformed (see port/DIVERGENCES.md),
/// so Rust ports a netip.Addr that may be zero as an `Option<IpAddr>`, whose
/// `None` is `null`.
struct Addr(Option<IpAddr>);

impl Marshal for Addr {
    fn lookup_type(_: &Marshaler) -> Result<Type> {
        Ok(Type::IP)
    }
    fn encode_any(&self, _: &Marshaler) -> Result<Value> {
        Ok(self.0.map_or(Value::Null, Value::Ip))
    }
}

/// Go's
///
/// ```go
/// type Pair struct {
///     A     int8              `super:"a,omitempty" json:"x"`
///     B     []Expr            `json:"b"`
///     C     map[string]uint16 `json:"c"`
///     D     *Lit              `json:"d"`
///     Skip  string            `json:"-"`
///     Plain bool
///     E     []any
///     T     super.Type
///     V     super.Value
///     F     float32 `json:",omitempty"`
///     priv  int
///     Addr  netip.Addr
///     Arr   [2]int16
/// }
/// ```
struct Pair {
    a: i8,
    b: Vec<Option<Iface>>,
    c: Option<BTreeMap<String, u16>>,
    d: Option<Box<Lit>>,
    plain: bool,
    e: Vec<Iface>,
    t: Option<Type>,
    v: Value,
    f: f32,
    addr: Addr,
    arr: [i16; 2],
}

impl Default for Pair {
    fn default() -> Pair {
        Pair {
            a: 0,
            b: Vec::new(),
            c: None,
            d: None,
            plain: false,
            e: Vec::new(),
            t: None,
            v: Value::Null,
            f: 0.0,
            addr: Addr(None),
            arr: [0, 0],
        }
    }
}

/// The record fields of Pair's Go fields, as Go's fieldName names them.
fn pair_names() -> Vec<&'static str> {
    [
        (Some("a,omitempty"), Some("x"), "A"),
        (None, Some("b"), "B"),
        (None, Some("c"), "C"),
        (None, Some("d"), "D"),
        (None, Some("-"), "Skip"),
        (None, None, "Plain"),
        (None, None, "E"),
        (None, None, "T"),
        (None, None, "V"),
        (None, Some(",omitempty"), "F"),
        (None, None, "Addr"),
        (None, None, "Arr"),
    ]
    .into_iter()
    .map(|(s, j, n)| field_name(s, j, n))
    .filter(|n| *n != "-")
    .collect()
}

impl Marshal for Pair {
    fn lookup_type(m: &Marshaler) -> Result<Type> {
        let types = vec![
            m.lookup_type::<i8>()?,
            m.lookup_type::<Vec<Option<Iface>>>()?,
            m.lookup_type::<Option<BTreeMap<String, u16>>>()?,
            m.lookup_type::<Option<Box<Lit>>>()?,
            m.lookup_type::<bool>()?,
            m.lookup_type::<Vec<Iface>>()?,
            m.lookup_type::<Option<Type>>()?,
            m.lookup_type::<Value>()?,
            m.lookup_type::<f32>()?,
            m.lookup_type::<Addr>()?,
            m.lookup_type::<[i16; 2]>()?,
        ];
        m.lookup_type_record(pair_names().into_iter().zip(types).collect())
    }
    fn encode_any(&self, m: &Marshaler) -> Result<Value> {
        let vals = vec![
            m.encode_value(&self.a)?,
            m.encode_value(&self.b)?,
            m.encode_value(&self.c)?,
            m.encode_value(&self.d)?,
            m.encode_value(&self.plain)?,
            m.encode_value(&self.e)?,
            m.encode_value(&self.t)?,
            m.encode_value(&self.v)?,
            m.encode_value(&self.f)?,
            m.encode_value(&self.addr)?,
            m.encode_value(&self.arr)?,
        ];
        m.encode_record(pair_names().into_iter().zip(vals).collect())
    }
    fn go_type() -> Option<GoType> {
        Some(GoType {
            name: "Pair",
            scope: "example.com/main",
        })
    }
}

fn lit(kind: &str, value: &str) -> Lit {
    Lit {
        kind: kind.into(),
        value: value.into(),
    }
}

#[test]
fn field_names() {
    assert_eq!(
        pair_names(),
        ["a", "b", "c", "d", "Plain", "E", "T", "V", "F", "Addr", "Arr"]
    );
    assert_eq!(field_name(Some(""), Some("j"), "N"), "j");
    assert_eq!(field_name(None, None, "N"), "N");
}

#[test]
fn zero_struct() {
    let sctx = Context::new();
    let v = marshal(&sctx, &Pair::default()).unwrap();
    assert_eq!(
        v.typ(&sctx).to_string(),
        "{a:int8,b:[null],c:null,d:null,Plain:bool,E:[null],T:null,V:super(all),F:float32,Addr:null,Arr:[int16]}"
    );
    let Value::Record(fields) = &v else { panic!() };
    // Go's zero netip.Addr is an ip value with an empty body (see Addr).
    assert_eq!(fields[9].1, Value::Null);
    assert_eq!(fields[1].1.to_string(), "[]::[null]");
    // Pair's static type by Rust's rules, not Go's: Pair's lookup_type
    // leaves out the fields it doesn't encode, and a leaf type's static
    // type is the type of its values.  Go's is
    // {a:int8,b:[null],c:map{string:uint16},d:{kind:string,value:string},
    // "-":string,Plain:bool,E:[null],T:null,V:{typ:null,base:uint8,
    // len:uint64},F:float32,priv:int64,Addr:{addr:{hi:uint64,lo:uint64},
    // z:{value:{isV6:bool,zoneV6:string}}},Arr:[int16]}.
    assert_eq!(
        Marshaler::new(&sctx)
            .lookup_type::<Pair>()
            .unwrap()
            .to_string(),
        "{a:int8,b:[null],c:map{string:uint16},d:{kind:string,value:string},Plain:bool,E:[null],T:type,V:super(all),F:float32,Addr:ip,Arr:[int16]}"
    );
}

#[test]
fn full_struct() {
    let sctx = Context::new();
    let p = Pair {
        a: -1,
        b: vec![Some(Iface::Lit(lit("Lit", "x"))), None],
        c: Some(
            [("zz", 1), ("a", 2), ("mmm", 3), ("b", 4)]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        ),
        d: Some(Box::new(lit("Lit", "y"))),
        plain: true,
        e: vec![Iface::Int(1), Iface::Str("s".into()), Iface::Int(2)],
        t: Some(Type::INT64),
        v: Value::String("v".into()),
        f: 1.5,
        addr: Addr(Some("10.0.0.1".parse().unwrap())),
        arr: [1, 2],
    };
    let v = marshal(&sctx, &p).unwrap();
    assert_eq!(
        v.typ(&sctx).to_string(),
        "{a:int8,b:[null|{kind:string,value:string}],c:map{string:uint16},d:{kind:string,value:string},Plain:bool,E:[int64|string],T:type,V:super(all),F:float32,Addr:ip,Arr:[int16]}"
    );
    let Value::Record(fields) = &v else { panic!() };
    // Map entries are in the order of their keys' encodings.
    assert_eq!(
        fields[2].1.to_string(),
        r#"map{"a":2::uint16,"b":4::uint16,"zz":1::uint16,"mmm":3::uint16}"#
    );
    let Value::Array(_, elems) = &fields[5].1 else {
        panic!()
    };
    assert!(elems.iter().all(|e| matches!(e, Value::Union(..))));
    assert_eq!(fields[7].1.to_string(), r#""v""#);
}

#[test]
fn empty_slices_have_static_types() {
    let sctx = Context::new();
    let m = Marshaler::new(&sctx);
    let s = |v: Value| v.typ(&sctx).to_string();
    assert_eq!(s(m.marshal(&Vec::<Iface>::new()).unwrap()), "[null]");
    assert_eq!(
        s(m.marshal(&Vec::<Option<Box<Lit>>>::new()).unwrap()),
        "[{kind:string,value:string}]"
    );
    assert_eq!(
        s(m.marshal(&Vec::<Vec<String>>::new()).unwrap()),
        "[[string]]"
    );
    assert_eq!(
        s(m.marshal(&BTreeMap::<String, Vec<isize>>::new()).unwrap()),
        "map{string:[int64]}"
    );
    // The static types of leaf types are Rust's own (Go's are [null],
    // [{typ:null,base:uint8,len:uint64}], a record of netip.Addr's fields,
    // and [int64]).
    assert_eq!(s(m.marshal(&Vec::<Type>::new()).unwrap()), "[type]");
    assert_eq!(s(m.marshal(&Vec::<Value>::new()).unwrap()), "[super(all)]");
    assert_eq!(s(m.marshal(&Vec::<IpAddr>::new()).unwrap()), "[ip]");
    assert_eq!(
        s(m.marshal(&Vec::<crate::ser::Timestamp>::new()).unwrap()),
        "[timestamp]"
    );
}

#[test]
fn mixed_map_is_an_error() {
    let sctx = Context::new();
    let mut m = HashMap::new();
    m.insert("a".to_string(), Iface::Int(1));
    m.insert("b".to_string(), Iface::Str("x".into()));
    let err = marshal(&sctx, &m).unwrap_err();
    assert_eq!(err.to_string(), "map has mixed value types");
}

#[test]
fn named_types() {
    let p = Pair {
        d: Some(Box::new(lit("Lit", ""))),
        ..Pair::default()
    };
    let mut m = Marshaler::new(&Context::new());
    m.decorate(TypeStyle::Simple);
    let v = m.marshal(&p).unwrap();
    assert_eq!(v.typ(m.context()).to_string(), "Pair");
    let Value::Named(_, rec) = &v else { panic!() };
    let Value::Record(fields) = &**rec else {
        panic!()
    };
    assert_eq!(fields[3].1.typ(m.context()).to_string(), "Lit");

    let mut m = Marshaler::new(&Context::new());
    m.decorate(TypeStyle::Scoped);
    let v = m.marshal(&lit("Lit", "")).unwrap();
    let Value::Named(named, _) = &v else { panic!() };
    assert_eq!((named.scope(), named.name()), ("example.com/main", "Lit"));

    let mut m = Marshaler::new(&Context::new());
    m.named_bindings(&[(
        "MyLit",
        GoType {
            name: "Lit",
            scope: "example.com/main",
        },
    )]);
    let v = m.marshal(&vec![Some(Box::new(lit("Lit", "")))]).unwrap();
    assert_eq!(v.typ(m.context()).to_string(), "[MyLit]");
}

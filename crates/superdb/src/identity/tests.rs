//! Tests of identities against the test vectors in
//! `tests/data/scoped-types.json`, which other implementations share.

use crate::Value;
use std::sync::Arc;

use super::*;
use crate::typedefs::{TypeDefs, TypeDefsEncoder, TypeDefsMapper};
use crate::typevalue::{decode_type_value, encode_type_value};
use serde::de::{self, Deserialize};

/// A JSON value whose objects keep their order.
#[derive(Debug)]
enum J {
    N(u64),
    S(String),
    A(Vec<J>),
    O(Vec<(String, J)>),
}

impl<'de> Deserialize<'de> for J {
    fn deserialize<D: de::Deserializer<'de>>(d: D) -> std::result::Result<J, D::Error> {
        struct V;
        impl<'de> de::Visitor<'de> for V {
            type Value = J;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("JSON")
            }
            fn visit_u64<E>(self, v: u64) -> std::result::Result<J, E> {
                Ok(J::N(v))
            }
            fn visit_str<E>(self, v: &str) -> std::result::Result<J, E> {
                Ok(J::S(v.to_string()))
            }
            fn visit_seq<A: de::SeqAccess<'de>>(
                self,
                mut a: A,
            ) -> std::result::Result<J, A::Error> {
                let mut out = Vec::new();
                while let Some(v) = a.next_element()? {
                    out.push(v);
                }
                Ok(J::A(out))
            }
            fn visit_map<A: de::MapAccess<'de>>(
                self,
                mut a: A,
            ) -> std::result::Result<J, A::Error> {
                let mut out = Vec::new();
                while let Some(kv) = a.next_entry()? {
                    out.push(kv);
                }
                Ok(J::O(out))
            }
        }
        d.deserialize_any(V)
    }
}

impl J {
    fn get(&self, key: &str) -> Option<&J> {
        let J::O(o) = self else { return None };
        o.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    fn str(&self) -> &str {
        let J::S(s) = self else { panic!("{self:?}") };
        s
    }

    fn list(&self) -> &[J] {
        let J::A(a) = self else { panic!("{self:?}") };
        a
    }

    fn num(&self) -> u64 {
        let J::N(n) = self else { panic!("{self:?}") };
        *n
    }
}

fn vectors() -> J {
    serde_json::from_str(include_str!("../../tests/data/scoped-types.json")).unwrap()
}

fn uuid(s: &str) -> [u8; 16] {
    let digits = s.replace('-', "");
    let mut b = [0; 16];
    for (i, b) in b.iter_mut().enumerate() {
        *b = u8::from_str_radix(&digits[2 * i..2 * i + 2], 16).unwrap();
    }
    b
}

/// Adds the type `t` of a vector to `g`, whose named types are `keys`.
fn node(g: &mut Graph, sctx: &Context, keys: &[&str], t: &J) -> Result<usize> {
    let wrapped = |code, g: &mut Graph, t| {
        let n = node(g, sctx, keys, t)?;
        g.wrapped(code, n)
    };
    let (kind, v) = match t {
        J::S(name) => return Ok(g.typ(Type::Primitive(Primitive::from_name(name).unwrap()))),
        J::O(o) => (&o[0].0, &o[0].1),
        t => panic!("{t:?}"),
    };
    match kind.as_str() {
        "named" => {
            let d = keys.iter().position(|k| *k == v.str()).unwrap();
            Ok(g.named(d))
        }
        "record" => {
            let mut fields = Vec::new();
            for f in v.list() {
                let n = node(g, sctx, keys, &f.list()[1])?;
                fields.push((f.list()[0].str().to_string(), n));
            }
            g.record(fields)
        }
        "union" => {
            let mut members = Vec::new();
            for m in v.list() {
                members.push(node(g, sctx, keys, m)?);
            }
            g.union(members)
        }
        "map" => {
            let key = node(g, sctx, keys, &v.list()[0])?;
            let val = node(g, sctx, keys, &v.list()[1])?;
            Ok(g.map(key, val))
        }
        "ref" => {
            let key = node(g, sctx, keys, &v.list()[1])?;
            Ok(g.ref_type(uuid(v.list()[0].str()), key))
        }
        "array" => wrapped(TV_ARRAY, g, v),
        "set" => wrapped(TV_SET, g, v),
        "error" => wrapped(TV_ERROR, g, v),
        "super" => wrapped(TV_SUPER, g, v),
        "option" => wrapped(TV_OPTION, g, v),
        "enum" => {
            let symbols = v.list().iter().map(|s| s.str().to_string()).collect();
            Ok(g.typ(sctx.lookup_type_enum(symbols)))
        }
        "enum_n" => {
            let symbols = (0..v.num()).map(|i| format!("symbol{i}")).collect();
            Ok(g.typ(sctx.lookup_type_enum(symbols)))
        }
        "decimal" => {
            let (p, s) = (v.list()[0].num() as u32, v.list()[1].num() as u32);
            Ok(g.typ(sctx.lookup_type_decimal(p, s)))
        }
        kind => panic!("{kind}"),
    }
}

/// Defines the types of a case in `sctx`, in the order given by `order`.
fn define(sctx: &Context, types: &[(String, J)], order: &[usize]) -> Result<Vec<Type>> {
    let mut g = Graph::new(sctx, true);
    let keys: Vec<&str> = order.iter().map(|&i| types[i].0.as_str()).collect();
    for &i in order {
        let t = &types[i].1;
        g.declare(Def {
            scope: t.get("scope").unwrap().str().into(),
            name: t.get("name").unwrap().str().to_string(),
            labels: t.get("label").map(|l| l.num() as u32).into_iter().collect(),
            claim: None,
        });
    }
    for (d, &i) in order.iter().enumerate() {
        let n = node(&mut g, sctx, &keys, types[i].1.get("def").unwrap())?;
        g.define(d, n)?;
    }
    g.finish()?;
    let mut out = vec![Type::NULL; types.len()];
    for (d, &i) in order.iter().enumerate() {
        out[i] = g.types[d].clone().unwrap();
    }
    Ok(out)
}

fn identity_hex(sctx: &Context, t: &Type) -> String {
    let Type::Named(n) = t else { panic!("{t:?}") };
    hex(&sctx.identity_of(n).unwrap())
}

#[test]
fn scopes_and_names() {
    let v = vectors();
    let each = |of: &str, kind: &str, f: &dyn Fn(&str) -> bool| {
        let list = v.get(of).unwrap().get(kind).unwrap().list();
        assert!(!list.is_empty());
        for s in list {
            assert_eq!(f(s.str()), kind == "valid", "{of} {s:?}");
        }
    };
    let scope = |s: &str| s.is_empty() || crate::check_scope(s).is_ok();
    let name = |s: &str| crate::scope::check_type_name(s).is_ok();
    for kind in ["valid", "invalid"] {
        each("scopes", kind, &scope);
        each("names", kind, &name);
    }
}

#[test]
fn test_vectors() {
    let v = vectors();
    for case in v.get("cases").unwrap().list() {
        let what = case.get("name").unwrap().str();
        let J::O(types) = case.get("types").unwrap() else {
            panic!()
        };
        let forward: Vec<usize> = (0..types.len()).collect();
        let backward: Vec<usize> = forward.iter().rev().copied().collect();
        if let Some(err) = case.get("error") {
            let want = match err.str() {
                "duplicate union member" => "union has a member twice",
                _ => "is bound to itself",
            };
            for order in [&forward, &backward] {
                let sctx = Context::new();
                let e = define(&sctx, types, order).unwrap_err().to_string();
                assert!(e.contains(want), "{what}: {e}");
                // Nothing is left half defined.
                let e = define(&sctx, types, order).unwrap_err().to_string();
                assert!(e.contains(want), "{what}: {e}");
            }
            continue;
        }
        let sctx = Context::new();
        let got = define(&sctx, types, &forward).unwrap();
        // Another definition of the types finds them, in either order.
        for order in [&forward, &backward] {
            assert_eq!(define(&sctx, types, order).unwrap(), got, "{what}");
        }
        let other = Context::new();
        assert_eq!(define(&other, types, &backward).unwrap(), got, "{what}");
        let mut enc = TypeDefsEncoder::new();
        let mut ids = Vec::new();
        for ((key, want), t) in types.iter().zip(&got) {
            let want = |field: &str| want.get(field).map(|s| s.str().to_string());
            let what = format!("{what}: {key}");
            assert_eq!(Some(identity_hex(&sctx, t)), want("identity"), "{what}");
            assert_eq!(Some(identity_hex(&other, t)), want("identity"), "{what}");
            let Type::Named(n) = t else { unreachable!() };
            let canon = if n.cycle().is_empty() {
                assert_eq!(want("cycle"), None, "{what}");
                canonical(&sctx, n.scope(), n.name(), n.inner()).unwrap()
            } else {
                let members: Vec<_> = n.cycle().iter().cloned().map(Member::Named).collect();
                let (cycle, bytes) = Cycle::new(&sctx, None, &members).unwrap();
                assert_eq!(Some(hex(&bytes)), want("cycle"), "{what}");
                let mut b = vec![1];
                put_name(&mut b, n.scope());
                put_name(&mut b, n.name());
                b.extend(blake3::derive_key(CYCLE_CONTEXT, &bytes));
                put_uvarint(&mut b, cycle.ranks[&Key::Named(n.id())] as u64);
                b
            };
            assert_eq!(Some(hex(&canon)), want("canonical"), "{what}");
            let tv = encode_type_value(t).unwrap();
            assert_eq!(Some(hex(&tv)), want("type_value"), "{what}");
            for sctx in [&sctx, &other, &Context::new()] {
                let u = decode_type_value(sctx, &tv).unwrap();
                assert_eq!(&u, t, "{what}");
                assert_eq!(Some(identity_hex(sctx, &u)), want("identity"), "{what}");
            }
            assert_eq!(&Context::new().translate_type(t).unwrap(), t, "{what}");
            ids.push(enc.lookup_type(t).unwrap());
        }
        let bytes = enc.bytes();
        let want = case.get("typedefs").unwrap().str();
        assert_eq!(hex(&bytes), want, "{what}");
        let defs = Arc::new(TypeDefs::from_bytes(&bytes).unwrap());
        for sctx in [sctx, Context::new()] {
            let mut m = TypeDefsMapper::new(&sctx, defs.clone());
            for (&id, t) in ids.iter().zip(&got) {
                assert_eq!(m.lookup_type(id).as_ref(), Some(t), "{what}");
            }
        }
    }
}

const SCOPE: &str = "acme.com/billing";

/// Version `n` of a record type, `User` in `SCOPE`, with `labels`.
fn user(sctx: &Context, n: usize, labels: &[u32]) -> Type {
    let fields = (0..n).map(|i| Field::new(format!("f{i}"), Type::INT64));
    let rec = sctx.lookup_type_record(fields.collect()).unwrap();
    let t = sctx.lookup_type_scoped(SCOPE, "User", &rec).unwrap();
    let Type::Named(named) = &t else {
        unreachable!()
    };
    sctx.add_labels(named, labels);
    t
}

fn labels(t: &Type) -> Vec<u32> {
    let Type::Named(named) = t else { panic!() };
    named.labels()
}

fn table(types: &[&Type]) -> (Arc<TypeDefs>, Vec<u32>) {
    let mut enc = TypeDefsEncoder::new();
    let ids = types.iter().map(|t| enc.lookup_type(t).unwrap()).collect();
    let defs = TypeDefs::from_bytes(&enc.bytes()).unwrap();
    (Arc::new(defs), ids)
}

#[test]
fn versions_coexist() {
    let sctx = Context::new();
    let (one, two) = (user(&sctx, 1, &[]), user(&sctx, 2, &[]));
    assert_ne!(one, two);
    assert_eq!(user(&sctx, 1, &[]), one);
    let global = sctx.lookup_type_named("User", &Type::INT64).unwrap();
    assert_ne!(one, global);
    // In order of scope, name and hash.
    let u = sctx.must_lookup_type_union(&[two.clone(), one.clone(), global.clone()]);
    let Type::Union(members) = &u else {
        unreachable!()
    };
    assert_eq!(members[0], global);
    assert_eq!(members.len(), 3);
    // Types of other contexts are the same, whatever they're labeled.
    let other = Context::new();
    let two2 = user(&other, 2, &[7]);
    assert_eq!(two, two2);
    assert_eq!(two.hash_value(), two2.hash_value());
    assert_ne!(one, two2);
    let mut fuser = crate::Fuser::new(&sctx);
    for t in [&one, &two, &two2] {
        fuser.fuse(t).unwrap();
    }
    let fused = fuser.fused_type().unwrap();
    let Type::Super(fused) = &fused else {
        panic!("{fused:?}")
    };
    assert_eq!(
        **fused,
        sctx.must_lookup_type_union(&[one.clone(), two.clone()])
    );
}

/// The rows of the table of labels, in both orders: none is an error, and
/// the types have all of their labels.
#[test]
fn labels_never_conflict() {
    for (a, b, want) in [
        ((1, vec![]), (1, vec![1]), vec![vec![1], vec![1]]),
        ((1, vec![2]), (1, vec![1]), vec![vec![1, 2], vec![1, 2]]),
        ((1, vec![1]), (2, vec![1]), vec![vec![1], vec![1]]),
        (
            (1, vec![1, 3]),
            (2, vec![1, 2]),
            vec![vec![1, 3], vec![1, 2]],
        ),
    ] {
        for swap in [false, true] {
            let sctx = Context::new();
            let mut got = [Type::NULL, Type::NULL];
            for i in if swap { [1, 0] } else { [0, 1] } {
                let (n, labels) = [&a, &b][i];
                let t = user(&Context::new(), *n, labels);
                let (defs, ids) = table(&[&t]);
                got[i] = TypeDefsMapper::new(&sctx, defs)
                    .lookup_type(ids[0])
                    .unwrap();
                assert_eq!(got[i], t);
            }
            let have: Vec<_> = got.iter().map(labels).collect();
            assert_eq!(have, want);
            // They're all in tables made from the context's types, and in
            // its own.
            let (defs, ids) = table(&[&got[0], &got[1]]);
            let own = [got[0].type_id(), got[1].type_id()];
            for (defs, ids) in [
                (defs, &ids[..]),
                (Arc::new(sctx.type_defs_snapshot()), &own[..]),
            ] {
                let defs = Arc::new(TypeDefs::from_bytes(&defs.bytes()).unwrap());
                let mut m = TypeDefsMapper::new(&Context::new(), defs);
                let have: Vec<_> = ids
                    .iter()
                    .map(|&id| labels(&m.lookup_type(id).unwrap()))
                    .collect();
                assert_eq!(have, want);
            }
            // They're translated with the types.
            let other = Context::new();
            let have: Vec<_> = got
                .iter()
                .map(|t| labels(&other.translate_type(t).unwrap()))
                .collect();
            assert_eq!(have, want);
        }
    }
}

/// An encoder writes a label that's learned after the type is entered.
#[test]
fn late_labels() {
    let sctx = Context::new();
    let t = user(&sctx, 1, &[]);
    let mut enc = TypeDefsEncoder::new();
    let id = enc.lookup_type(&t).unwrap();
    user(&sctx, 1, &[2]);
    user(&sctx, 1, &[1]);
    let defs = Arc::new(TypeDefs::from_bytes(&enc.bytes()).unwrap());
    let got = TypeDefsMapper::new(&Context::new(), defs)
        .lookup_type(id)
        .unwrap();
    assert_eq!(labels(&got), [1, 2]);
}

#[test]
fn bad_tables() {
    let map = |bytes: &[u8]| {
        let sctx = Context::new();
        let defs = Arc::new(TypeDefs::from_bytes(bytes).unwrap());
        let mut m = TypeDefsMapper::new(&sctx, defs.clone());
        let id = 47 + defs.n_types() as u32;
        m.lookup_type(id).ok_or_else(|| m.error(id).to_string())
    };
    let build = |typedefs: &[Vec<u8>]| {
        let mut b = Vec::new();
        put_uvarint(&mut b, typedefs.len() as u64);
        let mut off = 0;
        for t in typedefs {
            put_uvarint(&mut b, off as u64);
            off += t.len();
        }
        b.extend(typedefs.concat());
        b
    };
    let scope = |s: &str| {
        let mut b = vec![12];
        put_name(&mut b, s);
        b
    };
    let sctx = Context::new();
    let t = sctx.lookup_type_scoped(SCOPE, "ID", &Type::INT64).unwrap();
    let Type::Named(n) = &t else { unreachable!() };
    let named = |scope: u8, name: &str, identity: &Identity, label: u8| {
        let mut b = vec![13, scope];
        put_name(&mut b, name);
        b.extend(identity);
        b.extend([0, 0, 0, label, 0, 0, 0, 8]);
        b
    };
    let id = n.identity().unwrap();
    let good = map(&build(&[scope(SCOPE), named(48, "ID", id, 0)]));
    assert_eq!(good, Ok(t.clone()));
    // Entries that differ in their labels are one type.
    let two = map(&build(&[
        scope(SCOPE),
        named(48, "ID", id, 3),
        named(48, "ID", id, 1),
    ]));
    assert_eq!(labels(&two.unwrap()), [1, 3]);
    let bad = |typedefs: &[Vec<u8>], want: &str| {
        assert_eq!(
            map(&build(typedefs)).unwrap_err(),
            format!("malformed BSUP: {want}")
        );
    };
    let mut wrong = *id;
    wrong[15] ^= 1;
    bad(
        &[scope(SCOPE), named(48, "ID", &wrong, 0)],
        &format!(
            "the definition of type acme.com/billing.ID has hash {}, not {}",
            hex(id),
            hex(&wrong)
        ),
    );
    for label in [0, 1] {
        bad(
            &[
                scope(SCOPE),
                named(48, "ID", id, label),
                named(48, "ID", id, label),
            ],
            "typedefs table repeats a type",
        );
    }
    bad(
        &[scope(SCOPE), named(48, "ID", id, 0), named(48, "ID", id, 1)],
        "typedefs table repeats a type",
    );
    bad(
        &[scope(SCOPE), scope(SCOPE), named(48, "ID", id, 0)],
        "bad scope at type ID 49",
    );
    bad(&[scope(""), vec![1, 8]], "bad scope at type ID 48");
    // A scope isn't a type, and only a scope is a scope.
    bad(&[scope(SCOPE), vec![1, 48]], "bad typedef for type ID 48");
    bad(
        &[scope(SCOPE), vec![1, 8], named(49, "ID", id, 0)],
        "bad typedef for type ID 50",
    );
    let bad_scope = map(&build(&[scope("acme"), named(48, "ID", id, 0)]));
    assert_eq!(
        bad_scope.unwrap_err(),
        r#"malformed BSUP: scope "acme": host must have a dot, as in "example.com""#
    );
    let bad_name = map(&build(&[scope(SCOPE), named(48, "a.b", id, 0)]));
    assert!(bad_name.unwrap_err().contains("can't contain"));
}

#[test]
fn labels_in_type_values() {
    let t = user(&Context::new(), 1, &[5, 2]);
    let tv = encode_type_value(&t).unwrap();
    let sctx = Context::new();
    assert!(labels(&decode_type_value(&sctx, &tv).unwrap()).is_empty());
    let fused = crate::encode_fused_type_value(&t);
    assert_ne!(tv, fused);
    let err = decode_type_value(&sctx, &fused).unwrap_err();
    assert_eq!(err.to_string(), "malformed BSUP: type value has a label");
    assert_eq!(labels(&sctx.lookup_fused_type(&fused).unwrap()), [2]);
}

/// Values of two versions, and of type values with labels, are the same
/// when they're written as BSUP and read back.
#[test]
fn bsup_roundtrip() {
    use crate::bsup::{Reader, Writer, WriterOptions};
    use crate::Value;
    let sctx = Context::new();
    let value = |t: &Type| {
        let Type::Named(n) = t else { unreachable!() };
        let fields = n.inner().fields().unwrap();
        let rec = fields.iter().map(|f| (f.name.clone(), Value::Int64(1)));
        Value::Named(n.clone(), Box::new(Value::Record(rec.collect())))
    };
    let (one, two) = (user(&sctx, 1, &[1]), user(&sctx, 2, &[1, 2]));
    // Version 3 is only in type values.
    let three = user(&sctx, 3, &[3]);
    let vals = [
        value(&one),
        value(&two),
        Value::Type(sctx.lookup_type_array(&three)),
        value(&one),
    ];
    for column_frames in [false, true] {
        let opts = WriterOptions {
            column_frames,
            ..WriterOptions::default()
        };
        let mut w = Writer::with_options(Vec::new(), opts);
        vals.iter().for_each(|v| w.write_value(v).unwrap());
        let b = w.finish().unwrap();
        let mut r = Reader::new(&b[..]);
        let got: Vec<Value> = r.by_ref().collect::<Result<_>>().unwrap();
        assert_eq!(got, vals);
        let sctx = r.context();
        assert_eq!(labels(&got[0].typ(sctx)), [1]);
        assert_eq!(labels(&got[1].typ(sctx)), [1, 2]);
        assert_eq!(labels(&user(sctx, 3, &[])), [3]);
        let fused = r.fused_types()[0].clone().unwrap();
        let members = sctx.must_lookup_type_union(&[one.clone(), two.clone(), Type::TYPE]);
        assert_eq!(fused, sctx.must_lookup_type_super(&members));
    }
}

/// Threads that define the types of one cycle at once get the same types.
#[test]
fn concurrent_cycles() {
    let v = vectors();
    let cases = v.get("cases").unwrap().list();
    for name in ["mutually recursive", "JSON", "cycle over a cycle"] {
        let case = cases
            .iter()
            .find(|c| c.get("name").unwrap().str() == name)
            .unwrap();
        let J::O(types) = case.get("types").unwrap() else {
            panic!()
        };
        let order: Vec<usize> = (0..types.len()).collect();
        for _ in 0..20 {
            let sctx = Context::new();
            let got: Vec<Vec<Type>> = std::thread::scope(|s| {
                let threads: Vec<_> = (0..4)
                    .map(|_| s.spawn(|| define(&sctx, types, &order).unwrap()))
                    .collect();
                threads.into_iter().map(|t| t.join().unwrap()).collect()
            });
            assert!(got.iter().all(|g| *g == got[0]), "{name}");
        }
    }
}

/// A small table can describe a definition too large to hash, which is an
/// error rather than a hang.
#[test]
fn huge_definitions() {
    let sctx = Context::new();
    let mut t = Type::INT64;
    for _ in 0..64 {
        t = sctx.lookup_type_map(&t, &t);
    }
    let err = sctx.lookup_type_scoped(SCOPE, "T", &t).unwrap_err();
    assert_eq!(err.to_string(), "definition of a named type is too large");
    for _ in 0..64 {
        t = sctx.must_lookup_type_union(&[sctx.lookup_type_array(&t), sctx.lookup_type_set(&t)]);
    }
    assert!(sctx.lookup_type_scoped(SCOPE, "T", &t).is_err());
}

#[test]
fn deep_definitions() {
    let sctx = Context::new();
    let mut t = Type::INT64;
    for _ in 0..crate::typedefs::MAX_TYPE_DEPTH - 1 {
        t = sctx.lookup_type_array(&t);
    }
    let t = sctx.lookup_type_scoped(SCOPE, "T", &t).unwrap();
    let (defs, ids) = table(&[&t]);
    let mut m = TypeDefsMapper::new(&Context::new(), defs);
    assert!(m.lookup_type(ids[0]).is_some());
    // A chain of named types, of which each is hashed.
    let mut t = Type::INT64;
    for i in 0..5_000 {
        t = sctx.lookup_type_named(&format!("n{i}"), &t).unwrap();
        t = sctx.lookup_type_array(&t);
    }
    sctx.lookup_type_scoped(SCOPE, "T", &t).unwrap();
}

/// Threads that define the same versions of recursive types in one context,
/// by table, by type value and by definition, get the same types.
#[test]
fn concurrent_definitions() {
    let text = format!(
        "scope b=\"{SCOPE}\"\n\
         type b.A@1={{x:int64,n:[b.B]}}\ntype b.B={{y:string,n:[b.A@1]}}\n\
         type b.A@2={{x:b.B,old:[b.A@1]}}\n<b.A@2>\n"
    );
    let sctx = Context::new();
    let mut r = crate::sup::Reader::new(&sctx, text.as_bytes());
    let Some(crate::Value::Type(ref t)) = r.read().unwrap() else {
        panic!()
    };
    let tv = encode_type_value(t).unwrap();
    let (defs, ids) = table(&[t]);
    for _ in 0..500 {
        let sctx = Context::new();
        let start = std::sync::Barrier::new(8);
        let types: Vec<Type> = std::thread::scope(|s| {
            let threads: Vec<_> = (0..8)
                .map(|i| {
                    let (sctx, start, defs, ids, tv, t) = (&sctx, &start, &defs, &ids, &tv, t);
                    s.spawn(move || {
                        start.wait();
                        match i % 3 {
                            0 => sctx.lookup_by_value(tv).unwrap(),
                            1 => sctx.translate_type(t).unwrap(),
                            _ => TypeDefsMapper::new(sctx, defs.clone())
                                .lookup_type(ids[0])
                                .unwrap(),
                        }
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        for u in &types {
            assert_eq!(u.type_id(), types[0].type_id());
            assert_eq!(encode_type_value(u).unwrap(), tv);
            assert_eq!(labels(u), [2]);
        }
    }
}

/// An option of an option type is malformed, unless the option type is by way
/// of a global type.
#[test]
fn options_of_options() {
    let sctx = Context::new();
    let option = sctx.lookup_type_option(&Type::INT64);
    let scoped = |name: &str, t: &Type| sctx.lookup_type_scoped(SCOPE, name, t).unwrap();
    let global = sctx.lookup_type_named("G", &option).unwrap();
    for (inner, ok) in [
        (global.clone(), true),
        (scoped("A", &global), true),
        (scoped("B", &option), false),
        (scoped("N", &Type::NONE), false),
    ] {
        let t = scoped("T", &sctx.lookup_type_option(&inner));
        let (defs, ids) = table(&[&t]);
        let mut m = TypeDefsMapper::new(&Context::new(), defs);
        assert_eq!(m.lookup_type(ids[0]).is_some(), ok, "{inner}");
        let tv = encode_type_value(&t).unwrap();
        assert_eq!(
            decode_type_value(&Context::new(), &tv).is_ok(),
            ok,
            "{inner}"
        );
    }
}

#[test]
fn types_in_scope() {
    let types = |sctx: &Context, text: &str| {
        let Value::Type(Type::Record(ref fields)) = crate::sup::parse_value(sctx, text).unwrap()
        else {
            panic!("{text}");
        };
        fields.iter().map(|f| f.ty.clone()).collect::<Vec<_>>()
    };
    let globals = types(
        &Context::new(),
        "scope b=\"b.com\" type b.X=string
        type Tree={v:Point,kids:[Tree],up?:Leaf,x:b.X} type Leaf=map{int64:Tree|string}
        type Point={x:int64} <{t:Tree,l:Leaf,p:Point}>",
    );
    let sctx = Context::new();
    let scoped = sctx.lookup_types_in_scope("a.com/m", &globals).unwrap();
    // They're the types that SUP declares.
    let want = types(
        &sctx,
        "scope b=\"b.com\" type b.X=string scope m=\"a.com/m\"
        type m.Tree={v:m.Point,kids:[m.Tree],up?:m.Leaf,x:b.X}
        type m.Leaf=map{int64:m.Tree|string}
        type m.Point={x:int64} <{t:m.Tree,l:m.Leaf,p:m.Point}>",
    );
    assert_eq!(scoped, want);
    assert!(sctx.lookup_types_in_scope("m", &globals).is_err());
    let int = [Type::INT64];
    assert!(sctx.lookup_types_in_scope("a.com", &int).is_err());
}

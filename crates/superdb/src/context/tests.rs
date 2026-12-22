//! Tests that the context assigns type IDs as Go's `super.Context` does.
//! The expected IDs come from running the same sequence of calls against
//! the Go implementation (superdb/super at e57d93de1).

use super::*;
use crate::types::Field;

fn field(name: &str, ty: &Type) -> Field {
    Field::new(name, ty.clone())
}

#[test]
fn lookup_ids_match_go() {
    let c = Context::new();
    let rec = c.must_lookup_type_record(vec![field("a", &Type::INT64), field("b", &Type::STRING)]);
    let ids = |t: &Type| (t.type_id(), t.to_string());
    assert_eq!(ids(&rec), (48, "{a:int64,b:string}".into()));
    assert_eq!(c.lookup_type_array(&rec).type_id(), 49);
    assert_eq!(c.lookup_type_set(&Type::STRING).type_id(), 50);
    assert_eq!(c.lookup_type_map(&Type::STRING, &Type::INT64).type_id(), 51);
    let u1 = c.must_lookup_type_union(&[Type::STRING, Type::INT64]);
    assert_eq!(ids(&u1), (52, "int64|string".into()));
    let u2 = c.must_lookup_type_union(&[Type::INT64, Type::STRING]);
    assert_eq!(u2.type_id(), 52);
    assert_eq!(u1, u2);
    let e = c.lookup_type_enum(vec!["a".into(), "b".into()]);
    assert_eq!(e.type_id(), 53);
    assert_eq!(c.lookup_type_decimal(10, 2).type_id(), 54);
    assert_eq!(c.lookup_type_error(&Type::STRING).type_id(), 55);
    let foo = c.lookup_type_named("foo", &rec).unwrap();
    assert_eq!(foo.type_id(), 56);
    // A named type's ID() is its underlying type's.
    assert_eq!(foo.id(), 48);
    assert_eq!(c.lookup_type_named("foo", &rec).unwrap().type_id(), 56);
    assert_eq!(c.lookup_by_name("foo"), Some(foo));
    assert_eq!(c.lookup_type_option(&Type::INT64).type_id(), 57);
    assert_eq!(c.super_all().type_id(), 58);
    c.must_lookup_type_record(vec![field("y", &Type::INT8)]);
    // Every type looks up by its ID.
    for id in 48..=59 {
        assert_eq!(c.lookup_type(id).unwrap().type_id(), id);
    }
    assert!(c.lookup_type(60).is_err());
    assert_eq!(c.lookup_type(8).unwrap(), Type::INT64);
}

#[test]
fn named_rebinding_is_an_error() {
    let c = Context::new();
    c.lookup_type_named("foo", &Type::INT64).unwrap();
    match c.lookup_type_named("foo", &Type::STRING) {
        Err(Error::Redefined(name)) => assert_eq!(name, "foo"),
        r => panic!("{r:?}"),
    }
    assert_eq!(
        c.lookup_by_name("foo").unwrap().under(),
        &Type::INT64,
        "the first binding stands"
    );
}

#[test]
fn decode_and_translate_match_go() {
    let c2 = Context::new();
    let inner = c2.must_lookup_type_record(vec![field("y", &Type::INT16)]);
    let nested = c2.must_lookup_type_record(vec![field("x", &c2.lookup_type_array(&inner))]);
    let tv = encode_type_value(&nested).unwrap();

    // Decoding enters the children before their parents.
    let c3 = Context::new();
    let (t3, rest) = c3.decode_type_value(&tv).unwrap();
    assert!(rest.is_empty());
    assert_eq!(t3.type_id(), 50);
    assert_eq!(c3.lookup_type(48).unwrap().to_string(), "{y:int16}");
    assert_eq!(c3.lookup_type(49).unwrap().to_string(), "[{y:int16}]");

    // Translation into a context with types appends the new ones.
    let c = Context::new();
    for i in 0..12 {
        c.lookup_type_array(&c.lookup_type_set(&Type::Primitive(Primitive::from_id(i).unwrap())));
    }
    assert_eq!(c.n_types(), 24);
    let tr = c.translate_type(&nested).unwrap();
    assert_eq!(tr.type_id(), 48 + 24 + 2);
    assert_eq!(c.translate_type(&nested).unwrap().type_id(), tr.type_id());
    assert!(c.is_local(&tr));
    assert!(!c.is_local(&nested));
    // Types of different contexts with the same encoding are equal.
    assert_eq!(tr, nested);
}

/// The type value Go encodes for `type list={next:list|null}`.
const LIST_TV: &[u8] = &[
    0x37, 0x04, 0x6c, 0x69, 0x73, 0x74, 0x30, 0x01, 0x04, 0x6e, 0x65, 0x78, 0x74, 0x34, 0x02, 0x38,
    0x04, 0x6c, 0x69, 0x73, 0x74, 0x25,
];

#[test]
fn recursive_named_types() {
    // Declared and bound as Go's DeclareTypeNamed and BindTypeNamed.
    let c = Context::new();
    let (list, patch) = c.declare_type_named("list").unwrap();
    let named = Type::Named(list.clone());
    let rec = c.must_lookup_type_record(vec![field("next", &c.nullable(&named))]);
    c.bind_type_named(patch.unwrap(), &rec).unwrap();
    assert_eq!(named.type_id(), 48);
    assert_eq!(rec.type_id(), 50);
    assert_eq!(rec.to_string(), "{next:list|null}");
    assert_eq!(encode_type_value(&named).unwrap(), LIST_TV);

    // Decoded twice into one context and into another, the copies are
    // equal (comparing them must not recurse forever).
    let c5 = Context::new();
    let (a, _) = c5.decode_type_value(LIST_TV).unwrap();
    let (b, _) = c5.decode_type_value(LIST_TV).unwrap();
    assert_eq!(a.type_id(), 48);
    assert_eq!(b.type_id(), 48);
    let c6 = Context::new();
    let (d, _) = c6.decode_type_value(LIST_TV).unwrap();
    assert_eq!(a, b);
    assert_eq!(a, d);
    assert_eq!(d, named);
    assert_eq!(compare_types(&a, &d), std::cmp::Ordering::Equal);
    let hash = |t: &Type| {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        t.hash(&mut h);
        h.finish()
    };
    assert_eq!(hash(&a), hash(&d));
    assert_eq!(a.to_string(), "list");
    assert_eq!(format!("{a:?}"), format!("{d:?}"));
    let mut decls = Vec::new();
    crate::types::declare(&a, &mut Default::default(), &mut decls);
    assert_eq!(decls, ["type list={next:list|null}"]);
}

#[test]
fn bad_named_cycle() {
    // A name bound to itself (with no record in between) is an error.
    let c = Context::new();
    let (n, patch) = c.declare_type_named("loop").unwrap();
    let t = Type::Named(n.clone());
    assert!(c.bind_type_named(patch.unwrap(), &t).is_err());
}

#[test]
fn option_of_none_type_value_is_an_error() {
    // Go's DecodeTypeValue panics on these.
    let c = Context::new();
    let none = Primitive::None.id() as u8;
    let missing = Primitive::Missing.id() as u8;
    for tv in [vec![58, none], vec![58, missing], vec![58, 58, 8]] {
        assert!(c.decode_type_value(&tv).is_err(), "{tv:?}");
    }
    assert_eq!(
        c.decode_type_value(&[58, 8]).unwrap().0.to_string(),
        "option(int64)"
    );
}

/// The type value of `foo={x:foo=int64}`, which defines `foo` again inside
/// its own definition.
const FOO_IN_FOO: &[u8] = &[
    55, 3, b'f', b'o', b'o', 48, 1, 1, b'x', 55, 3, b'f', b'o', b'o', 8,
];

#[test]
fn name_defined_in_its_own_definition_is_an_error() {
    // Go fails cleanly here; Rust used to panic on the unbound type.
    let c = Context::new();
    assert!(c.decode_type_value(FOO_IN_FOO).is_err());
    // The same type value as the body of a value of type type.
    assert!(crate::Value::decode(&Context::new(), &Type::TYPE, FOO_IN_FOO).is_err());
    // A name the calling thread declared and hasn't bound yet.
    let c = Context::new();
    let (_foo, patch) = c.declare_type_named("foo").unwrap();
    assert!(patch.is_some());
    assert!(c.declare_type_named("foo").is_err());
    assert!(c.lookup_type_named("foo", &Type::INT64).is_err());
    assert!(c.decode_type_value(&[55, 3, b'f', b'o', b'o', 8]).is_err());
}

#[test]
fn concurrent_decodes_of_a_named_type_succeed() {
    // A thread that finds the name declared by another waits for it to be
    // bound.  (Go fails spuriously here; see port/DIVERGENCES.md.)
    let c0 = Context::new();
    let fields: Vec<Field> = (0..200)
        .map(|i| {
            let p = Type::Primitive(Primitive::from_id(i % 30).unwrap());
            Field::new(
                format!("f{i}"),
                c0.lookup_type_array(&c0.lookup_type_set(&p)),
            )
        })
        .collect();
    let foo = c0
        .lookup_type_named("foo", &c0.must_lookup_type_record(fields))
        .unwrap();
    let tv = Arc::new(encode_type_value(&foo).unwrap());
    for _ in 0..200 {
        let c = Context::new();
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let (c, tv, barrier) = (c.clone(), tv.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    c.decode_type_value(&tv).map(|(t, _)| t)
                })
            })
            .collect();
        for t in threads {
            assert_eq!(t.join().unwrap().unwrap(), foo);
        }
    }
}

#[test]
fn lookup_by_name_waits_for_other_threads() {
    // Whether the name's definition succeeds or fails, a lookup made while
    // another thread is defining it returns nothing until the definition is
    // done.
    for bind in [true, false] {
        let c = Context::new();
        let (_, patch) = c.declare_type_named("foo").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let c2 = c.clone();
        let t = std::thread::spawn(move || {
            tx.send(None).unwrap();
            let foo = c2.lookup_by_name("foo");
            tx.send(Some(foo.map(|t| format!("{t:?}")))).unwrap();
        });
        assert_eq!(rx.recv().unwrap(), None);
        // The calling thread sees the name it declared.
        assert!(c.lookup_by_name("foo").is_some());
        assert!(rx
            .recv_timeout(std::time::Duration::from_millis(100))
            .is_err());
        let want = if bind {
            c.bind_type_named(patch.unwrap(), &Type::INT64).unwrap();
            Some("foo=int64".to_string())
        } else {
            drop(patch);
            None
        };
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("deadlock");
        assert_eq!(got, Some(want));
        t.join().unwrap();
    }
}

#[test]
fn concurrent_conflicting_decodes_have_one_winner() {
    // Threads decode foo=int64 and foo=string at once: the first binding
    // stands, and the other type value is a redefinition.
    let tvs = [Type::INT64, Type::STRING].map(|t| [55, 3, b'f', b'o', b'o', t.type_id() as u8]);
    for _ in 0..1000 {
        let c = Context::new();
        let barrier = std::sync::Barrier::new(4);
        let got: Vec<_> = std::thread::scope(|s| {
            let threads: Vec<_> = (0..4)
                .map(|k| {
                    let (c, barrier, tv) = (&c, &barrier, &tvs[k % 2]);
                    s.spawn(move || {
                        barrier.wait();
                        c.decode_type_value(tv).map(|(t, _)| t)
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let foo = c.lookup_by_name("foo").unwrap();
        let winner = usize::from(foo.under() == &Type::STRING);
        for (k, r) in got.into_iter().enumerate() {
            match r {
                Ok(t) if k % 2 == winner => assert_eq!(t, foo),
                Err(Error::Redefined(name)) if k % 2 != winner => assert_eq!(name, "foo"),
                r => panic!("thread {k}, winner {winner}: {r:?}"),
            }
        }
    }
}

#[test]
fn conflicting_bindings_are_errors() {
    let c = Context::new();
    c.lookup_type_named("foo", &Type::INT64).unwrap();
    // foo=string as a type value.
    let tv = [55, 3, b'f', b'o', b'o', Primitive::String.id() as u8];
    assert!(matches!(
        c.decode_type_value(&tv),
        Err(Error::Redefined(name)) if name == "foo"
    ));
    // Go's LookupByValue reports any failure as a bad encoding.
    assert_eq!(
        c.lookup_by_value(&tv).unwrap_err().to_string(),
        "bad type value encoding"
    );
    assert_eq!(
        c.lookup_by_value(&[55]).unwrap_err().to_string(),
        "bad type value encoding"
    );
    // The same binding is fine.
    let tv = [55, 3, b'f', b'o', b'o', 8];
    assert_eq!(c.decode_type_value(&tv).unwrap().0.type_id(), 48);
    // foo=string from another context.
    let other = Context::new();
    let foo = other.lookup_type_named("foo", &Type::STRING).unwrap();
    assert!(matches!(
        c.translate_type(&foo),
        Err(Error::Redefined(name)) if name == "foo"
    ));
    let rec = other.must_lookup_type_record(vec![field("a", &foo)]);
    assert!(c.translate_type(&rec).is_err());
}

#[test]
fn translation_cache_is_bounded() {
    let c = Context::new();
    for i in 0..(MAX_TRANSLATED + 100) {
        let other = Context::new();
        let t = other.lookup_type_array(&Type::INT64);
        assert_eq!(c.translate_type(&t).unwrap().type_id(), 48);
        assert!(c.n_translated() <= MAX_TRANSLATED, "{i}");
    }
}

/// Returns the type values of A={b:B|null} and B={a:A|null} rooted at A
/// and at B, and the type A in its own context.
fn mutual_type_values() -> ([Vec<u8>; 2], Type) {
    let c = Context::new();
    let (a, pa) = c.declare_type_named("A").unwrap();
    let (b, pb) = c.declare_type_named("B").unwrap();
    let (ta, tb) = (Type::Named(a.clone()), Type::Named(b.clone()));
    let ra = c.must_lookup_type_record(vec![field("b", &c.nullable(&tb))]);
    let rb = c.must_lookup_type_record(vec![field("a", &c.nullable(&ta))]);
    c.bind_type_named(pa.unwrap(), &ra).unwrap();
    c.bind_type_named(pb.unwrap(), &rb).unwrap();
    let tvs = [
        encode_type_value(&ta).unwrap(),
        encode_type_value(&tb).unwrap(),
    ];
    (tvs, ta)
}

/// Returns `tv`, the type value of A or B (see mutual_type_values), made
/// malformed after both names are defined: the innermost record gets a
/// second field whose type code is bad.
fn malformed(tv: &[u8]) -> Vec<u8> {
    // The innermost record is `1 <len> <name> <union of the outer name and
    // null>`, where the union's members are a name reference and null.
    // Make it 2 fields and append a field "z" of type code 200.
    let mut out = tv.to_vec();
    let inner = out.iter().rposition(|&b| b == TV_RECORD).expect("record");
    assert_eq!(out[inner + 1], 1);
    out[inner + 1] = 2;
    out.extend_from_slice(&[1, b'z', 200]);
    out
}

#[test]
fn concurrent_mutually_recursive_decodes_succeed() {
    // A={b:B={a:A|null}|null} and B={a:A={b:B|null}|null} decoded at
    // once: each would declare its root and find the other's name declared
    // by the other thread.  Both succeed, and the context stays usable.
    let (tvs, ta) = mutual_type_values();
    for _ in 0..1000 {
        let c = Context::new();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (tx, rx) = std::sync::mpsc::channel();
        for tv in tvs.clone() {
            let (c, barrier, tx) = (c.clone(), barrier.clone(), tx.clone());
            std::thread::spawn(move || {
                barrier.wait();
                tx.send(c.decode_type_value(&tv).map(|(t, _)| t.to_string()).ok())
                    .unwrap();
            });
        }
        let mut got = Vec::new();
        for _ in 0..2 {
            got.push(
                rx.recv_timeout(std::time::Duration::from_secs(10))
                    .expect("deadlock"),
            );
        }
        got.sort();
        assert_eq!(got, [Some("A".into()), Some("B".into())]);
        assert_eq!(c.translate_type(&ta).unwrap().to_string(), "A");
    }
}

#[test]
fn failed_definitions_forget_their_names() {
    // A definition that fails after declaring its names leaves none of
    // them bound (Go binds them to missing for good).
    let c = Context::new();
    assert!(c.decode_type_value(FOO_IN_FOO).is_err());
    assert!(c.lookup_by_name("foo").is_none());
    let foo = c
        .decode_type_value(&[55, 3, b'f', b'o', b'o', 8])
        .unwrap()
        .0;
    assert_eq!(format!("{foo:?}"), "foo=int64");
    // A nested definition that succeeded is forgotten with the outer one.
    let (tvs, ta) = mutual_type_values();
    for tv in &tvs {
        assert!(c.decode_type_value(&malformed(tv)).is_err());
        assert!(c.lookup_by_name("A").is_none());
        assert!(c.lookup_by_name("B").is_none());
    }
    assert_eq!(c.decode_type_value(&tvs[1]).unwrap().0.to_string(), "B");
    assert_eq!(c.translate_type(&ta).unwrap().to_string(), "A");
    // A binding that fails is forgotten too.
    let (_, patch) = c.declare_type_named("bar").unwrap();
    let all = c.super_all();
    let bad = c.lookup_type_super(&c.lookup_type_array(&all)).unwrap();
    assert!(c.bind_type_named(patch.unwrap(), &bad).is_err());
    assert!(c.lookup_by_name("bar").is_none());
    assert_eq!(
        c.lookup_type_named("bar", &Type::STRING)
            .unwrap()
            .to_string(),
        "bar"
    );
}

#[test]
fn stress_concurrent_definitions() {
    // Threads decode valid and malformed type values of the same names
    // into one context at once.  The valid ones always succeed, the
    // malformed ones always fail, and afterwards the names are bound as the
    // valid type values bind them.
    let (tvs, ta) = mutual_type_values();
    let inputs: Vec<(Vec<u8>, bool)> = vec![
        (tvs[0].clone(), true),
        (tvs[1].clone(), true),
        (malformed(&tvs[0]), false),
        (malformed(&tvs[1]), false),
        (FOO_IN_FOO.to_vec(), false),
        (vec![55, 3, b'f', b'o', b'o', 8], true),
    ];
    let inputs = Arc::new(inputs);
    for round in 0..300 {
        let c = Context::new();
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let (tx, rx) = std::sync::mpsc::channel();
        for k in 0..8 {
            let (c, barrier, tx, inputs) = (c.clone(), barrier.clone(), tx.clone(), inputs.clone());
            std::thread::spawn(move || {
                let (tv, valid) = &inputs[(k + round) % inputs.len()];
                barrier.wait();
                tx.send((c.decode_type_value(tv).is_ok(), *valid)).unwrap();
            });
        }
        for _ in 0..8 {
            let (ok, valid) = rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("deadlock");
            assert_eq!(ok, valid, "round {round}");
        }
        assert_eq!(c.translate_type(&ta).unwrap().to_string(), "A");
        assert_eq!(c.decode_type_value(&tvs[1]).unwrap().0.to_string(), "B");
        let foo = c
            .decode_type_value(&[55, 3, b'f', b'o', b'o', 8])
            .unwrap()
            .0;
        assert_eq!(format!("{foo:?}"), "foo=int64");
    }
}

#[test]
fn panicking_binder_frees_the_binder() {
    // A thread that panics while binding named types (here, in nested
    // binder scopes) frees the binder and forgets the names it declared,
    // so other threads neither wait forever nor find the names unbound.
    let c = Context::new();
    let c2 = c.clone();
    let res = std::thread::spawn(move || {
        let _outer = c2.binder_scope();
        let _x = c2.declare_type_named("x").unwrap();
        let _inner = c2.binder_scope();
        panic!("binder panics");
    })
    .join();
    assert!(res.is_err());
    let (tx, rx) = std::sync::mpsc::channel();
    let c3 = c.clone();
    std::thread::spawn(move || {
        tx.send(
            c3.lookup_type_named("x", &Type::STRING)
                .map(|t| t.to_string()),
        )
        .unwrap();
    });
    let got = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("binder never freed");
    assert_eq!(got.unwrap(), "x");
    c.reset();
}

#[test]
fn failed_binding_leaves_no_type_of_forgotten_names() {
    // Binding `outer` to {a:N,b:super(int64)} from another context fails
    // and forgets N, which translating the record defined.  No type the
    // context hands out afterwards refers to the forgotten N.
    let other = Context::new();
    let n = other.lookup_type_named("N", &Type::INT64).unwrap();
    let int_super = other.lookup_type_super(&Type::INT64).unwrap();
    let bad = other.must_lookup_type_record(vec![field("a", &n), field("b", &int_super)]);
    let c = Context::new();
    let (_, patch) = c.declare_type_named("outer").unwrap();
    assert!(c.bind_type_named(patch.unwrap(), &bad).is_err());
    assert!(c.lookup_by_name("N").is_none());
    let n2 = c.lookup_type_named("N", &Type::INT64).unwrap();
    let Type::Record(fields) = c.translate_type(&bad).unwrap() else {
        panic!("not a record")
    };
    assert_eq!(fields[0].ty, n2);
}

#[test]
fn dropped_declarations_free_the_binder() {
    // A thread that declares a named type and panics, or drops its patch
    // unbound, doesn't keep holding the binder, so other threads' named
    // types (here, an unrelated name) don't wait forever, and the name is
    // forgotten.
    let c = Context::new();
    let c2 = c.clone();
    let res = std::thread::spawn(move || {
        let _patch = c2.declare_type_named("x").unwrap();
        panic!("declarer panics");
    })
    .join();
    assert!(res.is_err());
    let c3 = c.clone();
    std::thread::spawn(move || {
        let (_, patch) = c3.declare_type_named("z").unwrap();
        drop(patch);
    })
    .join()
    .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let c4 = c.clone();
    std::thread::spawn(move || {
        let names = ["y", "x", "z"].map(|n| {
            c4.lookup_type_named(n, &Type::STRING)
                .map(|t| t.to_string())
                .unwrap()
        });
        tx.send(names).unwrap();
    });
    let got = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("binder never freed");
    assert_eq!(got, ["y", "x", "z"]);
    // A patch dropped unbound in this thread forgets its name too.
    let (_, patch) = c.declare_type_named("w").unwrap();
    drop(patch);
    assert!(c.lookup_by_name("w").is_none());
    assert_eq!(
        c.lookup_type_named("w", &Type::INT64).unwrap().to_string(),
        "w"
    );
}

#[test]
fn declare_check_refuses_new_names_of_its_context() {
    // The check runs only for a new name in its own context, refuses it
    // before anything is declared, and ends with the call.
    let c = Context::new();
    let other = Context::new();
    c.lookup_type_named("old", &Type::INT64).unwrap();
    let calls = std::rc::Rc::new(std::cell::Cell::new(0));
    let check: DeclareCheck = {
        let calls = calls.clone();
        std::rc::Rc::new(move || {
            calls.set(calls.get() + 1);
            Err(Error::msg("refused"))
        })
    };
    with_declare_check(&c, check, || {
        // An existing name, with its binding, isn't checked.
        assert!(c.lookup_type_named("old", &Type::INT64).is_ok());
        assert!(matches!(
            c.lookup_type_named("old", &Type::STRING),
            Err(Error::Redefined(_))
        ));
        assert_eq!(calls.get(), 0);
        let err = c.lookup_type_named("new", &Type::INT64).unwrap_err();
        assert_eq!(err.to_string(), "refused");
        assert_eq!(calls.get(), 1);
        assert!(c.lookup_by_name("new").is_none());
        // Another context isn't checked.
        assert!(other.lookup_type_named("new", &Type::INT64).is_ok());
        assert_eq!(calls.get(), 1);
    });
    // The binder was left, and the check is gone.
    assert!(c.lookup_type_named("new", &Type::STRING).is_ok());
    assert_eq!(calls.get(), 1);
}

//! Go's `vector/vhash/table_test.go`, the NaN tests of the table this one
//! replaced, and a differential test against that table (see
//! [`Oracle`]).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use superdb::Field;
use superdb_vector::bitvec::Bits;
use superdb_vector::scode;
use superdb_vector::types::{Context, Primitive, Type, TypeView, view};
use superdb_vector::{
    Any, Bool, Const, Dict, Error, Int, Named, Net, Record, StringVec, View, int_value,
    new_value_builder,
};

use super::fixed::NAN_BITS;
use super::hash::fmix64;
use super::oracle::Oracle;
use super::scode::Plan;
use super::{MISS, Table};

fn ints(vals: &[i64]) -> Any {
    Int::new(Type::INT64, vals.to_vec()).into()
}

fn strs(vals: &[&str]) -> Any {
    let mut v = StringVec::new_empty(0);
    for s in vals {
        v.append(s);
    }
    v.into()
}

fn bools(vals: &[bool]) -> Any {
    let mut bits = Bits::new_false(vals.len() as u32);
    for (i, &v) in vals.iter().enumerate() {
        bits.set_to(i as u32, v);
    }
    Bool::new(bits).into()
}

#[test]
fn table_find_or_insert() {
    let mut tab = Table::new(vec![Type::INT64]);
    let (ids, created) = tab.find_or_insert(&[ints(&[5, 7, 5, 9, 7, 5])]).unwrap();
    assert_eq!(ids, [0, 1, 0, 2, 1, 0]);
    assert_eq!(created, 3);

    let (ids, created) = tab.find_or_insert(&[ints(&[9, 11, 5, 11])]).unwrap();
    assert_eq!(ids, [2, 3, 0, 3]);
    assert_eq!(created, 1);
    assert_eq!(tab.len(), 4);

    let keys = tab.keys(&Context::new());
    let Any::Int(k) = &keys[0] else { panic!() };
    assert_eq!(k.values, [5, 7, 9, 11]);

    assert_eq!(tab.find(&[ints(&[11, 12, 5])]).unwrap(), [3, MISS, 0]);
    assert_eq!(tab.len(), 4);
}

/// Keys whose type differs from the table's are rejected even when they
/// share a vector representation.
#[test]
fn table_type_mismatch() {
    let mut tab = Table::new(vec![Type::INT64]);
    let vec: Any = Int::new(Type::INT32, vec![1]).into();
    assert!(tab.find_or_insert(&[vec]).is_err());
}

/// Keys that share a home slot and a salt but differ exercise the
/// mismatch-and-retry path of the probe loop.
#[test]
fn table_salt_collision() {
    const SALT: u64 = 0xabcd1234 << 32;
    let k1 = unmix(SALT | 5) as i64; // home slot 5
    let k2 = unmix(SALT | 1 << 16 | 5) as i64; // home slot 5, same salt, different key
    let k3 = unmix(0x11111111 << 32 | 50) as i64;
    assert_eq!(fmix64(k1 as u64), SALT | 5);

    let mut tab = Table::new(vec![Type::INT64]);
    let (ids, created) = tab.find_or_insert(&[ints(&[k1, k2, k3, k1, k2])]).unwrap();
    // k2 collides with k1 in the first pass and is inserted in the second,
    // so it gets a higher key ID than k3 even though it comes first.
    assert_eq!(ids, [0, 2, 1, 0, 2]);
    assert_eq!(created, 3);
    let k4 = unmix(SALT | 1 << 17 | 5) as i64;
    assert_eq!(
        tab.find(&[ints(&[k1, k2, k3, k4])]).unwrap(),
        [0, 2, 1, MISS]
    );
}

/// Inverts fmix64 so tests can make int64 keys with chosen hashes.
fn unmix(mut h: u64) -> u64 {
    // x ^= x >> 33 is its own inverse since 2*33 >= 64.
    h ^= h >> 33;
    h = h.wrapping_mul(inverse(0xc4ceb9fe1a85ec53));
    h ^= h >> 33;
    h = h.wrapping_mul(inverse(0xff51afd7ed558ccd));
    h ^= h >> 33;
    h
}

/// Returns the multiplicative inverse of odd `a` modulo 2^64.
fn inverse(a: u64) -> u64 {
    let mut x = a; // correct to 3 bits; each Newton step doubles that
    for _ in 0..5 {
        x = x.wrapping_mul(2u64.wrapping_sub(a.wrapping_mul(x)));
    }
    x
}

/// Inserts enough keys across batches to grow the slots several times and
/// checks that every key is still found with its key ID.
#[test]
fn table_resize() {
    let mut tab = Table::new(vec![Type::INT64]);
    let mut vals = Vec::new();
    let mut key_ids = Vec::new();
    for b in 0..10 {
        let batch: Vec<i64> = (0..1000).map(|i| b * 1000 + i).collect();
        let (ids, created) = tab.find_or_insert(&[ints(&batch)]).unwrap();
        assert_eq!(created, 1000);
        vals.extend(batch);
        key_ids.extend(ids);
    }
    assert_eq!(tab.len() as usize, vals.len());
    assert_eq!(tab.find(&[ints(&vals)]).unwrap(), key_ids);
    let keys = tab.keys(&Context::new());
    for (&v, &id) in vals.iter().zip(&key_ids) {
        assert_eq!(int_value(&keys[0], id), v);
    }
}

#[test]
fn table_bool_keys() {
    let mut tab = Table::new(vec![Type::BOOL, Type::STRING]);
    let (ids, created) = tab
        .find_or_insert(&[
            bools(&[true, false, true, true, false]),
            strs(&["a", "a", "a", "b", "a"]),
        ])
        .unwrap();
    assert_eq!(ids, [0, 1, 0, 2, 1]);
    assert_eq!(created, 3);

    // Const and view inputs.
    let (ids, _) = tab
        .find_or_insert(&[Const::new_bool(false, 2).into(), strs(&["b", "a"])])
        .unwrap();
    assert_eq!(ids, [3, 1]);
    let view: Any = View::new(bools(&[false, true]), vec![1, 1, 0]).into();
    assert_eq!(
        tab.find(&[view, strs(&["a", "b", "c"])]).unwrap(),
        [0, 2, MISS]
    );

    let keys = tab.keys(&Context::new());
    let Any::Bool(b) = &keys[0] else { panic!() };
    let got: Vec<bool> = (0..b.bits.len()).map(|i| b.is_set(i)).collect();
    assert_eq!(got, [true, false, true, false]);
}

/// Nets that differ only in host bits are one key, as their encodings
/// are, though a vector can hold their addresses unmasked (e.g., from a
/// file Go wrote).  Go makes them two groups that print the same.
#[test]
fn nets_masked() {
    let ip = |a, b, c, d| IpAddr::V4(Ipv4Addr::new(a, b, c, d));
    let v6: IpAddr = "2001:db8::1".parse().unwrap();
    let v6_net: IpAddr = "2001:db8::".parse().unwrap();
    let nets: Any = Net::new(vec![
        (ip(10, 1, 2, 3), 16),
        (ip(10, 1, 0, 0), 16),
        (ip(10, 1, 0, 0), 24),
        (ip(1, 2, 3, 4), 0),
        (ip(9, 9, 9, 9), 0),
        (ip(10, 1, 2, 3), 32),
        (v6, 32),
        (v6_net, 32),
        (v6, 128),
    ])
    .into();
    let mut t = Table::new(vec![Type::NET]);
    let (ids, _) = t.find_or_insert(&[nets]).unwrap();
    assert_eq!(ids, [0, 0, 1, 2, 2, 3, 4, 4, 5]);
    let keys = t.keys(&Context::new());
    let Any::Net(k) = &keys[0] else { panic!() };
    assert_eq!(k.values[0], (ip(10, 1, 0, 0), 16));
    assert_eq!(k.values[2], (ip(0, 0, 0, 0), 0));
}

/// Values that zero an operand of wyhash's multiply still hash apart
/// (the plain multiply collapses them all to one hash).
#[test]
fn hash_zero_operands() {
    use super::hash::{hash_bytes, hash128};
    const P1: u64 = 0xe7037ed1a0b428db;
    const SEED: u64 = 0x2d358dccaa6c78a5;
    let h: std::collections::HashSet<u64> = (0..1000).map(|lo| hash128(lo, SEED)).collect();
    assert_eq!(h.len(), 1000);
    let h: std::collections::HashSet<u64> = (0..1000u64)
        .map(|x| {
            // 16 bytes whose first operand, bytes 0..4 and 8..12, is P1,
            // with x in the rest.
            let mut b = [0u8; 16];
            b[0..4].copy_from_slice(&((P1 >> 32) as u32).to_le_bytes());
            b[8..12].copy_from_slice(&(P1 as u32).to_le_bytes());
            b[4..8].copy_from_slice(&(x as u32).to_le_bytes());
            b[12..16].copy_from_slice(&((x >> 32) as u32 ^ 0x55).to_le_bytes());
            hash_bytes(&b)
        })
        .collect();
    assert_eq!(h.len(), 1000);
}

/// A NaN other than Go's.
const OTHER_NAN: u64 = 0x7FF8000000000002;

fn nan(bits: u64) -> Vec<u8> {
    scode::encode_float64(f64::from_bits(bits)).to_vec()
}

/// A vector of type `typ` of values with `bodies`.
fn vec_of(sctx: &Context, typ: &Type, bodies: &[Vec<u8>]) -> Any {
    let mut b = new_value_builder(typ);
    for body in bodies {
        b.write(body);
    }
    b.build(sctx)
}

fn container(elems: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for e in elems {
        scode::append(&mut out, e);
    }
    out
}

fn ids(sctx: &Context, typ: &Type, bodies: &[Vec<u8>]) -> Vec<u32> {
    let mut t = Table::new(vec![typ.clone()]);
    let (ids, _) = t.find_or_insert(&[vec_of(sctx, typ, bodies)]).unwrap();
    ids
}

#[test]
fn nans() {
    let sctx = Context::new();
    let (a, b) = (nan(NAN_BITS), nan(OTHER_NAN));
    let one = scode::encode_float64(1.0).to_vec();

    // At the top level, in records and under named types.
    assert_eq!(
        ids(&sctx, &Type::FLOAT64, &[a.clone(), b.clone(), one.clone()]),
        [0, 0, 1]
    );
    let rec = sctx
        .lookup_type_record(vec![Field::new("x", Type::FLOAT64)])
        .unwrap();
    let bodies = [container(&[&a]), container(&[&b])];
    assert_eq!(ids(&sctx, &rec, &bodies), [0, 0]);
    let named = sctx.lookup_type_named("n", &Type::FLOAT64).unwrap();
    assert_eq!(ids(&sctx, &named, &[a.clone(), b.clone()]), [0, 0]);

    // -0 and +0 are different keys.
    let zeros = [
        scode::encode_float64(0.0).to_vec(),
        scode::encode_float64(-0.0).to_vec(),
    ];
    assert_eq!(ids(&sctx, &Type::FLOAT64, &zeros), [0, 1]);
}

#[test]
fn nans_in_containers() {
    let sctx = Context::new();
    let (a, b) = (nan(NAN_BITS), nan(OTHER_NAN));
    let one = scode::encode_float64(1.0).to_vec();

    let arr = sctx.lookup_type_array(&Type::FLOAT64);
    let bodies = [
        container(&[&a]),
        container(&[&b]),
        container(&[&one, &b]),
        container(&[&one, &a]),
    ];
    assert_eq!(ids(&sctx, &arr, &bodies), [0, 0, 1, 1]);

    // Arrays of records of NaNs.
    let rec = sctx
        .lookup_type_record(vec![Field::new("x", Type::FLOAT64)])
        .unwrap();
    let arr_rec = sctx.lookup_type_array(&rec);
    let bodies = [
        container(&[&container(&[&a])]),
        container(&[&container(&[&b])]),
    ];
    assert_eq!(ids(&sctx, &arr_rec, &bodies), [0, 0]);

    // Unions.
    let union = sctx
        .lookup_type_union(&[Type::FLOAT64, Type::STRING])
        .unwrap();
    let tag = scode::encode_uint(0).to_vec();
    let bodies = [container(&[&tag, &a]), container(&[&tag, &b])];
    assert_eq!(ids(&sctx, &union, &bodies), [0, 0]);

    // Sets, where the NaNs become one element.
    let set = sctx.lookup_type_set(&Type::FLOAT64);
    let bodies = [
        scode::normalize_set(&container(&[&a, &b])),
        container(&[&a]),
    ];
    assert_eq!(ids(&sctx, &set, &bodies), [0, 0]);

    // Different NaNs nested deeply.
    let mut typ = Type::FLOAT64;
    let (mut x, mut y) = (a.clone(), b.clone());
    for _ in 0..2_000 {
        typ = sctx.lookup_type_array(&typ);
        x = container(&[&x]);
        y = container(&[&y]);
    }
    assert_eq!(ids(&sctx, &typ, &[x, y]), [0, 0]);
}

/// Normalizing takes time linear in a value's size, however deep: 200
/// rows of 1000 nested arrays of a float.
#[test]
fn deep_floats() {
    let sctx = Context::new();
    let mut typ = Type::FLOAT64;
    let mut body = scode::encode_float64(1.0).to_vec();
    for _ in 0..1000 {
        typ = sctx.lookup_type_array(&typ);
        body = container(&[&body]);
    }
    let bodies = vec![body; 200];
    let start = std::time::Instant::now();
    assert_eq!(ids(&sctx, &typ, &bodies), vec![0; 200]);
    eprintln!("deep_floats: {:?}", start.elapsed());
}

/// Deep plans drop without overflowing the stack.
#[test]
fn deep_plans_drop() {
    let sctx = Context::new();
    type Chain<'a> = Box<dyn Fn(&Type) -> Type + 'a>;
    let chains: Vec<Chain> = vec![
        Box::new(|t: &Type| {
            sctx.lookup_type_record(vec![Field::new("a", t.clone())])
                .unwrap()
        }),
        Box::new(|t: &Type| sctx.lookup_type_array(t)),
        Box::new(|t: &Type| sctx.lookup_type_set(t)),
        Box::new(|t: &Type| {
            let a = sctx.lookup_type_array(t);
            sctx.lookup_type_union(&[a, Type::STRING]).unwrap()
        }),
    ];
    for chain in chains {
        let mut typ = Type::FLOAT64;
        for _ in 0..10_000 {
            typ = chain(&typ);
        }
        let plan = Plan::new(&typ);
        assert!(!plan.is_copy());
        drop(plan);
    }
}

/// Deeply nested records make keys of their own fields.
#[test]
fn deep_records() {
    let sctx = Context::new();
    let mut typ = Type::FLOAT64;
    let (mut x, mut y) = (nan(NAN_BITS), nan(OTHER_NAN));
    let mut z = scode::encode_float64(1.0).to_vec();
    for _ in 0..10_000 {
        typ = sctx
            .lookup_type_record(vec![Field::new("a", typ.clone())])
            .unwrap();
        x = container(&[&x]);
        y = container(&[&y]);
        z = container(&[&z]);
    }
    let mut t = Table::new(vec![typ.clone()]);
    let vec = vec_of(&sctx, &typ, &[x, y, z]);
    assert_eq!(t.find_or_insert(&[vec]).unwrap().0, [0, 0, 1]);
    assert_eq!(t.keys(&sctx)[0].len(), 2);
}

/// A xorshift generator, so the differential test is deterministic.
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub(crate) fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    pub(crate) fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

/// The key types of the differential test: every kind of key.
pub(crate) fn key_types(sctx: &Context) -> Vec<Type> {
    let rec = |fields: Vec<(&str, Type)>| {
        sctx.lookup_type_record(
            fields
                .into_iter()
                .map(|(name, t)| Field::new(name, t))
                .collect(),
        )
        .unwrap()
    };
    let inner = rec(vec![("c", Type::FLOAT64), ("d", Type::STRING)]);
    let nested = rec(vec![("a", Type::INT64), ("b", inner.clone())]);
    let named_float = sctx.lookup_type_named("nf", &Type::FLOAT64).unwrap();
    let named_rec = sctx.lookup_type_named("nr", &nested).unwrap();
    let union = sctx
        .lookup_type_union(&[Type::FLOAT64, Type::STRING])
        .unwrap();
    vec![
        Type::INT64,
        Type::INT32,
        Type::DURATION,
        Type::TIMESTAMP,
        Type::UINT8,
        Type::UINT64,
        Type::FLOAT64,
        Type::FLOAT32,
        Type::FLOAT16,
        Type::BOOL,
        Type::STRING,
        Type::BYTES,
        Type::IP,
        Type::NET,
        Type::UUID,
        Type::TYPE,
        Type::NULL,
        Type::NONE,
        rec(vec![]),
        nested.clone(),
        rec(vec![("n", Type::NULL), ("u", union.clone())]),
        named_float,
        named_rec,
        sctx.lookup_type_array(&Type::FLOAT64),
        sctx.lookup_type_array(&inner),
        sctx.lookup_type_set(&Type::FLOAT64),
        sctx.lookup_type_map(&Type::STRING, &Type::FLOAT64),
        union,
        sctx.lookup_type_enum(vec!["x".into(), "y".into(), "z".into()]),
        sctx.lookup_type_error(&Type::STRING),
        sctx.lookup_type_option(&Type::FLOAT64),
        // Adversarial additions.
        Type::MISSING,
        Type::INT8,
        Type::UINT32,
        sctx.lookup_type_error(&nested),
        sctx.lookup_type_named("ne", &sctx.lookup_type_error(&inner))
            .unwrap(),
        sctx.lookup_type_error(&named_rec2(sctx)),
        sctx.lookup_type_union(&[Type::NULL, Type::INT64, named_rec2(sctx)])
            .unwrap(),
        sctx.lookup_type_map(&Type::FLOAT64, &Type::STRING),
        sctx.lookup_type_set(&inner),
        sctx.lookup_type_option(&nested),
        sctx.lookup_type_array(&sctx.lookup_type_error(&Type::FLOAT32)),
        rec(vec![
            ("m", Type::MISSING),
            ("t", Type::TYPE),
            ("e", sctx.lookup_type_error(&Type::FLOAT16)),
            ("z", rec(vec![])),
        ]),
        rec(vec![(
            "r",
            rec(vec![(
                "r",
                rec(vec![
                    ("f", Type::FLOAT32),
                    ("o", sctx.lookup_type_option(&Type::INT64)),
                ]),
            )]),
        )]),
    ]
}

/// A named record type of a float and a null.
fn named_rec2(sctx: &Context) -> Type {
    let r = sctx
        .lookup_type_record(vec![
            Field::new("x", Type::FLOAT64),
            Field::new("y", Type::NULL),
        ])
        .unwrap();
    sctx.lookup_type_named("nr2", &r).unwrap()
}

/// Returns the body of a random value of type `typ`, from a small domain
/// so that values repeat.
fn gen_body(rng: &mut Rng, sctx: &Context, typ: &Type) -> Vec<u8> {
    let floats = [
        0.0,
        -0.0,
        1.5,
        f64::from_bits(NAN_BITS),
        f64::from_bits(OTHER_NAN),
        -f64::from_bits(NAN_BITS),
    ];
    match view(typ) {
        TypeView::Primitive(p) => {
            use Primitive as P;
            match p {
                P::Int64 if rng.below(4) == 0 => {
                    // Keys that share a salt and home slot.
                    const SALT: u64 = 0xabcd1234 << 32;
                    scode::encode_int(unmix(SALT | (rng.below(4) as u64) << 16 | 5) as i64).to_vec()
                }
                P::Int8 | P::Int16 | P::Int32 | P::Int64 | P::Duration | P::Timestamp => {
                    scode::encode_int(rng.below(7) as i64 - 3).to_vec()
                }
                P::Uint8 | P::Uint16 | P::Uint32 | P::Uint64 => {
                    scode::encode_uint(rng.below(5) as u64).to_vec()
                }
                P::Float64 => scode::encode_float64(*rng.pick(&floats)).to_vec(),
                P::Float32 => {
                    let mut f32s: Vec<f32> = floats.iter().map(|&f| f as f32).collect();
                    f32s.push(f32::from_bits(0x7fc00001));
                    scode::encode_float32(*rng.pick(&f32s)).to_vec()
                }
                P::Float16 => scode::encode_float16(*rng.pick(&floats) as f32).to_vec(),
                P::Bool => scode::encode_bool(rng.below(2) == 1).to_vec(),
                P::String | P::Bytes => {
                    let long = "a string long enough to hash in the loop".repeat(2);
                    let strs = ["", "a", "bb", "abcdefghijklmnopq", &long];
                    rng.pick(&strs).as_bytes().to_vec()
                }
                P::Ip => {
                    let addrs = [
                        IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)),
                        IpAddr::V4(Ipv4Addr::new(1, 2, 3, 5)),
                        IpAddr::V6(Ipv6Addr::LOCALHOST),
                        IpAddr::V6(Ipv4Addr::new(1, 2, 3, 4).to_ipv6_mapped()),
                    ];
                    scode::encode_ip(&Some(*rng.pick(&addrs))).to_vec()
                }
                P::Net => {
                    let ip = IpAddr::V4(Ipv4Addr::new(10, rng.below(2) as u8, 0, 0));
                    scode::encode_net(&(ip, 16 + 8 * rng.below(2) as u8))
                }
                P::Uuid => scode::encode_uuid(&[rng.below(3) as u8; 16]).to_vec(),
                P::Type => {
                    let types = [
                        Type::INT64,
                        Type::STRING,
                        sctx.lookup_type_array(&Type::IP),
                        sctx.lookup_type_named("nf", &Type::FLOAT64).unwrap(),
                        sctx.lookup_type_named(
                            "nrx",
                            &sctx
                                .lookup_type_record(vec![Field::new("a", Type::INT64)])
                                .unwrap(),
                        )
                        .unwrap(),
                        Type::NULL,
                        sctx.lookup_type_union(&[Type::NULL, Type::INT64]).unwrap(),
                    ];
                    sctx.lookup_type_value(rng.pick(&types)).unwrap()
                }
                P::Null | P::None | P::Missing => Vec::new(),
                _ => panic!("no values of {typ}"),
            }
        }
        TypeView::Record(fields) => {
            let bodies: Vec<Vec<u8>> = fields.iter().map(|f| gen_body(rng, sctx, &f.ty)).collect();
            container(&bodies.iter().map(Vec::as_slice).collect::<Vec<_>>())
        }
        TypeView::Array(t) | TypeView::Set(t) => {
            let n = rng.below(3);
            let bodies: Vec<Vec<u8>> = (0..n).map(|_| gen_body(rng, sctx, t)).collect();
            let body = container(&bodies.iter().map(Vec::as_slice).collect::<Vec<_>>());
            if matches!(view(typ), TypeView::Set(_)) {
                scode::normalize_set(&body)
            } else {
                body
            }
        }
        TypeView::Map(k, v) => {
            let mut bodies = Vec::new();
            for _ in 0..rng.below(3) {
                bodies.push(gen_body(rng, sctx, k));
                bodies.push(gen_body(rng, sctx, v));
            }
            scode::normalize_map(&container(
                &bodies.iter().map(Vec::as_slice).collect::<Vec<_>>(),
            ))
        }
        TypeView::Union(types) => {
            let tag = rng.below(types.len());
            let body = gen_body(rng, sctx, &types[tag]);
            container(&[&scode::encode_uint(tag as u64), &body])
        }
        TypeView::Enum(symbols) => scode::encode_uint(rng.below(symbols.len()) as u64).to_vec(),
        TypeView::Error(t) | TypeView::Named(_, t) => gen_body(rng, sctx, t),
        TypeView::Option(t) => {
            if rng.below(3) == 0 {
                container(&[&scode::encode_uint(1)])
            } else {
                let body = gen_body(rng, sctx, t);
                container(&[&scode::encode_uint(0), &body])
            }
        }
        _ => panic!("no values of {typ}"),
    }
}

/// Returns a random vector of `n` values of type `typ`, which may be a
/// view, dict or const vector, a named or error vector of one, or a
/// record whose fields are, at any depth.
pub(crate) fn gen_vec(rng: &mut Rng, sctx: &Context, typ: &Type, n: usize, depth: u32) -> Any {
    let plain = |rng: &mut Rng, n: usize| {
        let bodies: Vec<Vec<u8>> = (0..n).map(|_| gen_body(rng, sctx, typ)).collect();
        vec_of(sctx, typ, &bodies)
    };
    if depth > 3 {
        return plain(rng, n);
    }
    match rng.below(7) {
        // A view of a larger or smaller base.
        0 => {
            let m = rng.below(2 * n + 1) + 1;
            let base = gen_vec(rng, sctx, typ, m, depth + 1);
            let index = (0..n).map(|_| rng.below(m) as u32).collect();
            View::new(base, index).into()
        }
        1 => {
            let m = rng.below(4) + 1;
            let base = gen_vec(rng, sctx, typ, m, depth + 1);
            let index: Vec<u8> = (0..n).map(|_| rng.below(m) as u8).collect();
            let mut counts = vec![0; m];
            for &i in &index {
                counts[i as usize] += 1;
            }
            Dict::new(base, index, counts).into()
        }
        2 => Const::new(gen_vec(rng, sctx, typ, 1, depth + 1), n as u32).into(),
        3 => match view(typ) {
            TypeView::Record(fields) => {
                let fields = fields
                    .iter()
                    .map(|f| gen_vec(rng, sctx, &f.ty, n, depth + 1))
                    .collect();
                Record::new(typ.clone(), fields, n as u32).into()
            }
            TypeView::Named(_, inner) => {
                Named::new(typ.clone(), gen_vec(rng, sctx, inner, n, depth + 1)).into()
            }
            TypeView::Error(inner) => {
                Error::new(typ.clone(), gen_vec(rng, sctx, inner, n, depth + 1)).into()
            }
            _ => plain(rng, n),
        },
        4 if typ == &Type::TYPE => {
            let bodies: Vec<Vec<u8>> = (0..n).map(|_| gen_body(rng, sctx, typ)).collect();
            vec_of(&Context::new(), typ, &bodies)
        }
        _ => plain(rng, n),
    }
}

/// Checks that the table and the oracle group the rows of each batch the
/// same and store the same keys, for random key columns of every kind.
#[test]
fn differential() {
    differential_with(0x9e3779b97f4a7c15, 300, 3000);
}

/// The differential test with a hash so weak (see `WEAK_HASH`) that keys
/// collide in salt and home slot constantly and probe in long runs.
#[test]
fn differential_weak_hash() {
    super::WEAK_HASH.with(|w| w.set(true));
    differential_with(0x1234567, 300, 3000);
}

/// More trials of the differential test, with another seed.
#[test]
fn differential_more() {
    differential_with(0xdeadbeef1, 3000, 30000);
}

/// Runs `small` trials of the differential test (`full` at full scale)
/// from `seed`.
fn differential_with(seed: u64, small: usize, full: usize) {
    let sctx = Context::new();
    let types = key_types(&sctx);
    let mut rng = Rng(seed);
    let trials = superdb_testutil::scaled(small, full);
    for trial in 0..trials {
        // Each type alone, then random tuples of one to three.
        let key_types: Vec<Type> = if trial < types.len() {
            vec![types[trial].clone()]
        } else {
            (0..rng.below(3) + 1)
                .map(|_| rng.pick(&types).clone())
                .collect()
        };
        let mut t = Table::new(key_types.clone());
        let mut o = Oracle::new(key_types.clone());
        // The oracle's key ID of each of the table's key IDs.
        let mut to_oracle: Vec<u32> = Vec::new();
        let batches: Vec<Vec<Any>> = (0..rng.below(4) + 1)
            .map(|_| {
                let n = rng.below(150);
                key_types
                    .iter()
                    .map(|typ| gen_vec(&mut rng, &sctx, typ, n, 0))
                    .collect()
            })
            .collect();
        let ctx = || format!("trial {trial}, key types {key_types:?}");
        for vecs in &batches {
            let missing = o.find(vecs).unwrap();
            let found = t.find(vecs).unwrap();
            for (&f, &m) in found.iter().zip(&missing) {
                let f = if f == MISS {
                    MISS
                } else {
                    to_oracle[f as usize]
                };
                assert_eq!(f, m, "{}", ctx());
            }
            let (ids, created) = t.find_or_insert(vecs).unwrap();
            let (oids, ocreated) = o.find_or_insert(vecs).unwrap();
            assert_eq!(created, ocreated, "{}", ctx());
            to_oracle.resize(t.len() as usize, MISS);
            for (&id, &oid) in ids.iter().zip(&oids) {
                let mapped = &mut to_oracle[id as usize];
                if *mapped == MISS {
                    *mapped = oid;
                }
                assert_eq!(*mapped, oid, "{}", ctx());
            }
            assert_eq!(t.find(vecs).unwrap(), ids, "{}", ctx());
        }
        // The mapping is a bijection, and the table's keys are the
        // oracle's.
        let mut seen: HashMap<u32, u32> = HashMap::new();
        for (id, &oid) in to_oracle.iter().enumerate() {
            assert!(seen.insert(oid, id as u32).is_none(), "{}", ctx());
        }
        assert_eq!(t.len(), o.len(), "{}", ctx());
        let keys = t.keys(&sctx);
        for (k, typ) in keys.iter().zip(&key_types) {
            assert_eq!(&k.typ(), typ, "{}", ctx());
        }
        if !t.is_empty() {
            assert_eq!(o.find(&keys).unwrap(), to_oracle, "{}", ctx());
        }
    }
}

/// A table of millions of keys (3 * 2^20 at full scale) grows through
/// many resizes and finds every key, in batches and in one batch.
#[test]
fn big_table() {
    let n: i64 = superdb_testutil::scaled(1 << 18, 3 << 20);
    let mut tab = Table::new(vec![Type::INT64, Type::STRING]);
    let mut all = Vec::new();
    let mut i = 0;
    while i < n {
        let m = (n - i).min(5000);
        let a: Vec<i64> = (i..i + m)
            .map(|x| x.wrapping_mul(0x9e3779b97f4a7c15u64 as i64))
            .collect();
        let s: Vec<String> = (i..i + m).map(|x| format!("s{}", x % 7)).collect();
        let sr: Vec<&str> = s.iter().map(String::as_str).collect();
        let (ids, created) = tab.find_or_insert(&[ints(&a), strs(&sr)]).unwrap();
        assert_eq!(created, m as usize);
        all.extend(ids);
        i += m;
    }
    assert_eq!(tab.len() as i64, n);
    // Re-find all in one big batch and with a miss on each row's string.
    let a: Vec<i64> = (0..n)
        .map(|x| x.wrapping_mul(0x9e3779b97f4a7c15u64 as i64))
        .collect();
    let s: Vec<String> = (0..n).map(|x| format!("s{}", x % 7)).collect();
    let sr: Vec<&str> = s.iter().map(String::as_str).collect();
    assert_eq!(tab.find(&[ints(&a), strs(&sr)]).unwrap(), all);
    let s2: Vec<String> = (0..n).map(|x| format!("s{}", (x + 1) % 7)).collect();
    let sr2: Vec<&str> = s2.iter().map(String::as_str).collect();
    assert!(
        tab.find(&[ints(&a), strs(&sr2)])
            .unwrap()
            .iter()
            .all(|&id| id == MISS)
    );
    let keys = tab.keys(&Context::new());
    for (x, &id) in all.iter().enumerate().step_by(997) {
        assert_eq!(int_value(&keys[0], id), a[x]);
    }
}

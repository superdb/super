//! Functions on values (Go's `runtime/expr/function` `nullif.go`,
//! `coalesce.go`, `has.go`, `len.go`, `hash.go` and `uuid.go`).

use std::collections::HashMap;
use std::sync::Arc;

use superdb_vector::bitvec::Bits;
use superdb_vector::scode::{self, Builder, Iter};
use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::{
    APPLY_NONE, APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, ApplyOpt, Bool, Bytes, Const, Dynamic,
    Error as ErrorVec, Int, Kind, Null, Uuid, bool_value, bytes_value, combine, container_offset,
    ip_value, net_value, reverse_pick, under, value_at,
};

use super::types::{str_at, type_at};
use super::{Function, Spec};
use crate::context::Context;
use crate::expr::Compare;
use crate::expr::apply_all;

/// The function `name` if it's one of this module's.
pub(super) fn lookup(rctx: &Arc<Context>, name: &str) -> Option<Spec> {
    let sctx = &rctx.sctx;
    Some(match name {
        "coalesce" => Spec::new(Coalesce, 1, -1),
        "has" => Spec::new(Has { sctx: sctx.clone() }, 2, 2),
        "hash" => Spec::unary(Hash { sctx: sctx.clone() }),
        "len" => Spec::unary(Len {
            sctx: sctx.clone(),
            name: "len",
        }),
        "length" => Spec::unary(Len {
            sctx: sctx.clone(),
            name: "length",
        }),
        "nullif" => Spec::new(NullIf::new(rctx), 2, 2),
        "uuid" => Spec::new(UuidFn, 0, 0),
        _ => return None,
    })
}

/// Go's `NullIf`.
pub struct NullIf {
    compare: Compare,
}

impl NullIf {
    fn new(rctx: &Arc<Context>) -> NullIf {
        NullIf {
            compare: Compare::new_lenient(rctx, "=="),
        }
    }
}

impl Function for NullIf {
    fn call(&mut self, vecs: &[Any]) -> Any {
        let k = vecs[0].kind();
        if k == Kind::Null || k == Kind::Error {
            return vecs[0].clone();
        }
        if vecs[1].kind() == Kind::Error {
            return vecs[1].clone();
        }
        let compare = &mut self.compare;
        let mask = apply_all(
            APPLY_RIP_UNIONS,
            |vecs| compare.compare(&vecs[0], &vecs[1]),
            vec![vecs[0].clone(), vecs[1].clone()],
        );
        let index = bool_mask(&mask);
        let n = vecs[0].len();
        if index.is_empty() {
            return vecs[0].clone();
        }
        if index.len() == n as usize {
            return Null::new(n).into();
        }
        let nulls = Null::new(index.len() as u32);
        combine(&reverse_pick(&vecs[0], &index), &index, nulls.into())
    }

    fn apply_opt(&self) -> ApplyOpt {
        APPLY_NONE
    }
}

/// The slots of `mask` that are true, in order (the first result of Go's
/// `BoolMask` in `runtime/expr/conditional.go`).
fn bool_mask(mask: &Any) -> Vec<u32> {
    let mask = apply_all(
        APPLY_RIP_SUPERS | APPLY_RIP_UNIONS,
        |vecs| vecs[0].clone(),
        vec![mask.clone()],
    );
    let mut bools = Vec::new();
    match &mask {
        Any::Dynamic(d) => {
            let reverse = d.reverse_tag_map();
            for (i, val) in d.values.iter().enumerate() {
                bool_mask_ridx(Some(&reverse[i]), &mut bools, val);
            }
            bools.sort_unstable();
        }
        _ => bool_mask_ridx(None, &mut bools, &mask),
    }
    bools
}

fn bool_mask_ridx(ridx: Option<&[u32]>, bools: &mut Vec<u32>, vec: &Any) {
    if vec.kind() == Kind::Error {
        return;
    }
    let slot = |i: u32| ridx.map_or(i, |r| r[i as usize]);
    // A named bool is a bool.
    match under(vec) {
        Any::Const(c) => {
            if *c.any.typ().under() != Type::BOOL || !bool_value(vec, 0) {
                return;
            }
            bools.extend((0..vec.len()).map(slot));
        }
        Any::Bool(b) => {
            bools.extend((0..b.bits.len()).filter(|&i| b.bits.is_set(i)).map(slot));
        }
        _ => {}
    }
}

/// Go's `Coalesce`.
pub struct Coalesce;

impl Function for Coalesce {
    fn call(&mut self, vecs: &[Any]) -> Any {
        for (i, vec) in vecs.iter().enumerate() {
            if !contains_null_or_error(vec) {
                return vec.clone();
            }
            let k = vec.kind();
            if k == Kind::Union || k == Kind::Super {
                return slow(&vecs[i..]);
            }
        }
        Null::new(vecs[0].len()).into()
    }

    fn apply_opt(&self) -> ApplyOpt {
        APPLY_NONE
    }
}

/// Go's `Coalesce.slow`.
fn slow(vecs: &[Any]) -> Any {
    let mut indexes: Vec<Vec<u32>> = Vec::new();
    let mut num_nulls = 0u32;
    let mut vecs_index_to_tag: HashMap<usize, u32> = HashMap::new();
    let mut from_of_tag: Vec<usize> = Vec::new();
    let mut tags = vec![0u32; vecs[0].len() as usize];
    'outer: for (i, tag) in tags.iter_mut().enumerate() {
        let i = i as u32;
        for (j, vec) in vecs.iter().enumerate() {
            if !slot_is_null_or_error(vec, i) {
                let t = *vecs_index_to_tag.entry(j).or_insert_with(|| {
                    indexes.push(Vec::new());
                    from_of_tag.push(j);
                    from_of_tag.len() as u32 - 1
                });
                indexes[t as usize].push(i);
                *tag = t;
                continue 'outer;
            }
        }
        num_nulls += 1;
        *tag = u32::MAX;
    }
    let mut outvecs: Vec<Any> = from_of_tag
        .iter()
        .zip(&indexes)
        .map(|(&from, index)| superdb_vector::pick(&vecs[from], index))
        .collect();
    if num_nulls > 0 {
        outvecs.push(Null::new(num_nulls).into());
        let null_tag = outvecs.len() as u32 - 1;
        for tag in tags.iter_mut() {
            if *tag == u32::MAX {
                *tag = null_tag;
            }
        }
    }
    Dynamic::new(tags, outvecs).into()
}

/// Go's `containsNullOrError`.
fn contains_null_or_error(vec: &Any) -> bool {
    // Recursive through wrappers, which may nest deeply.
    superdb_vector::stack::grow(|| match under(vec) {
        Any::Null(_) | Any::Missing(_) | Any::None(_) | Any::Error(_) => true,
        Any::Union(u) => u.values().iter().any(contains_null_or_error),
        Any::Named(n) => contains_null_or_error(&n.any),
        Any::Super(s) => contains_null_or_error(&s.values),
        Any::Const(c) => contains_null_or_error(&c.any),
        Any::Dict(d) => contains_null_or_error(&d.any),
        Any::Dynamic(d) => d.values.iter().any(contains_null_or_error),
        Any::View(v) => contains_null_or_error(&v.any),
        _ => false,
    })
}

/// Go's `slotIsNullOrError`.
fn slot_is_null_or_error(vec: &Any, slot: u32) -> bool {
    let (mut vec, mut slot) = (vec, slot);
    loop {
        (vec, slot) = match vec {
            Any::Null(_) | Any::Missing(_) | Any::None(_) | Any::Error(_) => return true,
            Any::Union(u) => {
                let d = u.dynamic();
                (
                    &d.values[d.tags[slot as usize] as usize],
                    d.forward_tag_map()[slot as usize],
                )
            }
            Any::Named(n) => (&n.any, slot),
            Any::Const(c) => (&c.any, 0),
            Any::Dict(d) => (&d.any, u32::from(d.index[slot as usize])),
            Any::Dynamic(d) => (
                &d.values[d.tags[slot as usize] as usize],
                d.forward_tag_map()[slot as usize],
            ),
            Any::View(v) => (&v.any, v.index[slot as usize]),
            Any::Super(s) => (&s.values, slot),
            _ => return false,
        };
    }
}

/// Implements `has(val, key)`, which is true if
///   - `val` is a record whose type has a field named `key`,
///   - `val` is a type value of a record type with a field named `key`, or
///   - `val` is a map with the key `key`.
///
/// For a record, the answer depends only on its type, so it's true for a
/// field whose value is null, an error, or an option's none.  It's false
/// for any other value (Go's `Has`).
pub struct Has {
    sctx: superdb::Context,
}

impl Function for Has {
    fn call(&mut self, args: &[Any]) -> Any {
        let (val, key) = (&args[0], under(&args[1]));
        if key.kind() == Kind::Error {
            return key.clone();
        }
        let n = val.len();
        let val_type = val.typ();
        match view(val_type.under()) {
            TypeView::Record(fields) => {
                if key.kind() != Kind::String {
                    return ErrorVec::new_wrapped(
                        &self.sctx,
                        "has: field name must be a string",
                        key,
                    )
                    .into();
                }
                let has_field = |name: &str| fields.iter().any(|f| f.name == name);
                if let Any::Const(_) = key {
                    return Const::new_bool(has_field(&str_at(key, 0)), n).into();
                }
                return each_slot(n, |slot| has_field(&str_at(key, slot)));
            }
            TypeView::Map(key_type, _) => {
                let (mut mb, mut kb) = (Builder::new(), Builder::new());
                return each_slot(n, |slot| {
                    has_map_key(key_type, val, key, slot, &mut mb, &mut kb)
                });
            }
            _ => {}
        }
        if val.kind() == Kind::Type && key.kind() == Kind::String {
            // A type value is tested by its record type.  Any other type
            // value, or a key that isn't a string, is false.
            return each_slot(n, |slot| match view(type_at(val, slot).under()) {
                TypeView::Record(fields) => {
                    let name = str_at(key, slot);
                    fields.iter().any(|f| f.name == name)
                }
                _ => false,
            });
        }
        Const::new_bool(false, n).into()
    }
}

fn each_slot(n: u32, mut f: impl FnMut(u32) -> bool) -> Any {
    let mut bits = Bits::new_false(n);
    for slot in 0..n {
        if f(slot) {
            bits.set(slot);
        }
    }
    Bool::new(bits).into()
}

/// Go's `hasMapKey`: whether the map at `slot` of `vec` has the key at
/// `slot` of `key`.  Keys are compared by value after removing named and
/// union types.
fn has_map_key(
    key_type: &Type,
    vec: &Any,
    key: &Any,
    slot: u32,
    mb: &mut Builder,
    kb: &mut Builder,
) -> bool {
    let (_, body) = value_at(mb, vec, slot);
    let (kt, kbody) = value_at(kb, key, slot);
    let (kt, kbody) = value_under(&kt, kbody);
    let mut it = Iter::new(body);
    while !it.done() {
        let (mt, mbody) = value_under(key_type, it.next_body());
        it.next_body();
        if mt == kt && mbody == kbody {
            return true;
        }
    }
    false
}

/// Go's `Value.Under`: the type and body of the value of type `typ` with
/// body `body` with named, union and super types removed.
fn value_under<'a>(typ: &Type, body: &'a [u8]) -> (Type, &'a [u8]) {
    let (mut typ, mut body) = (typ.under().clone(), body);
    loop {
        match view(&typ) {
            TypeView::Union(types) => {
                let (tag, inner) = scode::untag(body);
                let Some(t) = types.get(tag) else {
                    return (typ, body);
                };
                (typ, body) = (t.under().clone(), inner);
            }
            TypeView::Super(t) => {
                let t = t.under().clone();
                body = Iter::new(body).next_body();
                typ = t;
            }
            _ => return (typ, body),
        }
    }
}

/// Go's `Len`, which is both `len` and `length`.
pub struct Len {
    sctx: superdb::Context,
    name: &'static str,
}

impl Function for Len {
    fn call(&mut self, args: &[Any]) -> Any {
        let val = under(&args[0]);
        let n = val.len();
        let typ = val.typ();
        let lengths: Vec<i64> = match view(&typ) {
            TypeView::Primitive(_) if typ == Type::NULL => {
                return Const::new_int(Type::INT64, 0, n).into();
            }
            TypeView::Record(fields) => {
                return Const::new_int(Type::INT64, fields.len() as i64, n).into();
            }
            TypeView::Array(_) | TypeView::Set(_) | TypeView::Map(..) => (0..n)
                .map(|i| {
                    let (start, end) = container_offset(val, i);
                    i64::from(end) - i64::from(start)
                })
                .collect(),
            TypeView::Primitive(_) if typ == Type::STRING => (0..n)
                .map(|i| str_at(val, i).chars().count() as i64)
                .collect(),
            TypeView::Primitive(_) if typ == Type::BYTES => {
                (0..n).map(|i| bytes_value(val, i).len() as i64).collect()
            }
            TypeView::Primitive(_) if typ == Type::IP => (0..n)
                .map(|i| scode::encode_ip(&ip_value(val, i)).len() as i64)
                .collect(),
            TypeView::Primitive(_) if typ == Type::NET => (0..n)
                .map(|i| scode::encode_net(&net_value(val, i)).len() as i64)
                .collect(),
            TypeView::Error(_) => {
                let msg = format!("{}: error value encountered", self.name);
                return ErrorVec::new_wrapped(&self.sctx, &msg, val).into();
            }
            TypeView::Primitive(_) if typ == Type::TYPE => (0..n)
                .map(|i| type_length(&type_at(val, i)) as i64)
                .collect(),
            _ => {
                let msg = format!("{}: bad type", self.name);
                return ErrorVec::new_wrapped(&self.sctx, &msg, val).into();
            }
        };
        Int::new(Type::INT64, lengths).into()
    }
}

/// Go's `TypeLength` (in `runtime/sam/expr/function/len.go`).
fn type_length(typ: &Type) -> usize {
    let mut typ = typ;
    loop {
        typ = match view(typ) {
            TypeView::Named(_, t) | TypeView::Ref(_, t) => t,
            TypeView::Record(fields) => return fields.len(),
            TypeView::Union(types) => return types.len(),
            TypeView::Set(t) | TypeView::Array(t) => t,
            TypeView::Enum(symbols) => return symbols.len(),
            TypeView::Map(_, v) => v,
            TypeView::Error(t) => t,
            // Primitive type
            _ => return 1,
        };
    }
}

/// The length in bytes of a value's hash (Go's `HashLen`).
const HASH_LEN: usize = 16;

/// Computes a content hash of a value: the BLAKE3 hash, truncated to
/// [`HASH_LEN`] bytes, of a canonical serialization of the value's type and
/// the value's bytes.  The type is serialized as a type value, which
/// describes the type by its structure (with the names of named types and
/// record fields) rather than by context-local IDs, so a value hashes the
/// same in any query, process, or file.  The value's type is part of its
/// hash, so values of different types hash differently.  An argument is
/// defused and taken out of its union before it's hashed (as for any
/// function), so a value hashes the same whether or not it's a super value
/// or in a union (Go's `Hash`).
pub struct Hash {
    sctx: superdb::Context,
}

impl Function for Hash {
    fn call(&mut self, args: &[Any]) -> Any {
        let vec = &args[0];
        match vec.kind() {
            Kind::Error => return vec.clone(),
            Kind::Missing => {
                return ErrorVec::new_string(&self.sctx, "hash: missing value", vec.len()).into();
            }
            _ => {}
        }
        let tv = superdb::encode_type_value(&vec.typ())
            .unwrap_or_else(|err| panic!("type value of a type of the query context: {err}"));
        let mut prefix = Vec::with_capacity(tv.len() + 10);
        put_uvarint(&mut prefix, tv.len() as u64);
        prefix.extend_from_slice(&tv);
        let n = vec.len();
        let mut out = Bytes::new_empty(n);
        let mut b = Builder::new();
        for slot in 0..n {
            let (_, body) = value_at(&mut b, vec, slot);
            let mut hasher = blake3::Hasher::new();
            hasher.update(&prefix);
            hasher.update(body);
            out.append(&hasher.finalize().as_bytes()[..HASH_LEN]);
        }
        out.into()
    }
}

/// Go's `binary.AppendUvarint`.
fn put_uvarint(dst: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        dst.push(v as u8 | 0x80);
        v >>= 7;
    }
    dst.push(v as u8);
}

/// Implements `uuid()`, which returns a new UUID (version 7) for each
/// input value.  Conversions between uuid, string, and bytes are done with
/// cast (Go's `UUID`).
pub struct UuidFn;

impl Function for UuidFn {
    fn call(&mut self, args: &[Any]) -> Any {
        let vals = (0..args[0].len())
            .map(|_| *uuid::Uuid::now_v7().as_bytes())
            .collect();
        Uuid::new(vals).into()
    }

    fn needs_input(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::tests::{call, rctx, run, sup, vec_of};
    use super::*;

    #[test]
    fn nullif() {
        assert_eq!(
            run("nullif", &[&["1", "2", "\"a\""], &["1", "1", "\"a\""]]),
            ["null", "2", "null"]
        );
        assert_eq!(run("nullif", &[&["1", "2"], &["3", "4"]]), ["1", "2"]);
        assert_eq!(run("nullif", &[&["1", "1"], &["1", "1"]]), ["null", "null"]);
        assert_eq!(run("nullif", &[&["error(1)"], &["1"]]), ["error(1)"]);
        assert_eq!(run("nullif", &[&["1"], &["error(2)"]]), ["error(2)"]);
        assert_eq!(run("nullif", &[&["1"], &["\"a\""]]), ["1"]);
    }

    #[test]
    fn coalesce() {
        assert_eq!(run("coalesce", &[&["null", "1"], &["2", "1"]]), ["2", "1"]);
        assert_eq!(run("coalesce", &[&["null"], &["error(1)"]]), ["null"]);
        assert_eq!(run("coalesce", &[&["1", "2"], &["3", "4"]]), ["1", "2"]);
        // A union with nulls and errors goes slot by slot.
        assert_eq!(
            run(
                "coalesce",
                &[
                    &[
                        "null::(int64|null)",
                        "1::(int64|null)",
                        "null::(int64|null)"
                    ],
                    &["2", "3", "null"]
                ]
            ),
            ["2", "1::(int64|null)", "null"]
        );
    }

    #[test]
    fn has() {
        assert_eq!(
            run("has", &[&["{a:1}", "{a:1}"], &["\"a\"", "\"b\""]]),
            ["true", "false"]
        );
        let rctx = rctx();
        let recs = vec_of(&rctx, &["{a:1}", "{a:2}"]);
        let key: Any = Const::new_string("a", 2).into();
        assert_eq!(call(&rctx, "has", vec![recs, key]), ["true", "true"]);
        assert_eq!(
            run("has", &[&["{a:1}"], &["1"]]),
            [r#"error({message:"has: field name must be a string",on:1})"#]
        );
        assert_eq!(
            run(
                "has",
                &[&["map{\"a\":1}", "map{\"a\":1}"], &["\"a\"", "\"b\""]]
            ),
            ["true", "false"]
        );
        assert_eq!(
            run("has", &[&["map{1::(int64|string):1}"], &["1"]]),
            ["true"]
        );
        assert_eq!(
            run("has", &[&["<{a:int64}>", "<int64>"], &["\"a\"", "\"a\""]]),
            ["true", "false"]
        );
        assert_eq!(run("has", &[&["1"], &["\"a\""]]), ["false"]);
        assert_eq!(run("has", &[&["{a:1}"], &["error(1)"]]), ["error(1)"]);
    }

    #[test]
    fn len() {
        assert_eq!(
            run(
                "len",
                &[&[
                    "null",
                    "{a:1,b:2}",
                    "[1,2,3]",
                    "set[1]",
                    "map{1:2}",
                    "\"héllo\"",
                    "0x0102",
                    "1.2.3.4",
                    "::1",
                    "1.2.3.0/24",
                    "<{a:int64,b:int64}>",
                    "<[int64|string]>",
                    "<int64>",
                ]]
            ),
            [
                "0", "2", "3", "1", "1", "5", "2", "4", "16", "8", "2", "2", "1"
            ]
        );
        assert_eq!(
            run("length", &[&["error(1)"]]),
            [r#"error({message:"length: error value encountered",on:error(1)})"#]
        );
        assert_eq!(
            run("len", &[&["1"]]),
            [r#"error({message:"len: bad type",on:1})"#]
        );
    }

    #[test]
    fn hash() {
        let a = run("hash", &[&["1", "1", "2"]]);
        assert_eq!(a[0], a[1]);
        assert_ne!(a[0], a[2]);
        assert_eq!(a[0].len(), 2 + 2 * HASH_LEN);
        assert_ne!(run("hash", &[&["1::int32"]])[0], a[0]);
        assert_eq!(run("hash", &[&["error(1)"]]), ["error(1)"]);
        let rctx = rctx();
        let m: Any = superdb_vector::Missing::new(1).into();
        assert_eq!(
            call(&rctx, "hash", vec![m]),
            [r#"error("hash: missing value")"#]
        );
    }

    #[test]
    fn uuid() {
        let rctx = rctx();
        let this = vec_of(&rctx, &["1", "2"]);
        let out = sup(&UuidFn.call(&[this]));
        assert_eq!(out.len(), 2);
        assert_ne!(out[0], out[1]);
    }
}

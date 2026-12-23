//! The index operator, `container[index]` (Go's `runtime/expr/index.go`).
//!
//! An array or set takes an integer index (negative counts from the end),
//! a record takes a field name or an integer position, a map takes a key
//! of any type, and a type value takes a field name or an integer (see
//! [`index_type_value`]).

use std::collections::HashMap;
use std::sync::Arc;

use superdb_vector::scode::Builder;
use superdb_vector::types::{Type, TypeView, record_fields, view};
use superdb_vector::{
    APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, Dynamic, DynamicValueBuilder, Error as ErrorVec, Kind,
    NoneVec, combine, deunion, int_value, new_combined_error, pick, push_view_or_const, scode,
    string_value, under, unwrap_view_or_const, value_at,
};

use super::coerce::{is_float, is_integer, is_signed, is_unsigned};
use super::dot::{deref_type, union_of_types};
use super::function::types::{type_value_bytes, wrap_error};
use super::logic::flatten_bool;
use super::{BoxEval, Compare, Evaluator, apply_all, cast};
use crate::context::Context;

/// Go's `Index`.
pub struct Index {
    rctx: Arc<Context>,
    container: BoxEval,
    index: BoxEval,
    /// True for SQL's 1-based indexes.
    base1: bool,
    map_key_eq: Compare,
}

impl Index {
    /// Go's `NewIndexExpr`.
    pub fn new(rctx: &Arc<Context>, container: BoxEval, index: BoxEval, base1: bool) -> Index {
        Index {
            rctx: rctx.clone(),
            container,
            index,
            base1,
            map_key_eq: Compare::new_lenient(rctx, "=="),
        }
    }

    fn eval2(&mut self, args: &[Any]) -> Any {
        let container = under(&args[0]);
        let index = under(&args[1]);
        let sctx = &self.rctx.sctx;
        match container.kind() {
            Kind::Array | Kind::Set => index_array_or_set(&self.rctx, container, index, self.base1),
            Kind::Record => index_record(&self.rctx, container, index, self.base1),
            Kind::Map => index_map(&mut self.map_key_eq, container, index),
            Kind::Type => index_type_value(sctx, container, index, self.base1),
            Kind::Null => container.clone(),
            Kind::Option => ErrorVec::new_wrapped(
                sctx,
                "option value cannot be indexed (consider ??)",
                container,
            )
            .into(),
            _ => ErrorVec::new_wrapped(sctx, "value cannot be indexed", container).into(),
        }
    }
}

impl Evaluator for Index {
    fn eval(&mut self, this: &Any) -> Any {
        let container = self.container.eval(this);
        let index = self.index.eval(this);
        apply_all(
            APPLY_RIP_UNIONS | APPLY_RIP_SUPERS,
            |vecs| self.eval2(vecs),
            vec![container, index],
        )
    }
}

/// Go's `indexArrayOrSet`.
fn index_array_or_set(rctx: &Arc<Context>, vec: &Any, index_vec: &Any, base1: bool) -> Any {
    let sctx = &rctx.sctx;
    if matches!(index_vec, Any::Error(_)) {
        return index_vec.clone();
    }
    let id = index_vec.typ().id();
    if is_unsigned(id) {
        let index_vec = cast::to(rctx, index_vec, &Type::INT64);
        return apply_all(
            APPLY_RIP_UNIONS,
            |args| index_array_or_set(rctx, &args[0], &args[1], base1),
            vec![vec.clone(), index_vec],
        );
    } else if !is_integer(id) {
        return ErrorVec::new_wrapped(sctx, "index is not an integer", index_vec).into();
    }
    let (inner_vec, index) = unwrap_view_or_const(vec);
    let (offsets, vals) = array_or_set_contents(inner_vec);
    let mut errs = Vec::new();
    let mut view_indexes = Vec::new();
    for i in 0..index_vec.len() {
        let idx = index.as_ref().map_or(i, |index| index[i as usize]) as usize;
        let mut k = int_value(index_vec, i);
        let start = offsets[idx];
        let len = i64::from(offsets[idx + 1]) - i64::from(start);
        if k < 0 {
            k = len.saturating_add(k);
        } else if base1 {
            k -= 1;
        }
        if (0..len).contains(&k) {
            view_indexes.push(start + k as u32);
            continue;
        }
        errs.push(i);
    }
    let out = pick(&deunion(vals), &view_indexes);
    if !errs.is_empty() {
        return new_combined_error(sctx, "index out of range", &out, index_vec, &errs);
    }
    out
}

/// Go's `indexRecord`.
fn index_record(rctx: &Arc<Context>, vec: &Any, index_vec: &Any, base1: bool) -> Any {
    let sctx = &rctx.sctx;
    let id = index_vec.typ().id();
    let is_int = if is_unsigned(id) {
        let index_vec = cast::to(rctx, index_vec, &Type::INT64);
        return apply_all(
            APPLY_RIP_UNIONS,
            |args| index_record(rctx, &args[0], &args[1], base1),
            vec![vec.clone(), index_vec],
        );
    } else if is_signed(id) {
        true
    } else if id == Type::STRING.id() && matches!(index_vec.typ(), Type::Primitive(_)) {
        false
    } else {
        if matches!(view(&index_vec.typ()), TypeView::Error(_)) {
            return index_vec.clone();
        }
        return ErrorVec::new_wrapped(sctx, "invalid value for record index", index_vec).into();
    };
    let Any::Record(rec) = push_view_or_const(vec) else {
        panic!("index of a record: not a record vector");
    };
    let fields = record_fields(&rec.typ);
    let n = fields.len();
    let mut errs = Vec::new();
    let mut tags = vec![0u32; vec.len() as usize];
    let mut view_indexes = vec![Vec::new(); n];
    for i in 0..vec.len() {
        let k = if is_int {
            let k = int_value(index_vec, i);
            if k < 0 {
                (n as i64).saturating_add(k)
            } else if base1 {
                k - 1
            } else {
                k
            }
        } else {
            let field = string_value(index_vec, i);
            fields
                .iter()
                .position(|f| f.name == *field)
                .map_or(-1, |k| k as i64)
        };
        if k < 0 || k >= n as i64 {
            tags[i as usize] = n as u32;
            errs.push(i);
            continue;
        }
        tags[i as usize] = k as u32;
        view_indexes[k as usize].push(i);
    }
    let mut out: Vec<Any> = rec
        .fields
        .iter()
        .zip(&view_indexes)
        .map(|(field, index)| pick(field, index))
        .collect();
    out.push(ErrorVec::new_wrapped(sctx, "invalid record index", &pick(index_vec, &errs)).into());
    Dynamic::new(tags, out).into()
}

/// Go's `indexMap`: looks up `index_vec` in map `vec`, comparing keys with
/// `key_eq`, a lenient `==`.  The result for a key that isn't in the map
/// is none.
pub(crate) fn index_map(key_eq: &mut Compare, vec: &Any, index_vec: &Any) -> Any {
    if matches!(index_vec, Any::Error(_)) {
        return index_vec.clone();
    }
    let (vals, absent) = lookup_map(key_eq, vec, index_vec);
    if !absent.is_empty() {
        let n = absent.len() as u32;
        return combine(&vals, &absent, NoneVec::new(n).into());
    }
    vals
}

/// Go's `lookupMap`: looks up `index_vec` in map `vec`, comparing keys
/// with `key_eq`, and returns the values of the keys that are present (in
/// slot order) and the slots of the keys that are absent.  The first
/// entry whose key is equal wins.
pub(crate) fn lookup_map(key_eq: &mut Compare, vec: &Any, index_vec: &Any) -> (Any, Vec<u32>) {
    if let Some(found) = lookup_shared_map(vec, index_vec) {
        return found;
    }
    let Any::Map(m) = push_view_or_const(vec) else {
        panic!("lookup in a map: not a map vector");
    };
    // Each key of map i is compared with the index at slot i.
    let mut slots = Vec::new();
    for i in 0..vec.len() {
        let (start, end) = (m.offsets[i as usize], m.offsets[i as usize + 1]);
        slots.extend(std::iter::repeat_n(i, (end - start) as usize));
    }
    let hits = apply_all(
        APPLY_RIP_SUPERS | APPLY_RIP_UNIONS,
        |vecs| key_eq.eval_allowing_option(vecs),
        vec![pick(index_vec, &slots), m.keys.clone()],
    );
    let bits = flatten_bool(&hits).bits;
    let mut val_indexes = Vec::new();
    let mut absent = Vec::new();
    for i in 0..vec.len() {
        let (start, end) = (m.offsets[i as usize], m.offsets[i as usize + 1]);
        match (start..end).find(|&off| bits.is_set(off)) {
            Some(off) => val_indexes.push(off),
            None => absent.push(i),
        }
    }
    (pick(&deunion(&m.values), &val_indexes), absent)
}

/// The fast path of [`lookup_map`] for a const or a view of maps, where many
/// slots share the same map (e.g. a map from a named query): the keys of
/// each distinct map are hashed once and each slot is one lookup, instead of
/// comparing every slot with every key of its own copy of the map (n slots x
/// m keys, in time and memory).  It applies only when the keys and
/// `index_vec` have the same primitive type, other than float (-0 and NaN),
/// where lenient == is equality of the bytes; `None` otherwise, and the
/// caller takes the general path.
fn lookup_shared_map(vec: &Any, index_vec: &Any) -> Option<(Any, Vec<u32>)> {
    let (base, rows): (&Any, Option<&[u32]>) = match vec {
        Any::Const(c) => (&c.any, None),
        Any::View(v) => (&v.any, Some(&v.index)),
        _ => return None,
    };
    let Any::Map(m) = base else {
        return None;
    };
    let typ = m.keys.typ();
    if index_vec.typ() != typ || !matches!(typ, Type::Primitive(_)) || is_float(typ.id()) {
        return None;
    }
    let mut b = Builder::new();
    let mut hashed: HashMap<u32, HashMap<Vec<u8>, u32>> = HashMap::new();
    let mut val_indexes = Vec::new();
    let mut absent = Vec::new();
    for i in 0..vec.len() {
        let row = rows.map_or(0, |r| r[i as usize]);
        let keys = hashed.entry(row).or_insert_with(|| {
            let (start, end) = (m.offsets[row as usize], m.offsets[row as usize + 1]);
            let mut keys = HashMap::with_capacity((end - start) as usize);
            for off in start..end {
                // the first matching key wins, as in lookup_map
                keys.entry(value_at(&mut b, &m.keys, off).1.to_vec())
                    .or_insert(off);
            }
            keys
        });
        match keys.get(value_at(&mut b, index_vec, i).1) {
            Some(&off) => val_indexes.push(off),
            None => absent.push(i),
        }
    }
    Some((pick(&deunion(&m.values), &val_indexes), absent))
}

/// Go's `indexTypeValue`: the type for each type value in `vec` indexed
/// by the corresponding value in `index_vec`.  A string index is a field
/// name and is the same as the dot operator (see [`deref_type`]), so,
/// e.g., `<{x:int64}>["x"]` is `<int64>`.  An integer index is the
/// position of a field of a record type or selects the element type of an
/// array or set type, so, e.g., `<{x:int64,y:string}>[1]` and
/// `<[string]>[0]` are `<string>`.
fn index_type_value(sctx: &superdb::Context, vec: &Any, index_vec: &Any, base1: bool) -> Any {
    if matches!(index_vec, Any::Error(_)) {
        return index_vec.clone();
    }
    let ityp = index_vec.typ();
    let id = ityp.id();
    let is_string = ityp == Type::STRING;
    if !is_string && !(matches!(ityp, Type::Primitive(_)) && is_integer(id)) {
        return ErrorVec::new_wrapped(sctx, "invalid value for type index", index_vec).into();
    }
    let mut out = DynamicValueBuilder::new();
    let (mut b, mut ib) = (Builder::new(), Builder::new());
    for i in 0..vec.len() {
        let (vtyp, body) = value_at(&mut b, vec, i);
        if vtyp == Type::NULL {
            out.write(&vtyp, body);
            continue;
        }
        let typ = sctx
            .lookup_by_value(body)
            .unwrap_or_else(|err| panic!("type value of the query context: {err}"));
        let (_, idx) = value_at(&mut ib, index_vec, i);
        let (typ, msg) = if is_string {
            let name = String::from_utf8_lossy(idx);
            let typ = deref_type(sctx, &typ, &name);
            let msg = format!("no such field '{}'", superdb::sup::quoted_name(&name));
            (typ, msg)
        } else {
            let k = if is_signed(id) {
                scode::decode_int(idx)
            } else {
                scode::decode_uint(idx).min(i64::MAX as u64) as i64
            };
            (
                index_type(sctx, &typ, k, base1),
                "invalid type index".into(),
            )
        };
        match typ {
            Some(typ) => out.write(&Type::TYPE, &type_value_bytes(sctx, &typ)),
            None => {
                let (etyp, ebody) = wrap_error(sctx, &msg, &vtyp, body);
                out.write(&etyp, &ebody);
            }
        }
    }
    out.build(sctx)
}

/// Go's `indexType`: the type at integer index `k` in `typ`, or `None` if
/// there is no such type.  See [`index_type_value`].
fn index_type(sctx: &superdb::Context, typ: &Type, k: i64, base1: bool) -> Option<Type> {
    superdb_vector::stack::grow(|| match view(typ) {
        TypeView::Named(_, t)
        | TypeView::Ref(_, t)
        | TypeView::Super(t)
        | TypeView::Option(t)
        | TypeView::Error(t) => index_type(sctx, t, k, base1),
        TypeView::Record(fields) => {
            let n = fields.len() as i64;
            let k = if k < 0 {
                k.saturating_add(n)
            } else if base1 {
                k - 1
            } else {
                k
            };
            (0..n).contains(&k).then(|| fields[k as usize].ty.clone())
        }
        TypeView::Array(t) | TypeView::Set(t) => Some(t.clone()),
        TypeView::Union(_) => union_of_types(sctx, typ, |t| index_type(sctx, t, k, base1)),
        _ => None,
    })
}

/// Go's `arrayOrSetContents`: the offsets and values of an array or set
/// vector.
pub(crate) fn array_or_set_contents(vec: &Any) -> (&[u32], &Any) {
    match vec {
        Any::Array(a) => (&a.offsets, &a.values),
        Any::Set(s) => (&s.offsets, &s.values),
        _ => panic!("not an array or set vector"),
    }
}

//! Defusing super values (Go's `runtime/expr/superdefuse.go`) and checking
//! types for super types (Go's `SuperChecker`).
//!
//! Defusing a super value downcasts it to its subtype (see
//! [`downcast`](super::downcast), which is implemented on [`SuperDefuse`]
//! since the two call each other).

// Types are hash keys here as in Go: a type's hash and equality depend
// only on its immutable identity, not on the caches inside it.
#![allow(clippy::mutable_key_type)]

use std::collections::HashMap;
use std::sync::Arc;

use superdb_vector::types::{Field, Type, TypeView, view};
use superdb_vector::{
    APPLY_NONE, Any, Array, Const, Dynamic, Empty, Error as ErrorVec, Kind, Null, OptionVec,
    Record, Set, TypeValue, defuse_any, pick, push_view_or_const, type_value_value, under,
};

use super::apply_all;
use super::defuse::{split_list_by_types, split_map, union_dynamic};
use super::merge::merge_same_types;
use crate::context::Context;

/// Reports whether types contain a super type, caching the answers (Go's
/// `samfunc.SuperChecker`).  A named type is a barrier: a super type under
/// one doesn't count.
#[derive(Default)]
pub struct SuperChecker {
    cache: HashMap<Type, bool>,
}

impl SuperChecker {
    /// Returns true if `typ` contains a super type.
    pub fn check(&mut self, typ: &Type) -> bool {
        // A primitive type holds no super type: no need to hash it.
        if let Type::Primitive(_) = typ {
            return false;
        }
        if let Some(&has) = self.cache.get(typ) {
            return has;
        }
        let has = stacker::maybe_grow(128 * 1024, 2 * 1024 * 1024, || match view(typ) {
            TypeView::Record(fields) => fields.iter().any(|f| self.check(&f.ty)),
            TypeView::Array(t) | TypeView::Set(t) | TypeView::Error(t) | TypeView::Option(t) => {
                self.check(t)
            }
            TypeView::Union(types) => types.iter().any(|t| self.check(t)),
            TypeView::Map(k, v) => self.check(k) || self.check(v),
            TypeView::Super(_) => true,
            _ => false,
        });
        self.cache.insert(typ.clone(), has);
        has
    }
}

/// Defuses the super values of a vector (Go's `SuperDefuse`).
pub struct SuperDefuse {
    pub(super) sctx: superdb_vector::types::Context,
    has_super: SuperChecker,
}

impl SuperDefuse {
    /// Go's `NewSuperDefuse`.
    pub fn new(rctx: &Arc<Context>) -> SuperDefuse {
        SuperDefuse::with_sctx(&rctx.sctx)
    }

    /// A defuser whose types are in `sctx`.
    pub fn with_sctx(sctx: &superdb_vector::types::Context) -> SuperDefuse {
        SuperDefuse {
            sctx: sctx.clone(),
            has_super: SuperChecker::default(),
        }
    }

    /// Go's `HasSuper`: true if a value of type `typ` is changed by
    /// [`eval`](super::Evaluator::eval).
    pub fn has_super(&mut self, typ: &Type) -> bool {
        self.has_super.check(typ)
    }

    /// Go's `eval`: defuses `input`, which isn't a Dynamic.
    pub(super) fn eval1(&mut self, input: &Any) -> Any {
        superdb_vector::stack::grow(|| self.eval_here(input))
    }

    fn eval_here(&mut self, input: &Any) -> Any {
        if !self.has_super.check(&input.typ()) {
            return input.clone();
        }
        if input.is_empty() {
            // With no values, there are no types to defuse to.  As for an
            // empty array in the sequential runtime, the result is empty
            // with type none (e.g., an empty array defuses to [none]).
            return Empty::new(Type::NONE).into();
        }
        match input.kind() {
            Kind::Record => self.defuse_record(input),
            Kind::Array | Kind::Set => self.defuse_list(input),
            Kind::Map => self.defuse_map(input),
            Kind::Union => match union_dynamic(input) {
                Some(d) => self.eval_all(&d),
                None => input.clone(),
            },
            Kind::Error => self.defuse_error(input),
            Kind::Option => self.defuse_option(input),
            Kind::Super => match push_view_or_const(input) {
                Any::Super(sup) => {
                    // A subtype can have super types in it (e.g., the
                    // subtype of `[2::any]::any` is `[super(all)]`), so
                    // the values under a super value are defused in turn.
                    // (Go returns them as they are; see DIVERGENCES.md.)
                    let under = if sup.typ.is_super_all() {
                        defuse_any(&sup)
                    } else {
                        let types = sup.subtypes.types();
                        self.downcast_types(&sup.values, &types)
                    };
                    self.eval_all(&under)
                }
                _ => input.clone(),
            },
            // Primitives, named types and enums.  Named types are a barrier
            // to defuse.
            _ => input.clone(),
        }
    }

    /// Go's `Eval`, which applies `eval` to each vector of a Dynamic.
    pub(super) fn eval_all(&mut self, input: &Any) -> Any {
        // Flat values of a primitive type (or a constant, view or
        // dictionary of them) have nothing to defuse.
        if flat_primitive(input) {
            return input.clone();
        }
        apply_all(APPLY_NONE, |vecs| self.eval1(&vecs[0]), vec![input.clone()])
    }

    fn defuse_record(&mut self, input: &Any) -> Any {
        let Any::Record(rec) = push_view_or_const(input) else {
            return input.clone();
        };
        let mut vecs: Vec<Any> = rec.fields.iter().map(|f| self.eval1(f)).collect();
        // Append the length so this still works with empty records.
        vecs.push(Null::new(rec.len()).into());
        let sctx = &self.sctx;
        let rfields = superdb_vector::types::record_fields(&rec.typ);
        apply_all(
            APPLY_NONE,
            |vecs| {
                let n = vecs[vecs.len() - 1].len();
                let mut fields = Vec::new();
                let mut field_vecs = Vec::new();
                for (i, f) in rfields.iter().enumerate() {
                    let vec = &vecs[i];
                    if vec.kind() == Kind::Missing {
                        continue;
                    }
                    fields.push(Field::new(f.name.clone(), vec.typ()));
                    field_vecs.push(vec.clone());
                }
                let typ = sctx.must_lookup_type_record(fields);
                Record::new(typ, field_vecs, n).into()
            },
            vecs,
        )
    }

    /// Go's `defuseOption`: defuses the payload of an option.  As for a
    /// super value, each value gets its own type: a some's payload type is
    /// that of its defused value, while a none's has each super type
    /// replaced by its supertype.
    fn defuse_option(&mut self, input: &Any) -> Any {
        let option = match push_view_or_const(under(input)) {
            Any::Option(o) => o,
            // A constant option isn't pushed down, so expand it.
            Any::Const(c) => match pick(&c.any, &vec![0; input.len() as usize]) {
                Any::Option(o) => o,
                _ => return input.clone(),
            },
            _ => return input.clone(),
        };
        let otyp = option.typ.clone();
        let sctx = self.sctx.clone();
        let sctx = &sctx;
        option.apply(|tags, some, none| {
            let mut vecs: Vec<Any> = Vec::new();
            let mut some_tags: Option<Vec<u32>> = None;
            if let Some(some) = some {
                let some = merge_same_types(&self.eval1(some));
                let somes = match &some {
                    Any::Dynamic(d) => {
                        some_tags = Some(d.tags.clone());
                        d.values.clone()
                    }
                    _ => vec![some.clone()],
                };
                for vec in somes {
                    let typ = sctx.lookup_type_option(&vec.typ());
                    vecs.push(OptionVec::new_some(typ, vec).into());
                }
            }
            if let Some(none) = none {
                let mut typ = otyp.clone();
                if let Some(t) = self.defuse_type(superdb_vector::types::option_inner(&otyp)) {
                    typ = sctx.lookup_type_option(&t);
                }
                vecs.push(OptionVec::new_none(typ, none.len()).into());
            }
            if vecs.len() == 1 {
                return vecs.pop().unwrap();
            }
            if tags.is_empty() {
                // Only somes, of more than one type.
                return Dynamic::new(some_tags.unwrap_or_default(), vecs).into();
            }
            // Map each some to the vector for its type and each none to the
            // last vector.
            let last = vecs.len() as u32 - 1;
            let mut k = 0;
            let out_tags = tags
                .iter()
                .map(|&tag| {
                    if tag == superdb_vector::types::OPTION_NONE_TAG {
                        return last;
                    }
                    match &some_tags {
                        Some(st) => {
                            k += 1;
                            st[k - 1]
                        }
                        None => 0,
                    }
                })
                .collect();
            merge_same_types(&Dynamic::new(out_tags, vecs).into())
        })
    }

    /// Go's `defuseType`: `typ` with each super type replaced by its
    /// supertype, or `None` if `typ` contains `super(all)`, whose supertype
    /// isn't a type of values.
    pub(super) fn defuse_type(&mut self, typ: &Type) -> Option<Type> {
        if !self.has_super.check(typ) {
            return Some(typ.clone());
        }
        superdb_vector::stack::grow(|| {
            let sctx = self.sctx.clone();
            Some(match view(typ) {
                TypeView::Super(inner) => {
                    if *inner == Type::ALL {
                        return None;
                    }
                    return self.defuse_type(inner);
                }
                TypeView::Record(fields) => {
                    let mut out = Vec::with_capacity(fields.len());
                    for f in fields {
                        out.push(Field::new(f.name.clone(), self.defuse_type(&f.ty)?));
                    }
                    return sctx.lookup_type_record(out).ok();
                }
                TypeView::Array(t) => sctx.lookup_type_array(&self.defuse_type(t)?),
                TypeView::Set(t) => sctx.lookup_type_set(&self.defuse_type(t)?),
                TypeView::Map(k, v) => {
                    let k = self.defuse_type(k)?;
                    let v = self.defuse_type(v)?;
                    sctx.lookup_type_map(&k, &v)
                }
                TypeView::Union(types) => {
                    let mut out = Vec::with_capacity(types.len());
                    for t in types {
                        out.push(self.defuse_type(t)?);
                    }
                    let mut out = flatten(out);
                    if out.len() == 1 {
                        return out.pop();
                    }
                    return sctx.lookup_type_union(&out);
                }
                TypeView::Option(t) => sctx.lookup_type_option(&self.defuse_type(t)?),
                TypeView::Error(t) => sctx.lookup_type_error(&self.defuse_type(t)?),
                _ => typ.clone(),
            })
        })
    }

    /// Go's `defuseArray` and `defuseSet`.
    fn defuse_list(&mut self, input: &Any) -> Any {
        let (offsets, values, is_set) = match push_view_or_const(input) {
            Any::Array(a) => (a.offsets.clone(), a.values.clone(), false),
            Any::Set(s) => (s.offsets.clone(), s.values.clone(), true),
            _ => return input.clone(),
        };
        let sctx = self.sctx.clone();
        let new = |inner: Any, offsets: Vec<u32>| -> Any {
            if is_set {
                Set::new(sctx.lookup_type_set(&inner.typ()), offsets, inner).into()
            } else {
                Array::new(sctx.lookup_type_array(&inner.typ()), offsets, inner).into()
            }
        };
        let inner = merge_same_types(&self.eval1(&values));
        let (tags, inners, offs) = split_list_by_types(&sctx, &offsets, &inner, false);
        let mut vals: Vec<Any> = inners
            .into_iter()
            .zip(offs)
            .map(|(inner, offsets)| new(inner, offsets))
            .collect();
        let out = if vals.len() > 1 {
            Dynamic::new(tags, vals).into()
        } else {
            vals.pop().unwrap()
        };
        if !has_empty_beside_others(&offsets) {
            return out;
        }
        let alone = {
            let empty = pick(&values, &[]);
            let typ = input.typ();
            let one: Any = if is_set {
                Set::new(typ, vec![0, 0], empty).into()
            } else {
                Array::new(typ, vec![0, 0], empty).into()
            };
            self.defuse_list(&one)
        };
        apart_empties(out, &offsets, &alone)
    }

    fn defuse_map(&mut self, input: &Any) -> Any {
        let Any::Map(vmap) = push_view_or_const(input) else {
            return input.clone();
        };
        let keys = self.eval1(&vmap.keys);
        let vals = self.eval1(&vmap.values);
        let out = split_map(&self.sctx, &vmap.offsets, &keys, &vals, false);
        if !has_empty_beside_others(&vmap.offsets) {
            return out;
        }
        let one: Any = superdb_vector::Map::new(
            input.typ(),
            vec![0, 0],
            pick(&vmap.keys, &[]),
            pick(&vmap.values, &[]),
        )
        .into();
        let alone = self.defuse_map(&one);
        apart_empties(out, &vmap.offsets, &alone)
    }

    fn defuse_error(&mut self, input: &Any) -> Any {
        let Any::Error(err) = push_view_or_const(input) else {
            return input.clone();
        };
        let vals = self.eval1(&err.vals);
        let sctx = &self.sctx;
        apply_all(
            APPLY_NONE,
            |vecs| {
                let vec = &vecs[0];
                ErrorVec::new(sctx.lookup_type_error(&vec.typ()), vec.clone()).into()
            },
            vec![vals],
        )
    }

    /// Go's `Types`: a vector of the types of the values that
    /// [`eval`](super::Evaluator::eval) returns for `input`.  Unlike `eval`,
    /// `types` doesn't access the data of `input`, which need not be loaded
    /// (see [`superdb_vector::TypeOnly`]), except for arrays, sets, and maps
    /// whose element types have super types.
    pub fn types(&mut self, input: &Any) -> Any {
        apply_all(
            APPLY_NONE,
            |vecs| self.types1(&vecs[0]),
            vec![input.clone()],
        )
    }

    fn types1(&mut self, input: &Any) -> Any {
        superdb_vector::stack::grow(|| self.types_here(input))
    }

    fn types_here(&mut self, input: &Any) -> Any {
        let sctx = self.sctx.clone();
        if !self.has_super.check(&input.typ()) {
            return Const::new_type(&sctx, &input.typ(), input.len()).into();
        }
        match input.kind() {
            Kind::Record => self.record_types(input),
            Kind::Union => match union_dynamic(input) {
                Some(d) => self.types(&d),
                None => Const::new_type(&sctx, &input.typ(), input.len()).into(),
            },
            Kind::Error => {
                let Any::Error(err) = push_view_or_const(input) else {
                    return Const::new_type(&sctx, &input.typ(), input.len()).into();
                };
                let vals = self.types(&err.vals);
                let types: Vec<Type> = (0..input.len())
                    .map(|i| sctx.lookup_type_error(&type_value_value(&vals, i)))
                    .collect();
                self.types_vector(&types)
            }
            Kind::Super => match push_view_or_const(input) {
                Any::Super(sup) => self.types_vector(&sup.subtypes.types()),
                _ => Const::new_type(&sctx, &input.typ(), input.len()).into(),
            },
            _ => {
                // The type of a superdefused array, set, or map depends on
                // the types of its elements so we defuse the data.
                let defused = self.eval1(input);
                apply_all(
                    APPLY_NONE,
                    |vecs| Const::new_type(&sctx, &vecs[0].typ(), vecs[0].len()).into(),
                    vec![defused],
                )
            }
        }
    }

    fn record_types(&mut self, input: &Any) -> Any {
        let sctx = self.sctx.clone();
        let Any::Record(rec) = push_view_or_const(input) else {
            return Const::new_type(&sctx, &input.typ(), input.len()).into();
        };
        let vecs: Vec<Any> = rec.fields.iter().map(|f| self.types(f)).collect();
        let rfields = superdb_vector::types::record_fields(&rec.typ);
        // Each distinct combination of field types is looked up once.
        let mut cache: HashMap<Vec<Type>, Type> = HashMap::new();
        let mut types = Vec::with_capacity(rec.len() as usize);
        for i in 0..rec.len() {
            let field_types: Vec<Type> = vecs.iter().map(|v| type_value_value(v, i)).collect();
            if let Some(t) = cache.get(&field_types) {
                types.push(t.clone());
                continue;
            }
            let fields: Vec<Field> = rfields
                .iter()
                .zip(&field_types)
                // See defuse_record.
                .filter(|(_, t)| **t != Type::MISSING)
                .map(|(f, t)| Field::new(f.name.clone(), t.clone()))
                .collect();
            let typ = sctx.must_lookup_type_record(fields);
            cache.insert(field_types, typ.clone());
            types.push(typ);
        }
        self.types_vector(&types)
    }

    /// Go's `typesVector`: a vector of type values for `types` with a
    /// constant for each distinct type.
    fn types_vector(&self, types: &[Type]) -> Any {
        let sctx = &self.sctx;
        if types.is_empty() {
            return TypeValue::new_empty(sctx).into();
        }
        let mut tag_of: HashMap<&Type, u32> = HashMap::new();
        let mut distinct: Vec<&Type> = Vec::new();
        let mut counts: Vec<u32> = Vec::new();
        let tags: Vec<u32> = types
            .iter()
            .map(|typ| {
                let tag = *tag_of.entry(typ).or_insert_with(|| {
                    distinct.push(typ);
                    counts.push(0);
                    distinct.len() as u32 - 1
                });
                counts[tag as usize] += 1;
                tag
            })
            .collect();
        if distinct.len() == 1 {
            return Const::new_type(sctx, distinct[0], types.len() as u32).into();
        }
        let vecs = distinct
            .iter()
            .zip(&counts)
            .map(|(typ, &n)| Const::new_type(sctx, typ, n).into())
            .collect();
        Dynamic::new(tags, vecs).into()
    }
}

impl super::Evaluator for SuperDefuse {
    fn eval(&mut self, this: &Any) -> Any {
        self.eval_all(this)
    }
}

/// Whether `vec` holds flat values of a primitive type, or is a constant,
/// view or dictionary of them.
fn flat_primitive(vec: &Any) -> bool {
    match vec {
        Any::Int(_)
        | Any::Uint(_)
        | Any::Float(_)
        | Any::Bool(_)
        | Any::Bytes(_)
        | Any::String(_)
        | Any::Null(_) => true,
        Any::Const(c) => flat_primitive(&c.any),
        Any::View(v) => flat_primitive(&v.any),
        Any::Dict(d) => flat_primitive(&d.any),
        _ => false,
    }
}

/// Go's `super.Flatten`: `types` with unions replaced by their members,
/// deduplicated and sorted.
fn flatten(types: Vec<Type>) -> Vec<Type> {
    fn add(out: &mut Vec<Type>, t: Type) {
        match view(&t) {
            TypeView::Union(members) => {
                for m in members {
                    add(out, m.clone());
                }
            }
            _ => out.push(t),
        }
    }
    let mut out = Vec::new();
    for t in types {
        add(&mut out, t);
    }
    superdb::unique_types(out)
}

/// Whether the lists or maps with offsets `offsets` include an empty one
/// and a non-empty one.
fn has_empty_beside_others(offsets: &[u32]) -> bool {
    let mut empty = false;
    let mut full = false;
    for w in offsets.windows(2) {
        if w[0] == w[1] {
            empty = true;
        } else {
            full = true;
        }
    }
    empty && full
}

/// `out` (the defused lists or maps with offsets `offsets`) with each empty
/// one given the type `alone` has, which is what superdefuse gives for the
/// empty one by itself.  So an empty container's result doesn't depend on
/// its neighbors: only its super types become none, while its other
/// element, key and value types are kept.  (Go gives it the type the
/// neighbors' elements defuse to; see DIVERGENCES.md.)
fn apart_empties(out: Any, offsets: &[u32], alone: &Any) -> Any {
    let n = offsets.len() - 1;
    let (tags, pieces) = match &out {
        Any::Dynamic(d) => (d.tags.clone(), d.values.clone()),
        _ => (vec![0; n], vec![out.clone()]),
    };
    let atyp = alone.typ();
    let moved: Vec<bool> = (0..n)
        .map(|i| offsets[i] == offsets[i + 1] && pieces[tags[i] as usize].typ() != atyp)
        .collect();
    if !moved.contains(&true) {
        return out;
    }
    // The rows of each piece that stay, by their index in the piece.
    let mut stay: Vec<Vec<u32>> = vec![Vec::new(); pieces.len()];
    let mut seen = vec![0u32; pieces.len()];
    for i in 0..n {
        let t = tags[i] as usize;
        if !moved[i] {
            stay[t].push(seen[t]);
        }
        seen[t] += 1;
    }
    let mut new_tag = vec![u32::MAX; pieces.len()];
    let mut values = Vec::new();
    for (t, piece) in pieces.iter().enumerate() {
        if stay[t].is_empty() {
            continue;
        }
        new_tag[t] = values.len() as u32;
        if stay[t].len() as u32 == seen[t] {
            values.push(piece.clone());
        } else {
            values.push(pick(piece, &stay[t]));
        }
    }
    let empty_tag = values.len() as u32;
    let nmoved = moved.iter().filter(|&&m| m).count();
    values.push(pick(alone, &vec![0; nmoved]));
    let tags = (0..n)
        .map(|i| {
            if moved[i] {
                empty_tag
            } else {
                new_tag[tags[i] as usize]
            }
        })
        .collect();
    merge_same_types(&Dynamic::new(tags, values).into())
}

/// The vector defuser of the writers of `superdb_sio::anyio::new_writer`
/// (Go's `newDefuser`, which calls `NewSuperDefuse`): a [`SuperDefuse`]
/// in the writer's type context.
pub fn writer_defuse() -> superdb_sio::anyio::NewDefuse {
    superdb_sio::anyio::NewDefuse(Arc::new(|sctx: &superdb::Context| {
        let mut defuse = SuperDefuse::new(&Context::new(sctx.clone()));
        Box::new(move |vec: &Any| super::Evaluator::eval(&mut defuse, vec))
    }))
}

/// Rips a vector for an evaluator that takes its values as they are
/// (see [`super::apply_all`]): a super vector's values are downcast to
/// their own types (a Dynamic if they differ), and a record with super
/// fields is defused, so that its values have only their own fields.
/// Super vectors deeper in the values are left as they are.  Any other
/// vector is returned unchanged.
///
/// `APPLY_RIP_SUPERS` rips a super vector into its fused values (Go's
/// `Fused`), which have the fused type: a record's fields are the union
/// of its values' fields, in the fused order, and a field a value lacks is
/// missing.  JSON input's records also have a super field for a field
/// some of their values lack.  Field access (`dot`) takes a field by name,
/// and its result keeps the field's own super vector, so it rips this
/// way, but an evaluator that returns, indexes, compares or groups by the
/// values, or shows them in an error, would see fields in the fused order
/// and fields a value lacks (Go bug, see DIVERGENCES.md).
pub(crate) fn rip_super(vec: &Any) -> Any {
    match vec.kind() {
        Kind::Super => match push_view_or_const(vec) {
            Any::Super(sup) if sup.typ.is_super_all() => defuse_any(&sup),
            Any::Super(sup) => {
                let types = sup.subtypes.types();
                SuperDefuse::with_sctx(sup.subtypes.sctx()).downcast_types(&sup.values, &types)
            }
            _ => vec.clone(),
        },
        Kind::Record => {
            let Any::Record(rec) = under_view(vec) else {
                return vec.clone();
            };
            let Some(sctx) = rec.fields.iter().find_map(|f| match under_view(f) {
                Any::Super(s) => Some(s.subtypes.sctx().clone()),
                _ => None,
            }) else {
                return vec.clone();
            };
            SuperDefuse::with_sctx(&sctx).eval_all(vec)
        }
        _ => vec.clone(),
    }
}

/// The vector under a view, if `vec` is one.
fn under_view(vec: &Any) -> &Any {
    match vec {
        Any::View(v) => under_view(&v.any),
        _ => vec,
    }
}

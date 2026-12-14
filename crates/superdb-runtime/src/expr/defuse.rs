//! Removing unions from values (Go's `runtime/expr/defuse.go`), and the
//! helpers for splitting lists by element type that superdefuse shares.
//!
//! Go's `Defuse` switches on a vector's kind, which looks through names,
//! so it defuses a named union (dropping the name) but takes a named
//! record, array, set or map apart with type assertions that panic, and
//! it recurses forever on an empty union vector.  Here a named union is
//! defused as in Go, a named vector of another kind is a barrier, as
//! it is to superdefuse, and an empty union vector defuses to an empty
//! vector of type none, as the elements of an empty list do.

// Types are hash keys here as in Go: a type's hash and equality depend
// only on its immutable identity, not on the caches inside it.
#![allow(clippy::mutable_key_type)]

use std::collections::HashMap;

use superdb_vector::types::{Context, Field, Type, TypeView, record_fields, view};
use superdb_vector::{
    APPLY_NONE, Any, Array, Dynamic, Empty, Kind, Map, Null, Record, Set, Union, deunion,
    flatten_unions, pick, push_view_or_const,
};

use super::apply_all;

/// Go's `Defuse`: `vec` with the unions in its values removed, so each
/// value has the type of its union member.
pub fn defuse(sctx: &Context, vec: &Any) -> Any {
    superdb_vector::stack::grow(|| defuse1(sctx, vec))
}

fn defuse1(sctx: &Context, vec: &Any) -> Any {
    if vec.is_empty() {
        // With no values there's no member to defuse a union to, so a
        // vector whose type has a union (e.g., the elements of empty
        // lists) defuses to an empty vector of type none, as the elements
        // of empty lists of several element types do in Go.  (Go instead
        // takes the types of other rows' elements under a view, or
        // panics; see DIVERGENCES.md.)
        if has_union(&vec.typ()) {
            return Empty::new(Type::NONE).into();
        }
        return vec.clone();
    }
    match vec.kind() {
        Kind::Record => defuse_record(sctx, vec),
        Kind::Array => match push_view_or_const(vec) {
            Any::Array(array) => {
                let elems = defuse(sctx, &array.values);
                let split = has_union(&array.values.typ());
                let (tags, inners, offsets) =
                    split_list_by_types(sctx, &array.offsets, &elems, split);
                lists(tags, inners, offsets, |inner, offsets| {
                    let typ = sctx.lookup_type_array(&inner.typ());
                    Array::new(typ, offsets, inner).into()
                })
            }
            _ => vec.clone(),
        },
        Kind::Set => match push_view_or_const(vec) {
            Any::Set(set) => {
                let elems = defuse(sctx, &set.values);
                let split = has_union(&set.values.typ());
                let (tags, inners, offsets) =
                    split_list_by_types(sctx, &set.offsets, &elems, split);
                lists(tags, inners, offsets, |inner, offsets| {
                    let typ = sctx.lookup_type_set(&inner.typ());
                    Set::new(typ, offsets, inner).into()
                })
            }
            _ => vec.clone(),
        },
        Kind::Map => match push_view_or_const(vec) {
            Any::Map(m) => defuse_map(sctx, &m),
            _ => vec.clone(),
        },
        Kind::Union => {
            let Some(d) = union_dynamic_named(vec) else {
                return vec.clone();
            };
            let out = apply_all(APPLY_NONE, |vecs| defuse(sctx, &vecs[0]), vec![d]);
            // Members that defuse to the same type become one vector, so
            // the pieces have distinct types.  (Go leaves them separate,
            // so the union type it builds from them has duplicate members
            // and values are lost; see DIVERGENCES.md.)
            let out = crate::expr::merge::merge_same_types(sctx, &out);
            if let Any::Dynamic(d) = &out {
                // If the Dynamic has a single vector with values, return it.
                let mut nonempty = d.values.iter().filter(|v| !v.is_empty());
                if let (Some(v), None) = (nonempty.next(), nonempty.next()) {
                    return v.clone();
                }
            }
            out
        }
        _ => vec.clone(),
    }
}

/// Whether `typ` has a union that defuse removes: one it reaches through
/// records, arrays, sets and maps (as `defuse1` does), named or not, but
/// not under a named type of another kind, which defuse treats as a
/// barrier.
fn has_union(typ: &Type) -> bool {
    superdb_vector::stack::grow(|| match view(typ) {
        TypeView::Union(_) => true,
        TypeView::Named(..) => matches!(view(typ.under()), TypeView::Union(_)),
        TypeView::Record(fields) => fields.iter().any(|f| has_union(&f.ty)),
        TypeView::Array(t) | TypeView::Set(t) => has_union(t),
        TypeView::Map(k, v) => has_union(k) || has_union(v),
        _ => false,
    })
}

/// The Dynamic of the union vector `vec`, which may be named (as Go's
/// `Defuse` defuses a named union), or `None` if it isn't one.
fn union_dynamic_named(vec: &Any) -> Option<Any> {
    match vec {
        Any::Named(n) => union_dynamic_named(&n.any),
        // Picking from a named vector gives a named vector.
        Any::Const(_) | Any::View(_) if matches!(under_pick(vec), Some(Any::Named(_))) => {
            union_dynamic_named(&pick_through(vec))
        }
        _ => union_dynamic(vec),
    }
}

/// The Dynamic of the union vector `vec` (which may be a constant or view
/// of one), or `None` if `vec` isn't one (e.g., it's a named vector, or an
/// empty vector of a union type).
pub(crate) fn union_dynamic(vec: &Any) -> Option<Any> {
    match vec {
        Any::Union(_) => Some(deunion(vec)),
        // Picking from a union gives a union, and from a constant a
        // constant, so these recurse only on what holds a union.
        Any::Const(_) | Any::View(_) if holds_union(vec) => union_dynamic(&pick_through(vec)),
        _ => None,
    }
}

/// The vector under the constant or view `vec`.
fn under_pick(vec: &Any) -> Option<&Any> {
    match vec {
        Any::Const(c) => Some(&c.any),
        Any::View(v) => Some(&v.any),
        _ => None,
    }
}

/// Whether `vec` is a union or a constant or view of one.
fn holds_union(vec: &Any) -> bool {
    match vec {
        Any::Union(_) => true,
        Any::Const(_) | Any::View(_) => under_pick(vec).is_some_and(holds_union),
        _ => false,
    }
}

/// The vector under the constant or view `vec`, picked as `vec` picks it.
fn pick_through(vec: &Any) -> Any {
    match vec {
        Any::Const(c) => pick(&c.any, &vec![0; vec.len() as usize]),
        Any::View(v) => pick(&v.any, &v.index),
        _ => vec.clone(),
    }
}

/// Builds a list vector of each of `inners` with `new` and returns them in a
/// Dynamic with `tags` if there's more than one.
fn lists(
    tags: Vec<u32>,
    inners: Vec<Any>,
    offsets: Vec<Vec<u32>>,
    new: impl Fn(Any, Vec<u32>) -> Any,
) -> Any {
    let mut vals: Vec<Any> = inners
        .into_iter()
        .zip(offsets)
        .map(|(inner, offsets)| new(inner, offsets))
        .collect();
    if vals.len() > 1 {
        return Dynamic::new(tags, vals).into();
    }
    vals.pop().expect("a list vector")
}

fn defuse_record(sctx: &Context, input: &Any) -> Any {
    let Any::Record(rec) = push_view_or_const(input) else {
        return input.clone();
    };
    if rec.fields.is_empty() {
        return input.clone();
    }
    let mut fields: Vec<Any> = rec.fields.iter().map(|f| defuse(sctx, f)).collect();
    // Append a vector of the record's length so the apply knows the length
    // of each piece.
    fields.push(Null::new(rec.len()).into());
    let rfields = record_fields(&rec.typ);
    apply_all(
        APPLY_NONE,
        |vecs| {
            let n = vecs[vecs.len() - 1].len();
            let mut types = Vec::new();
            let mut fvecs = Vec::new();
            for (i, vec) in vecs[..vecs.len() - 1].iter().enumerate() {
                if matches!(vec, Any::Missing(_)) {
                    continue;
                }
                fvecs.push(vec.clone());
                types.push(Field::new(rfields[i].name.clone(), vec.typ()));
            }
            let typ = sctx.must_lookup_type_record(types);
            Record::new(typ, fvecs, n).into()
        },
        fields,
    )
}

/// Go's `SplitListByTypes`: groups the lists of a list vector, whose
/// offsets are `offsets` and elements `elements`, by the type of their
/// elements.  It returns the group of each list and each group's elements
/// and offsets.  If `split_empty`, empty lists are a group of their own
/// (of element type none) even when the elements have one type, so that
/// an empty list whose element type was a union defuses to the same type
/// whatever the other lists in the vector hold.  (Go's result takes the
/// other lists' element type; see DIVERGENCES.md.)
pub fn split_list_by_types(
    sctx: &Context,
    offsets: &[u32],
    elements: &Any,
    split_empty: bool,
) -> (Vec<u32>, Vec<Any>, Vec<Vec<u32>>) {
    if !matches!(elements, Any::Dynamic(_))
        && !(split_empty && offsets.windows(2).any(|w| w[0] == w[1]))
    {
        return (Vec::new(), vec![elements.clone()], vec![offsets.to_vec()]);
    }
    let slot_types = slot_types_in_list(sctx, elements, offsets);
    let elements = &flatten_pieces(sctx, elements);
    // Group the lists by element type in order of first appearance.
    let mut keys: Vec<SlotKey> = Vec::new();
    let mut groups: HashMap<SlotKey, Vec<u32>> = HashMap::new();
    for (i, typ) in slot_types.into_iter().enumerate() {
        let key = SlotKey {
            typ,
            empty: offsets[i] == offsets[i + 1],
        };
        groups
            .entry(key.clone())
            .or_insert_with(|| {
                keys.push(key);
                Vec::new()
            })
            .push(i as u32);
    }
    let mut dtags = vec![0u32; offsets.len() - 1];
    let mut inners = Vec::with_capacity(keys.len());
    let mut offs = Vec::with_capacity(keys.len());
    for key in &keys {
        let index = &groups[key];
        let (inner, off) = if key.empty {
            empty_lists(index)
        } else {
            subset_of_list(sctx, elements, offsets, index, &key.typ)
        };
        for &idx in index {
            dtags[idx as usize] = inners.len() as u32;
        }
        inners.push(inner);
        offs.push(off);
    }
    (dtags, inners, offs)
}

fn defuse_map(sctx: &Context, vmap: &Map) -> Any {
    let keys = defuse(sctx, &vmap.keys);
    let vals = defuse(sctx, &vmap.values);
    // Empty maps defuse to maps of none to none if a union is removed from
    // their type, as empty lists do (see split_list_by_types).
    let split = has_union(&vmap.keys.typ()) || has_union(&vmap.values.typ());
    split_map(sctx, &vmap.offsets, &keys, &vals, split)
}

/// The maps with offsets `offsets`, keys `keys` and values `vals` (which
/// may be Dynamics) grouped by key and value types, which is a Dynamic if
/// there's more than one group (the shared part of Go's `defuseMap` and
/// `SuperDefuse.defuseMap`).  `split_empty` is as for
/// [`split_list_by_types`].
pub(crate) fn split_map(
    sctx: &Context,
    offsets: &[u32],
    keys: &Any,
    vals: &Any,
    split_empty: bool,
) -> Any {
    if !matches!(keys, Any::Dynamic(_))
        && !matches!(vals, Any::Dynamic(_))
        && !(split_empty && offsets.windows(2).any(|w| w[0] == w[1]))
    {
        let typ = sctx.lookup_type_map(&keys.typ(), &vals.typ());
        return Map::new(typ, offsets.to_vec(), keys.clone(), vals.clone()).into();
    }
    let key_types = slot_types_in_list(sctx, keys, offsets);
    let val_types = slot_types_in_list(sctx, vals, offsets);
    let keys = &flatten_pieces(sctx, keys);
    let vals = &flatten_pieces(sctx, vals);
    let n = offsets.len() - 1;
    let mut mkeys: Vec<MapSlotKey> = Vec::new();
    let mut groups: HashMap<MapSlotKey, Vec<u32>> = HashMap::new();
    for i in 0..n {
        let key = MapSlotKey {
            key: key_types[i].clone(),
            val: val_types[i].clone(),
            empty: offsets[i] == offsets[i + 1],
        };
        groups
            .entry(key.clone())
            .or_insert_with(|| {
                mkeys.push(key);
                Vec::new()
            })
            .push(i as u32);
    }
    let mut dtags = vec![0u32; n];
    let mut vecs: Vec<Any> = Vec::with_capacity(mkeys.len());
    for mkey in &mkeys {
        let index = &groups[mkey];
        let (k, v, offs) = subset_of_map(sctx, keys, vals, offsets, index, mkey);
        for &idx in index {
            dtags[idx as usize] = vecs.len() as u32;
        }
        let typ = sctx.lookup_type_map(&k.typ(), &v.typ());
        vecs.push(Map::new(typ, offs, k, v).into());
    }
    if vecs.len() == 1 {
        return vecs.pop().unwrap();
    }
    Dynamic::new(dtags, vecs).into()
}

/// Go's `SubsetOfList`: the elements and offsets of the lists at `index`
/// in a list vector, all of whose elements have type `typ` or, if `typ` is
/// a union, the types of its members (whose union the elements become).
/// The pieces of `elements`, if it's a Dynamic, have distinct types and
/// none is a union (see [`flatten_pieces`]).
fn subset_of_list(
    sctx: &Context,
    elements: &Pieces,
    parent_offsets: &[u32],
    index: &[u32],
    typ: &Type,
) -> (Any, Vec<u32>) {
    // Go doesn't deunion here and panics on a union vector, e.g., the keys
    // of maps whose values are a Dynamic (SlotTypesInList deunions).
    let elements = deunion(&elements.0);
    let dynamic = match &elements {
        Any::Dynamic(d) => Some(d),
        _ => None,
    };
    let all_vals: Vec<Any> = match dynamic {
        Some(d) => d.values.clone(),
        None => vec![elements.clone()],
    };
    // Go appends len(tags) as each offset, which stays zero when the
    // elements aren't a Dynamic (e.g., the keys of maps whose values are),
    // so the lists lose their elements.  Count the elements instead.
    let sub_types: Vec<Type> = match typ {
        Type::Union(types) => types.to_vec(),
        _ => vec![typ.clone()],
    };
    // Map the parent's tags to the subset's tags.
    let mut tag_map = vec![0u32; all_vals.len()];
    let mut sub_vals: Vec<Any> = sub_types
        .iter()
        .map(|t| Empty::new(t.clone()).into())
        .collect();
    for (i, t) in sub_types.iter().enumerate() {
        // The slot types come from the element vectors, so each is there.
        let Some(idx) = all_vals.iter().position(|v| v.typ() == *t) else {
            continue;
        };
        tag_map[idx] = i as u32;
        sub_vals[i] = all_vals[idx].clone();
    }
    let mut tags = Vec::new();
    let mut indexes: Vec<Vec<u32>> = vec![Vec::new(); sub_types.len()];
    let mut suboffsets = vec![0u32];
    let mut count = 0u32;
    for &idx in index {
        let (start, end) = (
            parent_offsets[idx as usize],
            parent_offsets[idx as usize + 1],
        );
        match dynamic {
            Some(d) => {
                let forward = d.forward_tag_map();
                for slot in start..end {
                    let tag = tag_map[d.tags[slot as usize] as usize];
                    tags.push(tag);
                    indexes[tag as usize].push(forward[slot as usize]);
                }
            }
            None => indexes[0].extend(start..end),
        }
        count += end - start;
        suboffsets.push(count);
    }
    let sub_vals: Vec<Any> = sub_vals
        .iter()
        .zip(&indexes)
        .map(|(v, index)| pick(v, index))
        .collect();
    if sub_vals.len() > 1 {
        // Each piece has the type of a distinct member of the union typ
        // (the pieces of elements have distinct types, none a union), so
        // the union built here has no duplicate members.
        let d = flatten_unions(&std::sync::Arc::new(Dynamic::new(tags, sub_vals)));
        return (Union::from_dynamic(sctx, d).into(), suboffsets);
    }
    (sub_vals.into_iter().next().unwrap(), suboffsets)
}

/// Go's `SlotTypesInList`: the element type of each list in `inner` (given
/// by `offsets`), which is the type of its elements or, if they have more
/// than one type, their union.  The type for an empty list is none.
pub fn slot_types_in_list(sctx: &Context, inner: &Any, offsets: &[u32]) -> Vec<Type> {
    let deunioned = deunion(inner);
    let dynamic = match &deunioned {
        Any::Dynamic(d) => Some(d),
        _ => None,
    };
    let all_types: Vec<Type> = match dynamic {
        Some(d) => d.values.iter().map(Any::typ).collect(),
        None => vec![inner.typ()],
    };
    offsets
        .windows(2)
        .map(|w| {
            let (start, end) = (w[0], w[1]);
            if start == end {
                // An empty list has no elements, whose type is none as for
                // an empty array literal.  Callers tell empty lists from
                // lists of none values by their offsets (see SlotKey).
                Type::NONE
            } else if let Some(d) = dynamic {
                type_of_range(sctx, d, &all_types, start, end)
            } else {
                all_types[0].clone()
            }
        })
        .collect()
}

fn type_of_range(sctx: &Context, d: &Dynamic, all_types: &[Type], start: u32, end: u32) -> Type {
    let mut tags = d.tags[start as usize..end as usize].to_vec();
    tags.sort_unstable();
    tags.dedup();
    match tags.len() {
        0 => Type::NULL,
        1 => all_types[tags[0] as usize].clone(),
        _ => {
            // A piece may be a union (superdefuse downcasts to a union
            // subtype), whose members join the others', and distinct tags
            // may have the same type, while a union's members must be
            // distinct.
            let mut types = Vec::new();
            for &t in &tags {
                match view(&all_types[t as usize]) {
                    TypeView::Union(members) => types.extend(members.iter().cloned()),
                    _ => types.push(all_types[t as usize].clone()),
                }
            }
            let types = superdb::unique_types(types);
            match types.len() {
                1 => types[0].clone(),
                _ => sctx.must_lookup_type_union(&types),
            }
        }
    }
}

/// Elements whose pieces, if they're a Dynamic, have distinct types and
/// none is a union, as [`subset_of_list`] needs: it finds the piece of each
/// type by its type.  Only [`flatten_pieces`] makes them.
struct Pieces(Any);

/// `elements` with each piece that's a union vector (or a view or constant
/// of one) replaced by the pieces of its members, and pieces of the same
/// type merged, so that each type is one piece and none is a union.
/// Superdefuse downcasts values to union subtypes, so its pieces can be
/// unions whose members are other pieces' types, and it can have several
/// pieces of one type (e.g., map values downcast from different unions).
/// (Go takes a union piece for none of its members' types and panics or
/// mixes up values; see DIVERGENCES.md.)
fn flatten_pieces(sctx: &Context, elements: &Any) -> Pieces {
    Pieces(flatten_unions_in(sctx, elements))
}

fn flatten_unions_in(sctx: &Context, elements: &Any) -> Any {
    let Any::Dynamic(d) = elements else {
        return elements.clone();
    };
    let unions: Vec<Option<Any>> = d
        .values
        .iter()
        .map(|v| match v.kind() {
            Kind::Union => union_dynamic(v),
            _ => None,
        })
        .collect();
    if unions.iter().all(Option::is_none) {
        return crate::expr::merge::merge_same_types(sctx, elements);
    }
    let mut bases = Vec::with_capacity(d.values.len());
    let mut flat: Vec<Option<std::sync::Arc<Dynamic>>> = Vec::with_capacity(d.values.len());
    let mut values = Vec::new();
    for (v, u) in d.values.iter().zip(unions) {
        bases.push(values.len() as u32);
        match u.map(|u| flatten_unions_in(sctx, &u)) {
            Some(Any::Dynamic(inner)) => {
                values.extend(inner.values.iter().cloned());
                flat.push(Some(inner));
            }
            Some(other) => {
                values.push(other);
                flat.push(None);
            }
            None => {
                values.push(v.clone());
                flat.push(None);
            }
        }
    }
    let forward = d.forward_tag_map();
    let tags = d
        .tags
        .iter()
        .enumerate()
        .map(|(slot, &old)| {
            let base = bases[old as usize];
            match &flat[old as usize] {
                Some(inner) => base + inner.tags[forward[slot] as usize],
                None => base,
            }
        })
        .collect();
    crate::expr::merge::merge_same_types(
        sctx,
        &Any::Dynamic(std::sync::Arc::new(Dynamic::new(tags, values))),
    )
}

/// Groups lists by element type, keeping empty lists apart from lists with
/// elements of the same type (none for an empty list) (Go's `slotKey`).
#[derive(Clone, PartialEq, Eq, Hash)]
struct SlotKey {
    typ: Type,
    empty: bool,
}

/// Groups maps by key and value types as [`SlotKey`] does lists (Go's
/// `mapSlotKey`).
#[derive(Clone, PartialEq, Eq, Hash)]
struct MapSlotKey {
    key: Type,
    val: Type,
    empty: bool,
}

/// Go's `subsetOfMap`: the keys, values, and offsets of the maps at
/// `index` in a map vector, all of which have the key and value types of
/// `mtyp`.
fn subset_of_map(
    sctx: &Context,
    keys: &Pieces,
    vals: &Pieces,
    offsets: &[u32],
    index: &[u32],
    mtyp: &MapSlotKey,
) -> (Any, Any, Vec<u32>) {
    if mtyp.empty {
        let (keys, offs) = empty_lists(index);
        let (vals, _) = empty_lists(index);
        return (keys, vals, offs);
    }
    let (keys, offs) = subset_of_list(sctx, keys, offsets, index, &mtyp.key);
    let (vals, _) = subset_of_list(sctx, vals, offsets, index, &mtyp.val);
    (keys, vals, offs)
}

/// Go's `emptyLists`: the elements and offsets of `index.len()` empty
/// lists.  They have no elements, whose type is none as for an empty array
/// literal.
fn empty_lists(index: &[u32]) -> (Any, Vec<u32>) {
    (Empty::new(Type::NONE).into(), vec![0; index.len() + 1])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expr::merge::tests::{sups, types, vec_of};
    use superdb_vector::APPLY_RIP_UNIONS;

    fn defused(vals: &[&str]) -> Vec<String> {
        let sctx = Context::new();
        let vec = vec_of(&sctx, vals);
        let out = apply_all(APPLY_RIP_UNIONS, |v| defuse(&sctx, &v[0]), vec![vec]);
        sups(&out)
            .into_iter()
            .zip(types(&out))
            .map(|(v, t)| format!("{v} {t}"))
            .collect()
    }

    #[test]
    fn records() {
        assert_eq!(
            defused(&[
                "{x:{y:2::(int64|bool)},z:\"foo\"::(missing|string)}",
                "{x:{y:true::(int64|bool)},z:missing::(missing|string)}",
                "{}",
            ]),
            [
                "{x:{y:2},z:\"foo\"} {x:{y:int64},z:string}",
                "{x:{y:true}} {x:{y:bool}}",
                "{} {}"
            ]
        );
    }

    #[test]
    fn arrays_maps_and_empties() {
        assert_eq!(
            defused(&[
                "[1::(int64|string),\"a\"::(int64|string)]",
                "[]::[int64|string]",
                "[2::(int64|string)]",
            ]),
            ["[1,\"a\"] [int64|string]", "[] [none]", "[2] [int64]"]
        );
        // Every list empty.
        assert_eq!(defused(&["[]::[int64|string]"]), ["[] [none]"]);
        assert_eq!(
            defused(&[
                "map{1::(int64|string):\"a\"::(int64|string)}",
                "map{}::map{int64|string:int64|string}",
            ]),
            [
                "map{1:\"a\"} map{int64:string}",
                // Not the other row's type, as in Go (see DIVERGENCES.md).
                "map{} map{none:none}"
            ]
        );
        // Keys of one type with values of more than one (Go loses the
        // entries).
        assert_eq!(
            defused(&[
                "map{\"a\":1::(int64|string),\"b\":\"x\"::(int64|string)}",
                "map{\"c\":2::(int64|string)}",
            ]),
            [
                "map{\"a\":1,\"b\":\"x\"} map{string:int64|string}",
                "map{\"c\":2} map{string:int64}"
            ]
        );
    }

    #[test]
    fn named_is_a_barrier() {
        let sctx = Context::new();
        let v = superdb::sup::parse_value(&sctx, "[1::(int64|string)]").unwrap();
        let typ = sctx.lookup_type_named("foo", &v.typ(&sctx)).unwrap();
        let mut body = Vec::new();
        v.encode_body(&mut body).unwrap();
        let named = superdb::Value::decode(&sctx, &typ, &body).unwrap();
        let vec = superdb_vector::from_values(&sctx, &[named]).unwrap();
        let out = defuse(&sctx, &vec);
        assert_eq!(sups(&out), sups(&vec));
    }

    /// A constant (or view) that isn't a union has no union Dynamic.
    /// Picking from a constant gives a constant, so without the check on
    /// its kind this recursed until the stack overflowed.
    #[test]
    fn union_dynamic_of_non_union() {
        let sctx = Context::new();
        let one = vec_of(&sctx, &["1"]);
        let c: Any = superdb_vector::Const::new(one.clone(), 3).into();
        assert!(union_dynamic(&c).is_none());
        assert!(union_dynamic_named(&c).is_none());
        let u = vec_of(&sctx, &["1::(int64|string)"]);
        let cu: Any = superdb_vector::Const::new(u, 2).into();
        let Some(Any::Dynamic(d)) = union_dynamic(&cu) else {
            panic!("no Dynamic");
        };
        assert_eq!(d.tags.len(), 2);
        // Picking from a view of an empty vector gives a view, so this
        // recursed forever too.
        let utyp = sctx.must_lookup_type_union(&[Type::INT64, Type::STRING]);
        let empty: Any = Empty::new(utyp.clone()).into();
        let view: Any = superdb_vector::View::new(empty, Vec::new()).into();
        assert_eq!(view.kind(), Kind::Union);
        assert!(union_dynamic(&view).is_none());
        assert!(union_dynamic_named(&view).is_none());
        // Nor does it recurse forever under a name.
        let ntyp = sctx.lookup_type_named("nu", &utyp).unwrap();
        let named: Any = superdb_vector::Named::new(ntyp.clone(), Empty::new(utyp).into()).into();
        let view: Any = superdb_vector::View::new(named, Vec::new()).into();
        assert!(union_dynamic_named(&view).is_none());
        // A constant or view can wrap a named union directly (pick keeps
        // views under names, but Const::new and View::new take any vector).
        let u = vec_of(&sctx, &["1::(int64|string)"]);
        let named: Any = superdb_vector::Named::new(ntyp, u).into();
        for v in [
            superdb_vector::Const::new(named.clone(), 2).into(),
            superdb_vector::View::new(named, vec![0, 0]).into(),
        ] {
            let Some(Any::Dynamic(d)) = union_dynamic_named(&v) else {
                panic!("no Dynamic");
            };
            assert_eq!(d.tags.len(), 2);
        }
    }
}

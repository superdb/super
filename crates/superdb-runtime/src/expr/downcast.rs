//! Downcasting values to subtypes of their types (Go's
//! `runtime/expr/downcast.go`), which is how super values are defused.
//!
//! Go's `Downcast` and `SuperDefuse` point to each other.  Here the
//! downcast methods are on [`SuperDefuse`] and [`Downcast`] wraps one.
//!
//! Differences from Go, which are Go bugs:
//!
//! * Downcasting a list whose elements are all of a type other than the
//!   element type gives an error per list (for its first element) rather
//!   than per element, so the result has a value per list, and an empty
//!   list among them stays a list.  Go returns the elements' errors as the
//!   lists' values, so the result has as many values as there are elements.
//! * Downcasting an option's some to a type it isn't a subtype of gives the
//!   error, not an option holding it (which Go formats as garbage).

// Types are hash keys here as in Go: a type's hash and equality depend
// only on its immutable identity, not on the caches inside it.
#![allow(clippy::mutable_key_type)]
// The to_* methods keep Go's names (toRecord, etc.).
#![allow(clippy::wrong_self_convention)]

use std::collections::HashMap;
use std::sync::Arc;

use superdb_vector::types::{Type, TypeView, format_type, view};
use superdb_vector::{
    APPLY_NONE, APPLY_RIP_OPTIONS, Any, Array, Dynamic, Empty, Enum, Error as ErrorVec, Kind, Map,
    OptionVec, Record, Set, Union, defuse_any, pick, push_view_or_const, type_value_value, under,
    unwrap_view_or_const,
};

use super::apply_all;
use super::merge::merge;
use super::superdefuse::SuperDefuse;
use crate::context::Context;

/// Downcasts values to types (Go's `Downcast`).
pub struct Downcast {
    defuser: SuperDefuse,
}

impl Downcast {
    /// Go's `NewDowncast`.
    pub fn new(rctx: &Arc<Context>) -> Downcast {
        Downcast {
            defuser: SuperDefuse::new(rctx),
        }
    }

    /// Go's `To`: the values of `from` downcast to the types in `to`.
    pub fn to(&mut self, from: &Any, to: &Any) -> Any {
        self.defuser.downcast_to(from, to)
    }
}

impl SuperDefuse {
    /// Go's `Downcast.To`.
    pub(super) fn downcast_to(&mut self, from: &Any, to: &Any) -> Any {
        if to.kind() != Kind::Type {
            return ErrorVec::new_wrapped(
                &self.rctx.sctx,
                "downcast: type argument not a type",
                to,
            )
            .into();
        }
        if let Any::Const(_) = to {
            return self.downcast(from, &type_value_value(to, 0));
        }
        let types: Vec<Type> = (0..to.len()).map(|i| type_value_value(to, i)).collect();
        self.downcast_types(from, &types)
    }

    /// Go's `Downcast.to`: the values of `from` downcast to `types`, a type
    /// per value.
    pub(super) fn downcast_types(&mut self, from: &Any, types: &[Type]) -> Any {
        if types.is_empty() {
            return Empty::new(Type::NONE).into();
        }
        let mut distinct: Vec<Type> = Vec::new();
        let mut type_to_tag: HashMap<Type, u32> = HashMap::new();
        let mut indexes: Vec<Vec<u32>> = Vec::new();
        let mut tags = Vec::with_capacity(types.len());
        for (i, typ) in types.iter().enumerate() {
            let tag = *type_to_tag.entry(typ.clone()).or_insert_with(|| {
                distinct.push(typ.clone());
                indexes.push(Vec::new());
                distinct.len() as u32 - 1
            });
            tags.push(tag);
            indexes[tag as usize].push(i as u32);
        }
        if distinct.len() == 1 {
            return self.downcast(from, &types[0]);
        }
        let vals: Vec<Any> = distinct
            .iter()
            .zip(&indexes)
            .map(|(typ, index)| self.downcast(&pick(from, index), typ))
            .collect();
        // Stitch any Dynamics among the results into one.
        apply_all(
            APPLY_NONE,
            |vecs| vecs[0].clone(),
            vec![Dynamic::new(tags, vals).into()],
        )
    }

    /// Go's `downcast`: converts `vec` to type `to` presuming `vec` resulted
    /// from a super value having an input type `to`.  The result has the
    /// length of `vec` and type `to`, or is an error of that length or a
    /// Dynamic of a vector of type `to` and errors.  The caller can check for
    /// success by comparing the result's type with `to`.
    fn downcast(&mut self, vec: &Any, to: &Type) -> Any {
        superdb_vector::stack::grow(|| self.downcast_here(vec, to))
    }

    fn downcast_here(&mut self, vec: &Any, to: &Type) -> Any {
        let vec = push_view_or_const(vec);
        // (Go: this shouldn't happen but for some reason super vectors show
        // up with dynamics in the sup.Values fields so this dynamic ends up
        // here.)
        if let Any::Dynamic(_) = vec {
            return self.downcast_dynamic(&vec, to);
        }
        if vec.typ() == *to {
            return vec;
        }
        if vec.is_empty() {
            return Empty::new(to.clone()).into();
        }
        if let Any::Super(sup) = &vec {
            if sup.typ.is_super_all() {
                return defuse_any(sup);
            }
            if !matches!(to, Type::Union(_)) {
                return self.downcast_super(&sup.values, &sup.subtypes.types(), to);
            }
        }
        if let Any::Union(_) = vec {
            return self.downcast_dynamic(&superdb_vector::deunion(&vec), to);
        }
        if let Any::Option(o) = &vec
            && !matches!(to.under(), Type::Option(_))
        {
            return self.downcast(&o.any, to);
        }
        match view(to) {
            TypeView::Record(_) => self.to_record(&vec, to),
            TypeView::Array(elem) => match &vec {
                Any::Array(a) => self.to_container(&a.offsets, &a.values, to, elem),
                _ => self.err_mismatch(&vec, to),
            },
            TypeView::Set(elem) => match &vec {
                Any::Set(s) => self.to_container(&s.offsets, &s.values, to, elem),
                _ => self.err_mismatch(&vec, to),
            },
            TypeView::Map(..) => self.to_map(&vec, to),
            TypeView::Union(_) => self.to_union(&vec, to),
            TypeView::Enum(_) => self.to_enum(&vec, to),
            TypeView::Error(inner) => self.to_error(&vec, to, inner),
            TypeView::Super(_) => ErrorVec::new_wrapped(
                &self.rctx.sctx,
                "downcast: cannot downcast to a super type",
                &vec,
            )
            .into(),
            TypeView::Option(_) => self.to_option(&vec, to),
            _ => self.err_mismatch(&vec, to),
        }
    }

    fn downcast_super(&mut self, values: &Any, subtypes: &[Type], to: &Type) -> Any {
        let vec = self.downcast_types(values, subtypes);
        apply_all(
            APPLY_NONE,
            |vecs| {
                let vec = &vecs[0];
                if vec.typ() != *to {
                    return self.err_subtype(vec, to);
                }
                vec.clone()
            },
            vec![vec],
        )
    }

    fn downcast_dynamic(&mut self, dynamic: &Any, to: &Type) -> Any {
        apply_all(
            APPLY_NONE,
            |vecs| self.downcast(&vecs[0], to),
            vec![dynamic.clone()],
        )
    }

    fn to_record(&mut self, vec: &Any, to: &Type) -> Any {
        let Any::Record(rec) = vec else {
            return self.err_mismatch(vec, to);
        };
        let to_fields = superdb_vector::types::record_fields(to);
        if to_fields.is_empty() {
            return Record::new(to.clone(), Vec::new(), vec.len()).into();
        }
        let from_fields = superdb_vector::types::record_fields(&rec.typ);
        let mut fields = Vec::with_capacity(to_fields.len());
        for f in to_fields {
            let Some(i) = from_fields.iter().position(|ff| ff.name == f.name) else {
                return self.err_subtype(vec, to);
            };
            fields.push(self.downcast(&rec.fields[i], &f.ty));
        }
        apply_all(
            APPLY_NONE,
            |vecs| {
                for (k, vec) in vecs.iter().enumerate() {
                    if vec.typ() != to_fields[k].ty {
                        return vec.clone();
                    }
                }
                Record::new(to.clone(), vecs.to_vec(), vecs[0].len()).into()
            },
            fields,
        )
    }

    /// Go's `toContainer`: arrays or sets of type `to` with element type
    /// `elem` from lists with offsets `offsets` and elements `inner`.
    fn to_container(&mut self, offsets: &[u32], inner: &Any, to: &Type, elem: &Type) -> Any {
        let list = self.to_list(offsets, inner, elem);
        let Some(err) = list.err else {
            return new_container(to, offsets.to_vec(), list.valid.expect("valid lists"));
        };
        let Some(valid) = list.valid else {
            return err;
        };
        let mut offset = 0;
        let mut new_offsets = vec![offset];
        for (i, &tag) in list.tags.iter().enumerate() {
            if tag == 0 {
                offset += offsets[i + 1] - offsets[i];
                new_offsets.push(offset);
            }
        }
        let vecs = vec![new_container(to, new_offsets, valid), err];
        Dynamic::new(list.tags, vecs).into()
    }

    fn to_map(&mut self, vec: &Any, to: &Type) -> Any {
        let Any::Map(m) = vec else {
            return self.err_mismatch(vec, to);
        };
        let TypeView::Map(key_type, val_type) = view(to) else {
            unreachable!("map type")
        };
        let keys = self.to_list(&m.offsets, &m.keys, key_type);
        let vals = self.to_list(&m.offsets, &m.values, val_type);
        if keys.err.is_none() && vals.err.is_none() {
            return Map::new(
                to.clone(),
                m.offsets.clone(),
                keys.valid.expect("valid keys"),
                vals.valid.expect("valid values"),
            )
            .into();
        }
        let mut off = 0;
        let mut new_offsets = vec![off];
        let (mut key_index, mut val_index) = (Vec::new(), Vec::new());
        let (mut key_count, mut val_count) = (0, 0);
        let (mut key_err_count, mut val_err_count) = (0, 0);
        let mut err_indexes: [Vec<u32>; 2] = [Vec::new(), Vec::new()];
        let mut tags = vec![0u32; m.len() as usize];
        #[allow(clippy::needless_range_loop)] // Each index reads several slices.
        for i in 0..m.len() as usize {
            let offlen = m.offsets[i + 1] - m.offsets[i];
            let (key_err, val_err) = (keys.tags[i] == 1, vals.tags[i] == 1);
            if key_err || val_err {
                // Skip the valid keys or values of a map with an error so
                // the indexes stay correct for the valid ones that follow.
                let mut err_tag = 0;
                let mut err_index = 0;
                if !val_err {
                    val_count += offlen;
                } else {
                    err_tag = 1;
                    err_index = val_err_count;
                    val_err_count += 1;
                }
                if !key_err {
                    key_count += offlen;
                } else {
                    err_tag = 0;
                    err_index = key_err_count;
                    key_err_count += 1;
                }
                tags[i] = err_tag + 1;
                err_indexes[err_tag as usize].push(err_index);
                continue;
            }
            key_index.extend(key_count..key_count + offlen);
            val_index.extend(val_count..val_count + offlen);
            key_count += offlen;
            val_count += offlen;
            off += offlen;
            new_offsets.push(off);
        }
        // Build the Dynamic of the valid maps and the errors from the parts
        // that have values.
        let mut parts: Vec<Option<Any>> = vec![None, None, None];
        if tags.contains(&0) {
            let k = pick(keys.valid.as_ref().expect("valid keys"), &key_index);
            let v = pick(vals.valid.as_ref().expect("valid values"), &val_index);
            parts[0] = Some(Map::new(to.clone(), new_offsets, k, v).into());
        }
        if !err_indexes[0].is_empty() {
            parts[1] = Some(pick(
                keys.err.as_ref().expect("key errors"),
                &err_indexes[0],
            ));
        }
        if !err_indexes[1].is_empty() {
            parts[2] = Some(pick(
                vals.err.as_ref().expect("value errors"),
                &err_indexes[1],
            ));
        }
        let mut remap = [0u32; 3];
        let mut vecs = Vec::new();
        for (i, part) in parts.into_iter().enumerate() {
            if let Some(part) = part {
                remap[i] = vecs.len() as u32;
                vecs.push(part);
            }
        }
        if vecs.len() == 1 {
            return vecs.pop().unwrap();
        }
        let tags = tags.into_iter().map(|t| remap[t as usize]).collect();
        Dynamic::new(tags, vecs).into()
    }

    /// Go's `toList`: downcasts the elements `vec` of lists with offsets
    /// `offsets` to `to`.  A list with an element that fails is an error,
    /// the error of its first such element.
    fn to_list(&mut self, offsets: &[u32], vec: &Any, to: &Type) -> Lists {
        let n = offsets.len() - 1;
        let vec = self.downcast(vec, to);
        let (inner_tags, valid, err) = match &vec {
            Any::Dynamic(d) => self.separate_valid_and_err_vecs(d, to),
            _ if vec.typ() == *to => {
                return Lists {
                    tags: vec![0; n],
                    valid: Some(vec),
                    err: None,
                };
            }
            // Every element failed.
            _ => (vec![1; vec.len() as usize], None, Some(vec.clone())),
        };
        if err.is_none() {
            return Lists {
                tags: vec![0; n],
                valid,
                err: None,
            };
        }
        // The slot of each element in its vector.
        let mut counts = [0u32; 2];
        let forward: Vec<u32> = inner_tags
            .iter()
            .map(|&t| {
                counts[t as usize] += 1;
                counts[t as usize] - 1
            })
            .collect();
        let mut indexes: [Vec<u32>; 2] = [Vec::new(), Vec::new()];
        let mut tags = vec![0u32; n];
        for i in 0..n {
            let range = offsets[i] as usize..offsets[i + 1] as usize;
            match range.clone().find(|&slot| inner_tags[slot] == 1) {
                Some(slot) => {
                    indexes[1].push(forward[slot]);
                    tags[i] = 1;
                }
                None => indexes[0].extend(range.map(|slot| forward[slot])),
            }
        }
        let valid = tags.contains(&0).then(|| match &valid {
            Some(valid) => pick(valid, &indexes[0]),
            // The valid lists are empty.
            None => Empty::new(to.clone()).into(),
        });
        let err = tags
            .contains(&1)
            .then(|| pick(err.as_ref().unwrap(), &indexes[1]));
        Lists { tags, valid, err }
    }

    /// Go's `separateValidAndErrVecs`: the tag of each value of `dynamic`
    /// (0 if its type is `valid_type`, 1 if not), the valid values, and the
    /// others.
    fn separate_valid_and_err_vecs(
        &mut self,
        dynamic: &Dynamic,
        valid_type: &Type,
    ) -> (Vec<u32>, Option<Any>, Option<Any>) {
        let mut err_tag_map = vec![u32::MAX; dynamic.values.len()];
        let mut valid_tag_map = err_tag_map.clone();
        let (mut valid_vecs, mut err_vecs) = (Vec::new(), Vec::new());
        for (i, vec) in dynamic.values.iter().enumerate() {
            if vec.typ() != *valid_type {
                if !vec.is_empty() {
                    err_tag_map[i] = err_vecs.len() as u32;
                    err_vecs.push(vec.clone());
                }
            } else {
                valid_tag_map[i] = valid_vecs.len() as u32;
                valid_vecs.push(vec.clone());
            }
        }
        let (mut valid_tags, mut err_tags) = (Vec::new(), Vec::new());
        let new_tags = dynamic
            .tags
            .iter()
            .map(|&tag| {
                let err_tag = err_tag_map[tag as usize];
                if err_tag != u32::MAX {
                    err_tags.push(err_tag);
                    1
                } else {
                    valid_tags.push(valid_tag_map[tag as usize]);
                    0
                }
            })
            .collect();
        let errs = match err_vecs.len() {
            0 => None,
            1 => err_vecs.pop(),
            _ => Some(Dynamic::new(err_tags, err_vecs).into()),
        };
        let valid = match valid_vecs.len() {
            0 => None,
            1 => valid_vecs.pop(),
            _ => Some(merge(&self.rctx.sctx, &valid_tags, &valid_vecs)),
        };
        (new_tags, valid, errs)
    }

    fn to_union(&mut self, vec: &Any, to: &Type) -> Any {
        let types = superdb_vector::types::union_types(to).to_vec();
        let vec = self.eval1(vec);
        match &vec {
            Any::Dynamic(d) => {
                let vals = d
                    .values
                    .iter()
                    .map(|v| {
                        let tag = downcast_subtype_index(&types, &v.typ());
                        self.to_union_value(tag, v, to, &types)
                    })
                    .collect();
                Dynamic::new(d.tags.clone(), vals).into()
            }
            _ => {
                let tag = downcast_subtype_index(&types, &vec.typ());
                self.to_union_value(tag, &vec, to, &types)
            }
        }
    }

    fn to_union_value(&mut self, tag: Option<usize>, vec: &Any, to: &Type, types: &[Type]) -> Any {
        let Some(tag) = tag else {
            if let Any::Union(_) = vec {
                // Try downcasting the pieces of the union...
                return self.downcast(vec, to);
            }
            return self.err_subtype(vec, to);
        };
        let member = &types[tag];
        let vec = self.downcast(vec, member);
        if let Any::Dynamic(d) = &vec {
            let vals = d
                .values
                .iter()
                .map(|v| {
                    if v.typ() == *member {
                        Union::new_of_one(to.clone(), v.clone()).into()
                    } else {
                        v.clone()
                    }
                })
                .collect();
            return Dynamic::new(d.tags.clone(), vals).into();
        }
        if vec.typ() != *member {
            return self.err_subtype(&vec, to);
        }
        Union::new_of_one(to.clone(), vec).into()
    }

    fn to_enum(&mut self, vec: &Any, to: &Type) -> Any {
        let (inner, index) = unwrap_view_or_const(vec);
        let Any::Enum(e) = inner else {
            return self.err_mismatch(vec, to);
        };
        let (TypeView::Enum(from_syms), TypeView::Enum(to_syms)) = (view(&e.typ), view(to)) else {
            return self.err_mismatch(vec, to);
        };
        let mut indexes = Vec::with_capacity(vec.len() as usize);
        for i in 0..vec.len() {
            let j = match &index {
                Some(index) => index[i as usize],
                None => i,
            };
            let from = e.uint.value(j);
            let Some(symbol) = usize::try_from(from).ok().and_then(|k| from_syms.get(k)) else {
                return self.err_mismatch(vec, to);
            };
            let Some(k) = to_syms.iter().position(|s| s == symbol) else {
                return self.err_mismatch(vec, to);
            };
            indexes.push(k as u64);
        }
        Enum::new(to.clone(), indexes).into()
    }

    fn to_error(&mut self, vec: &Any, to: &Type, inner: &Type) -> Any {
        let Any::Error(err) = vec else {
            return self.err_mismatch(vec, to);
        };
        let vals = self.downcast(&err.vals, inner);
        apply_all(
            APPLY_NONE,
            |vecs| {
                let vec = &vecs[0];
                if vec.typ() != *inner {
                    return vec.clone();
                }
                ErrorVec::new(to.clone(), vec.clone()).into()
            },
            vec![vals],
        )
    }

    fn to_option(&mut self, vec: &Any, to: &Type) -> Any {
        let inner = superdb_vector::types::option_inner(to).clone();
        match under(vec) {
            Any::Option(_) => {
                return apply_all(
                    APPLY_RIP_OPTIONS,
                    |vecs| {
                        let o = match under(&vecs[0]) {
                            Any::Option(o) => o.clone(),
                            v => return self.downcast(v, to),
                        };
                        match &o.any {
                            Any::None(n) => OptionVec::new_none(to.clone(), n.len()).into(),
                            some => self.some(some, to, &inner),
                        }
                    },
                    vec![under(vec).clone()],
                );
            }
            Any::View(v) => {
                if let Any::Option(_) = under(&v.any) {
                    let out = self.to_option(&v.any, to);
                    return pick(&out, &v.index);
                }
            }
            _ => {}
        }
        self.some(vec, to, &inner)
    }

    /// The somes of option type `to` (whose values have type `inner`) of
    /// `vec` downcast to `inner`, or the errors where that fails.
    fn some(&mut self, vec: &Any, to: &Type, inner: &Type) -> Any {
        let vec = self.downcast(vec, inner);
        apply_all(
            APPLY_NONE,
            |vecs| {
                let vec = &vecs[0];
                if vec.typ() != *inner {
                    return vec.clone();
                }
                OptionVec::new_some(to.clone(), vec.clone()).into()
            },
            vec![vec],
        )
    }

    fn err_mismatch(&self, vec: &Any, to: &Type) -> Any {
        let msg = format!("downcast: type mismatch to {}", format_type(to));
        ErrorVec::new_wrapped(&self.rctx.sctx, &msg, vec).into()
    }

    fn err_subtype(&self, vec: &Any, to: &Type) -> Any {
        let msg = format!("downcast: invalid subtype {}", format_type(to));
        ErrorVec::new_wrapped(&self.rctx.sctx, &msg, vec).into()
    }
}

/// The lists [`SuperDefuse::to_list`] returns: the tag of each list (0 if
/// valid, 1 if an error), the elements of the valid lists (if any), and an
/// error for each list that is one (if any).
struct Lists {
    tags: Vec<u32>,
    valid: Option<Any>,
    err: Option<Any>,
}

fn new_container(typ: &Type, offsets: Vec<u32>, inner: Any) -> Any {
    match view(typ) {
        TypeView::Array(_) => Array::new(typ.clone(), offsets, inner).into(),
        _ => Set::new(typ.clone(), offsets, inner).into(),
    }
}

/// Go's `samfunc.DowncastSubtypeIndex`: the index of `typ` in `types`.  If
/// `typ` isn't in `types` and is a record type, it's the index of the first
/// record type in `types` having all of `typ`'s required fields.
pub fn downcast_subtype_index(types: &[Type], typ: &Type) -> Option<usize> {
    if let Some(i) = types.iter().position(|t| t == typ) {
        return Some(i);
    }
    let TypeView::Record(from) = view(typ) else {
        return None;
    };
    // Look for a record that has all of from's required fields.
    types.iter().position(|t| match view(t) {
        TypeView::Record(to) => from.iter().all(|f| {
            matches!(f.ty.under(), Type::Option(_))
                || to.iter().any(|tf| tf.name == f.name && tf.ty == f.ty)
        }),
        _ => false,
    })
}

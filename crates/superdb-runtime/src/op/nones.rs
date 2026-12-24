//! Dropping plain none values (Go's `runtime/op/nones.go`).

use superdb_vector::types::{Type, TypeView, super_inner, view};
use superdb_vector::{Any, pick};

use super::vsubquery::Mapped;

/// Go's `dropPlainNones`: `vec` without its plain none values, or `None`
/// if all of its values are plain nones.  A plain none comes from an
/// expression like `ok()` or `?.` that handles a none.  It disappears from
/// a record, array, or map and, as a value output by the values operator
/// or the query, is dropped.  A none of a named type and an option's none
/// are values and are kept.
pub fn drop_plain_nones(vec: Any) -> Option<Any> {
    drop_plain_nones_from(vec).map(|m| m.vec)
}

/// [`drop_plain_nones`], also returning the slots of `vec` it kept.
pub(crate) fn drop_plain_nones_from(vec: Any) -> Option<Mapped> {
    let (nones, all) = plain_none_slots(&vec);
    let n = vec.len();
    if all || nones.len() == n as usize {
        return None;
    }
    if nones.is_empty() {
        return Some(Mapped { vec, from: None });
    }
    let mut rest = Vec::with_capacity(n as usize - nones.len());
    let mut k = 0;
    for slot in 0..n {
        if k < nones.len() && nones[k] == slot {
            k += 1;
            continue;
        }
        rest.push(slot);
    }
    Some(Mapped {
        vec: pick(&vec, &rest),
        from: Some(rest),
    })
}

/// Go's `plainNoneSlots`: the slots of `vec`, in order, whose values are
/// plain nones, or true if all of them are, in which case the slots aren't
/// returned.
fn plain_none_slots(vec: &Any) -> (Vec<u32>, bool) {
    match vec {
        Any::Dynamic(d) => {
            // The values of a dynamic may themselves be dynamics.
            let mut marks: Vec<Option<Vec<bool>>> = vec![None; d.values.len()];
            let mut all_none = vec![false; d.values.len()];
            let mut found = false;
            for (k, val) in d.values.iter().enumerate() {
                let (slots, all) = plain_none_slots(val);
                if all {
                    all_none[k] = true;
                    found = true;
                } else if !slots.is_empty() {
                    marks[k] = Some(mark_slots(val.len(), &slots));
                    found = true;
                }
            }
            if !found {
                return (vec![], false);
            }
            let mut nones = Vec::new();
            let mut counts = vec![0usize; d.values.len()];
            for (slot, &tag) in d.tags.iter().enumerate() {
                let tag = tag as usize;
                let marked = marks[tag].as_ref().is_some_and(|m| m[counts[tag]]);
                if all_none[tag] || marked {
                    nones.push(slot as u32);
                }
                counts[tag] += 1;
            }
            (nones, false)
        }
        Any::Union(u) => {
            // Check the type first so the tags of a union without a none
            // member aren't loaded.
            if !has_plain_none_member(&u.typ) {
                return (vec![], false);
            }
            let values = u.values();
            let nones = u
                .tags()
                .iter()
                .enumerate()
                .filter(|&(_, &tag)| is_none_vec(&values[tag as usize]))
                .map(|(slot, _)| slot as u32)
                .collect();
            (nones, false)
        }
        Any::Super(s) => {
            // A super value is a plain none if its subtype is none, which
            // is possible only if the super value's type has none.
            let fused = super_inner(&s.typ);
            if !has_plain_none_member(fused) && *fused != Type::NONE {
                return (vec![], false);
            }
            let nones = s
                .subtypes
                .types()
                .iter()
                .enumerate()
                .filter(|&(_, t)| *t == Type::NONE)
                .map(|(slot, _)| slot as u32)
                .collect();
            (nones, false)
        }
        Any::View(v) => {
            let (slots, all) = plain_none_slots(&v.any);
            if all {
                return (vec![], true);
            }
            if slots.is_empty() {
                return (vec![], false);
            }
            let marks = mark_slots(v.any.len(), &slots);
            let nones = v
                .index
                .iter()
                .enumerate()
                .filter(|&(_, &index)| marks[index as usize])
                .map(|(slot, _)| slot as u32)
                .collect();
            (nones, false)
        }
        _ => (vec![], is_none_vec(vec)),
    }
}

/// Go's `hasPlainNoneMember`: whether `typ`, a union type, has plain none
/// as a member.
fn has_plain_none_member(typ: &Type) -> bool {
    matches!(view(typ), TypeView::Union(types) if types.contains(&Type::NONE))
}

fn mark_slots(n: u32, slots: &[u32]) -> Vec<bool> {
    let mut marks = vec![false; n as usize];
    for &slot in slots {
        marks[slot as usize] = true;
    }
    marks
}

/// Go's `isNoneVec`: whether `vec` is a plain none.  (A none of a named
/// type is a value.)
pub(crate) fn is_none_vec(vec: &Any) -> bool {
    match vec {
        Any::Dynamic(_) => false,
        vec => vec.typ() == Type::NONE,
    }
}

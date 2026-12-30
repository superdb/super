//! Picking the values at a list of slots.
//!
//! Go source: `vector/pick.go`, `vector/pick_test.go`.

use std::sync::Arc;

use crate::bitvec::reverse_index;
use crate::types::OPTION_SOME_TAG;
use crate::{
    Any, Bool, Const, Dict, Dynamic, Error, Missing, Named, NoRip, NoneVec, Null, OptionVec,
    TypeOnly, Union, View,
};

/// Go's `Pick`: a vector of the values of `val` at the slots in `index`.
/// The result may be a [`View`] of `val`.
pub fn pick(val: &Any, index: &[u32]) -> Any {
    // Wrappers (errors, named, options, ...) pick their vectors recursively.
    crate::stack::grow(|| pick_any(val, index))
}

fn pick_any(val: &Any, index: &[u32]) -> Any {
    let n = index.len() as u32;
    match val {
        Any::Bool(b) => Bool::new(b.bits.pick(index)).into(),
        Any::Const(c) => Const::new(c.any.clone(), n).into(),
        Any::Dict(d) => {
            let mut counts = vec![0u32; d.any.len() as usize];
            let index2 = index
                .iter()
                .map(|&idx| {
                    let v = d.index[idx as usize];
                    counts[v as usize] += 1;
                    v
                })
                .collect();
            Dict::new(d.any.clone(), index2, counts).into()
        }
        Any::Error(e) => Error::new(e.typ.clone(), pick(&e.vals, index)).into(),
        Any::Empty(_) => val.clone(),
        Any::Missing(_) => Missing::new(n).into(),
        Any::TypeOnly(t) => TypeOnly::new(t.typ.clone(), n).into(),
        Any::None(_) => NoneVec::new(n).into(),
        Any::NoRip(r) => NoRip {
            any: pick(&r.any, index),
        }
        .into(),
        Any::Null(_) => Null::new(n).into(),
        Any::Union(u) => {
            let (tags, values) =
                view_for_union_or_dynamic(index, u.tags(), u.forward_tag_map(), u.values());
            Union::new(u.typ.clone(), tags, values).into()
        }
        Any::Dynamic(d) => pick_dynamic(d, index).into(),
        Any::View(v) => {
            let index2 = index.iter().map(|&idx| v.index[idx as usize]).collect();
            View::new(v.any.clone(), index2).into()
        }
        // Keep a view under the named vector so under() still works.
        Any::Named(nv) => Named::new(nv.typ.clone(), pick(&nv.any, index)).into(),
        Any::Option(o) => match &o.any {
            Any::None(_) => OptionVec::new_none(o.typ.clone(), n).into(),
            Any::Dynamic(d) => {
                let (tags, some_index) = option_tags(d, index);
                let none_len = (tags.len() - some_index.len()) as u32;
                let some = pick(&d.values[OPTION_SOME_TAG as usize], &some_index);
                OptionVec::new(o.typ.clone(), tags, some, NoneVec::new(none_len)).into()
            }
            vec => OptionVec::new_some(o.typ.clone(), pick(vec, index)).into(),
        },
        _ => View::new(val.clone(), index.to_vec()).into(),
    }
}

fn view_for_union_or_dynamic(
    index: &[u32],
    tags: &[u32],
    forward: &[u32],
    values: &[Any],
) -> (Vec<u32>, Vec<Any>) {
    let mut counts = vec![0usize; values.len()];
    let result_tags: Vec<u32> = index
        .iter()
        .map(|&slot| {
            let tag = tags[slot as usize];
            counts[tag as usize] += 1;
            tag
        })
        .collect();
    let mut indexes: Vec<Vec<u32>> = counts.iter().map(|&n| Vec::with_capacity(n)).collect();
    for (k, &slot) in index.iter().enumerate() {
        indexes[result_tags[k] as usize].push(forward[slot as usize]);
    }
    let results = values
        .iter()
        .zip(&indexes)
        .map(|(v, idx)| pick(v, idx))
        .collect();
    (result_tags, results)
}

/// Like `view_for_union_or_dynamic` but omits the vectors with no values in
/// `index` and renumbers the tags of the rest.  Unlike a union, a dynamic
/// needn't keep a vector for each of its types, and picking the empty ones
/// would recurse through every type of any nested unions and dynamics.
fn pick_dynamic(d: &Dynamic, index: &[u32]) -> Dynamic {
    let (tags, forward) = (&d.tags, d.forward_tag_map());
    let mut counts = vec![0usize; d.values.len()];
    for &slot in index {
        counts[tags[slot as usize] as usize] += 1;
    }
    let mut new_tag = vec![0u32; d.values.len()];
    let mut indexes: Vec<Vec<u32>> = Vec::new();
    for (tag, &count) in counts.iter().enumerate() {
        if count > 0 {
            new_tag[tag] = indexes.len() as u32;
            indexes.push(Vec::with_capacity(count));
        }
    }
    let result_tags = index
        .iter()
        .map(|&slot| {
            let tag = new_tag[tags[slot as usize] as usize];
            indexes[tag as usize].push(forward[slot as usize]);
            tag
        })
        .collect();
    let values = counts
        .iter()
        .enumerate()
        .filter(|&(_, &count)| count > 0)
        .map(|(tag, _)| pick(&d.values[tag], &indexes[new_tag[tag] as usize]))
        .collect();
    Dynamic::new(result_tags, values)
}

fn option_tags(d: &Dynamic, index: &[u32]) -> (Vec<u32>, Vec<u32>) {
    let forward = d.forward_tag_map();
    let mut new_tags = Vec::with_capacity(index.len());
    let mut some_index = Vec::new();
    for &slot in index {
        let tag = d.tags[slot as usize];
        new_tags.push(tag);
        if tag == OPTION_SOME_TAG {
            some_index.push(forward[slot as usize]);
        }
    }
    (new_tags, some_index)
}

/// Go's `ReversePick`: like [`pick`] but with the values of `vec` at the
/// slots not in `index` (which is sorted), in order.
pub fn reverse_pick(vec: &Any, index: &[u32]) -> Any {
    pick(vec, &reverse_index(index, vec.len()))
}

#[allow(dead_code)]
fn _assert_send_sync() {
    fn f<T: Send + Sync>() {}
    f::<Any>();
    f::<Arc<Dynamic>>();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Type;
    use crate::{Float, Int, StringVec, to_value};

    // Ported from pick_test.go.

    #[test]
    fn pick_dynamic_omits_unpicked_values() {
        let mut s = StringVec::new_empty(0);
        s.append("a");
        s.append("b");
        let f = Float::new(Type::FLOAT64, vec![1.5]);
        let d: Any = Dynamic::new(
            vec![0, 1, 2, 0, 1],
            vec![Int::new(Type::INT64, vec![1, 2]).into(), s.into(), f.into()],
        )
        .into();
        let vec = pick(&d, &[4, 2, 0]);
        assert_eq!(vec.as_dynamic().unwrap().values.len(), 3);
        let out: Vec<String> = (0..vec.len())
            .map(|slot| superdb::sup::format_value(&to_value(&vec, slot).unwrap()))
            .collect();
        assert_eq!(out, ["\"b\"", "1.5", "1"]);
        let vec = pick(&d, &[3, 0]);
        assert_eq!(vec.as_dynamic().unwrap().values.len(), 1);
        assert_eq!(vec.as_dynamic().unwrap().tags, vec![0, 0]);
        assert_eq!(superdb::sup::format_value(&to_value(&vec, 0).unwrap()), "2");
        assert_eq!(superdb::sup::format_value(&to_value(&vec, 1).unwrap()), "1");
    }
}

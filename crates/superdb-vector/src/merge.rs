//! Merging the vectors of a dynamic that have the same type (Go's
//! `vector/vbuild/merge.go`).
//!
//! Go's `vbuild` builds the merged vector by writing each vector into a
//! builder of its type.  Here the values are serialized and rebuilt with a
//! [`crate::ValueBuilder`], which gives the same values.

// Types are hash keys here as in Go: a type's hash and equality depend
// only on its immutable identity, not on the caches inside it.
#![allow(clippy::mutable_key_type)]

use std::collections::HashMap;

use crate::scode::Builder;
use crate::types::{Context, Type};
use crate::{Any, Dynamic, new_value_builder, pick, value_at};

/// Go's `mergeSameTypes` (in `runtime/expr/superdefuse.go`): a Dynamic
/// with its vectors of the same type merged, or any other vector unchanged.
pub fn merge_same_types(sctx: &Context, vec: &Any) -> Any {
    match vec {
        Any::Dynamic(d) => merge_same_types_in_dynamic(sctx, vec, d),
        _ => vec.clone(),
    }
}

/// Go's `MergeSameTypesInDynamic`: `d` (whose vector is `vec`) with its
/// vectors of the same type merged into one, which is a vector of one type
/// if all of them have the same type.
fn merge_same_types_in_dynamic(sctx: &Context, vec: &Any, d: &Dynamic) -> Any {
    // The vectors of each type in order of first appearance.  (Go
    // iterates over a map, so its order is random; the order of a
    // Dynamic's vectors doesn't change its values.)
    let mut order: Vec<Type> = Vec::new();
    let mut by_type: HashMap<Type, Vec<u32>> = HashMap::new();
    for (i, v) in d.values.iter().enumerate() {
        let typ = v.typ();
        by_type
            .entry(typ.clone())
            .or_insert_with(|| {
                order.push(typ);
                Vec::new()
            })
            .push(i as u32);
    }
    if order.len() == d.values.len() {
        return vec.clone();
    }
    if order.len() == 1 {
        return merge(sctx, &d.tags, &d.values);
    }
    let mut remap = vec![0u32; d.values.len()];
    let mut new_vecs = Vec::with_capacity(order.len());
    for typ in &order {
        let val_idx = &by_type[typ];
        if val_idx.len() > 1 {
            let mut tag_map = vec![-1i64; d.values.len()];
            let mut vecs = Vec::with_capacity(val_idx.len());
            for (i, &tag) in val_idx.iter().enumerate() {
                remap[tag as usize] = new_vecs.len() as u32;
                tag_map[tag as usize] = i as i64;
                vecs.push(d.values[tag as usize].clone());
            }
            let tags: Vec<u32> = d
                .tags
                .iter()
                .filter_map(|&t| u32::try_from(tag_map[t as usize]).ok())
                .collect();
            new_vecs.push(merge(sctx, &tags, &vecs));
        } else {
            remap[val_idx[0] as usize] = new_vecs.len() as u32;
            new_vecs.push(d.values[val_idx[0] as usize].clone());
        }
    }
    let tags = d.tags.iter().map(|&t| remap[t as usize]).collect();
    Dynamic::new(tags, new_vecs).into()
}

/// Go's `Merge`: the values of `vecs`, which all have the same type, as one
/// vector in the order given by `tags` (slot `k` holds the next value of
/// `vecs[tags[k]]`).
pub fn merge(sctx: &Context, tags: &[u32], vecs: &[Any]) -> Any {
    let typ = vecs[0].typ();
    let mut b = new_value_builder(&typ);
    let mut sb = Builder::new();
    let mut base = Vec::with_capacity(vecs.len());
    let mut k = 0u32;
    for vec in vecs {
        debug_assert!(vec.typ() == typ, "merge on vectors not of same type");
        base.push(k);
        for slot in 0..vec.len() {
            let (_, body) = value_at(&mut sb, vec, slot);
            b.write(body);
        }
        k += vec.len();
    }
    let out = b.build(sctx);
    let mut counts = vec![0u32; vecs.len()];
    let index: Vec<u32> = tags
        .iter()
        .map(|&tag| {
            let c = &mut counts[tag as usize];
            *c += 1;
            base[tag as usize] + *c - 1
        })
        .collect();
    pick(&out, &index)
}

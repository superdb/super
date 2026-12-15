//! Array, set and map expressions such as `[a,...b]`, `|[a,b]|` and
//! `|{k:v}|` (Go's `runtime/expr/arrayexpr.go`, `setexpr.go` and
//! `mapexpr.go`).
//!
//! An element whose value is a plain none (e.g., from `ok()` or `?.`)
//! disappears, as a field of a record expression does.  Elements of
//! different types make a union element type.

use std::sync::Arc;

use superdb_vector::types::Type;
use superdb_vector::{
    APPLY_NONE, APPLY_RIP_UNIONS, Any, Array, Dynamic, Empty, Kind, Map, NoneVec, Union,
    add_no_rip, flatten_unions, normalize_set, push_view_or_const, under,
};

use super::merge::merge_same_types;
use super::{BoxEval, Evaluator, SuperDefuse, apply_all};
use crate::context::Context;

/// An element of an array or set expression (Go's `ListElem`): a value,
/// or a spread (`...e`) of the elements of an array or set.
pub enum ListElem {
    /// A value.
    Value(BoxEval),
    /// A spread.
    Spread(BoxEval),
}

impl ListElem {
    fn is_spread(&self) -> bool {
        matches!(self, ListElem::Spread(_))
    }
}

/// Evaluates the elements of a list expression on `this`, defused, for
/// [`build_list`] (the first half of Go's `ArrayExpr.Eval`).
fn eval_elems(defuse: &mut SuperDefuse, elems: &mut [ListElem], this: &Any) -> Vec<Any> {
    elems
        .iter_mut()
        .map(|e| match e {
            ListElem::Spread(e) => {
                let v = e.eval(this);
                defuse.eval(&v)
            }
            ListElem::Value(e) => {
                let v = e.eval(this);
                let v = defuse.eval(&v);
                // A value that is a union stays one element.
                add_no_rip(Some(&v)).expect("a vector")
            }
        })
        .collect()
}

/// An array expression (Go's `ArrayExpr`).
pub struct ArrayExpr {
    rctx: Arc<Context>,
    elems: Vec<ListElem>,
    defuse: SuperDefuse,
}

impl ArrayExpr {
    /// Go's `NewArrayExpr`.
    pub fn new(rctx: &Arc<Context>, elems: Vec<ListElem>) -> ArrayExpr {
        ArrayExpr {
            rctx: rctx.clone(),
            elems,
            defuse: SuperDefuse::new(rctx),
        }
    }
}

impl Evaluator for ArrayExpr {
    fn eval(&mut self, this: &Any) -> Any {
        let sctx = &self.rctx.sctx;
        if self.elems.is_empty() {
            let typ = sctx.lookup_type_array(&Type::NONE);
            let offsets = vec![0; this.len() as usize + 1];
            return Array::new(typ, offsets, NoneVec::new(0).into()).into();
        }
        let vecs = eval_elems(&mut self.defuse, &mut self.elems, this);
        let elems = &self.elems;
        apply_all(
            APPLY_RIP_UNIONS,
            |vecs| {
                let (offsets, inner) = build_list(sctx, elems, vecs);
                Array::new(sctx.lookup_type_array(&inner.typ()), offsets, inner).into()
            },
            vecs,
        )
    }
}

/// A set expression (Go's `setExpr`).
pub struct SetExpr {
    rctx: Arc<Context>,
    elems: Vec<ListElem>,
    defuse: SuperDefuse,
}

impl SetExpr {
    /// Go's `NewSetExpr`.
    pub fn new(rctx: &Arc<Context>, elems: Vec<ListElem>) -> SetExpr {
        SetExpr {
            rctx: rctx.clone(),
            elems,
            defuse: SuperDefuse::new(rctx),
        }
    }
}

impl Evaluator for SetExpr {
    fn eval(&mut self, this: &Any) -> Any {
        let sctx = &self.rctx.sctx;
        if self.elems.is_empty() {
            let typ = sctx.lookup_type_set(&Type::NONE);
            let offsets = vec![0; this.len() as usize + 1];
            return superdb_vector::Set::new(typ, offsets, NoneVec::new(0).into()).into();
        }
        let vecs = eval_elems(&mut self.defuse, &mut self.elems, this);
        let elems = &self.elems;
        apply_all(
            APPLY_RIP_UNIONS,
            |vecs| {
                let (offsets, inner) = build_list(sctx, elems, vecs);
                normalize_set(sctx.lookup_type_set(&inner.typ()), offsets, inner).into()
            },
            vecs,
        )
    }
}

/// Go's `buildList`: the offsets and inner values of the lists made of
/// the values of `elems`, which evaluated to `input`.
fn build_list(sctx: &superdb::Context, elems: &[ListElem], input: &[Any]) -> (Vec<u32>, Any) {
    let mut has_spreads = false;
    let mut vecs = Vec::new();
    let mut spread_offsets: Vec<Option<Vec<u32>>> = Vec::new();
    for (elem, vec) in elems.iter().zip(input) {
        if vec.kind() == Kind::None {
            continue;
        }
        let mut offsets = None;
        let mut vec = vec.clone();
        if elem.is_spread() {
            let Some((values, offs)) = unwrap_spread(&vec) else {
                // Drop unspreadable elements.
                continue;
            };
            vec = values;
            offsets = Some(offs);
            has_spreads = true;
        }
        vecs.push(vec);
        spread_offsets.push(offsets);
    }
    let (mut vecs, mut spread_offsets) = drop_empty_nones(vecs, spread_offsets);
    let n = input[0].len();
    if vecs.is_empty() {
        return (vec![0; n as usize + 1], Empty::new(Type::NONE).into());
    }
    if vecs.len() == 1 {
        let vec = vecs.pop().expect("one vector");
        let offsets = spread_offsets
            .pop()
            .flatten()
            .unwrap_or_else(|| static_offsets(1, vec.len()));
        return (offsets, vec);
    }
    let (offsets, tags) = if has_spreads {
        offsets_and_tags_for_spreads(&vecs, &spread_offsets, n)
    } else {
        offsets_and_tags(&vecs)
    };
    (offsets, merge_into_one(sctx, tags, vecs))
}

/// Merges `vecs`, the values of a Dynamic with tags `tags`, into one
/// vector, a union if they have different types (the end of Go's
/// `buildList` and `MapExpr.build`).  The record-shaping operators use it
/// to rebuild a union whose members they changed.
pub(super) fn merge_into_one(sctx: &superdb::Context, tags: Vec<u32>, vecs: Vec<Any>) -> Any {
    let d = flatten_unions(&Arc::new(Dynamic::new(tags, vecs)));
    let inner = merge_same_types(sctx, &Any::Dynamic(d));
    match inner {
        Any::Dynamic(d) => Union::from_dynamic(sctx, d).into(),
        inner => inner,
    }
}

/// Go's `buildListOffsetsAndTags`: the offsets and tags of lists of one
/// value from each of `vecs`.
fn offsets_and_tags(vecs: &[Any]) -> (Vec<u32>, Vec<u32>) {
    let k = vecs.len() as u32;
    let n = vecs[0].len();
    let tags = (0..n).flat_map(|_| 0..k).collect();
    (static_offsets(k, n), tags)
}

/// Go's `buildListOffsetsAndTagsForSpreads`.
fn offsets_and_tags_for_spreads(
    vecs: &[Any],
    spread_offsets: &[Option<Vec<u32>>],
    length: u32,
) -> (Vec<u32>, Vec<u32>) {
    let mut tags = Vec::new();
    let mut offsets = vec![0u32];
    let mut off = 0u32;
    for i in 0..length as usize {
        for (k, offs) in spread_offsets.iter().enumerate().take(vecs.len()) {
            let n = offs.as_ref().map_or(1, |o| o[i + 1] - o[i]);
            tags.extend(std::iter::repeat_n(k as u32, n as usize));
            off += n;
        }
        offsets.push(off);
    }
    (offsets, tags)
}

/// Go's `buildStaticOffsets`: offsets of `len` lists of `incr` values.
fn static_offsets(incr: u32, len: u32) -> Vec<u32> {
    (0..=len).map(|i| incr * i).collect()
}

/// Go's `unwrapSpread`: the values and offsets of the arrays or sets of
/// `vec`, or `None` if it holds neither.  An array or set of a named type
/// spreads like any other (Go panics on one; see port/DIVERGENCES.md,
/// "array and set expressions: spreading a value of a named type panics").
fn unwrap_spread(vec: &Any) -> Option<(Any, Vec<u32>)> {
    if !matches!(vec.kind(), Kind::Array | Kind::Set) {
        return None;
    }
    match under(&push_view_or_const(under(vec))) {
        Any::Array(a) => Some((a.values.clone(), a.offsets.clone())),
        Any::Set(s) => Some((s.values.clone(), s.offsets.clone())),
        v => panic!("spread of {:?}", v.kind()),
    }
}

/// Go's `dropEmptyNones`: drops the empty vectors of type none from
/// `vecs` (and their offsets) if other vectors remain.  These come from
/// spreading empty lists of fused values, which defuse to type none, and
/// add neither elements nor element types to a list.
fn drop_empty_nones(
    vecs: Vec<Any>,
    offsets: Vec<Option<Vec<u32>>>,
) -> (Vec<Any>, Vec<Option<Vec<u32>>>) {
    let is_empty_none = |v: &Any| v.is_empty() && v.typ() == Type::NONE;
    if vecs.len() < 2 || !vecs.iter().any(is_empty_none) || vecs.iter().all(is_empty_none) {
        return (vecs, offsets);
    }
    vecs.into_iter()
        .zip(offsets)
        .filter(|(v, _)| !is_empty_none(v))
        .unzip()
}

/// An entry of a map expression (Go's `Entry`).
pub struct Entry {
    /// The key.
    pub key: BoxEval,
    /// The value.
    pub val: BoxEval,
}

/// A map expression (Go's `MapExpr`).
pub struct MapExpr {
    rctx: Arc<Context>,
    defuse: SuperDefuse,
    entries: Vec<Entry>,
}

impl MapExpr {
    /// Go's `NewMapExpr`.
    pub fn new(rctx: &Arc<Context>, entries: Vec<Entry>) -> MapExpr {
        MapExpr {
            rctx: rctx.clone(),
            defuse: SuperDefuse::new(rctx),
            entries,
        }
    }

    /// An empty map of type `|{none:none}|` for each of `n` slots.
    fn empty(&self, n: u32) -> Any {
        let sctx = &self.rctx.sctx;
        let typ = sctx.lookup_type_map(&Type::NONE, &Type::NONE);
        let c: Any = NoneVec::new(0).into();
        Map::new(typ, vec![0; n as usize + 1], c.clone(), c).into()
    }

    fn eval2(&self, vecs: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        let n = self.entries.len();
        let (keys, vals) = vecs.split_at(n);
        // An entry whose value is a plain none disappears.  (An option
        // none or a none of a named type is a value and is kept.)
        let (keys, vals): (Vec<Any>, Vec<Any>) = keys
            .iter()
            .zip(vals)
            .filter(|(_, v)| v.typ() != Type::NONE)
            .map(|(k, v)| (k.clone(), v.clone()))
            .unzip();
        if keys.is_empty() {
            return self.empty(vecs[0].len());
        }
        let len = vecs[0].len();
        let offsets = static_offsets(keys.len() as u32, len);
        let key = build_map_part(sctx, keys);
        let val = build_map_part(sctx, vals);
        let typ = sctx.lookup_type_map(&key.typ(), &val.typ());
        Map::new(typ, offsets, key, val).into()
    }
}

/// Go's `MapExpr.build`: the keys or values of the maps, one from each
/// of `vecs` per map.
fn build_map_part(sctx: &superdb::Context, mut vecs: Vec<Any>) -> Any {
    if vecs.len() == 1 {
        return vecs.pop().expect("one vector");
    }
    let (_, tags) = offsets_and_tags(&vecs);
    merge_into_one(sctx, tags, vecs)
}

impl Evaluator for MapExpr {
    fn eval(&mut self, this: &Any) -> Any {
        if self.entries.is_empty() {
            return self.empty(this.len());
        }
        let mut vecs = Vec::with_capacity(2 * self.entries.len());
        for e in &mut self.entries {
            let v = e.key.eval(this);
            vecs.push(self.defuse.eval(&v));
        }
        for e in &mut self.entries {
            let v = e.val.eval(this);
            vecs.push(self.defuse.eval(&v));
        }
        apply_all(APPLY_NONE, |vecs| self.eval2(vecs), vecs)
    }
}

//! Vectors of union values.
//!
//! Go source: `vector/union.go`, `vector/union_test.go`.

use std::sync::{Arc, OnceLock};

use crate::scode::{self, Builder};
use crate::types::{Context, Type, union_tag_of, union_types};
use crate::{Any, Dynamic, Empty, Missing, pick};

/// A vector of union values of type `typ`.
///
/// As in Go, the vectors of the union's values needn't be in the order of
/// the union's types: the tags of the union's [`Dynamic`] index its vectors,
/// and serializing a value maps its vector's type to its tag in the union
/// type.  The tags of a union of two types may be held run-length encoded
/// and are decoded when first needed.
pub struct Union {
    /// The union type.
    pub typ: Type,
    values: Vec<Any>,
    /// The tag in `typ` of each vector of `values`.
    type_tags: Vec<usize>,
    /// The run-length encoding of the tags of a union built from one.
    rle: Option<Vec<u32>>,
    dynamic: OnceLock<Arc<Dynamic>>,
}

impl Union {
    fn with(typ: Type, values: Vec<Any>, rle: Option<Vec<u32>>) -> Union {
        let type_tags = values
            .iter()
            .map(|v| {
                let t = v.typ();
                union_tag_of(&typ, &t)
                    .unwrap_or_else(|| panic!("type {t} not a member of union {typ}"))
            })
            .collect();
        Union {
            typ,
            values,
            type_tags,
            rle,
            dynamic: OnceLock::new(),
        }
    }

    /// Go's `NewUnion`: the vector of the values of `vals` in the order of
    /// `tags`.
    ///
    /// # Panics
    ///
    /// Panics unless `vals` has one vector of each type of `typ`.
    pub fn new(typ: Type, tags: Vec<u32>, vals: Vec<Any>) -> Union {
        verify_union(&typ, &vals);
        let u = Union::with(typ, vals.clone(), None);
        let _ = u.dynamic.set(Arc::new(Dynamic::new(tags, vals)));
        u
    }

    /// Go's `NewUnionOfOne`: the union of type `typ` of the values of `vec`.
    pub fn new_of_one(typ: Type, vec: Any) -> Union {
        let vt = vec.typ();
        let tag =
            union_tag_of(&typ, &vt).unwrap_or_else(|| panic!("trying to put {vt} inside {typ}"));
        let tags = vec![tag as u32; vec.len() as usize];
        let vecs = union_types(&typ)
            .iter()
            .enumerate()
            .map(|(k, t)| {
                if k == tag {
                    vec.clone()
                } else {
                    Empty::new(t.clone()).into()
                }
            })
            .collect();
        Union::new(typ, tags, vecs)
    }

    /// Go's `NewUnionFromDynamic`: the union of the types of `d`'s vectors.
    pub fn from_dynamic(sctx: &Context, d: Arc<Dynamic>) -> Union {
        let types: Vec<Type> = d.values.iter().map(Any::typ).collect();
        let typ = sctx.must_lookup_type_union(&types);
        let u = Union::with(typ, d.values.clone(), None);
        let _ = u.dynamic.set(d);
        u
    }

    /// Go's `NewUnionFromRLE`: a union of two types whose tags are encoded
    /// by `rle` (see [`tags_from_rle`]).  It fails if `rle` runs past the
    /// union's length, which Go finds (and panics on) only when it decodes
    /// the tags.
    pub fn from_rle(typ: Type, rle: Vec<u32>, vecs: Vec<Any>) -> superdb::Result<Union> {
        verify_union(&typ, &vecs);
        let u = Union::with(typ, vecs, Some(rle));
        none_runs(u.rle.as_deref().unwrap_or_default(), u.len())?;
        Ok(u)
    }

    /// Go's `NewUnionNoneRLE`: the union of `vec`'s type (or members) and
    /// `missing` where `runlens` encodes the runs of missings and values in
    /// `length` slots.
    ///
    /// It fails if `runlens` runs past `length` slots.
    pub fn none_rle(
        sctx: &Context,
        vec: Any,
        length: u32,
        runlens: &[u32],
    ) -> superdb::Result<Union> {
        let typ = vec.typ();
        let union_missing = sctx.union_missing(&typ);
        if let Any::Union(union) = &vec {
            // Make it an option type by adding missing at the end.  These
            // aren't run-length encoded since there are more than two
            // vectors.
            let mut vecs = union.values().to_vec();
            let none_tag = vecs.len() as u32;
            // tags_from_rle gives tag 0 for a value and tag 1 for a
            // missing.  Convert to the union's tags for the values and
            // none_tag for the missings.
            let (mut tags, missing_len) = tags_from_rle(runlens, length)?;
            vecs.push(Missing::new(missing_len).into());
            let from_tags = union.tags();
            let mut from = 0;
            for t in tags.iter_mut() {
                if *t == 0 {
                    *t = from_tags[from];
                    from += 1;
                } else {
                    *t = none_tag;
                }
            }
            return Ok(Union::new(union_missing, tags, vecs));
        }
        // XXX we should use the RLEs only when substantially smaller than
        // tags
        none_runs(runlens, length)?;
        let vecs = vec![vec, Missing::new(missing_length(runlens)).into()];
        Union::from_rle(union_missing, runlens.to_vec(), vecs)
    }

    /// Returns the number of values.
    pub fn len(&self) -> u32 {
        match self.dynamic.get() {
            Some(d) => d.len(),
            None => self.values.iter().map(Any::len).sum(),
        }
    }

    /// Returns true if there are no values.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn serialize(&self, b: &mut Builder, slot: u32) {
        let d = self.dynamic();
        let tag = self.type_tags[d.tags[slot as usize] as usize];
        scode::begin_union(b, tag);
        d.serialize(b, slot);
        b.end_container();
    }

    /// Returns the vectors of the values.
    pub fn values(&self) -> &[Any] {
        &self.values
    }

    /// Returns the tag in the union type of the type of each vector of
    /// [`Union::values`].
    pub fn type_tags(&self) -> &[usize] {
        &self.type_tags
    }

    /// Returns the tags, which index [`Union::values`].
    pub fn tags(&self) -> &[u32] {
        &self.dynamic().tags
    }

    /// Go's `TagsRLE`: the run-length encoding of the tags of a union of two
    /// types (see [`Rle`]).  An empty result means every tag is 0.
    ///
    /// # Panics
    ///
    /// Panics if the union has more than two types.
    pub fn tags_rle(&self) -> Vec<u32> {
        match &self.rle {
            Some(rle) => rle.clone(),
            None => {
                if union_types(&self.typ).len() != 2 {
                    panic!("union tags RLEs can have only two types");
                }
                let mut rle = Rle::new();
                let tags = self.tags();
                for (k, &tag) in tags.iter().enumerate() {
                    if tag == 0 {
                        rle.touch(k as u32);
                    }
                }
                rle.end(tags.len() as u32)
            }
        }
    }

    /// Returns the union as a [`Dynamic`], decoding its tags if needed.
    pub fn dynamic(&self) -> &Arc<Dynamic> {
        self.dynamic.get_or_init(|| {
            let rle = self.rle.as_deref().unwrap_or_default();
            // from_rle checked the runs.
            let (tags, _) = tags_from_rle(rle, self.len()).expect("tags runs");
            Arc::new(Dynamic::new(tags, self.values.clone()))
        })
    }

    /// Returns the forward tag map of the union's [`Dynamic`].
    pub fn forward_tag_map(&self) -> &[u32] {
        self.dynamic().forward_tag_map()
    }

    /// Go's `IsNormalizedOption`: true if at most one vector has values.
    pub fn is_normalized_option(&self) -> bool {
        self.values.iter().filter(|v| !v.is_empty()).count() <= 1
    }

    /// Go's `Normalized`: the vector with values.
    ///
    /// # Panics
    ///
    /// Panics if no vector has values.
    pub fn normalized(&self) -> Any {
        self.values
            .iter()
            .find(|v| !v.is_empty())
            .cloned()
            .expect("union has no values")
    }
}

/// Go's `verifyUnion`: checks that `vecs` has a vector for every type of the
/// union and no two vectors of the same type.
fn verify_union(utyp: &Type, vecs: &[Any]) {
    if union_types(utyp).len() != vecs.len() {
        panic!("NewUnion: must have one vector for each type");
    }
    let mut seen: Vec<Type> = Vec::with_capacity(vecs.len());
    for vec in vecs {
        let typ = vec.typ();
        if union_tag_of(utyp, &typ).is_none() {
            panic!("NewUnion: type {typ} not a member of union {utyp}");
        }
        if seen.contains(&typ) {
            panic!("NewUnion: multiple vectors with the same type {typ}");
        }
        seen.push(typ);
    }
}

/// Go's `Deunion`: the [`Dynamic`] of a union vector, or `vec`.
pub fn deunion(vec: &Any) -> Any {
    match vec {
        Any::Union(u) => Any::Dynamic(u.dynamic().clone()),
        _ => vec.clone(),
    }
}

/// Encodes the lengths of the alternating runs of nones (tag 1) and values
/// (tag 0) in a sequence of tags, beginning with nones.  Every run is
/// nonzero except the first, which is zero when the first tag is a value.
#[derive(Clone, Debug, Default)]
pub struct Rle {
    runs: Vec<u32>,
    prediction: u32,
    last: u32,
}

impl Rle {
    /// Go's `NewRLE`.
    pub fn new() -> Rle {
        Rle::default()
    }

    /// Records a value at slot `off`.  Call it for each slot holding a
    /// value, in increasing order.
    pub fn touch(&mut self, off: u32) {
        if self.prediction == self.last {
            // This happens only on the first call.  Emit the length of the
            // none run.
            self.runs.push(off);
            self.last = off;
        } else if self.prediction != off {
            // Emit the length of the value run and of the none run.
            self.runs.push(self.prediction - self.last);
            self.runs.push(off - self.prediction);
            self.last = off;
        }
        self.prediction = off + 1;
    }

    /// Returns the runs of `off` slots, or an empty vector if every slot
    /// holds a value.
    pub fn end(mut self, off: u32) -> Vec<u32> {
        if self.prediction == self.last {
            // All nones.
            self.runs.push(off);
        } else if self.prediction == off {
            if self.runs.len() == 1 && self.runs[0] == 0 {
                // All values.
                return Vec::new();
            }
            // The last run of values.
            self.runs.push(off - self.last);
        } else {
            // The last run of values and the last run of nones.
            self.touch(off);
        }
        self.runs
    }
}

/// Go's `TagsFromRLE`: the `n` tags encoded by `runlens`, the lengths of
/// alternating runs of tag 1 and tag 0 starting with tag 1 (where tags past
/// the runs are 0), and the number of tags that are 1.  Tag 1 is
/// [`OPTION_NONE_TAG`](crate::types::OPTION_NONE_TAG) and tag 0 is
/// [`OPTION_SOME_TAG`](crate::types::OPTION_SOME_TAG).
///
/// A run of tag 1 past the `n` tags is an error.  (Go indexes past its
/// slice and panics; see port/DIVERGENCES.md.)  As in Go, a run of tag 0
/// past them, or an empty run of tag 1 after it, isn't.
pub fn tags_from_rle(runlens: &[u32], n: u32) -> superdb::Result<(Vec<u32>, u32)> {
    let mut tags = vec![0u32; n as usize];
    let mut missing_len = 0;
    for (off, none_run) in none_runs(runlens, n)? {
        tags[off..off + none_run as usize].fill(1);
        missing_len += none_run;
    }
    Ok((tags, missing_len))
}

/// Returns the offset and length of each nonempty run of tag 1 encoded by
/// `runlens` (see [`tags_from_rle`]), or an error if one is past `n` tags.
fn none_runs(runlens: &[u32], n: u32) -> superdb::Result<Vec<(usize, u32)>> {
    let mut out = Vec::new();
    let mut off = 0u64;
    let mut runs = runlens.iter();
    while let Some(&none_run) = runs.next() {
        if none_run > 0 {
            if off + u64::from(none_run) > u64::from(n) {
                return Err(superdb::Error::Malformed(format!(
                    "run-length encoded tags run past {n} tags"
                )));
            }
            out.push((off as usize, none_run));
        }
        off += u64::from(none_run);
        match runs.next() {
            // Skip over the values (leaving tags 0).
            Some(&values_run) => off += u64::from(values_run),
            None => break,
        }
    }
    Ok(out)
}

fn missing_length(runlens: &[u32]) -> u32 {
    runlens.iter().step_by(2).sum()
}

/// The [`Dynamic`] of `vec` if it's a vector of a union type: a union, a
/// view or constant of one, or an [`Empty`].  With no values, it has an
/// [`Empty`] of each member type.
fn union_dynamic(vec: &Any) -> Option<Arc<Dynamic>> {
    let mut inner = vec;
    let typ = loop {
        inner = match inner {
            Any::View(v) => &v.any,
            Any::Const(c) => &c.any,
            Any::Union(u) => break &u.typ,
            Any::Empty(e) => break &e.typ,
            _ => return None,
        }
    };
    let Type::Union(types) = typ else {
        return None;
    };
    match vec {
        Any::Union(u) => Some(u.dynamic().clone()),
        _ if vec.is_empty() => {
            let vecs = types.iter().map(|t| Empty::new(t.clone()).into());
            Some(Arc::new(Dynamic::new(Vec::new(), vecs.collect())))
        }
        Any::View(v) => union_dynamic(&pick(&v.any, &v.index)),
        Any::Const(c) => union_dynamic(&pick(&c.any, &vec![0; c.len as usize])),
        _ => None,
    }
}

/// Go's `FlattenUnions`: `d` with any vectors of a union type replaced by
/// their members' vectors, with tags rewritten so each slot points directly
/// to a leaf vector.  (Go replaces only union vectors, not an empty vector
/// or view of a union type, e.g., the elements of empty arrays, so
/// [`Union::from_dynamic`] panics on the result; see port/DIVERGENCES.md.)
pub fn flatten_unions(d: &Arc<Dynamic>) -> Arc<Dynamic> {
    let unions: Vec<Option<Arc<Dynamic>>> = d
        .values
        .iter()
        .map(|v| union_dynamic(v).map(|u| flatten_unions(&u)))
        .collect();
    if unions.iter().all(Option::is_none) {
        return d.clone();
    }
    let mut bases = Vec::with_capacity(d.values.len());
    let mut new_values = Vec::new();
    for (val, union) in d.values.iter().zip(&unions) {
        bases.push(new_values.len() as u32);
        match union {
            Some(u) => new_values.extend(u.values.iter().cloned()),
            None => new_values.push(val.clone()),
        }
    }
    let forward = d.forward_tag_map();
    let new_tags = d
        .tags
        .iter()
        .enumerate()
        .map(|(slot, &old)| {
            let base = bases[old as usize];
            match &unions[old as usize] {
                Some(u) => base + u.tags[forward[slot] as usize],
                None => base,
            }
        })
        .collect();
    Arc::new(Dynamic::new(new_tags, new_values))
}

impl Drop for Union {
    /// Drops a deeply nested vector without overflowing the stack.
    fn drop(&mut self) {
        crate::stack::drop_parts(|| (std::mem::take(&mut self.values), self.dynamic.take()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Int, Ip, to_values};

    fn panic_message(f: impl FnOnce() + std::panic::UnwindSafe) -> String {
        let err = std::panic::catch_unwind(f).expect_err("no panic");
        err.downcast_ref::<String>()
            .cloned()
            .or_else(|| err.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap()
    }

    // Ported from union_test.go.

    #[test]
    fn new_union_verify_panics() {
        let sctx = Context::new();
        let int_vec: Any = Int::new(Type::INT64, vec![]).into();
        let utyp = sctx.must_lookup_type_union(&[Type::INT64, Type::STRING]);
        for from_rle in [false, true] {
            let new = |vals: Vec<Any>| {
                let utyp = utyp.clone();
                move || {
                    if from_rle {
                        let _ = Union::from_rle(utyp, vec![], vals);
                    } else {
                        Union::new(utyp, vec![], vals);
                    }
                }
            };
            assert_eq!(
                panic_message(new(vec![int_vec.clone()])),
                "NewUnion: must have one vector for each type"
            );
            assert_eq!(
                panic_message(new(vec![int_vec.clone(), int_vec.clone()])),
                "NewUnion: multiple vectors with the same type int64"
            );
            let ip_vec: Any = Ip::new(vec![]).into();
            assert_eq!(
                panic_message(new(vec![int_vec.clone(), ip_vec])),
                "NewUnion: type ip not a member of union int64|string"
            );
        }
    }

    #[test]
    fn union_all_zeros_tags_rle() {
        let utyp = Context::new().must_lookup_type_union(&[Type::INT64, Type::NULL]);
        let u = Union::from_rle(
            utyp,
            vec![],
            vec![
                Int::new(Type::INT64, vec![1, 2]).into(),
                Empty::new(Type::NULL).into(),
            ],
        )
        .unwrap();
        assert!(u.tags_rle().is_empty());
    }

    // Not in Go.

    #[test]
    fn tags_from_rle_malformed_runs() {
        // Go writes tags slot by slot, so zero-length none runs never
        // index past n even when a values run overshoots it.
        assert_eq!(tags_from_rle(&[0, 5, 0], 3).unwrap(), (vec![0, 0, 0], 0));
        assert_eq!(
            tags_from_rle(&[0, 3, 0, 9, 0], 3).unwrap(),
            (vec![0, 0, 0], 0)
        );
        assert_eq!(tags_from_rle(&[1, 1, 1], 3).unwrap(), (vec![1, 0, 1], 2));
        // A nonzero none run past n is an error (Go panics).
        for runs in [&[0, 5, 1][..], &[4], &[2, 1, 1], &[u32::MAX, 0, u32::MAX]] {
            let err = tags_from_rle(runs, 3).unwrap_err();
            assert_eq!(
                err.to_string(),
                "malformed BSUP: run-length encoded tags run past 3 tags",
                "{runs:?}"
            );
        }
        // And so is a union or option built from such runs.
        let utyp = Context::new().must_lookup_type_union(&[Type::INT64, Type::NULL]);
        let vecs: Vec<Any> = vec![
            Int::new(Type::INT64, vec![1, 2]).into(),
            Empty::new(Type::NULL).into(),
        ];
        assert!(Union::from_rle(utyp.clone(), vec![3], vecs.clone()).is_err());
        assert!(Union::from_rle(utyp, vec![0, 2], vecs).is_ok());
        let sctx = Context::new();
        let some: Any = Int::new(Type::INT64, vec![1]).into();
        assert!(crate::OptionVec::from_rle(&sctx, some.clone(), 2, &[3]).is_err());
        assert!(crate::OptionVec::from_rle(&sctx, some, 2, &[1]).is_ok());
        // none_rle fails on runs past its length, even when they're within
        // the length of its vector plus the missings.
        let five: Any = Int::new(Type::INT64, vec![1, 2, 3, 4, 5]).into();
        let Err(err) = Union::none_rle(&sctx, five.clone(), 3, &[0, 2, 2]) else {
            panic!("runs past length")
        };
        assert_eq!(
            err.to_string(),
            "malformed BSUP: run-length encoded tags run past 3 tags"
        );
        assert!(Union::none_rle(&sctx, five, 7, &[0, 2, 2]).is_ok());
    }

    #[test]
    fn rle_round_trip() {
        // Each case is a sequence of tags of a union of two types.
        let cases: &[&[u32]] = &[
            &[],
            &[0],
            &[1],
            &[0, 0, 0],
            &[1, 1],
            &[1, 0, 0, 1, 1, 0],
            &[0, 1, 0, 1, 0],
            &[0, 0, 1],
            &[1, 1, 0],
        ];
        for &tags in cases {
            let mut rle = Rle::new();
            for (k, &t) in tags.iter().enumerate() {
                if t == 0 {
                    rle.touch(k as u32);
                }
            }
            let runs = rle.end(tags.len() as u32);
            let (decoded, ones) = tags_from_rle(&runs, tags.len() as u32).unwrap();
            assert_eq!(decoded, tags, "runs {runs:?}");
            assert_eq!(ones as usize, tags.iter().filter(|&&t| t == 1).count());
            assert_eq!(missing_length(&runs), ones);
        }
        let mut rle = Rle::new();
        rle.touch(2);
        rle.touch(3);
        rle.touch(6);
        assert_eq!(rle.end(8), vec![2, 2, 2, 1, 1]);
    }

    #[test]
    fn union_from_rle_serializes() {
        let sctx = Context::new();
        let utyp = sctx.must_lookup_type_union(&[Type::INT64, Type::MISSING]);
        // Tags 1 0 0 1 0: runs of 1 missing, 2 values, 1 missing, 1 value.
        let u = Union::from_rle(
            utyp.clone(),
            vec![1, 2, 1, 1],
            vec![
                Int::new(Type::INT64, vec![7, 8, 9]).into(),
                Missing::new(2).into(),
            ],
        )
        .unwrap();
        assert_eq!(u.len(), 5);
        assert_eq!(u.tags(), &[1, 0, 0, 1, 0]);
        assert_eq!(u.tags_rle(), vec![1, 2, 1, 1]);
        let got: Vec<String> = to_values(&Any::Union(Arc::new(u)))
            .unwrap()
            .iter()
            .map(superdb::sup::format_value)
            .collect();
        assert_eq!(
            got,
            [
                "missing::(int64|missing)",
                "7::(int64|missing)",
                "8::(int64|missing)",
                "missing::(int64|missing)",
                "9::(int64|missing)"
            ]
        );
    }
}

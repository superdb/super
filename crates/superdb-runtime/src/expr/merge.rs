//! Merging the vectors of a dynamic that have the same type (Go's
//! `vector/vbuild/merge.go`), which is in `superdb_vector` since the BSUP
//! loader uses it too.  The tests check it against the merge it replaced,
//! which serialized each value and rebuilt the vector from the bodies.

pub use superdb_vector::{merge, merge_same_types};

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use superdb_vector::scode::Builder;
    use superdb_vector::types::Context;
    use superdb_vector::{Any, Dynamic, value_at};

    /// A vector of the SUP values `vals`.
    pub(crate) fn vec_of(sctx: &Context, vals: &[&str]) -> Any {
        let vals: Vec<superdb::Value> = vals
            .iter()
            .map(|v| superdb::sup::parse_value(sctx, v).unwrap())
            .collect();
        superdb_vector::from_values(sctx, &vals).unwrap()
    }

    /// The SUP text of the values of `vec`.
    pub(crate) fn sups(vec: &Any) -> Vec<String> {
        (0..vec.len())
            .map(|i| superdb::sup::format_value(&superdb_vector::to_value(vec, i).unwrap()))
            .collect()
    }

    /// The SUP text of the types of the values of `vec`.
    pub(crate) fn types(vec: &Any) -> Vec<String> {
        let mut b = Builder::new();
        (0..vec.len())
            .map(|i| value_at(&mut b, vec, i).0.to_string())
            .collect()
    }

    #[test]
    fn merges_same_types() {
        let sctx = Context::new();
        let a = vec_of(&sctx, &["1", "2"]);
        let b = vec_of(&sctx, &["\"x\""]);
        let c = vec_of(&sctx, &["3"]);
        let d: Any = Dynamic::new(vec![0, 1, 2, 0], vec![a, b, c]).into();
        let out = merge_same_types(&d);
        let Any::Dynamic(od) = &out else {
            panic!("not a dynamic")
        };
        assert_eq!(od.values.len(), 2);
        assert_eq!(sups(&out), ["1", "\"x\"", "3", "2"]);
        // All of one type.
        let a = vec_of(&sctx, &["1", "2"]);
        let c = vec_of(&sctx, &["3"]);
        let d: Any = Dynamic::new(vec![1, 0, 0], vec![a, c]).into();
        let out = merge_same_types(&d);
        assert!(!matches!(out, Any::Dynamic(_)));
        assert_eq!(sups(&out), ["3", "1", "2"]);
    }

    #[test]
    fn distinct_types_unchanged() {
        let sctx = Context::new();
        let a = vec_of(&sctx, &["1"]);
        let b = vec_of(&sctx, &["\"x\""]);
        let d: Any = Dynamic::new(vec![1, 0], vec![a, b]).into();
        let out = merge_same_types(&d);
        assert!(matches!(out, Any::Dynamic(_)));
        assert_eq!(sups(&out), ["\"x\"", "1"]);
    }

    /// The merge `merge` replaced: each value serialized and the vector
    /// rebuilt from the bodies (the differential test's oracle).
    fn merge_by_value(sctx: &Context, tags: &[u32], vecs: &[Any]) -> Any {
        let typ = vecs[0].typ();
        let mut b = superdb_vector::new_value_builder(&typ);
        let mut sb = Builder::new();
        let mut base = Vec::with_capacity(vecs.len());
        let mut k = 0u32;
        for vec in vecs {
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
        superdb_vector::pick(&out, &index)
    }

    /// The values of `vec` with their types (Debug shows them).
    fn show(vec: &Any) -> Vec<String> {
        superdb_vector::to_values(vec)
            .unwrap()
            .iter()
            .map(|v| format!("{v:?}"))
            .collect()
    }

    #[test]
    fn merge_same_as_by_value() {
        // Random Dynamics whose vectors (views, dicts, consts, records of
        // them, ...) often share a type, of every kind of value.
        use crate::vhash::tests::{Rng, gen_vec, key_types};
        let sctx = Context::new();
        let all = key_types(&sctx);
        let mut rng = Rng(0x853c49e6748fea9b);
        for case in 0..superdb_testutil::scaled(2000, 20000) {
            // A few types, so they repeat.
            let types: Vec<_> = (0..rng.below(2) + 1)
                .map(|_| rng.pick(&all).clone())
                .collect();
            let k = rng.below(4) + 2;
            let lens: Vec<usize> = (0..k).map(|_| rng.below(6) + 1).collect();
            let vecs: Vec<Any> = lens
                .iter()
                .map(|&n| {
                    let t = rng.pick(&types).clone();
                    gen_vec(&mut rng, &sctx, &t, n, 0)
                })
                .collect();
            // Tags that take each vector's values in a random interleaving.
            let mut left = lens.clone();
            let mut tags = Vec::new();
            while left.iter().any(|&n| n > 0) {
                let t = rng.below(k);
                if left[t] > 0 {
                    left[t] -= 1;
                    tags.push(t as u32);
                }
            }
            let d: Any = Dynamic::new(tags.clone(), vecs.clone()).into();
            let got = merge_same_types(&d);
            // The oracle: each type's vectors merged by value.
            let mut want = Vec::new();
            let mut merged: Vec<(superdb_vector::types::Type, Any)> = Vec::new();
            for typ in vecs.iter().map(Any::typ) {
                if merged.iter().any(|(t, _)| *t == typ) {
                    continue;
                }
                let members: Vec<usize> = (0..k).filter(|&i| vecs[i].typ() == typ).collect();
                let sub: Vec<u32> = tags
                    .iter()
                    .filter_map(|&t| members.iter().position(|&m| m == t as usize))
                    .map(|i| i as u32)
                    .collect();
                let mv: Vec<Any> = members.iter().map(|&m| vecs[m].clone()).collect();
                merged.push((typ, merge_by_value(&sctx, &sub, &mv)));
            }
            let mut slots = vec![0u32; merged.len()];
            for &t in &tags {
                let typ = vecs[t as usize].typ();
                let i = merged.iter().position(|(mt, _)| *mt == typ).unwrap();
                want.extend(show(&superdb_vector::pick(&merged[i].1, &[slots[i]])));
                slots[i] += 1;
            }
            assert_eq!(show(&got), want, "case {case}");
            // One vector of each type.
            match &got {
                Any::Dynamic(od) => assert_eq!(od.values.len(), merged.len(), "case {case}"),
                _ => assert_eq!(merged.len(), 1, "case {case}"),
            }
        }
    }
}

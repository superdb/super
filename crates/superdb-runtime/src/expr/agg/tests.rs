//! Differential tests of collect, array_agg and distinct, which build
//! their arrays with vectors as Go does, against the code that built
//! them value by value ([`super::oracle`]), on random mixed-type inputs
//! with dict, const and view vectors, unions, named types, errors,
//! missing and none values.

use std::sync::Arc;

use superdb_vector::types::{Context as Sctx, Type, TypeView};
use superdb_vector::{Any, Dynamic, pick, to_values};

use super::collect::Collect;
use super::distinct::Distinct;
use super::oracle::OldCollect;
use super::{AggFunc, BoxAgg};
use crate::context::Context;
use crate::vhash::tests::{Rng, gen_vec, key_types};

/// The value types of the inputs: the hash table test's key types (every
/// kind of value) and unions with missing, named unions and unions of
/// them.
fn types(sctx: &Sctx) -> Vec<Type> {
    let mut types = key_types(sctx);
    let named_union = sctx
        .lookup_type_named(
            "nu",
            &sctx
                .lookup_type_union(&[Type::INT64, Type::STRING])
                .unwrap(),
        )
        .unwrap();
    types.extend([
        sctx.lookup_type_union(&[Type::INT64, Type::MISSING])
            .unwrap(),
        sctx.lookup_type_union(&[Type::STRING, Type::MISSING, Type::NONE])
            .unwrap(),
        named_union.clone(),
        sctx.lookup_type_union(&[named_union, Type::FLOAT64])
            .unwrap(),
        sctx.lookup_type_named(
            "num",
            &sctx
                .lookup_type_union(&[Type::INT64, Type::MISSING])
                .unwrap(),
        )
        .unwrap(),
        sctx.lookup_type_array(
            &sctx
                .lookup_type_union(&[Type::INT64, Type::STRING])
                .unwrap(),
        ),
    ]);
    types
}

/// A random batch of `n` values: a vector of one type, or a Dynamic of
/// vectors of a few types (sometimes the same type twice), whose
/// vectors may be views, dicts and consts.
fn gen_batch(rng: &mut Rng, sctx: &Sctx, types: &[Type], n: usize) -> Any {
    if n == 0 || rng.below(4) == 0 {
        let t = rng_pick(rng, types).clone();
        return gen_vec(rng, sctx, &t, n, 0);
    }
    let k = rng.below(3) + 1;
    let picks: Vec<Type> = (0..k).map(|_| rng_pick(rng, types).clone()).collect();
    let raw: Vec<usize> = (0..n).map(|_| rng.below(k)).collect();
    // Number the tags that are used in order.
    let mut map = vec![usize::MAX; k];
    let mut used = Vec::new();
    let tags: Vec<u32> = raw
        .iter()
        .map(|&t| {
            if map[t] == usize::MAX {
                map[t] = used.len();
                used.push(t);
            }
            map[t] as u32
        })
        .collect();
    let vecs: Vec<Any> = used
        .iter()
        .enumerate()
        .map(|(i, &t)| {
            let count = tags.iter().filter(|&&x| x as usize == i).count();
            gen_vec(rng, sctx, &picks[t], count, 0)
        })
        .collect();
    let d: Any = Dynamic::new(tags, vecs).into();
    if rng.below(3) == 0 {
        // The dynamic in another order (a pick of it, which is a dynamic).
        let mut index: Vec<u32> = (0..n as u32).collect();
        for i in (1..index.len()).rev() {
            index.swap(i, rng.below(i + 1));
        }
        return pick(&d, &index);
    }
    d
}

fn rng_pick<'a, T>(rng: &mut Rng, items: &'a [T]) -> &'a T {
    rng.pick(items)
}

/// The values of `vec` as text (Debug shows their types).
fn show(vec: &Any) -> Vec<String> {
    to_values(vec)
        .unwrap()
        .iter()
        .map(|v| format!("{v:?}"))
        .collect()
}

/// A sequence of batches with their groups, and the final group count.
type Batches = (Vec<(u32, Vec<u32>, Any)>, u32);

fn gen_batches(rng: &mut Rng, sctx: &Sctx, types: &[Type]) -> Batches {
    let mut n = 0;
    let mut out = Vec::new();
    for _ in 0..rng.below(4) + 1 {
        // The number of groups grows as batches arrive, as an aggregate's.
        n += rng.below(5) as u32 + 1;
        let len = rng.below(12);
        let groups: Vec<u32> = (0..len).map(|_| rng.below(n as usize) as u32).collect();
        out.push((n, groups, gen_batch(rng, sctx, types, len)));
    }
    // Sometimes a group that no batch has values for.
    let n = n + rng.below(2) as u32;
    (out, n)
}

fn feed(f: &mut dyn AggFunc, batches: &Batches) {
    for (n, groups, vec) in &batches.0 {
        f.resize(*n);
        f.consume(groups, vec);
    }
    f.resize(batches.1);
}

/// The result of `f` over `batches`, and its result as a partial fed to a
/// fresh function (`g`) with the groups permuted.
fn results(
    rctx: &Arc<Context>,
    new: &dyn Fn() -> BoxAgg,
    batches: &Batches,
    as_partial: bool,
) -> (Vec<String>, Vec<String>) {
    let mut f = new();
    feed(f.as_mut(), batches);
    let result = show(&f.result(rctx));
    let mut f = new();
    feed(f.as_mut(), batches);
    let partial = f.result_as_partial(rctx);
    let n = batches.1;
    // Merge the partial's groups pairwise into half as many groups.
    let groups: Vec<u32> = (0..n).map(|g| g / 2).collect();
    let mut g = new();
    g.resize(n.div_ceil(2));
    let merged = if as_partial {
        // The aggregate operator rips a Dynamic of partials by type.
        match &partial {
            Any::Dynamic(d) => {
                for (tag, slots) in d.reverse_tag_map().iter().enumerate() {
                    let groups: Vec<u32> = slots.iter().map(|&s| groups[s as usize]).collect();
                    g.consume_as_partial(&groups, &d.values[tag]).unwrap();
                }
            }
            _ => g.consume_as_partial(&groups, &partial).unwrap(),
        }
        show(&g.result(rctx))
    } else {
        Vec::new()
    };
    let mut out = show(&partial);
    out.extend(merged);
    (result, out)
}

#[test]
fn collect_same_as_by_value() {
    let rctx = Context::new(superdb::Context::new());
    let sctx = rctx.sctx.clone();
    let types = types(&sctx);
    let mut rng = Rng(0x9e3779b97f4a7c15);
    let cases = superdb_testutil::scaled(400, 5000);
    for case in 0..cases {
        let batches = gen_batches(&mut rng, &sctx, &types);
        for null_if_empty in [false, true] {
            let r = rctx.clone();
            let new = move || -> BoxAgg { Box::new(Collect::new(&r, null_if_empty)) };
            let r = rctx.clone();
            let old = move || -> BoxAgg { Box::new(OldCollect::new(&r, null_if_empty)) };
            let got = results(&rctx, &new, &batches, true);
            let want = results(&rctx, &old, &batches, true);
            assert_eq!(got, want, "case {case} null_if_empty {null_if_empty}");
        }
    }
}

#[test]
fn distinct_same_as_by_value() {
    let rctx = Context::new(superdb::Context::new());
    let sctx = rctx.sctx.clone();
    // Distinct takes an option vector apart with Go's UnderOption, which
    // doesn't see through a dict or a const of options (as in Go), so
    // options are left to the fields of records here.
    let types: Vec<Type> = types(&sctx)
        .into_iter()
        .filter(|t| !matches!(superdb_vector::types::view(t.under()), TypeView::Option(_)))
        .collect();
    let mut rng = Rng(0x2545f4914f6cdd1d);
    let cases = superdb_testutil::scaled(400, 5000);
    for case in 0..cases {
        let batches = gen_batches(&mut rng, &sctx, &types);
        // collect(distinct x): the result goes through collect.
        let r = rctx.clone();
        let new =
            move || -> BoxAgg { Box::new(Distinct::new(&r, Box::new(Collect::new(&r, false)))) };
        let r = rctx.clone();
        let old =
            move || -> BoxAgg { Box::new(Distinct::new(&r, Box::new(OldCollect::new(&r, false)))) };
        let got = results(&rctx, &new, &batches, false);
        let want = results(&rctx, &old, &batches, false);
        assert_eq!(got.0, want.0, "case {case}: result");
        // The partial, which distinct builds itself.
        let mut d = Distinct::new(&rctx, Box::new(Collect::new(&rctx, false)));
        feed(&mut d, &batches);
        let got = show(&d.result_as_partial(&rctx));
        let mut d = Distinct::new(&rctx, Box::new(Collect::new(&rctx, false)));
        feed(&mut d, &batches);
        let want = show(&d.result_as_partial_by_value(&rctx));
        assert_eq!(got, want, "case {case}: partial");
    }
}

/// Min and max of strings in a constant in a view or another constant, as an
/// error for every value of a constant column gives.
#[test]
fn min_max_of_nested_constants() {
    use superdb_vector::{BytesTable, Const, Dict, StringVec, View};
    let mut table = BytesTable::new_empty(2);
    table.append(b"a");
    table.append(b"b");
    let strings: Any = StringVec::new(table).into();
    let b: Any = Const::new(pick(&strings, &[1]), 3).into();
    let rctx = Context::new(superdb::Context::new());
    for vec in [
        View::new(b.clone(), vec![2, 0]).into(),
        Const::new(b.clone(), 2).into(),
        View::new(View::new(strings.clone(), vec![1, 0]).into(), vec![0, 0]).into(),
        Dict::new(
            View::new(strings.clone(), vec![1, 1]).into(),
            vec![0, 1],
            vec![1, 1],
        )
        .into(),
    ] {
        let vec: Any = vec;
        for all in [false, true] {
            let mut f = super::minmax::MinMax::new(-1);
            f.resize(2);
            if all {
                f.consume_all(1, &vec);
            } else {
                f.consume(&[1, 1], &vec);
            }
            assert_eq!(
                show(&f.result(&rctx)),
                ["Null", "String(\"b\")"],
                "all={all}"
            );
        }
    }
}

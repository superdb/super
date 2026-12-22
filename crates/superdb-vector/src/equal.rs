//! Comparing the values of vectors for equality as Go's `super.Value.Equal`
//! does: two values are equal if they have the same type and the same
//! body, so, e.g., `1` and `1::(int64|null)` differ, and so do `0.` and
//! `-0.`.  The values are compared a vector at a time, by the vectors of
//! their types (the fields of records, the elements of arrays, the
//! members of unions and so on), not row by row.

use std::collections::HashMap;

use crate::scode::Builder;
use crate::{Any, value_at};

/// For each `k`, whether the value at slot `ai[k]` of `a` equals the value
/// at slot `bi[k]` of `b` (see the module comment).  `ai` and `bi` have
/// the same length.
pub fn equal_values(a: &Any, ai: &[u32], b: &Any, bi: &[u32]) -> Vec<bool> {
    assert_eq!(
        ai.len(),
        bi.len(),
        "equal_values: slots of different lengths"
    );
    let mut out = vec![true; ai.len()];
    let pos = (0..ai.len() as u32).collect();
    crate::stack::grow(|| eq(a, ai.to_vec(), b, bi.to_vec(), pos, &mut out));
    out
}

/// Pairs of slots of two vectors to compare, and the position in the
/// result of each pair.
struct Pairs {
    a: Vec<u32>,
    b: Vec<u32>,
    pos: Vec<u32>,
}

/// Clears `out[pos[k]]` for each `k` whose values of `a` and `b` differ.
fn eq(a: &Any, ai: Vec<u32>, b: &Any, bi: Vec<u32>, pos: Vec<u32>, out: &mut [bool]) {
    if pos.is_empty() {
        return;
    }
    let (a, ai) = unwrap(a, ai);
    let (b, bi) = unwrap(b, bi);
    if matches!(a, Any::Dynamic(_)) || matches!(b, Any::Dynamic(_)) {
        // Compare the pairs whose vectors are the same, a pair of vectors
        // at a time.
        let (ap, bp) = (parts(a, &ai), parts(b, &bi));
        let mut groups: HashMap<(u32, u32), Pairs> = HashMap::new();
        let mut order = Vec::new();
        for k in 0..pos.len() {
            let key = (ap.0[k], bp.0[k]);
            let g = groups.entry(key).or_insert_with(|| {
                order.push(key);
                Pairs {
                    a: Vec::new(),
                    b: Vec::new(),
                    pos: Vec::new(),
                }
            });
            g.a.push(ap.1[k]);
            g.b.push(bp.1[k]);
            g.pos.push(pos[k]);
        }
        for key in order {
            let g = groups.remove(&key).expect("group");
            eq(part(a, key.0), g.a, part(b, key.1), g.b, g.pos, out);
        }
        return;
    }
    if a.typ() != b.typ() {
        for &p in &pos {
            out[p as usize] = false;
        }
        return;
    }
    let mut clear = |k: usize| out[pos[k] as usize] = false;
    macro_rules! values {
        ($x:expr, $y:expr) => {
            for k in 0..pos.len() {
                if $x[ai[k] as usize] != $y[bi[k] as usize] {
                    clear(k);
                }
            }
        };
    }
    match (a, b) {
        (Any::Int(x), Any::Int(y)) => values!(x.values, y.values),
        (Any::Uint(x), Any::Uint(y)) => values!(x.values, y.values),
        (Any::Enum(x), Any::Enum(y)) => values!(x.uint.values, y.uint.values),
        (Any::Float(x), Any::Float(y)) => {
            for k in 0..pos.len() {
                let (u, v) = (x.values[ai[k] as usize], y.values[bi[k] as usize]);
                if u.to_bits() != v.to_bits() {
                    clear(k);
                }
            }
        }
        (Any::Bool(x), Any::Bool(y)) => {
            for k in 0..pos.len() {
                if x.bits.is_set(ai[k]) != y.bits.is_set(bi[k]) {
                    clear(k);
                }
            }
        }
        (Any::Bytes(x), Any::Bytes(y)) => {
            for k in 0..pos.len() {
                if x.table.bytes(ai[k]) != y.table.bytes(bi[k]) {
                    clear(k);
                }
            }
        }
        (Any::String(x), Any::String(y)) => {
            for k in 0..pos.len() {
                if x.table.bytes(ai[k]) != y.table.bytes(bi[k]) {
                    clear(k);
                }
            }
        }
        (Any::Ip(x), Any::Ip(y)) => values!(x.values, y.values),
        (Any::Net(x), Any::Net(y)) => values!(x.values, y.values),
        (Any::Uuid(x), Any::Uuid(y)) => values!(x.values, y.values),
        (Any::TypeValue(x), Any::TypeValue(y)) => {
            for k in 0..pos.len() {
                if x.value(ai[k]) != y.value(bi[k]) {
                    clear(k);
                }
            }
        }
        (Any::Null(_), Any::Null(_))
        | (Any::Missing(_), Any::Missing(_))
        | (Any::None(_), Any::None(_))
        | (Any::Empty(_), Any::Empty(_))
        | (Any::TypeOnly(_), Any::TypeOnly(_)) => {}
        (Any::Record(x), Any::Record(y)) => {
            let (mut ai, mut bi, mut pos) = (ai, bi, pos);
            for (fa, fb) in x.fields.iter().zip(&y.fields) {
                // Only the pairs still equal.
                let keep: Vec<bool> = pos.iter().map(|&p| out[p as usize]).collect();
                retain(&mut ai, &keep);
                retain(&mut bi, &keep);
                retain(&mut pos, &keep);
                eq(fa, ai.clone(), fb, bi.clone(), pos.clone(), out);
            }
        }
        (Any::Array(x), Any::Array(y)) => {
            lists(&x.offsets, &y.offsets, &ai, &bi, &pos, out, |p, out| {
                eq(&x.values, p.a, &y.values, p.b, p.pos, out);
            });
        }
        (Any::Set(x), Any::Set(y)) => {
            lists(&x.offsets, &y.offsets, &ai, &bi, &pos, out, |p, out| {
                eq(&x.values, p.a, &y.values, p.b, p.pos, out);
            });
        }
        (Any::Map(x), Any::Map(y)) => {
            lists(&x.offsets, &y.offsets, &ai, &bi, &pos, out, |p, out| {
                eq(
                    &x.keys,
                    p.a.clone(),
                    &y.keys,
                    p.b.clone(),
                    p.pos.clone(),
                    out,
                );
                eq(&x.values, p.a, &y.values, p.b, p.pos, out);
            });
        }
        // The member of a union is compared with the vectors of its
        // values, which are in the union's Dynamic.
        (Any::Union(x), Any::Union(y)) => {
            let (dx, dy) = (
                Any::Dynamic(x.dynamic().clone()),
                Any::Dynamic(y.dynamic().clone()),
            );
            eq(&dx, ai, &dy, bi, pos, out);
        }
        // An option's vector is of its somes, its nones, or a Dynamic of
        // both.
        (Any::Option(x), Any::Option(y)) => eq(&x.any, ai, &y.any, bi, pos, out),
        (Any::Named(x), Any::Named(y)) => eq(&x.any, ai, &y.any, bi, pos, out),
        (Any::Error(x), Any::Error(y)) => eq(&x.vals, ai, &y.vals, bi, pos, out),
        // Others (super values) compare by their bodies.
        _ => {
            let (mut ba, mut bb) = (Builder::new(), Builder::new());
            for k in 0..pos.len() {
                let (_, va) = value_at(&mut ba, a, ai[k]);
                let (_, vb) = value_at(&mut bb, b, bi[k]);
                if va != vb {
                    clear(k);
                }
            }
        }
    }
}

/// `vec` without the views, constants, dicts and no-rip wrappers over it,
/// and `slots` as the slots of what's under them.
fn unwrap(vec: &Any, mut slots: Vec<u32>) -> (&Any, Vec<u32>) {
    let mut vec = vec;
    loop {
        match vec {
            Any::View(v) => {
                for s in &mut slots {
                    *s = v.index[*s as usize];
                }
                vec = &v.any;
            }
            Any::Dict(d) => {
                for s in &mut slots {
                    *s = u32::from(d.index[*s as usize]);
                }
                vec = &d.any;
            }
            Any::Const(c) => {
                slots.fill(0);
                vec = &c.any;
            }
            Any::NoRip(r) => vec = &r.any,
            _ => return (vec, slots),
        }
    }
}

/// The vector (tag) of a Dynamic each slot is in and the slot in it, or
/// tag 0 and the slots for any other vector.
fn parts(vec: &Any, slots: &[u32]) -> (Vec<u32>, Vec<u32>) {
    match vec {
        Any::Dynamic(d) => {
            let forward = d.forward_tag_map();
            slots
                .iter()
                .map(|&s| (d.tags[s as usize], forward[s as usize]))
                .unzip()
        }
        _ => (vec![0; slots.len()], slots.to_vec()),
    }
}

/// The vector of tag `tag` of a Dynamic, or any other vector.
fn part(vec: &Any, tag: u32) -> &Any {
    match vec {
        Any::Dynamic(d) => &d.values[tag as usize],
        _ => vec,
    }
}

/// Keeps the elements of `v` whose `keep` is true.
fn retain(v: &mut Vec<u32>, keep: &[bool]) {
    let mut k = 0;
    v.retain(|_| {
        k += 1;
        keep[k - 1]
    });
}

/// Compares lists (arrays, sets and maps) with offsets `ao` and `bo`:
/// those of different lengths differ, and `elems` compares the elements
/// of the others, each pair at the position of its lists.
fn lists(
    ao: &[u32],
    bo: &[u32],
    ai: &[u32],
    bi: &[u32],
    pos: &[u32],
    out: &mut [bool],
    elems: impl FnOnce(Pairs, &mut [bool]),
) {
    let mut p = Pairs {
        a: Vec::new(),
        b: Vec::new(),
        pos: Vec::new(),
    };
    for k in 0..pos.len() {
        let (i, j) = (ai[k] as usize, bi[k] as usize);
        let (a0, a1, b0) = (ao[i], ao[i + 1], bo[j]);
        if a1 - a0 != bo[j + 1] - b0 {
            out[pos[k] as usize] = false;
            continue;
        }
        p.a.extend(a0..a1);
        p.b.extend(b0..b0 + (a1 - a0));
        p.pos
            .extend(std::iter::repeat_n(pos[k], (a1 - a0) as usize));
    }
    elems(p, out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{View, from_values, pick};

    /// Values of many types, with pairs that differ only in type (1 and
    /// 1::(int64|null)), in body (-0. and 0., NaN bits), or deep inside.
    const VALUES: &[&str] = &[
        "1",
        "1",
        "2",
        "1::(int64|null)",
        "1::(int64|string)",
        "\"1\"::(int64|string)",
        "1::uint8",
        "1.",
        "-0.",
        "0.",
        "NaN",
        "\"a\"",
        "\"a\"",
        "\"\"",
        "0x01",
        "true",
        "false",
        "null",
        "null::(int64|null)",
        "1.2.3.4",
        "10.0.0.0/8",
        "1s",
        "<int64>",
        "<string>",
        "{a:1,b:\"x\"}",
        "{a:1,b:\"x\"}",
        "{a:1,b:\"y\"}",
        "{a:1.,b:\"x\"}",
        "{b:\"x\",a:1}",
        "[1,2]",
        "[1,2]",
        "[1]",
        "[2,1]",
        "[1,\"a\"]",
        "[[1],[2,3]]",
        "[[1],[2,4]]",
        "set[1,2]",
        "map{1:\"a\"}",
        "map{1:\"b\"}",
        "error(\"x\")",
        "error(\"x\")",
        "error(1)",
        "\"a\"::enum(a,b)",
        "\"b\"::enum(a,b)",
        "00000000-0000-0000-0000-000000000001",
        "{x:[{y:1::(int64|null)}]}",
        "{x:[{y:null::(int64|null)}]}",
    ];

    #[test]
    fn equal_values_is_type_and_body_equality() {
        let sctx = superdb::Context::new();
        let mut values = Vec::new();
        for s in VALUES {
            let v = superdb::sup::Reader::new(&sctx, s.as_bytes())
                .next()
                .unwrap()
                .unwrap();
            values.push(v);
        }
        // A NaN with other bits.
        values.push(superdb::Value::Float64(f64::from_bits(
            0x7ff8_0000_0000_0002,
        )));
        let vec = from_values(&sctx, &values).unwrap();
        let n = vec.len();
        let (mut ai, mut bi) = (Vec::new(), Vec::new());
        for i in 0..n {
            for j in 0..n {
                ai.push(i);
                bi.push(j);
            }
        }
        let want: Vec<bool> = {
            let (mut ba, mut bb) = (Builder::new(), Builder::new());
            ai.iter()
                .zip(&bi)
                .map(|(&i, &j)| {
                    let (ta, va) = value_at(&mut ba, &vec, i);
                    let (tb, vb) = value_at(&mut bb, &vec, j);
                    ta == tb && va == vb
                })
                .collect()
        };
        assert_eq!(equal_values(&vec, &ai, &vec, &bi), want);
        // The same through a view, comparing values of two vectors.
        let rev: Vec<u32> = (0..n).rev().collect();
        let view: Any = View::new(vec.clone(), rev.clone()).into();
        let vi: Vec<u32> = ai.iter().map(|&i| n - 1 - i).collect();
        assert_eq!(equal_values(&view, &vi, &vec, &bi), want);
        // And through picks of the vector, which push views down.
        let picked = pick(&vec, &rev);
        assert_eq!(
            equal_values(&picked, &vi, &pick(&vec, &(0..n).collect::<Vec<_>>()), &bi),
            want
        );
    }
}

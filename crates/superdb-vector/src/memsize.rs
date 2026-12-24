//! Estimates of the memory that vectors and values hold.

use std::mem::size_of;
use std::ops::Range;

use crate::{Any, Dynamic};

impl Any {
    /// An estimate of the bytes of memory `self` holds: the elements of
    /// its buffers and of those of the vectors in it.  It doesn't count a
    /// buffer's spare capacity, the vectors' own small structs, or type
    /// values' tables, and it counts a vector that is shared, in an `Arc`,
    /// each time it appears.  The BSUP reader uses it to bound the memory
    /// of the frames it has decoded ahead of the query.
    pub fn heap_size(&self) -> usize {
        fn vec<T>(v: &[T]) -> usize {
            size_of_val(v)
        }
        let mut size = 0;
        // A stack, not recursion, as vectors may nest deeply.
        let mut todo = vec![self];
        while let Some(any) = todo.pop() {
            size += match any {
                Any::Int(v) => vec(&v.values),
                Any::Uint(v) => vec(&v.values),
                Any::Float(v) => vec(&v.values),
                Any::Bool(v) => v.bits.heap_size(),
                Any::Bytes(v) => v.table.heap_size(),
                Any::String(v) => v.table.heap_size(),
                Any::Ip(v) => vec(&v.values),
                Any::Net(v) => vec(&v.values),
                Any::Uuid(v) => vec(&v.values),
                Any::TypeValue(v) => v.len() as usize * size_of::<u32>(),
                Any::Enum(v) => vec(&v.uint.values),
                Any::Null(_)
                | Any::Missing(_)
                | Any::None(_)
                | Any::Empty(_)
                | Any::TypeOnly(_) => 0,
                Any::Record(v) => {
                    todo.extend(&v.fields);
                    0
                }
                Any::Array(v) => {
                    todo.push(&v.values);
                    vec(&v.offsets)
                }
                Any::Set(v) => {
                    todo.push(&v.values);
                    vec(&v.offsets)
                }
                Any::Map(v) => {
                    todo.push(&v.keys);
                    todo.push(&v.values);
                    vec(&v.offsets)
                }
                Any::Union(v) => {
                    todo.extend(v.values());
                    v.len() as usize * size_of::<u32>()
                }
                Any::Dynamic(v) => {
                    todo.extend(&v.values);
                    vec(&v.tags)
                }
                Any::Error(v) => {
                    todo.push(&v.vals);
                    0
                }
                Any::Named(v) => {
                    todo.push(&v.any);
                    0
                }
                Any::Super(v) => {
                    todo.push(&v.values);
                    0
                }
                Any::Option(v) => {
                    todo.push(&v.any);
                    0
                }
                Any::Const(v) => {
                    todo.push(&v.any);
                    0
                }
                Any::Dict(v) => {
                    todo.push(&v.any);
                    vec(&v.index) + vec(&v.counts)
                }
                Any::View(v) => {
                    todo.push(&v.any);
                    vec(&v.index)
                }
                Any::NoRip(v) => {
                    todo.push(&v.any);
                    0
                }
                Any::Labeled(v) => {
                    todo.extend(&v.any);
                    0
                }
                Any::Control(v) => {
                    todo.push(&v.any);
                    0
                }
            };
        }
        size
    }
}

/// The bytes counted for a value of a type whose values are all small, and
/// for each value in addition to the values in it.
const SLOT: usize = 8;

impl Any {
    /// An estimate of the bytes that the values in `slots` would take if
    /// each were copied, wherever they are: a value that many slots of a
    /// view, constant or dictionary share counts for each of them.
    pub fn value_size(&self, slots: Range<u32>) -> usize {
        // Values may nest deeply.
        crate::stack::grow(|| self.value_size_of(slots))
    }

    fn value_size_of(&self, slots: Range<u32>) -> usize {
        if slots.is_empty() {
            return 0;
        }
        let n = slots.len();
        let (lo, hi) = (slots.start as usize, slots.end as usize);
        match self {
            Any::String(v) => SLOT * n + v.table.byte_count(slots),
            Any::Bytes(v) => SLOT * n + v.table.byte_count(slots),
            Any::Record(v) => {
                let fields = v.fields.iter().map(|f| f.value_size(slots.clone()));
                fields.sum::<usize>().max(SLOT * n)
            }
            Any::Array(v) => SLOT * n + v.values.value_size(v.offsets[lo]..v.offsets[hi]),
            Any::Set(v) => SLOT * n + v.values.value_size(v.offsets[lo]..v.offsets[hi]),
            Any::Map(v) => {
                let entries = v.offsets[lo]..v.offsets[hi];
                SLOT * n + v.keys.value_size(entries.clone()) + v.values.value_size(entries)
            }
            Any::Union(v) => dynamic_value_size(v.dynamic(), slots),
            Any::Dynamic(v) => dynamic_value_size(v, slots),
            Any::Error(v) => v.vals.value_size(slots),
            Any::Named(v) => v.any.value_size(slots),
            Any::Super(v) => v.values.value_size(slots),
            Any::Option(v) => v.any.value_size(slots),
            Any::NoRip(v) => v.any.value_size(slots),
            Any::Const(v) => n * v.any.value_size(0..1),
            Any::Dict(v) => match v.any.fixed_value_size() {
                Some(size) => n * size,
                None => {
                    let mut slots = v.index[lo..hi].iter().map(|&i| u32::from(i));
                    repeated_sizes(&v.any, &mut slots)
                        .map(|(size, count)| size * count)
                        .sum()
                }
            },
            Any::View(v) => match v.any.fixed_value_size() {
                Some(size) => n * size,
                None => view_size(&v.any, &v.index[lo..hi]),
            },
            _ => SLOT * n,
        }
    }

    /// [`Any::value_size`] for each slot.
    pub fn value_sizes(&self) -> Vec<usize> {
        let n = self.len();
        if let Some(size) = self.fixed_value_size() {
            return vec![size; n as usize];
        }
        let lists = |offsets: &[u32], values: &Any| -> Vec<usize> {
            let ends = offsets[..n as usize + 1].windows(2);
            match values.fixed_value_size() {
                Some(size) => ends.map(|w| SLOT + (w[1] - w[0]) as usize * size).collect(),
                None => ends.map(|w| SLOT + values.value_size(w[0]..w[1])).collect(),
            }
        };
        let shared = |any: &Any, slots: &mut dyn Iterator<Item = u32>| {
            let mut sizes = Vec::with_capacity(n as usize);
            for (size, count) in repeated_sizes(any, slots) {
                sizes.extend(std::iter::repeat_n(size, count));
            }
            sizes
        };
        crate::stack::grow(|| match self {
            Any::Record(v) => {
                let mut sizes = vec![0; n as usize];
                for f in &v.fields {
                    match f.fixed_value_size() {
                        Some(size) => sizes.iter_mut().for_each(|s| *s += size),
                        None => (sizes.iter_mut().zip(f.value_sizes())).for_each(|(s, f)| *s += f),
                    }
                }
                sizes
            }
            Any::Array(v) => lists(&v.offsets, &v.values),
            Any::Set(v) => lists(&v.offsets, &v.values),
            Any::Named(v) => v.any.value_sizes(),
            Any::Dict(v) => shared(&v.any, &mut v.index.iter().map(|&i| u32::from(i))),
            Any::View(v) => shared(&v.any, &mut v.index.iter().copied()),
            _ => (0..n).map(|slot| self.value_size(slot..slot + 1)).collect(),
        })
    }

    /// The [`Any::value_size`] of every slot if it's the same for all by
    /// the vector's structure.
    fn fixed_value_size(&self) -> Option<usize> {
        crate::stack::grow(|| match self {
            Any::String(_) | Any::Bytes(_) | Any::Array(_) | Any::Set(_) | Any::Map(_) => None,
            Any::Union(_) | Any::Dynamic(_) => None,
            Any::Record(v) => {
                let sizes = v.fields.iter().map(Any::fixed_value_size);
                Some(sizes.sum::<Option<usize>>()?.max(SLOT))
            }
            Any::Error(v) => v.vals.fixed_value_size(),
            Any::Named(v) => v.any.fixed_value_size(),
            Any::Super(v) => v.values.fixed_value_size(),
            Any::Option(v) => v.any.fixed_value_size(),
            Any::NoRip(v) => v.any.fixed_value_size(),
            Any::Const(v) => Some(v.any.value_size(0..1)),
            Any::Dict(v) => v.any.fixed_value_size(),
            Any::View(v) => v.any.fixed_value_size(),
            _ => Some(SLOT),
        })
    }
}

/// The size of the values of `any` at `index`, whose slots are often
/// adjacent, as in a view of part of a vector, or the same, as in one of a
/// value copied to all the elements of an array.
fn view_size(any: &Any, index: &[u32]) -> usize {
    let mut size = 0;
    let mut rest = index;
    while let Some((&slot, after)) = rest.split_first() {
        let same = after.iter().take_while(|&&i| i == slot).count();
        let adjacent = (after.iter().zip(slot + 1..))
            .take_while(|(i, want)| **i == *want)
            .count();
        size += any.value_size(slot..slot + 1 + adjacent as u32) * (same + 1);
        rest = &after[same.max(adjacent)..];
    }
    size
}

/// The size of the value of `any` at each of `slots`, and how many times in a
/// row the slot is repeated, as those of a value copied to all the elements
/// of an array are.
fn repeated_sizes<'a>(
    any: &'a Any,
    slots: &'a mut dyn Iterator<Item = u32>,
) -> impl Iterator<Item = (usize, usize)> + 'a {
    let mut slots = slots.peekable();
    std::iter::from_fn(move || {
        let slot = slots.next()?;
        let mut count = 1;
        while slots.next_if_eq(&slot).is_some() {
            count += 1;
        }
        Some((any.value_size(slot..slot + 1), count))
    })
}

fn dynamic_value_size(d: &Dynamic, slots: Range<u32>) -> usize {
    let n = slots.len();
    if n as u32 == d.len() {
        let sizes = d.values.iter().map(|v| v.value_size(0..v.len()));
        return SLOT * n + sizes.sum::<usize>();
    }
    let slots = slots.start as usize..slots.end as usize;
    let (tags, forward) = (&d.tags[slots.clone()], &d.forward_tag_map()[slots]);
    if let ([tag], [slot]) = (tags, forward) {
        return SLOT + d.values[*tag as usize].value_size(*slot..*slot + 1);
    }
    // The slots in each vector are adjacent.
    let mut ranges = vec![0..0; d.values.len()];
    for (&tag, &slot) in tags.iter().zip(forward) {
        let range = &mut ranges[tag as usize];
        if range.start == range.end {
            *range = slot..slot;
        }
        range.end = slot + 1;
    }
    let sizes = d.values.iter().zip(ranges).map(|(v, r)| v.value_size(r));
    SLOT * n + sizes.sum::<usize>()
}

#[cfg(test)]
mod tests {
    use superdb::Context;

    use super::*;
    use crate::{DynamicValueBuilder, pick};

    #[test]
    fn value_sizes_add_up() {
        let sctx = Context::new();
        let mut b = DynamicValueBuilder::new();
        for v in [
            "1",
            "\"abc\"",
            "{x:1,s:\"defg\"}",
            "{x:2,s:\"\"}",
            "[1,2,3]",
            "[]",
            "[1,\"a\",\"bcd\"]",
            "[\"b\",1]",
            "map{\"k\":[1,2]}",
            "{a:[{s:\"x\"},{s:\"yz\"}],e:error(\"bad\")}",
            "null",
            "\"hi\"",
        ] {
            b.write_value(&sctx, &superdb::sup::parse_value(&sctx, v).unwrap());
        }
        let all = b.build(&sctx);
        let Any::Dynamic(d) = &all else {
            panic!("not of mixed types");
        };
        let mut vecs = vec![all.clone(), pick(&all, &[3, 3, 3, 4, 5, 6, 2, 0])];
        for v in &d.values {
            let last = v.len() - 1;
            vecs.push(v.clone());
            vecs.push(pick(v, &[last, 0, 0]));
            vecs.push(pick(v, &(0..=last).chain(0..=last).collect::<Vec<_>>()));
        }
        for vec in &vecs {
            let sizes = vec.value_sizes();
            assert_eq!(sizes.len(), vec.len() as usize);
            for lo in 0..=vec.len() {
                for hi in lo..=vec.len() {
                    let want: usize = sizes[lo as usize..hi as usize].iter().sum();
                    assert_eq!(vec.value_size(lo..hi), want, "{lo}..{hi}");
                }
            }
        }
        // Shared values count each time.
        let copies = pick(&all, &[9; 5]);
        assert_eq!(copies.value_size(0..5), 5 * all.value_size(9..10));
    }
}

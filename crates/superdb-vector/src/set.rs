//! Vectors of sets.
//!
//! Go source: `vector/set.go`.

use crate::scode::{self, Builder};
use crate::types::Type;
use crate::{Any, pick};

/// A vector of sets of type `typ`: set `k` holds the values of `values` from
/// `offsets[k]` to `offsets[k+1]`.
#[derive(Clone)]
pub struct Set {
    /// The set type.
    pub typ: Type,
    /// The offsets of the sets, one more than the number of sets.
    pub offsets: Vec<u32>,
    /// The elements.
    pub values: Any,
}

impl Set {
    /// Go's `NewSet`.
    pub fn new(typ: Type, offsets: Vec<u32>, values: Any) -> Set {
        Set {
            typ,
            offsets,
            values,
        }
    }

    /// Returns the number of sets.
    pub fn len(&self) -> u32 {
        self.offsets.len() as u32 - 1
    }

    /// Returns true if there are no sets.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn serialize(&self, b: &mut Builder, slot: u32) {
        let (start, end) = (self.offsets[slot as usize], self.offsets[slot as usize + 1]);
        b.begin_container();
        for off in start..end {
            self.values.serialize(b, off);
        }
        b.transform_container(scode::normalize_set);
        b.end_container();
    }
}

/// Go's `NormalizeSet`: a set vector of type `typ` whose sets hold the
/// values of `vals` delimited by `offsets`, with each set's elements sorted
/// and de-duplicated as [`scode::normalize_set`] does for a set body.  The
/// result may share `offsets` and `vals`.
pub fn normalize_set(typ: Type, offsets: Vec<u32>, vals: Any) -> Set {
    #[derive(Clone, Copy)]
    struct Elem {
        key: u64,
        slot: u32,
        start: u32,
        end: u32,
    }
    // cmp orders elements as their tagged encodings order.  Comparing the
    // keys first avoids most comparisons of the encodings.
    let cmp = |buf: &[u8], x: &Elem, y: &Elem| {
        x.key.cmp(&y.key).then_with(|| {
            buf[x.start as usize..x.end as usize].cmp(&buf[y.start as usize..y.end as usize])
        })
    };
    let mut b = Builder::new();
    let mut elems: Vec<Elem> = Vec::new();
    let mut changed = false;
    let mut new_offsets = Vec::with_capacity(offsets.len());
    new_offsets.push(0);
    let mut index: Vec<u32> = Vec::with_capacity(vals.len() as usize);
    for w in offsets.windows(2) {
        let (lo, hi) = (w[0], w[1]);
        if hi - lo < 2 {
            index.extend(lo..hi);
            new_offsets.push(index.len() as u32);
            continue;
        }
        b.truncate();
        elems.clear();
        for slot in lo..hi {
            let start = b.bytes().len() as u32;
            vals.serialize(&mut b, slot);
            elems.push(Elem {
                key: 0,
                slot,
                start,
                end: b.bytes().len() as u32,
            });
        }
        let buf = b.bytes();
        for e in elems.iter_mut() {
            e.key = set_elem_key(&buf[e.start as usize..e.end as usize]);
        }
        let sorted = elems.windows(2).all(|w| cmp(buf, &w[0], &w[1]).is_lt());
        if sorted {
            index.extend(elems.iter().map(|e| e.slot));
        } else {
            changed = true;
            elems.sort_by(|x, y| cmp(buf, x, y));
            index.push(elems[0].slot);
            for k in 1..elems.len() {
                if cmp(buf, &elems[k - 1], &elems[k]).is_ne() {
                    index.push(elems[k].slot);
                }
            }
        }
        new_offsets.push(index.len() as u32);
    }
    if !changed {
        return Set::new(typ, offsets, vals);
    }
    let values = pick(&vals, &index);
    Set::new(typ, new_offsets, values)
}

/// Returns the first eight bytes of `elem` as a big-endian integer, padded
/// with zeros, so keys order as the bytes do and only equal keys need a full
/// comparison.
fn set_elem_key(elem: &[u8]) -> u64 {
    if elem.len() >= 8 {
        return u64::from_be_bytes(elem[..8].try_into().unwrap());
    }
    let mut key = 0u64;
    for &c in elem {
        key = key << 8 | u64::from(c);
    }
    key << (8 * (8 - elem.len()))
}

impl Drop for Set {
    /// Drops a deeply nested vector without overflowing the stack.
    fn drop(&mut self) {
        crate::stack::drop_parts(|| {
            std::mem::replace(&mut self.values, crate::stack::placeholder())
        });
    }
}

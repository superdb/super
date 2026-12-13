//! Dictionary-encoded vectors.
//!
//! Go source: `vector/dict.go`, `vector/dict_test.go`.

use crate::Any;

/// A vector whose values are the values of a vector of distinct values
/// (`any`) at the positions in `index` (Go's `Dict`, which embeds that
/// vector).
#[derive(Clone)]
pub struct Dict {
    /// The distinct values.
    pub any: Any,
    /// The position in `any` of each value.
    pub index: Vec<u8>,
    /// The number of times each value of `any` occurs in `index`.
    pub counts: Vec<u32>,
}

impl Dict {
    /// Go's `NewDict`.
    pub fn new(vals: Any, index: Vec<u8>, counts: Vec<u32>) -> Dict {
        Dict {
            any: vals,
            index,
            counts,
        }
    }

    /// Go's `RebuildDropTags`: the index and counts with the values at
    /// positions `tags` of `any` removed, and the slots that held them.
    pub fn rebuild_drop_tags(&self, tags: &[u32]) -> (Vec<u8>, Vec<u32>, Vec<u32>) {
        let mut m = vec![0i64; self.any.len() as usize];
        for &i in tags {
            m[i as usize] = -1;
        }
        let mut k = 0;
        for v in m.iter_mut() {
            if *v != -1 {
                *v = k;
                k += 1;
            }
        }
        let mut counts = vec![0u32; self.any.len() as usize - tags.len()];
        let mut index = Vec::new();
        let mut dropped = Vec::new();
        for (i, &tag) in self.index.iter().enumerate() {
            let k = m[tag as usize];
            if k == -1 {
                dropped.push(i as u32);
                continue;
            }
            index.push(k as u8);
            counts[k as usize] += 1;
        }
        (index, counts, dropped)
    }
}

impl Drop for Dict {
    /// Drops a deeply nested vector without overflowing the stack.
    fn drop(&mut self) {
        crate::stack::drop_parts(|| std::mem::replace(&mut self.any, crate::stack::placeholder()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StringVec;

    #[test]
    fn dict_rebuild_drop_tags() {
        let mut s = StringVec::new_empty(0);
        s.append("foo");
        s.append("bar");
        s.append("baz");
        let index = vec![0, 1, 2, 0, 1, 2, 0, 1, 2];
        let counts = vec![3, 3, 3];
        let d = Dict::new(s.into(), index, counts);
        let (new_index, counts, dropped) = d.rebuild_drop_tags(&[0, 2]);
        assert_eq!(dropped, vec![0, 2, 3, 5, 6, 8]);
        assert_eq!(new_index, vec![0, 0, 0]);
        assert_eq!(counts, vec![3]);
    }
}

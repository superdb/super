//! Combining vectors into one at given slots.
//!
//! Go source: `vector/combine.go`.

use crate::types::Context;
use crate::{Any, Error, pick, stitch};

/// Go's `Combine`: `base` with the values of `vec` inserted at the slots in
/// `index` (see [`Combiner`]).
pub fn combine(base: &Any, index: &[u32], vec: Any) -> Any {
    let mut c = Combiner::new(base.clone());
    c.add(index.to_vec(), vec);
    c.result()
}

/// Builds a vector from a base vector and vectors whose values go at given
/// slots of the result (e.g., errors for some slots of an expression).
pub struct Combiner {
    base: Any,
    vecs: Vec<Any>,
    indexes: Vec<Vec<u32>>,
}

impl Combiner {
    /// Go's `NewCombiner`.
    pub fn new(base: Any) -> Combiner {
        Combiner {
            base,
            vecs: Vec::new(),
            indexes: Vec::new(),
        }
    }

    /// Go's `WrappedError`: adds wrapped errors of the values of `inner` at
    /// the slots in `index`.
    pub fn wrapped_error(&mut self, sctx: &Context, index: Vec<u32>, msg: &str, inner: &Any) {
        let err = Error::new_wrapped(sctx, msg, &pick(inner, &index));
        self.add(index, err.into());
    }

    /// Go's `Add`: puts the values of `vec` at the slots in `index`, which is
    /// sorted and has one slot per value.
    pub fn add(&mut self, index: Vec<u32>, vec: Any) {
        if index.is_empty() {
            return;
        }
        self.vecs.push(vec);
        self.indexes.push(index);
    }

    /// Go's `Result`: the combined vector, which is a [`Dynamic`](crate::Dynamic)
    /// unless nothing was added.
    pub fn result(self) -> Any {
        if self.vecs.is_empty() {
            return self.base;
        }
        let (base_vecs, base_tags) = match &self.base {
            Any::Dynamic(d) => (d.values.clone(), d.tags.clone()),
            base => (vec![base.clone()], vec![0; base.len() as usize]),
        };
        let size = self.base.len() + self.vecs.iter().map(Any::len).sum::<u32>();
        let n = base_vecs.len() as u32;
        let mut pos = vec![0usize; self.indexes.len()];
        let mut base_pos = 0;
        let mut tags = vec![0u32; size as usize];
        for i in 0..size {
            let matched = self
                .indexes
                .iter()
                .enumerate()
                .find(|(j, index)| index.get(pos[*j]) == Some(&i));
            match matched {
                Some((j, _)) => {
                    tags[i as usize] = n + j as u32;
                    pos[j] += 1;
                }
                None => {
                    tags[i as usize] = base_tags[base_pos];
                    base_pos += 1;
                }
            }
        }
        // stitch flattens any Dynamics among the vectors so the result
        // never nests a Dynamic.
        let vecs = base_vecs.into_iter().chain(self.vecs).map(Some).collect();
        stitch(&tags, vecs)
    }
}

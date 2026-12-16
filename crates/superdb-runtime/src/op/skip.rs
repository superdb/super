//! The skip operator (Go's `runtime/op/skip.go`).

use superdb_vector::{Any, pick};

use crate::error::Result;
use crate::vio::{BoxPuller, Puller};

/// Drops the first `offset` values of each stream and passes the rest
/// (Go's `Skip`).
pub struct Skip {
    parent: BoxPuller,
    offset: i64,
    /// How many values of the current stream have been seen, up to
    /// `offset`.
    count: i64,
}

impl Skip {
    /// Go's `NewSkip`.
    pub fn new(parent: BoxPuller, offset: i64) -> Skip {
        Skip {
            parent,
            offset,
            count: 0,
        }
    }
}

impl Puller for Skip {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        loop {
            let vec = match self.parent.pull(done) {
                Ok(Some(vec)) => vec,
                res => {
                    // EOS or an error ends the stream.
                    self.count = 0;
                    return res;
                }
            };
            if self.count >= self.offset {
                return Ok(Some(vec));
            }
            let n = i64::from(vec.len());
            let remaining = self.offset - self.count;
            if remaining < n {
                self.count = self.offset;
                let index: Vec<u32> = (remaining as u32..vec.len()).collect();
                return Ok(Some(pick(&vec, &index)));
            }
            self.count += n;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op::testing::{Streams, drain, ints};

    #[test]
    fn skips_across_vectors() {
        let vals: Vec<i64> = (0..50).collect();
        for size in [1, 3, 10, 49, 50] {
            for offset in [0, 1, 9, 10, 11, 49, 50, 51] {
                let vecs = vals.chunks(size).map(ints).collect();
                let mut s = Skip::new(Streams::boxed(vec![vecs]), offset);
                let want: Vec<i64> = vals.iter().copied().skip(offset as usize).collect();
                assert_eq!(drain(&mut s).unwrap(), want, "size {size} offset {offset}");
            }
        }
    }

    #[test]
    fn each_stream_starts_afresh() {
        let mut s = Skip::new(
            Streams::boxed(vec![vec![ints(&[1, 2, 3])], vec![ints(&[4, 5, 6])]]),
            2,
        );
        assert_eq!(drain(&mut s).unwrap(), vec![3]);
        assert_eq!(drain(&mut s).unwrap(), vec![6]);
    }

    #[test]
    fn done_resets() {
        let mut s = Skip::new(
            Streams::boxed(vec![
                vec![ints(&[1]), ints(&[2, 3])],
                vec![ints(&[4, 5, 6])],
            ]),
            2,
        );
        assert!(s.pull(true).unwrap().is_none());
        assert_eq!(drain(&mut s).unwrap(), vec![6]);
    }
}

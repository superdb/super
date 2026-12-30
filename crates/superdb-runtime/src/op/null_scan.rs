//! A null scan in the path of a fork or switch.

use superdb_vector::{Any, Null};

use crate::error::Result;
use crate::vio::{BoxPuller, Puller};

/// Produces one null for each stream of its parent, even an empty one,
/// and ignores the stream's values.
pub struct NullScan {
    parent: BoxPuller,
    /// The null of the current stream was returned.
    sent: bool,
}

impl NullScan {
    pub fn new(parent: BoxPuller) -> NullScan {
        NullScan {
            parent,
            sent: false,
        }
    }
}

impl Puller for NullScan {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if self.sent {
            // The parent is at EOS or has been sent done.
            self.sent = false;
            return Ok(None);
        }
        if done {
            self.parent.pull(true)?;
            return Ok(None);
        }
        if self.parent.pull(false)?.is_some() {
            self.parent.pull(true)?;
        }
        self.sent = true;
        Ok(Some(Null::new(1).into()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::op::testing::*;
    use crate::op::{Fork, StreamCount};

    #[test]
    fn one_null_per_stream() {
        let (src, log) = Streams::new(vec![
            vec![ints(&[1, 2]), ints(&[3])],
            vec![],
            vec![ints(&[4])],
        ]);
        let mut scan = NullScan::new(Box::new(src));
        for _ in 0..3 {
            let vec = scan.pull(false).unwrap().expect("a null");
            assert_eq!(vec.len(), 1);
            assert!(scan.pull(false).unwrap().is_none());
        }
        // The empty stream had already ended.
        assert_eq!(log.dones.load(Ordering::SeqCst), 2);
    }

    /// A join that stops early sends done to a subquery that has ended, and
    /// one that hasn't started gets done to skip a stream.  The other
    /// branch of the fork gets every stream.
    #[test]
    fn done_after_eos() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let src = Streams::boxed((1..=3).map(|i| vec![ints(&[i])]).collect());
            let fork = Fork::new(&rctx, &count, src);
            let mut other = fork.add_branch();
            let mut scan = NullScan::new(Box::new(fork.add_branch()));
            for i in 1..=3 {
                std::thread::scope(|s| {
                    let other = s.spawn(|| drain(&mut other).unwrap());
                    if i != 2 {
                        assert!(scan.pull(false).unwrap().is_some());
                        assert!(scan.pull(false).unwrap().is_none());
                    }
                    assert!(scan.pull(true).unwrap().is_none());
                    assert_eq!(other.join().unwrap(), [i]);
                });
                count.advance();
            }
        });
    }
}

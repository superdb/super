//! The fork operator (Go's `runtime/op/fork.go`).

use std::sync::Arc;

use superdb_vector::Any;

use crate::context::Context;
use crate::op::router::{Forwarder, Route, Router, Routes};
use crate::op::stream::StreamCount;
use crate::vio::BoxPuller;

/// Sends each vector of its parent to every branch (Go's `Fork`).  The
/// branches share the vector.
pub struct Fork {
    router: Router<ForkForwarder>,
}

impl Fork {
    /// Go's `NewFork`.  `stream` counts the streams of the flowgraph the
    /// fork is in.
    pub fn new(rctx: &Arc<Context>, stream: &StreamCount, parent: BoxPuller) -> Fork {
        Fork {
            router: Router::new(rctx, stream, parent, ForkForwarder),
        }
    }

    /// Adds a branch and returns its puller (Go's `AddBranch`).
    pub fn add_branch(&self) -> Route {
        self.router.add_route()
    }
}

pub(crate) struct ForkForwarder;

impl Forwarder for ForkForwarder {
    fn forward(&mut self, vec: Any, routes: &mut Routes) -> bool {
        for i in 0..routes.len() {
            if !routes.send(i, Ok(Some(vec.clone()))) {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::op::testing::*;
    use crate::op::{Combine, Head};
    use crate::vio::Puller;

    /// A fork into a combine: every branch sees every vector, stream after
    /// stream, and EOS ends each stream on every branch.
    #[test]
    fn fork_to_combine() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let src = Streams::boxed(vec![
                vec![ints(&[1, 2]), ints(&[3])],
                vec![],
                vec![ints(&[4])],
            ]);
            let fork = Fork::new(&rctx, &count, src);
            let branches: Vec<BoxPuller> = (0..3)
                .map(|_| Box::new(fork.add_branch()) as BoxPuller)
                .collect();
            let mut c = Combine::new(&rctx, branches);
            assert_eq!(sorted(drain(&mut c).unwrap()), [1, 1, 1, 2, 2, 2, 3, 3, 3]);
            count.advance();
            assert_eq!(drain(&mut c).unwrap(), Vec::<i64>::new());
            count.advance();
            assert_eq!(drain(&mut c).unwrap(), [4, 4, 4]);
            count.advance();
            assert_eq!(drain(&mut c).unwrap(), Vec::<i64>::new());
        });
    }

    /// Head after a fork stops early: done reaches the source once every
    /// branch has sent it, and the next stream starts afresh (Go's
    /// combine hangs or returns the old stream's values here).  The
    /// streams are long so that each one must end by done: after done the
    /// branches stop pulling, so the fork can't get far ahead.
    #[test]
    fn head_after_fork() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let stream = |k: i64| (0..50).map(|i| ints(&[k * 100 + i])).collect::<Vec<_>>();
            let (src, log) = Streams::new(vec![stream(1), stream(2), stream(3)]);
            let fork = Fork::new(&rctx, &count, Box::new(src));
            let branches: Vec<BoxPuller> = (0..2)
                .map(|_| Box::new(fork.add_branch()) as BoxPuller)
                .collect();
            let mut h = Head::new(Box::new(Combine::new(&rctx, branches)), 1);
            for k in 1..=3 {
                assert_eq!(drain(&mut h).unwrap(), [k * 100]);
                assert_eq!(log.dones.load(Ordering::SeqCst), k as usize);
                count.advance();
            }
        });
    }

    /// An endless source: head after a fork ends each stream.
    #[test]
    fn head_after_fork_endless() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let fork = Fork::new(&rctx, &count, Box::new(Endless(ints(&[1, 2, 3]))));
            let branches: Vec<BoxPuller> = (0..2)
                .map(|_| Box::new(fork.add_branch()) as BoxPuller)
                .collect();
            let mut h = Head::new(Box::new(Combine::new(&rctx, branches)), 5);
            for _ in 0..3 {
                assert_eq!(sorted(drain(&mut h).unwrap()), [1, 1, 2, 2, 3]);
                count.advance();
            }
            rctx.cancel();
        });
    }

    /// An error from the parent goes to every branch.
    #[test]
    fn parent_error() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let src = Failing {
                vec: ints(&[1]),
                n: 2,
                on_done: false,
            };
            let fork = Fork::new(&rctx, &count, Box::new(src));
            let mut a = fork.add_branch();
            let mut b = fork.add_branch();
            let other = std::thread::spawn(move || drain(&mut b));
            assert_eq!(drain(&mut a).unwrap_err().message(), "failed");
            assert_eq!(other.join().unwrap().unwrap_err().message(), "failed");
            rctx.cancel();
        });
    }

    /// A panic in the parent becomes an error on every branch.
    #[test]
    fn parent_panic() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let fork = Fork::new(&rctx, &count, Box::new(Panicker));
            let mut a = fork.add_branch();
            let mut b = fork.add_branch();
            let other = std::thread::spawn(move || drain(&mut b));
            assert_eq!(drain(&mut a).unwrap_err().message(), "panic: boom");
            assert_eq!(other.join().unwrap().unwrap_err().message(), "panic: boom");
        });
    }

    /// A branch that's dropped no longer holds up the others.
    #[test]
    fn dropped_branch() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let src = Streams::boxed(vec![vec![ints(&[1]), ints(&[2]), ints(&[3])]]);
            let fork = Fork::new(&rctx, &count, src);
            let mut a = fork.add_branch();
            let b = fork.add_branch();
            drop(b);
            assert_eq!(drain(&mut a).unwrap(), [1, 2, 3]);
        });
    }

    /// Done on a branch that has ended its stream is a no-op (as when an
    /// aggregate passes done on after its parent's EOS).  Go hangs here.
    #[test]
    fn done_after_eos() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let (src, log) = Streams::new(vec![vec![ints(&[1])], vec![ints(&[2])]]);
            let fork = Fork::new(&rctx, &count, Box::new(src));
            let mut a = fork.add_branch();
            let mut b = fork.add_branch();
            for r in [&mut a, &mut b] {
                assert_eq!(int_values(&r.pull(false).unwrap().unwrap()), [1]);
            }
            for r in [&mut a, &mut b] {
                assert!(r.pull(false).unwrap().is_none());
            }
            assert!(b.pull(true).unwrap().is_none());
            count.advance();
            for r in [&mut a, &mut b] {
                assert_eq!(int_values(&r.pull(false).unwrap().unwrap()), [2]);
            }
            for r in [&mut a, &mut b] {
                assert!(r.pull(false).unwrap().is_none());
            }
            assert_eq!(log.dones.load(Ordering::SeqCst), 0);
        });
    }

    /// Done on a branch ends its stream even while the router waits to send
    /// to another, and a second done, as from a join whose parent has
    /// already ended, is a no-op.  Go hangs here.
    #[test]
    fn done_while_sending_to_another() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let stream = |k: i64| (0..3).map(|i| ints(&[k * 10 + i])).collect::<Vec<_>>();
            let (src, log) = Streams::new(vec![stream(1), stream(2)]);
            let fork = Fork::new(&rctx, &count, Box::new(src));
            let mut a = fork.add_branch();
            let mut b = fork.add_branch();
            for k in [1, 2] {
                for r in [&mut a, &mut b] {
                    assert_eq!(int_values(&r.pull(false).unwrap().unwrap()), [k * 10]);
                }
                // The router now sends the next value to a, which isn't
                // pulled.
                assert!(b.pull(true).unwrap().is_none());
                assert!(b.pull(true).unwrap().is_none());
                assert_eq!(log.dones.load(Ordering::SeqCst), k as usize - 1);
                assert!(a.pull(true).unwrap().is_none());
                assert_eq!(log.dones.load(Ordering::SeqCst), k as usize);
                count.advance();
            }
        });
    }

    /// Done on a branch at the start of a stream skips that stream, though
    /// the branch's last pull returned EOS (as when a combine's consumer
    /// sends done before one of the combine's parents is pulled).
    #[test]
    fn done_skips_stream() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let src = Streams::boxed(vec![
                vec![ints(&[1])],
                vec![ints(&[2]), ints(&[3])],
                vec![ints(&[4])],
            ]);
            let fork = Fork::new(&rctx, &count, src);
            let mut a = fork.add_branch();
            let mut b = fork.add_branch();
            for (i, want) in [vec![1], vec![2, 3], vec![4]].into_iter().enumerate() {
                std::thread::scope(|s| {
                    let a = s.spawn(|| drain(&mut a).unwrap());
                    if i == 1 {
                        assert!(b.pull(true).unwrap().is_none());
                    } else {
                        assert_eq!(drain(&mut b).unwrap(), want);
                    }
                    assert_eq!(a.join().unwrap(), want);
                });
                count.advance();
            }
        });
    }

    /// A branch with `head 0` doesn't hold up the others.  Go hangs here.
    #[test]
    fn head_zero_branch() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let src = Streams::boxed(vec![vec![ints(&[1]), ints(&[2])], vec![ints(&[3])]]);
            let fork = Fork::new(&rctx, &count, src);
            let a = Box::new(fork.add_branch());
            let b = Box::new(Head::new(Box::new(fork.add_branch()), 0));
            let mut c = Combine::new(&rctx, vec![a, b]);
            assert_eq!(drain(&mut c).unwrap(), [1, 2]);
            count.advance();
            assert_eq!(drain(&mut c).unwrap(), [3]);
        });
    }

    /// Every branch sends done before the router's thread starts: the
    /// source gets done once, without being pulled for values, and the
    /// next stream goes to every branch.
    #[test]
    fn every_branch_done_before_start() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let (src, log) = Streams::new(vec![vec![ints(&[1])], vec![ints(&[2])]]);
            let fork = Fork::new(&rctx, &count, Box::new(src));
            let mut a = fork.add_branch();
            let mut b = fork.add_branch();
            assert!(a.pull(true).unwrap().is_none());
            assert_eq!(log.dones.load(Ordering::SeqCst), 0);
            assert!(b.pull(true).unwrap().is_none());
            assert_eq!(log.dones.load(Ordering::SeqCst), 1);
            assert_eq!(log.pulls.load(Ordering::SeqCst), 0);
            count.advance();
            let other = std::thread::spawn(move || drain(&mut b));
            assert_eq!(drain(&mut a).unwrap(), [2]);
            assert_eq!(other.join().unwrap().unwrap(), [2]);
            assert_eq!(log.dones.load(Ordering::SeqCst), 1);
        });
    }

    /// One branch sends done before the router's thread starts, and
    /// another starts it: the first gets nothing of the current stream,
    /// and both get the next one.  The source never gets done.
    #[test]
    fn one_branch_done_before_start() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let (src, log) = Streams::new(vec![vec![ints(&[1]), ints(&[2])], vec![ints(&[3])]]);
            let fork = Fork::new(&rctx, &count, Box::new(src));
            let mut a = fork.add_branch();
            let mut b = fork.add_branch();
            assert!(a.pull(true).unwrap().is_none());
            assert_eq!(drain(&mut b).unwrap(), [1, 2]);
            count.advance();
            let other = std::thread::spawn(move || drain(&mut b));
            assert_eq!(drain(&mut a).unwrap(), [3]);
            assert_eq!(other.join().unwrap().unwrap(), [3]);
            assert_eq!(log.dones.load(Ordering::SeqCst), 0);
        });
    }

    /// An error from the source when it's passed done before the router's
    /// thread starts goes to every branch, and the router ends: no branch
    /// reads the source's values after it.
    #[test]
    fn parent_error_on_done_before_start() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let src = Failing {
                vec: ints(&[1]),
                n: 1,
                on_done: true,
            };
            let fork = Fork::new(&rctx, &count, Box::new(src));
            let mut routes = [fork.add_branch(), fork.add_branch()];
            assert!(routes[0].pull(true).unwrap().is_none());
            assert_eq!(
                routes[1].pull(true).unwrap_err().message(),
                "failed on done"
            );
            for i in [0, 1, 0] {
                let err = routes[i].pull(false).unwrap_err();
                assert_eq!(err.message(), "failed on done");
            }
        });
    }

    /// A panic in the source when it's passed done before the router's
    /// thread starts becomes an error on every branch.
    #[test]
    fn parent_panic_on_done_before_start() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let fork = Fork::new(&rctx, &count, Box::new(Panicker));
            let mut a = fork.add_branch();
            let mut b = fork.add_branch();
            assert!(a.pull(true).unwrap().is_none());
            assert_eq!(b.pull(true).unwrap_err().message(), "panic: boom");
            for r in [&mut a, &mut b] {
                assert_eq!(r.pull(false).unwrap_err().message(), "panic: boom");
            }
        });
    }

    /// When the router's thread fails to start, every branch gets that
    /// error, not just the first one pulled.
    #[test]
    #[cfg_attr(
        feature = "single-thread",
        ignore = "a router has no thread on one thread"
    )]
    fn spawn_fails() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let fork = Fork::new(&rctx, &count, Streams::boxed(vec![vec![ints(&[1])]]));
            fork.router.fail_spawn();
            let mut routes = [fork.add_branch(), fork.add_branch()];
            for i in [0, 1, 0] {
                let err = routes[i].pull(false).unwrap_err();
                assert!(
                    err.message().starts_with("starting a router thread"),
                    "{err:?}"
                );
            }
        });
    }

    /// Canceling the query ends a branch's wait.
    #[test]
    #[cfg_attr(
        feature = "single-thread",
        ignore = "on one thread a route queues what another has not taken, so nothing waits"
    )]
    fn cancel() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let fork = Fork::new(&rctx, &count, Box::new(Endless(ints(&[1]))));
            let mut a = fork.add_branch();
            let _b = fork.add_branch();
            // b is never pulled, so the router blocks sending to it.
            assert!(a.pull(false).unwrap().is_some());
            let r = rctx.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                r.cancel();
            });
            assert_eq!(a.pull(false).unwrap_err().message(), "context canceled");
        });
    }

    /// Forks nested deeply, each branch a fork of the one before: values
    /// pass through every level, and an unpulled chain drops without
    /// overflowing a small stack.
    #[test]
    fn deep_nesting() {
        const DEPTH: usize = 300;
        within(30, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let mut p: BoxPuller = Streams::boxed(vec![vec![ints(&[1, 2])]]);
            for _ in 0..DEPTH {
                p = Box::new(Fork::new(&rctx, &count, p).add_branch());
            }
            assert_eq!(drain(&mut p).unwrap(), [1, 2]);
            rctx.cancel();
        });
        let rctx = rctx();
        let count = StreamCount::new();
        let chain = move || {
            let mut p: BoxPuller = Streams::boxed(vec![]);
            for _ in 0..100_000 {
                p = Box::new(Fork::new(&rctx, &count, p).add_branch());
            }
            drop(p);
        };
        std::thread::Builder::new()
            .stack_size(256 << 10)
            .spawn(chain)
            .unwrap()
            .join()
            .unwrap();
    }
}

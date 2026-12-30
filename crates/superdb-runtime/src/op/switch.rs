//! The switch operator with a predicate per case (Go's
//! `runtime/op/swtich.go`).

use std::sync::Arc;

use superdb_vector::{Any, Dynamic, pick, stitch_vec};

use crate::context::Context;
use crate::expr::BoxEval;
use crate::op::filter::bool_mask_with_errors;
use crate::op::router::{Forwarder, Route, Router, Routes};
use crate::op::stream::StreamCount;
use crate::vio::BoxPuller;

/// Sends each value to the first case whose predicate is true for it
/// (Go's `Switch`).  A value for which a case's predicate is an error goes
/// to that case as the error, and the later cases still see the value.
pub struct Switch {
    router: Router<SwitchForwarder>,
}

impl Switch {
    /// Go's `NewSwitch`.  `stream` counts the streams of the flowgraph the
    /// switch is in.
    pub fn new(rctx: &Arc<Context>, stream: &StreamCount, parent: BoxPuller) -> Switch {
        Switch {
            router: Router::new(rctx, stream, parent, SwitchForwarder { cases: Vec::new() }),
        }
    }

    /// Adds a case whose predicate is `e` and returns its puller (Go's
    /// `AddCase`).
    pub fn add_case(&self, e: BoxEval) -> Route {
        self.router.with_forwarder(|f| f.cases.push(e));
        self.router.add_route()
    }
}

pub(crate) struct SwitchForwarder {
    cases: Vec<BoxEval>,
}

impl Forwarder for SwitchForwarder {
    fn forward(&mut self, vec: Any, routes: &mut Routes) -> bool {
        // The values that have gone to a case.
        let mut done = vec![false; vec.len() as usize];
        for (i, case) in self.cases.iter_mut().enumerate() {
            let mask = case.eval(&vec);
            let (mut trues, mut errs) = bool_mask_with_errors(&mask);
            trues.retain(|&k| !done[k as usize]);
            errs.retain(|&k| !done[k as usize]);
            for &k in &trues {
                done[k as usize] = true;
            }
            let out = if errs.is_empty() {
                if trues.is_empty() {
                    continue;
                }
                pick(&vec, &trues)
            } else if trues.is_empty() {
                pick(&mask, &errs)
            } else {
                // Both, in the order of their slots.
                let mut tags = Vec::with_capacity(trues.len() + errs.len());
                let (mut j, mut k) = (0, 0);
                while j < trues.len() && k < errs.len() {
                    if trues[j] < errs[k] {
                        j += 1;
                        tags.push(0);
                    } else {
                        k += 1;
                        tags.push(1);
                    }
                }
                tags.extend(std::iter::repeat_n(0, trues.len() - j));
                tags.extend(std::iter::repeat_n(1, errs.len() - k));
                let vals = pick(&vec, &trues);
                let errs = pick(&mask, &errs);
                stitch_vec(&Dynamic::new(tags, vec![vals, errs]).into())
            };
            if !routes.send(i, Ok(Some(out))) {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use superdb_vector::{Dynamic, Error as ErrorVec};

    use super::*;
    use crate::expr::EvalFn;
    use crate::op::testing::*;
    use crate::op::{Combine, Head};
    use crate::vio::Puller;

    /// A predicate on int64 values.
    fn pred(f: fn(i64) -> bool) -> BoxEval {
        Box::new(EvalFn(move |vec: &Any| {
            let bits: Vec<bool> = int_values(vec).into_iter().map(f).collect();
            bools(&bits)
        }))
    }

    /// Every case sends done before the router's thread starts (e.g.,
    /// `switch case ... (head 0) case ... (head 0)`): the source gets done
    /// once, without being pulled for values, and the next stream goes to
    /// the cases.
    #[test]
    fn every_case_done_before_start() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let (src, log) = Streams::new(vec![vec![ints(&[1, 2])], vec![ints(&[3, 4])]]);
            let s = Switch::new(&rctx, &count, Box::new(src));
            let mut even = s.add_case(pred(|x| x % 2 == 0));
            let mut odd = s.add_case(pred(|x| x % 2 == 1));
            assert!(even.pull(true).unwrap().is_none());
            assert!(odd.pull(true).unwrap().is_none());
            assert_eq!(log.dones.load(Ordering::SeqCst), 1);
            assert_eq!(log.pulls.load(Ordering::SeqCst), 0);
            count.advance();
            let other = std::thread::spawn(move || drain(&mut odd));
            assert_eq!(drain(&mut even).unwrap(), [4]);
            assert_eq!(other.join().unwrap().unwrap(), [3]);
            assert_eq!(log.dones.load(Ordering::SeqCst), 1);
        });
    }

    /// Each value goes to the first case whose predicate is true, and to
    /// no case if none is.
    #[test]
    fn first_match() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let src = Streams::boxed(vec![vec![ints(&[1, 2, 3, 4, 5, 6])], vec![ints(&[9])]]);
            let s = Switch::new(&rctx, &count, src);
            let mut even = s.add_case(pred(|x| x % 2 == 0));
            let mut big = s.add_case(pred(|x| x > 3));
            let mut none = s.add_case(pred(|_| false));
            for (evens, bigs) in [(vec![2, 4, 6], vec![5]), (vec![], vec![9])] {
                std::thread::scope(|s| {
                    let big = s.spawn(|| drain(&mut big).unwrap());
                    let none = s.spawn(|| drain(&mut none).unwrap());
                    assert_eq!(drain(&mut even).unwrap(), evens);
                    assert_eq!(big.join().unwrap(), bigs);
                    assert_eq!(none.join().unwrap(), Vec::<i64>::new());
                });
                count.advance();
            }
        });
    }

    /// A value whose predicate is an error goes to that case as the error,
    /// in its place among the case's values, and later cases still see the
    /// value.
    #[test]
    fn error_predicate() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let src = Streams::boxed(vec![vec![ints(&[1, 2, 3, 4])]]);
            let s = Switch::new(&rctx, &count, src);
            // True for 1, an error for 2 and 4, false for 3.
            let sctx = rctx.clone();
            let first = Box::new(EvalFn(move |_: &Any| {
                let trues = bools(&[true]);
                let errs = ErrorVec::new_string(&sctx.sctx, "bad", 2).into();
                let falses = bools(&[false]);
                stitch_vec(&Dynamic::new(vec![0, 1, 2, 1], vec![trues, errs, falses]).into())
            }));
            let mut a = s.add_case(first);
            let mut b = s.add_case(pred(|_| true));
            let t = std::thread::spawn(move || drain(&mut b));
            let mut got = Vec::new();
            while let Some(vec) = a.pull(false).unwrap() {
                let mut f = superdb::sup::Formatter::new();
                for v in superdb_vector::to_values(&vec).unwrap() {
                    got.push(f.format(&v));
                }
            }
            assert_eq!(got, ["1", "error(\"bad\")", "error(\"bad\")"]);
            assert_eq!(t.join().unwrap().unwrap(), [2, 3, 4]);
        });
    }

    /// Head after a switch, into a combine, as rungen builds "switch ... |
    /// head" (Go hangs or leaks the old stream).
    #[test]
    fn head_after_switch() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let stream = |k: i64| (0..50).map(|i| ints(&[k * 100 + i])).collect::<Vec<_>>();
            let src = Streams::boxed(vec![stream(1), stream(2), stream(3)]);
            let s = Switch::new(&rctx, &count, src);
            let cases: Vec<BoxPuller> = vec![
                Box::new(s.add_case(pred(|x| x % 2 == 0))),
                Box::new(s.add_case(pred(|_| true))),
            ];
            let mut h = Head::new(Box::new(Combine::new(&rctx, cases)), 2);
            // The combine's order varies, but no value may come from
            // another stream.
            for k in 1..=3 {
                let got = drain(&mut h).unwrap();
                assert_eq!(got.len(), 2);
                assert!(got.iter().all(|v| v / 100 == k), "{got:?}");
                count.advance();
            }
        });
    }
}

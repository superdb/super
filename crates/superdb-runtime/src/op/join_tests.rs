//! Tests of the hash and nested loop joins that the Go-comparison tests
//! (tests/join.rs) can't do: inputs split into batches of every size,
//! each side forced to be the build side, parents fed by one source the
//! way a fork's router feeds its branches, and runs restarted after EOS
//! or done.

use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, bounded};
use superdb_dag::ChainElem;
use superdb_vector::{Any, from_values, to_values};

use crate::context::Context;
use crate::error::Result;
use crate::expr::dot::new_dotted_expr;
use crate::expr::{BoxEval, Compare};
use crate::op::hashjoin::{HashJoin, Style};
use crate::op::nestedloopjoin::NestedLoopJoin;
use crate::op::testing::{rctx, within};
use crate::op::{Combine, Fork, Head, StreamCount};
use crate::vio::{BoxPuller, Puller, VecPuller};

const STYLES: [Style; 5] = [
    Style::Inner,
    Style::Left,
    Style::Right,
    Style::Full,
    Style::Anti,
];

/// Keys with nulls, missing fields, duplicates, mixed types and deep
/// values.
const LEFT: &str = r#"
{k:1,a:1} {k:1.,a:2} {k:"1",a:3} {a:4} {k:null,a:5} {k:[1,2],a:6} {k:1,a:7}
{k:{x:{y:[{z:1}]}},a:8} {k:2,a:9} {k:1::int32,a:10} {k:2,a:11} {k:null,a:12}
"#;

const RIGHT: &str = r#"
{k:1.,b:1} {k:1,b:2} {k:null,b:3} {k:[1,2],b:4} {b:5} {k:1::int32,b:6}
{k:1,b:7} {k:{x:{y:[{z:1}]}},b:8} {k:3,b:9} {k:"x",b:10} {k:[1,2,3],b:11}
"#;

fn values(rctx: &Context, text: &str) -> Vec<superdb::Value> {
    superdb::sup::Reader::new(&rctx.sctx, text.as_bytes())
        .collect::<std::result::Result<_, _>>()
        .unwrap()
}

/// `text`'s values in batches of `size`.
fn batches(rctx: &Context, text: &str, size: usize) -> Vec<Any> {
    values(rctx, text)
        .chunks(size)
        .map(|chunk| from_values(&rctx.sctx, chunk).unwrap())
        .collect()
}

fn dot(rctx: &Arc<Context>, path: &[&str]) -> BoxEval {
    let chain = path
        .iter()
        .map(|id| ChainElem {
            id: id.to_string(),
            noneish: false,
            nullish: false,
        })
        .collect();
    new_dotted_expr(rctx, &chain)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Hash,
    /// A nested loop join on `left.a < right.b`.
    Loop,
}

/// A join of `kind` and `style` on `left` and `right`.
fn join(
    rctx: &Arc<Context>,
    kind: Kind,
    style: Style,
    left: BoxPuller,
    right: BoxPuller,
) -> BoxPuller {
    match kind {
        Kind::Hash => Box::new(
            HashJoin::new(
                rctx,
                style,
                left,
                right,
                dot(rctx, &["k"]),
                dot(rctx, &["k"]),
                "left",
                "right",
            )
            .unwrap(),
        ),
        Kind::Loop => {
            let cond = Compare::new(
                rctx,
                "<",
                dot(rctx, &["left", "a"]),
                dot(rctx, &["right", "b"]),
            );
            Box::new(NestedLoopJoin::new(
                rctx,
                left,
                right,
                style,
                "left",
                "right",
                Some(Box::new(cond)),
            ))
        }
    }
}

/// Pulls `p` to EOS and returns its values as sorted SUP.
fn run(p: &mut dyn Puller) -> Result<Vec<String>> {
    let mut f = superdb::sup::Formatter::new();
    let mut out = Vec::new();
    while let Some(vec) = p.pull(false)? {
        out.extend(to_values(&vec).unwrap().iter().map(|v| f.format(v)));
    }
    out.sort();
    Ok(out)
}

/// A puller that waits until `rx` disconnects before its first vector,
/// so that the other side of a join ends first.
struct Gated {
    inner: VecPuller,
    rx: Option<Receiver<()>>,
}

impl Puller for Gated {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if let Some(rx) = self.rx.take() {
            let _ = rx.recv();
        }
        self.inner.pull(done)
    }
}

/// A puller that disconnects `tx` when it reaches EOS.
struct Signal {
    inner: VecPuller,
    tx: Option<Sender<()>>,
}

impl Puller for Signal {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        let vec = self.inner.pull(done)?;
        if vec.is_none() {
            self.tx.take();
        }
        Ok(vec)
    }
}

/// The parents of a join of `left` and `right`, with the side that is
/// `first` reaching EOS before the other is pulled.
fn ordered(left: Vec<Any>, right: Vec<Any>, left_first: bool) -> (BoxPuller, BoxPuller) {
    // On one thread the second side can't wait for the first: a join
    // pulls its sides in turn.
    if cfg!(feature = "single-thread") {
        let _ = left_first;
        return (
            Box::new(VecPuller::new(left)),
            Box::new(VecPuller::new(right)),
        );
    }
    let (tx, rx) = bounded(0);
    let first = |vecs| -> BoxPuller {
        Box::new(Signal {
            inner: VecPuller::new(vecs),
            tx: Some(tx.clone()),
        })
    };
    let second = |vecs| -> BoxPuller {
        Box::new(Gated {
            inner: VecPuller::new(vecs),
            rx: Some(rx.clone()),
        })
    };
    if left_first {
        (first(left), second(right))
    } else {
        (second(left), first(right))
    }
}

/// Runs a join with each side split into batches of each size and each
/// side built into the table (or made the inner loop), and checks that
/// the output is always the same.  Returns it.
fn check_batching(kind: Kind, style: Style, left: &str, right: &str) -> Vec<String> {
    let rctx = rctx();
    let nl = values(&rctx, left).len().max(1);
    let nr = values(&rctx, right).len().max(1);
    let mut want: Option<Vec<String>> = None;
    for (ls, rs) in [(nl, nr), (1, 1), (1, nr), (nl, 1), (2, 3), (3, 2), (5, 7)] {
        for left_first in [true, false] {
            let (l, r) = ordered(
                batches(&rctx, left, ls),
                batches(&rctx, right, rs),
                left_first,
            );
            let mut j = join(&rctx, kind, style, l, r);
            let got = run(&mut *j).unwrap();
            match &want {
                None => want = Some(got),
                Some(want) => assert_eq!(
                    &got, want,
                    "{kind:?} {style:?}, batches of {ls} and {rs}, left first {left_first}"
                ),
            }
        }
    }
    want.unwrap()
}

#[test]
fn results_do_not_depend_on_batches_or_build_side() {
    for kind in [Kind::Hash, Kind::Loop] {
        for style in STYLES {
            check_batching(kind, style, LEFT, RIGHT);
            check_batching(kind, style, LEFT, "");
            check_batching(kind, style, "", RIGHT);
            check_batching(kind, style, "", "");
        }
    }
}

#[test]
fn cross_join() {
    let rctx = rctx();
    for left_first in [true, false] {
        let (l, r) = ordered(
            batches(&rctx, "1 2 3", 2),
            batches(&rctx, "\"a\" \"b\"", 1),
            left_first,
        );
        let mut j = NestedLoopJoin::new(&rctx, l, r, Style::Cross, "l", "r", None);
        let got = run(&mut j).unwrap();
        let want = [
            "{l:1,r:\"a\"}",
            "{l:1,r:\"b\"}",
            "{l:2,r:\"a\"}",
            "{l:2,r:\"b\"}",
            "{l:3,r:\"a\"}",
            "{l:3,r:\"b\"}",
        ];
        assert_eq!(got, want);
    }
}

fn hash(style: Style, left: &str, right: &str) -> Vec<String> {
    check_batching(Kind::Hash, style, left, right)
}

/// Keys match only keys of the same type (as Go's hash join compares
/// them); null keys match nothing, and missing fields (whose keys are
/// error("missing")) match each other, as in Go.
#[test]
fn hash_join_keys() {
    let l = "{k:1,a:1} {k:1.,a:2} {k:\"1\",a:3} {k:null,a:4} {a:5} {k:1,a:6}";
    let r = "{k:1,b:1} {k:1.,b:2} {k:1::int32,b:3} {k:null,b:4} {b:5}";
    let inner = [
        "{left:{a:5},right:{b:5}}",
        "{left:{k:1,a:1},right:{k:1,b:1}}",
        "{left:{k:1,a:6},right:{k:1,b:1}}",
        "{left:{k:1.,a:2},right:{k:1.,b:2}}",
    ];
    assert_eq!(hash(Style::Inner, l, r), inner);
    let mut left = inner.to_vec();
    left.extend(["{left:{k:\"1\",a:3}}", "{left:{k:null,a:4}}"]);
    left.sort();
    assert_eq!(hash(Style::Left, l, r), left);
    let mut right = inner.to_vec();
    right.extend(["{right:{k:1::int32,b:3}}", "{right:{k:null,b:4}}"]);
    right.sort();
    assert_eq!(hash(Style::Right, l, r), right);
    let mut full = left.clone();
    full.extend(["{right:{k:1::int32,b:3}}", "{right:{k:null,b:4}}"]);
    full.sort();
    assert_eq!(hash(Style::Full, l, r), full);
    assert_eq!(
        hash(Style::Anti, l, r),
        ["{k:\"1\",a:3}", "{k:null,a:4}"]
            .map(|s| format!("{{left:{s}}}"))
            .to_vec()
    );
}

/// Duplicate keys on both sides give every pair, and deep keys match.
#[test]
fn hash_join_duplicates_and_deep_keys() {
    let deep = "{x:{y:[{z:[1,{w:\"a\"}]}]}}";
    let l = format!("{{k:2,a:1}} {{k:2,a:2}} {{k:{deep},a:3}}");
    let r = format!("{{k:2,b:1}} {{k:2,b:2}} {{k:{deep},b:3}}");
    let want = [
        "{left:{k:2,a:1},right:{k:2,b:1}}".into(),
        "{left:{k:2,a:1},right:{k:2,b:2}}".into(),
        "{left:{k:2,a:2},right:{k:2,b:1}}".into(),
        "{left:{k:2,a:2},right:{k:2,b:2}}".into(),
        format!("{{left:{{k:{deep},a:3}},right:{{k:{deep},b:3}}}}"),
    ];
    assert_eq!(hash(Style::Inner, &l, &r), want);
}

/// A full join emits both sides' unmatched rows, whichever side is built
/// (Go's emits one side's at most; see DIVERGENCES.md).
#[test]
fn full_joins_keep_both_sides() {
    let l = "{k:1,a:1} {k:2,a:2}";
    let r = "{k:2,b:1} {k:3,b:5}";
    assert_eq!(
        hash(Style::Full, l, r),
        [
            "{left:{k:1,a:1}}",
            "{left:{k:2,a:2},right:{k:2,b:1}}",
            "{right:{k:3,b:5}}",
        ]
    );
    // On left.a < right.b: 1<5, 2<5.
    let l = "{a:1} {a:2} {a:9}";
    let r = "{b:1} {b:5}";
    assert_eq!(
        check_batching(Kind::Loop, Style::Full, l, r),
        [
            "{left:{a:1},right:{b:5}}",
            "{left:{a:2},right:{b:5}}",
            "{left:{a:9}}",
            "{right:{b:1}}",
        ]
    );
}

/// A source that sends each vector to two branches in turn over
/// rendezvous channels, as Go's router feeds a fork's branches.
fn diamond(rctx: &Context, n: usize) -> (BoxPuller, BoxPuller, std::thread::JoinHandle<()>) {
    struct Branch(Receiver<Any>);
    impl Puller for Branch {
        fn pull(&mut self, _done: bool) -> Result<Option<Any>> {
            Ok(self.0.recv().ok())
        }
    }
    let vecs: Vec<Any> = (0..n)
        .map(|i| batches(rctx, &format!("{{k:{i},a:{i}}} {{k:{i},a:{}}}", i + 1), 2).remove(0))
        .collect();
    let (ta, ra) = bounded(0);
    let (tb, rb) = bounded(0);
    let router = std::thread::spawn(move || {
        for vec in vecs {
            if ta.send(vec.clone()).is_err() || tb.send(vec).is_err() {
                return;
            }
        }
    });
    (Box::new(Branch(ra)), Box::new(Branch(rb)), router)
}

/// Runs `f` on a thread and fails if it takes longer than a minute.
fn within_a_minute<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = bounded(1);
    std::thread::spawn(move || tx.send(f()).unwrap());
    rx.recv_timeout(Duration::from_secs(60))
        .expect("join hangs on parents fed by one source")
}

/// Parents fed by one source must not hang a join (see PORT.md on
/// pullRace).
#[test]
fn branches_of_one_fork_do_not_hang() {
    let n = 1000;
    let rows = within_a_minute(move || {
        let rctx = rctx();
        let (a, b, router) = diamond(&rctx, n);
        let mut j = join(&rctx, Kind::Hash, Style::Inner, a, b);
        let rows = run(&mut *j).unwrap().len();
        router.join().unwrap();
        rows
    });
    // Each key has two rows on each side.
    assert_eq!(rows, 4 * n);
    let n = 100;
    let rows = within_a_minute(move || {
        let rctx = rctx();
        let (a, b, router) = diamond(&rctx, n);
        let cond = Compare::new(
            &rctx,
            "==",
            dot(&rctx, &["left", "k"]),
            dot(&rctx, &["right", "k"]),
        );
        let mut j = NestedLoopJoin::new(
            &rctx,
            a,
            b,
            Style::Inner,
            "left",
            "right",
            Some(Box::new(cond)),
        );
        let rows = run(&mut j).unwrap().len();
        router.join().unwrap();
        rows
    });
    assert_eq!(rows, 4 * n);
}

/// A puller that returns its vectors, then EOS, then starts over, as a
/// subquery's pipeline does for each of its streams.  Done ends a stream.
struct Replay {
    vecs: Vec<Any>,
    next: usize,
}

impl Puller for Replay {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done || self.next == self.vecs.len() {
            self.next = 0;
            return Ok(None);
        }
        self.next += 1;
        Ok(Some(self.vecs[self.next - 1].clone()))
    }
}

/// EOS isn't final: a join runs again on its parents' next streams, and
/// after done.
#[test]
fn runs_again_after_eos_and_done() {
    for kind in [Kind::Hash, Kind::Loop] {
        for style in STYLES {
            let rctx = rctx();
            let replay = |text, size| -> BoxPuller {
                Box::new(Replay {
                    vecs: batches(&rctx, text, size),
                    next: 0,
                })
            };
            let mut j = join(&rctx, kind, style, replay(LEFT, 2), replay(RIGHT, 3));
            let first = run(&mut *j).unwrap();
            assert!(!first.is_empty(), "{kind:?} {style:?}");
            assert_eq!(run(&mut *j).unwrap(), first, "{kind:?} {style:?}");
            assert!(j.pull(false).unwrap().is_some(), "{kind:?} {style:?}");
            assert!(j.pull(true).unwrap().is_none());
            assert_eq!(
                run(&mut *j).unwrap(),
                first,
                "{kind:?} {style:?} after done"
            );
        }
    }
}

/// An error from either parent ends the join with it.
#[test]
fn parent_errors() {
    struct Fail;
    impl Puller for Fail {
        fn pull(&mut self, _done: bool) -> Result<Option<Any>> {
            Err(crate::error::Error::new("boom"))
        }
    }
    for kind in [Kind::Hash, Kind::Loop] {
        let rctx = rctx();
        let ok = || -> BoxPuller { Box::new(VecPuller::new(batches(&rctx, LEFT, 2))) };
        let mut j = join(&rctx, kind, Style::Inner, ok(), Box::new(Fail));
        assert_eq!(j.pull(false).unwrap_err().to_string(), "boom");
        let mut j = join(&rctx, kind, Style::Inner, Box::new(Fail), ok());
        assert_eq!(j.pull(false).unwrap_err().to_string(), "boom");
    }
}

/// A join whose thread fails to start fails with an error.
#[test]
#[cfg_attr(
    feature = "single-thread",
    ignore = "a join has no thread on one thread"
)]
fn join_thread_fails_to_start() {
    for kind in [Kind::Hash, Kind::Loop] {
        let rctx = rctx();
        let ok = || -> BoxPuller { Box::new(VecPuller::new(batches(&rctx, LEFT, 2))) };
        let mut j = join(&rctx, kind, Style::Inner, ok(), ok());
        super::hashjoin::FAIL_SPAWN.set(true);
        let res = j.pull(false);
        super::hashjoin::FAIL_SPAWN.set(false);
        assert_eq!(
            res.unwrap_err().to_string(),
            "starting a join thread: failed for a test"
        );
    }
}

/// Canceling the context stops a join that has more to emit: its next
/// pull fails rather than go on (a key that matches every build row, or
/// a condition that always holds, makes for long work between pulls of
/// its parents, which are what would otherwise notice).
#[test]
fn cancel_stops_a_join_mid_run() {
    // Every left row matches every right row: k is equal and a < b.
    let left: String = (0..500).map(|_| "{k:1,a:0}\n").collect();
    let right: String = (0..500).map(|_| "{k:1,b:1}\n").collect();
    for kind in [Kind::Hash, Kind::Loop] {
        let rctx = rctx();
        let side = |text: &str| -> BoxPuller { Box::new(VecPuller::new(batches(&rctx, text, 50))) };
        let mut j = join(&rctx, kind, Style::Inner, side(&left), side(&right));
        assert!(j.pull(false).unwrap().is_some(), "{kind:?}");
        rctx.cancel();
        let err = j.pull(false).unwrap_err();
        assert_eq!(err.to_string(), "context canceled", "{kind:?}");
    }
}

/// Batches of one row each that both kinds of join match with themselves.
fn fork_rows(rctx: &Arc<Context>) -> BoxPuller {
    let rows: String = (0..20).map(|i| format!("{{k:{i},a:0,b:1}}\n")).collect();
    Box::new(VecPuller::new(batches(rctx, &rows, 1)))
}

/// A join of the branches of one fork stops when its consumer does, though
/// one branch has already stopped itself or one pulls the fork from a
/// combine's threads.  (Go hangs.)
#[test]
fn head_after_join_of_fork() {
    for kind in [Kind::Hash, Kind::Loop] {
        for n in 0..50 {
            within(10, move || {
                let rctx = rctx();
                let fork = Fork::new(&rctx, &StreamCount::new(), fork_rows(&rctx));
                let left: BoxPuller = if n % 2 == 0 {
                    Box::new(Head::new(Box::new(fork.add_branch()), 3))
                } else {
                    let a = Box::new(fork.add_branch());
                    let b = Box::new(fork.add_branch());
                    Box::new(Combine::new(&rctx, vec![a, b]))
                };
                let right = Box::new(fork.add_branch());
                let j = join(&rctx, kind, Style::Left, left, right);
                let mut h = Head::new(j, 1);
                assert_eq!(h.pull(false).unwrap().unwrap().len(), 1);
                assert!(h.pull(false).unwrap().is_none());
            });
        }
    }
}

/// A join of the branches of one fork returns the error, or panic,
/// of one branch, though the fork is waiting to send to that branch.  (Go hangs.)
#[test]
fn error_in_join_of_fork() {
    /// Fails, or panics, instead of returning a vector.
    struct Fails {
        parent: BoxPuller,
        panics: bool,
    }
    impl Puller for Fails {
        fn pull(&mut self, done: bool) -> Result<Option<Any>> {
            match self.parent.pull(done)? {
                Some(_) if self.panics => panic!("boom"),
                Some(_) => Err(crate::error::Error::new("failed")),
                None => Ok(None),
            }
        }
    }
    for kind in [Kind::Hash, Kind::Loop] {
        for i in 0..80 {
            within(10, move || {
                let rctx = rctx();
                let fork = Fork::new(&rctx, &StreamCount::new(), fork_rows(&rctx));
                // A combine's threads go on pulling the fork after it
                // returns a vector.
                let n = if i % 4 < 2 { 1 } else { 2 };
                let branches = (0..n).map(|_| Box::new(fork.add_branch()) as BoxPuller);
                let bad = Box::new(Fails {
                    parent: Box::new(Combine::new(&rctx, branches.collect())),
                    panics: i % 8 >= 4,
                });
                let good = Box::new(fork.add_branch());
                let (left, right): (BoxPuller, BoxPuller) =
                    if i % 2 == 0 { (good, bad) } else { (bad, good) };
                let mut j = join(&rctx, kind, Style::Inner, left, right);
                let want = if i % 8 >= 4 { "panic: boom" } else { "failed" };
                assert_eq!(j.pull(false).unwrap_err().message(), want);
            });
        }
    }
}

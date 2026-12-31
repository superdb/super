//! The combine operator, which joins parallel paths into one (Go's
//! `runtime/op/combine.go`).

use std::sync::Arc;

use crossbeam_channel::{Receiver, Sender, TryRecvError, select};
use superdb_vector::Any;

use crate::context::{Context, canceled};
use crate::error::{Error, Result};
use crate::op::mux::catch_panic;
use crate::op::router::DeepDrop;
use crate::vio::{BoxPuller, Puller};

/// A message from a parent's thread.
enum Msg {
    /// A vector, end of stream, or an error.
    Data(Result<Option<Any>>),
    /// An error from passing done upstream.
    DoneErr(Error),
    /// The reply to done: the parent is waiting to resume and has sent
    /// everything it will send before then.
    Ack,
}

/// Returns the vectors of its parents in the order they arrive (Go's
/// `Combine`).  Each parent is pulled from a thread of its own.  A stream
/// ends when every parent has reached end of stream; the parents then wait
/// until the combine is pulled for the next stream.
///
/// The order of vectors from different parents depends on scheduling, as
/// in Go.
///
/// Unlike Go's, done is acknowledged by each parent, and the combine
/// discards what the parents sent before, so the next pull starts a new
/// stream.  (Go's hangs or returns an empty stream; see
/// port/DIVERGENCES.md, "runtime: a combine pulled after done hangs".)
pub struct Combine {
    rctx: Arc<Context>,
    /// The parents, until their threads start.
    pending: DeepDrop<Vec<BoxPuller>>,
    parents: Vec<ParentEnd>,
    result_rx: Receiver<Msg>,
    result_tx: Option<Sender<Msg>>,
    nblocked: usize,
    /// An error from passing done upstream, for the next pull.
    pending_err: Option<Error>,
}

/// The combine's end of a parent's thread.
struct ParentEnd {
    done_tx: Sender<()>,
    resume_tx: Sender<()>,
}

impl Combine {
    /// Go's `NewCombine`.
    pub fn new(rctx: &Arc<Context>, parents: Vec<BoxPuller>) -> Combine {
        let (result_tx, result_rx) = crossbeam_channel::bounded(parents.len());
        Combine {
            rctx: rctx.clone(),
            pending: DeepDrop::new(parents),
            parents: Vec::new(),
            result_rx,
            result_tx: Some(result_tx),
            nblocked: 0,
            pending_err: None,
        }
    }

    /// Starts the parents' threads (Go's `once`).
    fn start(&mut self) -> Result<()> {
        let Some(result_tx) = self.result_tx.take() else {
            return Ok(());
        };
        for parent in self.pending.drain(..) {
            let (done_tx, done_rx) = crossbeam_channel::bounded(1);
            let (resume_tx, resume_rx) = crossbeam_channel::bounded(0);
            let p = CombineParent {
                rctx: self.rctx.clone(),
                parent,
                result_tx: result_tx.clone(),
                done_rx,
                resume_rx,
            };
            std::thread::Builder::new()
                .name("superdb-combine".into())
                .spawn(move || p.run())
                .map_err(|e| Error::new(format!("starting a combine thread: {e}")))?;
            self.parents.push(ParentEnd { done_tx, resume_tx });
        }
        Ok(())
    }

    /// Go's `resumeParents`.
    fn resume_parents(&mut self) -> Result<()> {
        for p in &self.parents {
            signal(&self.rctx, &p.resume_tx)?;
        }
        self.nblocked = 0;
        Ok(())
    }

    /// Receives the next message from a parent.  The combine holds no
    /// sender after start, so the channel is disconnected only if every
    /// parent's thread has ended, which happens on cancellation.
    fn recv(&self) -> Result<Msg> {
        select! {
            recv(self.result_rx) -> res => res.map_err(|_| canceled()),
            recv(self.rctx.done()) -> _ => Err(canceled()),
        }
    }

    /// Sends done to every parent and waits until each is waiting to
    /// resume, discarding what they send meanwhile but an error from
    /// passing done upstream.
    fn done(&mut self) -> Result<()> {
        for p in &self.parents {
            signal(&self.rctx, &p.done_tx)?;
        }
        let mut acks = 0;
        while acks < self.parents.len() {
            match self.recv()? {
                Msg::Ack => acks += 1,
                Msg::DoneErr(err) => {
                    self.pending_err.get_or_insert(err);
                }
                Msg::Data(_) => {}
            }
        }
        self.nblocked = self.parents.len();
        Ok(())
    }
}

/// Sends on `ch` unless the query is canceled first (Go's `signal`).  A
/// parent's thread ends only when the query is canceled or the combine is
/// dropped, so a failed send means the query was canceled.
fn signal(rctx: &Context, ch: &Sender<()>) -> Result<()> {
    select! {
        send(ch, ()) -> res => res.map_err(|_| canceled()),
        recv(rctx.done()) -> _ => Err(canceled()),
    }
}

impl Puller for Combine {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        self.start()?;
        if done {
            self.done()?;
            return Ok(None);
        }
        if let Some(err) = self.pending_err.take() {
            return Err(err);
        }
        if self.nblocked == self.parents.len() {
            self.resume_parents()?;
        }
        if self.parents.is_empty() {
            return Ok(None);
        }
        loop {
            match self.recv()? {
                Msg::Data(Ok(None)) => {
                    // EOS means the sending parent is now blocked.
                    self.nblocked += 1;
                    if self.nblocked == self.parents.len() {
                        // All parents are blocked.  Return EOS.
                        return Ok(None);
                    }
                }
                Msg::Data(res) => return res,
                Msg::Ack | Msg::DoneErr(_) => {
                    return Err(Error::new("internal error: combine out of step"));
                }
            }
        }
    }
}

/// A combine's parent and its thread (Go's `combineParent`).
struct CombineParent {
    rctx: Arc<Context>,
    parent: BoxPuller,
    result_tx: Sender<Msg>,
    done_rx: Receiver<()>,
    resume_rx: Receiver<()>,
}

impl CombineParent {
    /// Go's `combineParent.run`.  The thread ends when the query is
    /// canceled or the combine is dropped.  A panic in the parent becomes an
    /// error, since the combine would wait forever for a thread that ended.
    fn run(mut self) {
        loop {
            // Check for done before pulling, and again before sending,
            // so as not to pull or send needlessly.
            let got_done = match self.done_rx.try_recv() {
                Ok(()) => true,
                Err(TryRecvError::Empty) => false,
                Err(TryRecvError::Disconnected) => return,
            };
            if got_done {
                if !self.on_done() {
                    return;
                }
                continue;
            }
            let msg = catch_panic(|| self.parent.pull(false));
            let got_done = match self.done_rx.try_recv() {
                Ok(()) => true,
                Err(TryRecvError::Empty) => false,
                Err(TryRecvError::Disconnected) => return,
            };
            if got_done {
                if !self.on_done() {
                    return;
                }
                continue;
            }
            let eos = matches!(msg, Ok(None));
            select! {
                send(self.result_tx, Msg::Data(msg)) -> res => {
                    if res.is_err() {
                        return;
                    }
                    if eos && !self.wait_for_resume() {
                        // EOS blocks us.
                        return;
                    }
                }
                recv(self.done_rx) -> res => {
                    if res.is_err() || !self.on_done() {
                        return;
                    }
                }
                recv(self.rctx.done()) -> _ => return,
            }
        }
    }

    /// Passes done upstream, sends any error from that, acknowledges, and
    /// waits to resume.  Returns false if the thread should end.
    fn on_done(&mut self) -> bool {
        self.pass_done() && self.wait_for_resume()
    }

    /// Passes done upstream even if the stream has ended, since the done
    /// may skip the next stream (see [`StreamCount`](crate::op::StreamCount)).
    fn pass_done(&mut self) -> bool {
        if let Err(err) = catch_panic(|| self.parent.pull(true))
            && !self.send(Msg::DoneErr(err))
        {
            return false;
        }
        self.send(Msg::Ack)
    }

    fn send(&self, msg: Msg) -> bool {
        select! {
            send(self.result_tx, msg) -> res => res.is_ok(),
            recv(self.rctx.done()) -> _ => false,
        }
    }

    /// Go's `waitForResume`, but passing each done meanwhile upstream.
    /// Returns false if the thread should end.
    fn wait_for_resume(&mut self) -> bool {
        loop {
            select! {
                recv(self.done_rx) -> res => {
                    if res.is_err() || !self.pass_done() {
                        return false;
                    }
                }
                recv(self.resume_rx) -> res => return res.is_ok(),
                recv(self.rctx.done()) -> _ => return false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::op::testing::*;
    use crate::op::{Fork, Head, StreamCount};

    fn combine(rctx: &Arc<Context>, parents: Vec<BoxPuller>) -> Combine {
        Combine::new(rctx, parents)
    }

    /// Streams of different lengths: a stream ends when every parent's
    /// has ended, and empty streams are kept apart.
    #[test]
    fn streams() {
        within(10, || {
            let rctx = rctx();
            let a = Streams::boxed(vec![vec![ints(&[1]), ints(&[2])], vec![], vec![ints(&[5])]]);
            let b = Streams::boxed(vec![vec![ints(&[3])], vec![], vec![]]);
            let mut c = combine(&rctx, vec![a, b]);
            assert_eq!(sorted(drain(&mut c).unwrap()), [1, 2, 3]);
            assert_eq!(drain(&mut c).unwrap(), Vec::<i64>::new());
            assert_eq!(drain(&mut c).unwrap(), [5]);
            assert_eq!(drain(&mut c).unwrap(), Vec::<i64>::new());
        });
    }

    #[test]
    fn no_parents() {
        let rctx = rctx();
        let mut c = combine(&rctx, vec![]);
        assert!(c.pull(false).unwrap().is_none());
        assert!(c.pull(true).unwrap().is_none());
    }

    /// Done, then the next stream: every parent passes done upstream
    /// (unless already at EOS), and nothing of the old stream leaks into
    /// the new one.  Go's combine hangs or leaks here.
    #[test]
    fn done_then_next_stream() {
        within(10, || {
            let rctx = rctx();
            let stream = |k: i64| (0..20).map(|i| ints(&[k * 100 + i])).collect::<Vec<_>>();
            let (a, alog) = Streams::new(vec![stream(1), stream(3), stream(5)]);
            let (b, blog) = Streams::new(vec![stream(2), stream(4), stream(6)]);
            let mut c = combine(&rctx, vec![Box::new(a), Box::new(b)]);
            for k in [1, 3] {
                let got = int_values(&c.pull(false).unwrap().unwrap());
                assert!(got == [k * 100] || got == [(k + 1) * 100], "{got:?}");
                assert!(c.pull(true).unwrap().is_none());
            }
            let got = drain(&mut c).unwrap();
            assert_eq!(got.len(), 40);
            assert!(
                got.iter().all(|v| *v / 100 == 5 || *v / 100 == 6),
                "{got:?}"
            );
            assert_eq!(alog.dones.load(Ordering::SeqCst), 2);
            assert_eq!(blog.dones.load(Ordering::SeqCst), 2);
        });
    }

    /// Done at EOS doesn't skip the next stream of a fork, but done after
    /// that stream has started does.
    #[test]
    fn done_between_streams() {
        within(10, || {
            let rctx = rctx();
            let count = StreamCount::new();
            let (src, log) = Streams::new((1..=3).map(|i| vec![ints(&[i])]).collect());
            let fork = Fork::new(&rctx, &count, Box::new(src));
            let branches = (0..2).map(|_| Box::new(fork.add_branch()) as BoxPuller);
            let mut c = combine(&rctx, branches.collect());
            assert_eq!(drain(&mut c).unwrap(), [1, 1]);
            assert!(c.pull(true).unwrap().is_none());
            assert!(c.pull(true).unwrap().is_none());
            assert_eq!(log.dones.load(Ordering::SeqCst), 0);
            count.advance();
            assert!(c.pull(true).unwrap().is_none());
            assert_eq!(log.dones.load(Ordering::SeqCst), 1);
            count.advance();
            assert_eq!(drain(&mut c).unwrap(), [3, 3]);
        });
    }

    /// A panic in a parent is the combine's error, and done still reaches
    /// the other parents, which a fork may be waiting for.
    #[test]
    fn panic() {
        within(10, || {
            let rctx = rctx();
            let (b, log) = Streams::new(vec![vec![]]);
            let mut c = combine(&rctx, vec![Box::new(Panicker), Box::new(b)]);
            assert_eq!(c.pull(false).unwrap_err().message(), "panic: boom");
            let _ = c.pull(true);
            assert_eq!(log.dones.load(Ordering::SeqCst), 1);
        });
    }

    /// Head after a combine with "fork (count()) (pass) | head", the case
    /// Go's buffered done channel is for: one parent never ends a stream
    /// by itself.
    #[test]
    fn head_with_endless_parent() {
        within(10, || {
            let rctx = rctx();
            let a = Box::new(Endless(ints(&[7])));
            let b = Streams::boxed(vec![vec![ints(&[1])]]);
            let mut h = Head::new(Box::new(combine(&rctx, vec![a, b])), 3);
            assert_eq!(drain(&mut h).unwrap().len(), 3);
            assert_eq!(drain(&mut h).unwrap(), [7, 7, 7]);
            rctx.cancel();
        });
    }

    /// An error on one parent is the combine's error.
    #[test]
    fn error() {
        within(10, || {
            let rctx = rctx();
            let a = Box::new(Failing {
                vec: ints(&[1]),
                n: 3,
                on_done: false,
            });
            let b = Streams::boxed(vec![vec![ints(&[2])]]);
            let mut c = combine(&rctx, vec![a, b]);
            assert_eq!(drain(&mut c).unwrap_err().message(), "failed");
            rctx.cancel();
        });
    }

    /// An error passing done upstream is the next pull's error.
    #[test]
    fn error_on_done() {
        within(10, || {
            let rctx = rctx();
            let a = Box::new(Failing {
                vec: ints(&[1]),
                n: 100,
                on_done: true,
            });
            let mut c = combine(&rctx, vec![a]);
            assert!(c.pull(false).unwrap().is_some());
            assert!(c.pull(true).unwrap().is_none());
            assert_eq!(c.pull(false).unwrap_err().message(), "failed on done");
            rctx.cancel();
        });
    }

    /// Dropping a combine whose parents are blocked ends their threads
    /// (they'd otherwise run on, as nothing cancels the query).
    #[test]
    fn drop_ends_threads() {
        within(10, || {
            let rctx = rctx();
            let (src, log) = Streams::new(vec![vec![ints(&[1]); 1000]]);
            let mut c = combine(&rctx, vec![Box::new(src), Box::new(Endless(ints(&[2])))]);
            assert!(c.pull(false).unwrap().is_some());
            drop(c);
            std::thread::sleep(std::time::Duration::from_millis(50));
            let pulls = log.pulls.load(Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert_eq!(log.pulls.load(Ordering::SeqCst), pulls);
            assert!(pulls < 10, "{pulls}");
        });
    }
}

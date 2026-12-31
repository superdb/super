//! The mux, which collects a query's outputs (Go's `runtime/op/mux.go`).
//!
//! This is where the runtime first uses threads: Go's mux drives each leaf
//! of the flowgraph from a goroutine, and this one from a thread, with the
//! leaves' output operators sending on a channel that the mux receives
//! from.  Go's channel is unbuffered; this one buffers a few small vectors
//! (see [`Outputs::send`]).

// With the single-thread feature, the threaded code here is unused.
#![cfg_attr(
    feature = "single-thread",
    allow(dead_code, unused_imports, unused_variables)
)]

use std::any::Any as StdAny;
use std::collections::{BTreeSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crossbeam_channel::{Receiver, Sender, select};
use superdb_vector::{Any, Labeled};

use crate::context::{Context, canceled};
use crate::error::{Error, Result};
use crate::vio::{BoxPuller, Puller};

/// The channel on which a query's output operators send labeled vectors
/// to the mux (Go's `Outputs`).
pub struct Outputs {
    tx: Sender<MuxResult>,
    rx: Receiver<MuxResult>,
    /// The labels of the output operators.
    labels: Mutex<BTreeSet<String>>,
}

impl Default for Outputs {
    fn default() -> Outputs {
        Outputs::new()
    }
}

impl Outputs {
    /// Go's `NewOutputs`.
    pub fn new() -> Outputs {
        // Single-threaded, the mux pulls a leaf only when the channel is
        // empty, and a pull sends what it outputs, so the channel holds
        // what one pull sends.
        #[cfg(feature = "single-thread")]
        let (tx, rx) = crossbeam_channel::unbounded();
        #[cfg(not(feature = "single-thread"))]
        let (tx, rx) = crossbeam_channel::bounded(BUFFERED);
        Outputs {
            tx,
            rx,
            labels: Mutex::new(BTreeSet::new()),
        }
    }

    pub(crate) fn add_label(&self, label: &str) {
        self.labels.lock().unwrap().insert(label.to_string());
    }

    fn sorted_labels(&self) -> VecDeque<String> {
        self.labels.lock().unwrap().iter().cloned().collect()
    }

    /// Sends `vec` labeled `label` to the mux, or fails if the query is
    /// canceled first.
    ///
    /// As Go's unbuffered channel, a send waits until the mux receives the
    /// vector, but a vector of fewer than [`SMALL`] values is buffered (up
    /// to [`BUFFERED`] of them): handing a vector between threads costs a
    /// few microseconds (Go's goroutines are much cheaper to switch), which
    /// for small vectors (e.g., at a small `-inputcap`) was most of the
    /// time of a query that outputs them.  Waiting for a larger vector to
    /// be received keeps what the channel holds small.  A pump's vectors
    /// and its end are received in the order they're sent.
    pub(crate) fn send(&self, rctx: &Context, label: &str, vec: Any) -> Result<()> {
        // Single-threaded, the mux receives only after the pull that sends
        // returns, so nothing waits.
        let wait = cfg!(not(feature = "single-thread")) && vec.len() >= SMALL;
        let (ack, received) = if !wait {
            (None, None)
        } else {
            let (tx, rx) = crossbeam_channel::bounded(1);
            (Some(tx), Some(rx))
        };
        let res = MuxResult {
            vec: Some(vec),
            label: label.to_string(),
            err: None,
            pumped: false,
            ack,
        };
        select! {
            send(self.tx, res) -> r => r.map_err(|_| canceled())?,
            recv(rctx.done()) -> _ => return Err(canceled()),
        }
        if let Some(received) = received {
            select! {
                recv(received) -> r => r.map_err(|_| canceled())?,
                recv(rctx.done()) -> _ => return Err(canceled()),
            }
        }
        Ok(())
    }
}

/// Vectors of fewer values than this are sent without waiting for the mux
/// to receive them (see [`Outputs::send`]).
const SMALL: u32 = 64;

/// The most vectors the channel to the mux holds.
const BUFFERED: usize = 64;

struct MuxResult {
    vec: Option<Any>,
    label: String,
    err: Option<Error>,
    /// True when a pump is done (with `err` if it failed).
    pumped: bool,
    /// Told when the mux receives the vector, if its sender waits for that.
    ack: Option<Sender<()>>,
}

/// Collects the outputs of a query (Go's `Mux`).  The query's output
/// operators send vectors on its [`Outputs`], and the mux returns each one
/// labeled with the name of its output.  The mux drives the leaves of the
/// flowgraph, each of which ends in an output operator, with a pump for
/// each leaf: a thread that pulls the leaf until EOS.
///
/// When all of the pumps are done, no operator can send, so the mux
/// returns an end of channel (a labeled `None`) for each output's label
/// and then EOS, and it cancels the query.
pub struct Mux {
    rctx: Arc<Context>,
    outputs: Arc<Outputs>,
    pumps: Vec<BoxPuller>,
    threads: Vec<JoinHandle<()>>,
    started: bool,
    running: usize,
    ends: VecDeque<String>,
}

impl Mux {
    /// Go's `NewMux`: a mux for `outputs` and the leaves of a query's
    /// flowgraph, `pumps`.
    pub fn new(rctx: &Arc<Context>, outputs: Arc<Outputs>, pumps: Vec<BoxPuller>) -> Mux {
        Mux {
            rctx: rctx.clone(),
            outputs,
            running: pumps.len(),
            pumps,
            threads: Vec::new(),
            started: false,
            ends: VecDeque::new(),
        }
    }

    #[cfg(feature = "single-thread")]
    fn start(&mut self) {}

    #[cfg(not(feature = "single-thread"))]
    fn start(&mut self) {
        for pump in self.pumps.drain(..) {
            let rctx = self.rctx.clone();
            let outputs = self.outputs.clone();
            let handle = std::thread::Builder::new()
                .name("superdb-mux-pump".into())
                .spawn(move || run_pump(&rctx, &outputs, pump))
                .expect("spawn a mux pump thread");
            self.threads.push(handle);
        }
    }
}

/// Go's `pump`: pulls `p` until EOS or an error and then tells the mux
/// that it's done.  An output operator's vectors and then this end go on
/// one channel in order (see [`Outputs::send`]), so the mux receives all
/// of `p`'s vectors before its end.  A
/// panic becomes an error, as Go's `Catcher` makes it.
fn run_pump(rctx: &Context, outputs: &Outputs, mut p: BoxPuller) {
    let err = loop {
        match catch_unwind(AssertUnwindSafe(|| p.pull(false))) {
            Ok(Ok(Some(_))) => {}
            Ok(Ok(None)) => break None,
            Ok(Err(err)) => break Some(err),
            Err(panic) => break Some(Error::new(format!("panic: {}", panic_message(&panic)))),
        }
    };
    let res = MuxResult {
        vec: None,
        label: String::new(),
        err,
        pumped: true,
        ack: None,
    };
    select! {
        send(outputs.tx, res) -> _ => {},
        recv(rctx.done()) -> _ => {},
    }
}

/// Runs `f`, making a panic an error.
pub(crate) fn catch_panic<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(f))
        .unwrap_or_else(|panic| Err(Error::new(format!("panic: {}", panic_message(&panic)))))
}

pub(crate) fn panic_message(panic: &Box<dyn StdAny + Send>) -> String {
    if let Some(s) = panic.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

#[cfg(feature = "single-thread")]
impl Mux {
    /// Single-threaded, the pumps run one after another on the mux's
    /// thread: pulls the first pump once (an output operator sends its
    /// next vector), and when it's done, sends its end as its thread would
    /// and drops it.
    fn pump_once(&mut self) {
        let Some(p) = self.pumps.first_mut() else {
            return;
        };
        let err = match catch_unwind(AssertUnwindSafe(|| p.pump())) {
            Ok(Ok(true)) => return,
            Ok(Ok(false)) => None,
            Ok(Err(err)) => Some(err),
            Err(panic) => Some(Error::new(format!("panic: {}", panic_message(&panic)))),
        };
        drop(self.pumps.remove(0));
        let _ = self.outputs.tx.send(MuxResult {
            vec: None,
            label: String::new(),
            err,
            pumped: true,
            ack: None,
        });
    }
}

impl Puller for Mux {
    /// Returns the next vector from any output.  `done` is ignored since
    /// the mux doesn't pull from the flowgraph: to stop a query early,
    /// cancel its context (or drop the mux).
    fn pull(&mut self, _done: bool) -> Result<Option<Any>> {
        if !self.started {
            self.started = true;
            self.start();
        }
        while self.running != 0 {
            // Go's select picks at random between a pending output and
            // cancellation; checking first makes a canceled query stop.
            self.rctx.err()?;
            #[cfg(feature = "single-thread")]
            let res = match self.outputs.rx.try_recv() {
                Ok(res) => res,
                Err(_) => {
                    self.pump_once();
                    continue;
                }
            };
            #[cfg(not(feature = "single-thread"))]
            let res = select! {
                recv(self.outputs.rx) -> res => res.expect("the mux holds a sender"),
                recv(self.rctx.done()) -> _ => return Err(canceled()),
            };
            if let Some(ack) = &res.ack {
                let _ = ack.send(());
            }
            if let Some(err) = res.err {
                self.rctx.cancel();
                return Err(err);
            }
            if !res.pumped {
                return Ok(Some(Labeled::new(res.vec, res.label).into()));
            }
            self.running -= 1;
            if self.running == 0 {
                self.ends = self.outputs.sorted_labels();
            }
        }
        if let Some(label) = self.ends.pop_front() {
            return Ok(Some(Labeled::new(None, label).into()));
        }
        self.rctx.cancel();
        Ok(None)
    }
}

impl Drop for Mux {
    /// Cancels the query and waits for the pumps to finish (as Go's
    /// `Query.Pull(true)` and `Context.Cancel` do).
    fn drop(&mut self) {
        self.rctx.cancel();
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use superdb_vector::Int;
    use superdb_vector::types::Type;

    use super::*;
    use crate::op::Output;
    use crate::vio::VecPuller;

    fn ints(v: Vec<i64>) -> Any {
        Int::new(Type::INT64, v).into()
    }

    fn label_of(vec: &Any) -> (Option<u32>, String) {
        match vec {
            Any::Labeled(l) => (l.any.as_ref().map(|a| a.len()), l.label.clone()),
            _ => panic!("unlabeled vector from the mux"),
        }
    }

    /// Two leaves on threads: every vector arrives labeled, then an end
    /// of channel for each label in sorted order, then EOS.
    #[test]
    fn two_outputs() {
        let rctx = Context::new(superdb::Context::new());
        let outputs = Arc::new(Outputs::new());
        let leaf = |label: &str, vecs: Vec<Any>| -> BoxPuller {
            Box::new(Output::new(
                &rctx,
                Box::new(VecPuller::new(vecs)),
                Some(outputs.clone()),
                label,
            ))
        };
        let leaves = vec![
            leaf("main", vec![ints(vec![1, 2]), ints(vec![3])]),
            leaf("b", vec![ints(vec![4, 5, 6])]),
        ];
        let mut mux = Mux::new(&rctx, outputs.clone(), leaves);
        let mut got = Vec::new();
        while let Some(vec) = mux.pull(false).unwrap() {
            got.push(label_of(&vec));
        }
        let (data, ends) = got.split_at(3);
        let mut data = data.to_vec();
        data.sort();
        assert_eq!(
            data,
            [
                (Some(1), "main".to_string()),
                (Some(2), "main".to_string()),
                (Some(3), "b".to_string()),
            ]
        );
        assert_eq!(ends, [(None, "b".to_string()), (None, "main".to_string())]);
    }

    struct Panicker;

    impl Puller for Panicker {
        fn pull(&mut self, _: bool) -> Result<Option<Any>> {
            panic!("boom")
        }
    }

    /// A panic in a leaf's thread is the query's error.
    #[test]
    fn panic_is_error() {
        let rctx = Context::new(superdb::Context::new());
        let outputs = Arc::new(Outputs::new());
        let mut mux = Mux::new(&rctx, outputs, vec![Box::new(Panicker)]);
        let err = mux.pull(false).unwrap_err();
        assert_eq!(err.message(), "panic: boom");
    }

    /// An endless leaf blocked sending to the mux: dropping the mux
    /// cancels the query and joins the leaf's thread.
    #[test]
    #[cfg_attr(
        feature = "single-thread",
        ignore = "a leaf has no thread on one thread"
    )]
    fn drop_cancels() {
        struct Endless;
        impl Puller for Endless {
            fn pull(&mut self, _: bool) -> Result<Option<Any>> {
                Ok(Some(Int::new(Type::INT64, vec![1]).into()))
            }
        }
        let rctx = Context::new(superdb::Context::new());
        let outputs = Arc::new(Outputs::new());
        let leaf: BoxPuller = Box::new(Output::new(
            &rctx,
            Box::new(Endless),
            Some(outputs.clone()),
            "main",
        ));
        let mut mux = Mux::new(&rctx, outputs, vec![leaf]);
        assert!(mux.pull(false).unwrap().is_some());
        drop(mux);
        assert!(rctx.err().is_err());
    }

    /// A leaf that sends endlessly, waiting in its send without watching
    /// for cancellation (as a thread does between the moment it's parked
    /// and when it sees the query canceled), so its output is pending
    /// whenever the mux pulls.
    struct Endless {
        rctx: Arc<Context>,
        outputs: Arc<Outputs>,
    }

    impl Puller for Endless {
        fn pull(&mut self, _done: bool) -> Result<Option<Any>> {
            loop {
                let res = MuxResult {
                    vec: Some(ints(vec![1])),
                    label: "main".into(),
                    err: None,
                    pumped: false,
                    ack: None,
                };
                let wait = std::time::Duration::from_millis(50);
                match self.outputs.tx.send_timeout(res, wait) {
                    Ok(()) => return Ok(Some(ints(vec![1]))),
                    Err(crossbeam_channel::SendTimeoutError::Timeout(_)) => self.rctx.err()?,
                    Err(_) => return Err(canceled()),
                }
            }
        }
    }

    /// Once the query is canceled, the mux returns an error even with an
    /// output pending, which select alone would pick half of the time.
    #[test]
    fn canceled_with_output_pending() {
        let rctx = Context::new(superdb::Context::new());
        let outputs = Arc::new(Outputs::new());
        let leaf = Endless {
            rctx: rctx.clone(),
            outputs: outputs.clone(),
        };
        let mut mux = Mux::new(&rctx, outputs, vec![Box::new(leaf)]);
        assert!(mux.pull(false).unwrap().is_some());
        rctx.cancel();
        for i in 0..64 {
            // Let the leaf park in its send.
            std::thread::sleep(std::time::Duration::from_millis(2));
            assert!(mux.pull(false).is_err(), "pull {i} after cancel");
        }
    }

    // A pump doesn't wait for the mux to receive a small vector, which
    // costs a switch between threads a vector (most of the time of a
    // query at -inputcap 1), but it does for a large one, which keeps
    // what the channel holds small.
    #[test]
    #[cfg_attr(
        feature = "single-thread",
        ignore = "tests the channel between threads"
    )]
    fn small_vectors_are_buffered() {
        let rctx = Context::new(superdb::Context::new());
        let outputs = Arc::new(Outputs::new());
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        let (r, o) = (rctx.clone(), outputs.clone());
        let pump = std::thread::spawn(move || {
            for i in 0..BUFFERED as i64 {
                o.send(&r, "main", ints(vec![i])).unwrap();
            }
            done_tx.send(()).unwrap();
            o.send(&r, "main", ints((0..SMALL as i64).collect()))
                .unwrap();
            done_tx.send(()).unwrap();
        });
        // Nothing receives yet.  (A broken send waits forever: the timeout
        // is only so the test fails.)
        done_rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("small vectors were sent without the mux receiving them");
        for i in 0..BUFFERED as i64 {
            let res = outputs.rx.recv().unwrap();
            assert_eq!(res.vec.unwrap().len(), 1, "vector {i}");
            assert!(res.ack.is_none());
        }
        let res = outputs.rx.recv().unwrap();
        assert_eq!(res.vec.as_ref().unwrap().len(), SMALL);
        // The large vector is received but not yet acknowledged, so its
        // sender still waits.
        assert!(done_rx.try_recv().is_err());
        res.ack.unwrap().send(()).unwrap();
        done_rx.recv().unwrap();
        pump.join().unwrap();
    }

    // Vectors from a pump, small and large, arrive in order, and then its
    // end.  (A guard for the buffering: with Go's rendezvous channel, as
    // before it, this can't fail.)
    #[test]
    fn mixed_vectors_keep_their_order() {
        let rctx = Context::new(superdb::Context::new());
        let outputs = Arc::new(Outputs::new());
        let sizes: Vec<i64> = (0..500).map(|i| [1, 3, 64, 2, 200][i % 5]).collect();
        let vecs = sizes.iter().map(|&n| ints((0..n).collect())).collect();
        let leaf: BoxPuller = Box::new(Output::new(
            &rctx,
            Box::new(VecPuller::new(vecs)),
            Some(outputs.clone()),
            "main",
        ));
        let mut mux = Mux::new(&rctx, outputs, vec![leaf]);
        let mut got = Vec::new();
        while let Some(vec) = mux.pull(false).unwrap() {
            got.push(label_of(&vec));
        }
        let want: Vec<_> = sizes
            .iter()
            .map(|&n| (Some(n as u32), "main".to_string()))
            .chain([(None, "main".to_string())])
            .collect();
        assert_eq!(got, want);
    }

    // Single-threaded, the mux returns each vector before it pulls the
    // next, so a query that's stopped early doesn't read all of its input
    // and hold its output in memory.
    #[test]
    #[cfg(feature = "single-thread")]
    fn output_is_returned_as_it_comes() {
        struct Counter(Arc<Mutex<i64>>);
        impl Puller for Counter {
            fn pull(&mut self, _: bool) -> Result<Option<Any>> {
                let mut n = self.0.lock().unwrap();
                *n += 1;
                Ok((*n <= 100).then(|| ints(vec![*n])))
            }
        }
        let rctx = Context::new(superdb::Context::new());
        let outputs = Arc::new(Outputs::new());
        let pulls = Arc::new(Mutex::new(0));
        let parent = Box::new(Counter(pulls.clone()));
        let leaf = Output::new(&rctx, parent, Some(outputs.clone()), "main");
        let mut mux = Mux::new(&rctx, outputs, vec![Box::new(leaf)]);
        for want in 1..=3 {
            assert!(mux.pull(false).unwrap().is_some());
            assert_eq!(*pulls.lock().unwrap(), want);
        }
    }
}

//! Helpers for the unit tests of the fan-out and fan-in operators.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crossbeam_channel::RecvTimeoutError;
use std::time::Duration;

use superdb_vector::types::Type;
use superdb_vector::{Any, Int, to_values};

use crate::context::Context;
use crate::error::{Error, Result};
use crate::vio::{BoxPuller, Puller};

pub(crate) fn rctx() -> Arc<Context> {
    Context::new(superdb::Context::new())
}

pub(crate) fn ints(v: &[i64]) -> Any {
    Int::new(Type::INT64, v.to_vec()).into()
}

pub(crate) fn bools(v: &[bool]) -> Any {
    let mut bits = superdb_vector::bitvec::Bits::new_false(v.len() as u32);
    for (i, &b) in v.iter().enumerate() {
        bits.set_to(i as u32, b);
    }
    superdb_vector::Bool::new(bits).into()
}

/// The values of `vec`, which must be int64s (or nulls, as `i64::MIN`).
pub(crate) fn int_values(vec: &Any) -> Vec<i64> {
    to_values(vec)
        .unwrap()
        .into_iter()
        .map(|v| match v {
            superdb::Value::Int64(i) => i,
            superdb::Value::Null => i64::MIN,
            v => panic!("not an int64: {v:?}"),
        })
        .collect()
}

/// Pulls `p` to EOS and returns the values, or the first error.
pub(crate) fn drain(p: &mut dyn Puller) -> Result<Vec<i64>> {
    let mut out = Vec::new();
    while let Some(vec) = p.pull(false)? {
        out.extend(int_values(&vec));
    }
    Ok(out)
}

pub(crate) fn sorted(mut v: Vec<i64>) -> Vec<i64> {
    v.sort();
    v
}

/// What a [`Streams`] puller has been asked to do.
#[derive(Default)]
pub(crate) struct Log {
    pub(crate) pulls: AtomicUsize,
    pub(crate) dones: AtomicUsize,
}

/// A source of several streams, as a subquery's source is: each stream is
/// a list of vectors, then EOS.  Done ends the current stream.  After the
/// last stream it returns EOS.
pub(crate) struct Streams {
    streams: Vec<Vec<Any>>,
    stream: usize,
    next: usize,
    log: Arc<Log>,
}

impl Streams {
    pub(crate) fn new(streams: Vec<Vec<Any>>) -> (Streams, Arc<Log>) {
        let log = Arc::new(Log::default());
        let s = Streams {
            streams,
            stream: 0,
            next: 0,
            log: log.clone(),
        };
        (s, log)
    }

    pub(crate) fn boxed(streams: Vec<Vec<Any>>) -> BoxPuller {
        Box::new(Streams::new(streams).0)
    }

    fn end_stream(&mut self) {
        self.stream += 1;
        self.next = 0;
    }
}

impl Puller for Streams {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.log.dones.fetch_add(1, Ordering::SeqCst);
            self.end_stream();
            return Ok(None);
        }
        self.log.pulls.fetch_add(1, Ordering::SeqCst);
        let Some(stream) = self.streams.get(self.stream) else {
            return Ok(None);
        };
        if let Some(vec) = stream.get(self.next) {
            self.next += 1;
            return Ok(Some(vec.clone()));
        }
        self.end_stream();
        Ok(None)
    }
}

/// Returns `n` vectors of `vec` and then an error (or, with `done`, fails
/// when passed done).
pub(crate) struct Failing {
    pub(crate) vec: Any,
    pub(crate) n: usize,
    pub(crate) on_done: bool,
}

impl Puller for Failing {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            if self.on_done {
                return Err(Error::new("failed on done"));
            }
            return Ok(None);
        }
        if self.n == 0 {
            return Err(Error::new("failed"));
        }
        self.n -= 1;
        Ok(Some(self.vec.clone()))
    }
}

/// Returns the same vector forever.
pub(crate) struct Endless(pub(crate) Any);

impl Puller for Endless {
    fn pull(&mut self, _done: bool) -> Result<Option<Any>> {
        Ok(Some(self.0.clone()))
    }
}

/// Panics when pulled.
pub(crate) struct Panicker;

impl Puller for Panicker {
    fn pull(&mut self, _done: bool) -> Result<Option<Any>> {
        panic!("boom")
    }
}

/// Runs `f` on a thread and fails the test if it takes longer than `secs`
/// (as a hang would).
pub(crate) fn within<T: Send + 'static>(secs: u64, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = crossbeam_channel::bounded(1);
    let handle = std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(out) => out,
        Err(RecvTimeoutError::Timeout) => panic!("timed out after {secs}s"),
        Err(RecvTimeoutError::Disconnected) => match handle.join() {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(()) => unreachable!("sent nothing"),
        },
    }
}

//! Reading JSON into vectors, in parallel (Go's `sio/jsonio` reader as
//! the runtime uses it).
//!
//! As in Go, a reader splits the input into batches of values (at most
//! `-inputcap` values or about 16 MiB, see [`Stream`]) on a thread of its
//! own, and the batches are parsed into vectors on several threads.  Go's
//! scanners take the vectors in whatever order they finish; here they're
//! delivered in input order, so results are the same as reading serially.
//! Each batch's values are built straight into vectors with the types the
//! value reader gives them ([`VectorBuilder`]).
//!
//! Memory is bounded: the reading thread reads a batch only while fewer
//! than [`Reader`]'s number of workers are read and not yet taken.
//!
//! Stopping early (`pull(true)`, cancellation or drop) waits for nothing:
//! the reading thread may be blocked reading a pipe, so it's never joined.
//! It finds that the reader is gone when it next has a batch to queue, and
//! the parsing threads end once they've parsed what they hold.
//!
//! A small input from a file or memory (one batch) is parsed on the
//! caller's thread, with no threads started.  With `-json.maps`, map
//! detection carries over from batch to batch, so the batches are parsed
//! in order on one thread, as the value reader parses them.

// With the single-thread feature, the threaded code here is unused.
#![cfg_attr(
    feature = "single-thread",
    allow(dead_code, unused_imports, unused_variables)
)]

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Arc;

use crossbeam_channel::{Receiver, Sender, bounded, select, unbounded};
use superdb_sio::anyio::{Input, Source};
use superdb_sio::jsonio::{
    Batch, BytesTable, DEFAULT_BYTE_CAP, DEFAULT_INPUT_CAP, MapPaths, ReaderOpts, Stream,
    VectorBuilder,
};
use superdb_vector::Any;
use superdb_vector::projection::Projection;

use crate::context::{Context, canceled};
use crate::error::{Error, Result};
use crate::exec::sio_error;
use crate::vio::Puller;

/// What building a batch gives: its vector, if it has values, and the
/// error after them, if any.
type Built = (Option<Any>, Option<superdb_sio::Error>);
/// A batch's outcome, or the panic of the thread that built it.
type Outcome = std::thread::Result<Built>;
/// The outcomes of a group of batches, in order, up to any panic.
type Outcomes = Vec<Outcome>;
/// The input as the reading thread reads it.
type Batches = Stream<Box<dyn std::io::Read + Send>>;

/// A puller of the vectors of a JSON input.
pub struct Reader {
    rctx: Arc<Context>,
    state: State,
    /// The error after the values of the last vector returned.
    err: Option<Error>,
}

enum State {
    Start(Input, Opts),
    /// One batch, parsed on the caller's thread.
    Inline(Box<Batch>, Opts),
    /// Batches read and parsed on the caller's thread, one at a time
    /// (with the single-thread feature).
    #[cfg(feature = "single-thread")]
    Serial(Box<Serial>),
    Concurrent(Concurrent),
    Done,
}

#[derive(Clone)]
struct Opts {
    input_cap: usize,
    byte_cap: usize,
    maps: bool,
    /// The data to build (see [`VectorBuilder::with_projection`]).
    projection: Projection,
    /// The most parsing threads, and the budget of bytes in flight.
    max_workers: usize,
    budget: u64,
}

impl Reader {
    /// A reader of `input` (after any byte order mark) in batches of
    /// `input_cap` values (zero is the default) with `opts`.
    pub fn new(
        rctx: &Arc<Context>,
        input: Input,
        input_cap: usize,
        opts: &ReaderOpts,
        projection: &Projection,
    ) -> Reader {
        let opts = Opts {
            input_cap: if input_cap == 0 {
                DEFAULT_INPUT_CAP
            } else {
                input_cap
            },
            byte_cap: if opts.input_cap_bytes == 0 {
                DEFAULT_BYTE_CAP
            } else {
                opts.input_cap_bytes
            },
            maps: opts.maps,
            projection: projection.clone(),
            max_workers: max_workers(),
            budget: BUDGET,
        };
        Reader {
            rctx: rctx.clone(),
            state: State::Start(input, opts),
            err: None,
        }
    }

    /// Reads the start of the input: a stream starts the threads at once,
    /// since reading it may block; a file or bytes in memory is read up to
    /// its second batch here, and parsed here if it has only one.
    fn start(&mut self) -> Result<()> {
        let State::Start(input, opts) = std::mem::replace(&mut self.state, State::Done) else {
            unreachable!("not starting")
        };
        let (r, blocking): (Box<dyn std::io::Read + Send>, bool) = match input.into_source() {
            Source::Seek(r) => (Box::new(r), false),
            Source::Stream(r) => (r, true),
        };
        let mut stream = Stream::new(r, opts.input_cap, opts.byte_cap);
        let mut seed = Vec::new();
        if !blocking {
            self.rctx.err()?;
            let Some(first) = stream.next() else {
                return Ok(());
            };
            if first.err.is_some() {
                self.state = State::Inline(Box::new(first), opts);
                return Ok(());
            }
            match stream.next() {
                None => {
                    self.state = State::Inline(Box::new(first), opts);
                    return Ok(());
                }
                Some(second) => seed = vec![first, second],
            }
        }
        self.state = self.started(stream, seed, opts)?;
        Ok(())
    }

    /// The state that reads `stream` after `seed`, on one thread.
    #[cfg(feature = "single-thread")]
    fn started(&self, stream: Batches, seed: Vec<Batch>, opts: Opts) -> Result<State> {
        Ok(State::Serial(Box::new(Serial {
            builder: VectorBuilder::with_projection(&self.rctx.sctx, &opts.projection),
            maps: opts.maps.then(MapPaths::default),
            stream,
            seed: seed.into(),
        })))
    }

    /// The state that reads `stream` after `seed`, on threads.
    #[cfg(not(feature = "single-thread"))]
    fn started(&self, stream: Batches, seed: Vec<Batch>, opts: Opts) -> Result<State> {
        let max = if opts.maps { 1 } else { opts.max_workers };
        Ok(State::Concurrent(Concurrent::start(
            &self.rctx,
            stream,
            seed,
            max,
            opts.budget,
            opts.maps,
            opts.projection.clone(),
        )?))
    }

    /// Returns the vector of `built`, keeping its error for the next pull,
    /// or the error if there are no values.
    fn outcome(&mut self, built: Built) -> Result<Option<Any>> {
        let (vec, err) = built;
        let err = err.map(sio_error);
        if err.is_some() {
            self.state = State::Done;
        }
        match vec {
            Some(vec) => {
                self.err = err;
                Ok(Some(vec))
            }
            None => match err {
                Some(err) => Err(err),
                None => Ok(None),
            },
        }
    }
}

impl Puller for Reader {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.state = State::Done;
            self.err = None;
            return Ok(None);
        }
        if let Some(err) = self.err.take() {
            return Err(err);
        }
        loop {
            match &mut self.state {
                State::Start(..) => self.start()?,
                State::Inline(..) => {
                    let State::Inline(batch, opts) =
                        std::mem::replace(&mut self.state, State::Done)
                    else {
                        unreachable!()
                    };
                    let mut b = VectorBuilder::with_projection(&self.rctx.sctx, &opts.projection);
                    let mut maps = opts.maps.then(MapPaths::default);
                    let built = b.build(&batch, maps.as_mut());
                    return self.outcome(built);
                }
                #[cfg(feature = "single-thread")]
                State::Serial(s) => {
                    self.rctx.err()?;
                    let Some(batch) = s.seed.pop_front().or_else(|| s.stream.next()) else {
                        self.state = State::Done;
                        return Ok(None);
                    };
                    let built = s.builder.build(&batch, s.maps.as_mut());
                    if let (None, None) = built {
                        continue;
                    }
                    return self.outcome(built);
                }
                State::Concurrent(c) => match c.next(&self.rctx)? {
                    None => {
                        self.state = State::Done;
                        return Ok(None);
                    }
                    Some(built) => {
                        if let (None, None) = built {
                            continue;
                        }
                        return self.outcome(built);
                    }
                },
                State::Done => return Ok(None),
            }
        }
    }
}

/// A reader's batches on one thread (see [`State::Serial`]).
#[cfg(feature = "single-thread")]
struct Serial {
    stream: Batches,
    /// The batches read while starting.
    seed: std::collections::VecDeque<Batch>,
    builder: VectorBuilder,
    /// Map detection, which carries over from batch to batch.
    maps: Option<MapPaths>,
}

/// The most threads that parse batches: the available CPUs, up to
/// [`MAX_WORKERS`].
fn max_workers() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(MAX_WORKERS))
}

/// More parsing threads than this gain nothing: the thread that splits
/// the input into values (as Go's does) keeps up with about this many,
/// and on inputs whose values have many types (whose types the threads
/// create in the query's shared context) more threads cost CPU.
const MAX_WORKERS: usize = 4;

/// The most bytes of input in the batches read and not yet taken by the
/// puller (unless one batch is larger).
const BUDGET: u64 = 64 * 1024 * 1024;

/// The most bytes of input, and the most batches, in a group of batches
/// that a parsing thread takes at once (see [`read`]).
const GROUP_BYTES: usize = 1 << 20;
const GROUP_BATCHES: usize = 1024;

/// A group of batches' place in input order: the receiver of their
/// outcomes, and their size.
type Slot = (Receiver<Outcomes>, u64);
/// Makes the builder of a parsing thread.
type NewBuilder = Arc<dyn Fn() -> VectorBuilder + Send + Sync>;
/// A group of batches for a parsing thread, with the sender of their
/// outcomes.
type Work = (Vec<Batch>, Sender<Outcomes>);

/// The threads of a reader: one reads the batches and queues each for a
/// parsing thread and, in input order, a receiver of its outcome for the
/// puller.
///
/// One parsing thread starts with the reader.  Another starts when the
/// puller waits for a batch while a later one waits to be parsed (so
/// parsing is behind reading), up to `max`: when reading is what takes
/// time, more threads would only cost more.
struct Concurrent {
    /// The batches' slots, in input order.
    order: Receiver<Slot>,
    /// The sizes of the batches the puller has taken, for the reading
    /// thread's budget.
    taken: Sender<u64>,
    /// The batches waiting for a parsing thread, for starting more.
    work: Receiver<Work>,
    /// Dropped with the reader, which lets the parsing threads end.  They
    /// wait for it rather than end as soon as the input does, since a
    /// thread's allocations, which the vectors it built hold, are freed
    /// faster while it lives.
    _stop: Sender<()>,
    stop_rx: Receiver<()>,
    /// The tables of parsed batches, given back to the reading thread
    /// for reuse (see [`Stream::recycle`]).
    spare: Sender<BytesTable>,
    builder: NewBuilder,
    maps: bool,
    workers: usize,
    max: usize,
    /// The outcomes of the group of batches being taken, in order.
    pending: std::collections::VecDeque<Outcome>,
    /// The groups taken.
    groups: u64,
}

impl Concurrent {
    fn start(
        rctx: &Arc<Context>,
        stream: Batches,
        seed: Vec<Batch>,
        max: usize,
        budget: u64,
        maps: bool,
        projection: Projection,
    ) -> Result<Concurrent> {
        // A batch is read only while fewer than max + 1 are queued for the
        // puller, and their bytes are within the budget.
        let (order_tx, order) = bounded::<Slot>(max + 1);
        let (work_tx, work) = unbounded::<Work>();
        let (taken, taken_rx) = unbounded::<u64>();
        let (stop, stop_rx) = bounded::<()>(0);
        let (spare, spare_rx) = unbounded::<BytesTable>();
        let mut c = Concurrent {
            order,
            taken,
            work,
            _stop: stop,
            stop_rx,
            spare,
            builder: {
                let sctx = rctx.sctx.clone();
                Arc::new(move || VectorBuilder::with_projection(&sctx, &projection))
            },
            maps,
            workers: 0,
            max,
            pending: Default::default(),
            groups: 0,
        };
        c.add_worker()?;
        spawn(
            "json reader",
            Box::new(move || read(stream, seed, order_tx, work_tx, taken_rx, spare_rx, budget)),
        )?;
        // The threads aren't joined (see the module's comment).
        Ok(c)
    }

    fn add_worker(&mut self) -> Result<()> {
        let work = self.work.clone();
        let stop = self.stop_rx.clone();
        let spare = self.spare.clone();
        let builder = self.builder.clone();
        let maps = self.maps;
        spawn(
            "json parser",
            Box::new(move || parse(builder, work, spare, stop, maps)),
        )?;
        self.workers += 1;
        Ok(())
    }

    /// The next batch's outcome, in input order, or `None` at the end.
    fn next(&mut self, rctx: &Context) -> Result<Option<Built>> {
        rctx.err()?;
        if self.pending.is_empty() {
            let Some(outcomes) = self.next_group(rctx)? else {
                return Ok(None);
            };
            self.pending = outcomes.into();
            self.groups += 1;
        }
        match self.pending.pop_front() {
            Some(Ok(built)) => Ok(Some(built)),
            Some(Err(panic)) => resume_unwind(panic),
            None => Ok(Some((None, None))),
        }
    }

    /// The outcomes of the next group of batches, in input order, or `None`
    /// at the end.
    fn next_group(&mut self, rctx: &Context) -> Result<Option<Outcomes>> {
        let (slot, size) = select! {
            recv(self.order) -> slot => match slot {
                Ok(slot) => slot,
                Err(_) => return Ok(None),
            },
            recv(rctx.done()) -> _ => return Err(canceled()),
        };
        if slot.is_empty() && !self.work.is_empty() && self.workers < self.max {
            self.add_worker()?;
        }
        let outcome = select! {
            recv(slot) -> outcome => outcome.expect("a batch's outcome"),
            recv(rctx.done()) -> _ => return Err(canceled()),
        };
        let _ = self.taken.send(size);
        Ok(Some(outcome))
    }
}

fn spawn(name: &str, f: Box<dyn FnOnce() + Send>) -> Result<()> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(f)
        .map(drop)
        .map_err(|e| Error::new(format!("json: can't start a thread: {e}")))
}

/// The reading thread: queues the batches, `seed` first, until the input
/// ends, a batch ends with an error, or the reader is gone.
///
/// Small batches (e.g., with a small `-inputcap`) are queued in groups,
/// so that each handoff between threads carries enough work: after a
/// batch, the batches whose values are read already (see
/// [`Stream::next_buffered`]) go in its group, up to [`GROUP_BYTES`] and
/// [`GROUP_BATCHES`].  So a group never waits for input, and its first
/// batch goes no later than it would alone.  Each batch is still built
/// into a vector of its own, as in Go, where `-inputcap` sets the size of
/// vectors (and so, e.g., where `super db load` cuts objects).
fn read(
    mut stream: Batches,
    seed: Vec<Batch>,
    order: Sender<Slot>,
    work: Sender<Work>,
    taken: Receiver<u64>,
    spares: Receiver<BytesTable>,
    budget: u64,
) {
    let mut seed = seed.into_iter();
    let mut charged = 0u64;
    loop {
        // Wait for the puller to take batches until the bytes in flight
        // are within the budget.
        while charged >= budget {
            match taken.recv() {
                Ok(size) => charged -= size,
                Err(_) => return,
            }
        }
        for table in spares.try_iter() {
            stream.recycle(table);
        }
        let next = match seed.next() {
            Some(batch) => Ok(Some(batch)),
            None => catch_unwind(AssertUnwindSafe(|| stream.next())),
        };
        while let Ok(size) = taken.try_recv() {
            charged -= size;
        }
        let (tx, rx) = bounded(1);
        let batch = match next {
            Ok(Some(batch)) => batch,
            Ok(None) => return,
            Err(panic) => {
                // The puller re-raises the panic in its turn.
                let _ = tx.send(vec![Err(panic)]);
                let _ = order.send((rx, 0));
                return;
            }
        };
        let mut bytes = batch.table.bytes.len();
        let mut last = batch.err.is_some();
        let mut group = vec![batch];
        let mut batches = 1;
        while !last && bytes < GROUP_BYTES && batches < GROUP_BATCHES {
            // The seed's batches come before the stream's.
            let next = match seed.next() {
                Some(batch) => Ok(Some(batch)),
                None => catch_unwind(AssertUnwindSafe(|| stream.next_buffered())),
            };
            let next = match next {
                Ok(Some(batch)) => batch,
                // A panic is raised again when the stream is next read.
                Ok(None) | Err(_) => break,
            };
            bytes += next.table.bytes.len();
            last = next.err.is_some();
            batches += 1;
            group.push(next);
        }
        let size = bytes as u64;
        charged += size;
        if order.send((rx, size)).is_err() || work.send((group, tx)).is_err() || last {
            return;
        }
    }
}

/// A parsing thread: builds the batches it takes until the reading thread
/// ends, then waits for the reader to stop.
fn parse(
    builder: NewBuilder,
    work: Receiver<Work>,
    spare: Sender<BytesTable>,
    stop: Receiver<()>,
    maps: bool,
) {
    let mut b = builder();
    let mut paths = maps.then(MapPaths::default);
    for (group, tx) in work.iter() {
        let mut outcomes = Vec::with_capacity(group.len());
        for batch in group {
            let outcome = catch_unwind(AssertUnwindSafe(|| b.build(&batch, paths.as_mut())));
            let panicked = outcome.is_err();
            outcomes.push(outcome);
            // The reading thread may be gone.
            let _ = spare.send(batch.table);
            if panicked {
                // The builder may be in any state, and the puller stops
                // at the panic.
                b = builder();
                break;
            }
        }
        // The puller may be gone.
        let _ = tx.send(outcomes);
    }
    let _ = stop.recv();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use superdb_sio::jsonio::Stream;

    impl Reader {
        /// A reader with at most `max` parsing threads and a budget of
        /// `budget` bytes.
        fn with_limits(
            rctx: &Arc<Context>,
            input: Input,
            input_cap: usize,
            opts: &ReaderOpts,
            max: usize,
            budget: u64,
        ) -> Reader {
            let mut r = Reader::new(rctx, input, input_cap, opts, &Projection::all());
            let State::Start(_, o) = &mut r.state else {
                unreachable!()
            };
            o.max_workers = max;
            o.budget = budget;
            r
        }
    }

    /// The vectors (structure and values) and the error, if any.
    type Read = (Vec<String>, Option<String>);

    fn describe(v: &Any) -> String {
        format!(
            "{}\n{}",
            superdb_vector::format(v),
            superdb_vector::format_values(v)
        )
    }

    fn read_all(r: &mut Reader) -> Read {
        let mut vecs = Vec::new();
        loop {
            match r.pull(false) {
                Ok(Some(v)) => vecs.push(describe(&v)),
                Ok(None) => return (vecs, None),
                Err(e) => {
                    // As with every puller, the input ends after an error.
                    assert!(matches!(r.pull(false), Ok(None)));
                    return (vecs, Some(e.to_string()));
                }
            }
        }
    }

    /// Reading serially: the batches of a [`Stream`] built in order.
    fn serial(sctx: &superdb::Context, input: &[u8], cap: usize, opts: &ReaderOpts) -> Read {
        let byte_cap = if opts.input_cap_bytes == 0 {
            DEFAULT_BYTE_CAP
        } else {
            opts.input_cap_bytes
        };
        let s = Stream::new(input, cap, byte_cap);
        let mut b = VectorBuilder::new(sctx);
        let mut maps = opts.maps.then(MapPaths::default);
        let mut vecs = Vec::new();
        for batch in s {
            let (vec, err) = b.build(&batch, maps.as_mut());
            if let Some(v) = vec {
                vecs.push(describe(&v));
            }
            if let Some(e) = err {
                return (vecs, Some(sio_error(e).to_string()));
            }
        }
        (vecs, None)
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// Lines of JSON of a few shapes, with an error now and then.
    /// `data` without its lines that may be invalid, repeated (with more random
    /// input) to over 768 KiB, more than a buffer of the value reader.
    fn big(data: &[u8], rng: &mut Rng) -> Vec<u8> {
        let valid = |d: &[u8]| -> Vec<u8> {
            String::from_utf8_lossy(d)
                .lines()
                // Duplicate fields (the wide records may have them too)
                // and truncated values.
                .filter(|l| {
                    !l.contains("\"a\":1,\"a\":2")
                        && !l.ends_with("{\"a\":")
                        && !l.starts_with("{\"m")
                })
                .flat_map(|l| format!("{l}\n").into_bytes())
                .collect()
        };
        let mut out = valid(data);
        while out.len() < 3 << 18 {
            out.extend(valid(&input(rng)));
        }
        out
    }

    fn input(rng: &mut Rng) -> Vec<u8> {
        let mut out = String::new();
        let n = rng.below(300);
        for i in 0..n {
            match rng.below(12) {
                0 => out.push_str(&format!("{{\"k\":{i},\"s\":\"key{i}\",\"v\":{}}}", i * 7)),
                1 => out.push_str(&format!("{{\"v\":{i},\"k\":{i}}}")),
                2 => out.push_str(&format!("[{i},\"x\",{{\"a\":[{i},1.5]}}]")),
                3 => out.push_str(&format!(
                    "{{\"a\":{{\"b\":[{{\"c\":{i}}},{{\"c\":\"{i}\"}}]}}}}"
                )),
                4 => out.push_str("null"),
                5 => out.push_str(&format!("\"e\\u0301{i}\"")),
                6 => out.push_str("{}"),
                7 => out.push_str("[]"),
                8 if rng.below(20) == 0 => out.push_str("{\"a\":1,\"a\":2}"),
                9 if rng.below(20) == 0 => out.push_str("{\"a\":"),
                10 => {
                    out.push('{');
                    for k in 0..70 {
                        out.push_str(&format!("\"m{}\":{k},", k * (1 + rng.below(3))));
                    }
                    out.push_str("\"end\":0}");
                }
                _ => out.push_str(&format!("{}.5", i)),
            }
            out.push('\n');
        }
        out.into_bytes()
    }

    // Small batches go to the parsing threads, and come back, in groups
    // (see `read`), so that a small -inputcap costs few handoffs between
    // threads: 20,000 batches of one value take only a few handoffs, and
    // still make a vector each, with the same values.
    #[test]
    fn small_batches_are_grouped() {
        let data: Vec<u8> = (0..20_000)
            .flat_map(|i| format!("{{\"a\":{i},\"s\":\"x{i}\"}}\n").into_bytes())
            .collect();
        for maps in [false, true] {
            for stream in [false, true] {
                let rctx = Context::new(superdb::Context::new());
                let opts = ReaderOpts {
                    maps,
                    ..Default::default()
                };
                let want = serial(&rctx.sctx, &data, 1, &opts);
                let input = if stream {
                    Input::from_reader(std::io::Cursor::new(data.clone()))
                } else {
                    Input::from_bytes(data.clone())
                };
                let mut r = Reader::with_limits(&rctx, input, 1, &opts, 4, BUDGET);
                let mut vecs = 0;
                let mut got = Vec::new();
                while let Some(v) = r.pull(false).unwrap() {
                    vecs += 1;
                    got.push(describe(&v));
                    if let State::Concurrent(c) = &r.state {
                        assert!(
                            c.groups <= 100,
                            "maps {maps} stream {stream}: {} groups",
                            c.groups
                        );
                    }
                }
                assert_eq!((got, None), want, "maps {maps} stream {stream}");
                assert_eq!(vecs, 20_000, "maps {maps} stream {stream}");
            }
        }
    }

    // Each vector has -inputcap values but the last, as in Go, where
    // -inputcap sets the size of vectors (e.g., where `super db load` cuts
    // objects), on input that spans many of the value reader's buffers.
    #[test]
    fn vectors_have_inputcap_values() {
        let data: Vec<u8> = (0..120_000)
            .flat_map(|i| format!("{{\"a\":{i},\"s\":\"{}\"}}\n", "x".repeat(i % 61)).into_bytes())
            .collect();
        assert!(data.len() > 4 << 20);
        for cap in [1, 7, 100, 4096] {
            for stream in [false, true] {
                let rctx = Context::new(superdb::Context::new());
                let input = if stream {
                    Input::from_reader(std::io::Cursor::new(data.clone()))
                } else {
                    Input::from_bytes(data.clone())
                };
                let mut r =
                    Reader::with_limits(&rctx, input, cap, &ReaderOpts::default(), 4, BUDGET);
                let mut sizes = Vec::new();
                while let Some(v) = r.pull(false).unwrap() {
                    sizes.push(v.len() as usize);
                }
                let (last, rest) = sizes.split_last().expect("vectors");
                let short: Vec<_> = rest.iter().filter(|&&n| n != cap).collect();
                assert!(
                    short.is_empty() && *last <= cap,
                    "cap {cap} stream {stream}: {short:?}"
                );
                assert_eq!(sizes.iter().sum::<usize>(), 120_000);
            }
        }
    }

    // Reading concurrently, from bytes in memory or a stream, gives what
    // reading serially gives, batch by batch, errors included.
    #[test]
    fn concurrent_same_as_serial() {
        let cases: u64 = superdb_testutil::scaled(150, 3000);
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        for case in 0..cases {
            let mut data = input(&mut rng);
            // The first cases span many of the value reader's buffers, so
            // that batches whose values end a buffer are checked to be
            // whole (as the serial reader's are): their inputs have no
            // errors, which would end them early.
            if case < 4 {
                data = big(&data, &mut rng);
            }
            let cap = [1, 2, 3, 10, 0][rng.below(5) as usize];
            let opts = ReaderOpts {
                input_cap_bytes: [0, 40, 1000][rng.below(3) as usize],
                maps: rng.below(5) == 0,
            };
            let max = 1 + rng.below(5) as usize;
            let budget = [1, 100, 10_000, BUDGET][rng.below(4) as usize];
            let rctx = Context::new(superdb::Context::new());
            let want = serial(
                &rctx.sctx,
                &data,
                if cap == 0 { DEFAULT_INPUT_CAP } else { cap },
                &opts,
            );
            let stream = rng.below(2) == 0;
            let input = if stream {
                Input::from_reader(std::io::Cursor::new(data.clone()))
            } else {
                Input::from_bytes(data.clone())
            };
            let mut r = Reader::with_limits(&rctx, input, cap, &opts, max, budget);
            let got = read_all(&mut r);
            assert_eq!(
                got,
                want,
                "case {case} cap {cap} {opts:?} max {max} budget {budget} stream {stream}\n{}",
                String::from_utf8_lossy(&data[..data.len().min(10_000)])
            );
        }
    }

    /// A pipe that a thread writes `lines` of JSON to and then keeps open
    /// until the returned sender is dropped.
    fn pipe(lines: usize) -> (std::io::PipeReader, crossbeam_channel::Sender<()>) {
        let (r, mut w) = std::io::pipe().unwrap();
        let (close, closed) = crossbeam_channel::bounded::<()>(0);
        std::thread::spawn(move || {
            for i in 0..lines {
                if writeln!(w, "{{\"a\":{i}}}").is_err() {
                    return;
                }
            }
            let _ = closed.recv();
        });
        (r, close)
    }

    /// Runs `f` on a thread of its own and fails if it doesn't return soon.
    fn promptly<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || tx.send(f()).unwrap());
        rx.recv_timeout(std::time::Duration::from_secs(20))
            .unwrap_or_else(|_| panic!("{what} hangs"))
    }

    // Stopping a reader whose input is blocked (a pipe nothing more is
    // written to) returns at once, by pull(true) or by drop.
    #[test]
    fn early_stop_on_blocked_pipe() {
        for drop_it in [false, true] {
            // More than the value reader's buffer (512 KiB), as it reads
            // until its buffer is full, as Go's does.
            let (pr, w) = pipe(100_000);
            let rctx = Context::new(superdb::Context::new());
            let mut r = Reader::new(
                &rctx,
                Input::from_reader(pr),
                2,
                &ReaderOpts::default(),
                &Projection::all(),
            );
            let first = promptly("the first batch", move || {
                let v = r.pull(false).unwrap().unwrap();
                (r, v.len())
            });
            let (mut r, n) = first;
            assert_eq!(n, 2);
            // The rest of the pipe's lines are read; it's then blocked.
            promptly("stopping", move || {
                if drop_it {
                    drop(r);
                } else {
                    assert!(r.pull(true).unwrap().is_none());
                    assert!(r.pull(false).unwrap().is_none());
                }
            });
            // The reading thread ends once the pipe does.
            drop(w);
        }
    }

    // Canceling the query wakes a puller waiting on a blocked input.
    #[test]
    #[cfg_attr(
        feature = "single-thread",
        ignore = "a blocked read blocks its one thread"
    )]
    fn cancel_wakes_a_blocked_pull() {
        let (pr, w) = pipe(1);
        let rctx = Context::new(superdb::Context::new());
        let mut r = Reader::new(
            &rctx,
            Input::from_reader(pr),
            2,
            &ReaderOpts::default(),
            &Projection::all(),
        );
        let rctx2 = rctx.clone();
        let canceler = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            rctx2.cancel();
        });
        let err = promptly("a canceled pull", move || {
            r.pull(false).unwrap_err().to_string()
        });
        assert_eq!(err, "context canceled");
        canceler.join().unwrap();
        drop(w);
    }

    /// A reader of `data` that counts the bytes read.
    struct Counting(std::io::Cursor<Vec<u8>>, Arc<AtomicU64>);

    impl std::io::Read for Counting {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.read(b)?;
            self.1.fetch_add(n as u64, Ordering::SeqCst);
            Ok(n)
        }
    }

    // The reading thread reads ahead only up to its budget (and the number
    // of batches in flight) while the puller takes nothing.
    #[test]
    fn read_ahead_is_bounded() {
        let line = format!("{{\"s\":\"{}\"}}\n", "x".repeat(990));
        let data = line.repeat(20_000).into_bytes();
        const BATCH: u64 = 200_000;
        for (budget, max) in [(1u64, 4usize), (500_000, 6), (100_000_000, 2)] {
            let read = Arc::new(AtomicU64::new(0));
            let input =
                Input::from_reader(Counting(std::io::Cursor::new(data.clone()), read.clone()));
            let rctx = Context::new(superdb::Context::new());
            let opts = ReaderOpts {
                input_cap_bytes: BATCH as usize,
                ..Default::default()
            };
            let mut r = Reader::with_limits(&rctx, input, 0, &opts, max, budget);
            assert!(r.pull(false).unwrap().is_some());
            // Give the reading thread time to read ahead as far as it may.
            std::thread::sleep(std::time::Duration::from_millis(300));
            let n = read.load(Ordering::SeqCst);
            // Batches of about 200 KB, in groups of up to GROUP_BYTES and a
            // batch: in flight, up to the budget and a group (or max + 1
            // groups), and one more read, the one taken, and the read
            // buffer of the value reader (512 KiB) ahead of them.
            let group = GROUP_BYTES as u64 + BATCH + 1000;
            let bound = (budget + group).min((max as u64 + 1) * group) + 2 * group + 512 * 1024;
            assert!(
                n <= bound,
                "budget {budget} max {max}: read {n} bytes, bound {bound}"
            );
            assert!(r.pull(false).unwrap().is_some());
        }
    }
}

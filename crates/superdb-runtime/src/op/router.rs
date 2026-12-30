//! The router behind fork and switch (Go's `runtime/op/router.go`).
//!
//! A router pulls its parent from a thread of its own (Go's goroutine) and
//! hands each vector to a forwarder, which sends it, or parts of it, to the
//! router's routes.  Each route is a [`Puller`] that receives on a
//! rendezvous channel (Go's unbuffered channel), so the router runs at the
//! pace of its slowest consumer, as in Go.
//!
//! `done` works per route: a route pulled with `done` has ended the current
//! stream and is sent nothing more of it, and once every route has, the
//! router passes `done` to its parent.  End of stream goes to every route
//! that hasn't ended the stream itself.
//!
//! Done can hang Go's router in several ways that it can't hang this one
//! (see port/DIVERGENCES.md, "joins: hangs on a fork into a join" and
//! "subquery: done after a fork or switch merges hangs"):
//!
//! - While it waits to send to one route, it takes done from any of them.
//! - Each route knows which stream it's on (see [`StreamCount`]), so it
//!   ignores a done for a stream it has already ended, and doesn't ignore
//!   one that skips a stream it hasn't pulled.
//! - It pulls nothing of a stream until a route asks for it, and the done
//!   that ends a stream on the last route waits until the router's parent
//!   has been passed done.  So once a stream has ended on every route,
//!   nothing upstream is running.
//!
//! When every route wants nothing of a stream (e.g.,
//! `fork (head 0) (head 0)`), the parent gets `done` without first being
//! pulled for values, and the thread isn't started for that.
//!
//! The router doesn't buffer, so a consumer that waits for one route
//! before it reads another can hang (Go's fork into merge).  The
//! operators that read several parents ([`super::Merge`], [`super::Combine`]
//! and the joins) are the ones that keep reading, so the router needn't.
//! For the same reason, an operator that stops pulling a parent before the
//! end of its stream must pass it done.
//!
//! Unlike Go's, a route that's dropped (its consumer is gone) is skipped
//! from then on, and the router's thread ends when every route is gone or
//! the query is canceled.  A panic in the router's thread becomes an error
//! on each route, as does a failure to start the thread.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, OnceLock};

use crossbeam_channel::{Receiver, Sender, select};
use superdb_vector::Any;

use crate::context::{Context, canceled};
use crate::error::{Error, Result};
use crate::op::mux::panic_message;
use crate::op::stream::StreamCount;
use crate::vio::{BoxPuller, Puller};

pub(crate) use super::deep_drop::DeepDrop;

/// What a router does with each vector it pulls (Go's `forwarder`).
pub(crate) trait Forwarder: Send + 'static {
    /// Sends `vec`, or parts of it, to `routes`.  Returns false if the
    /// query was canceled, which ends the router.
    fn forward(&mut self, vec: Any, routes: &mut Routes) -> bool;
}

/// A message to a route: a vector, end of stream, or an error.
type Msg = Result<Option<Any>>;

/// A message from a route to the router.
enum Request {
    /// The route was pulled for a value of the numbered stream for the
    /// first time.
    Start(u64),
    /// The route's consumer sent done for the numbered stream and waits
    /// for a reply.
    Done { route: usize, stream: u64 },
}

/// The router's end of a route.
struct RouteEnd {
    tx: Sender<Msg>,
    /// Replies to the route's done.  It has a buffer of one, and a route
    /// sends one done at a time, so sending never blocks.
    reply_tx: Sender<()>,
    /// The route's consumer sent done for the current stream (Go's
    /// `blocked`).
    blocked: bool,
    /// The route was dropped.
    gone: bool,
}

/// A router's routes, as its forwarder sees them.
pub(crate) struct Routes {
    rctx: Arc<Context>,
    ends: Vec<RouteEnd>,
    req_rx: Receiver<Request>,
    /// The current stream, or the last one between streams.
    stream: u64,
    /// The last stream that has ended.
    finished: u64,
    /// The route whose done was the last of the current stream's, which
    /// waits for a reply until the parent has been passed done.
    last: Option<usize>,
}

impl Routes {
    /// The number of routes.
    pub(crate) fn len(&self) -> usize {
        self.ends.len()
    }

    /// Sends `msg` to route `i` unless its consumer has sent done (Go's
    /// `route.send`).  Returns false if the query was canceled.
    pub(crate) fn send(&mut self, i: usize, msg: Msg) -> bool {
        loop {
            let r = &mut self.ends[i];
            if r.blocked || r.gone {
                return true;
            }
            select! {
                send(r.tx, msg) -> res => {
                    r.gone = res.is_err();
                    return true;
                }
                recv(self.req_rx) -> req => match req {
                    Ok(req) => self.handle(req),
                    Err(_) => self.all_gone(),
                },
                recv(self.rctx.done()) -> _ => return false,
            }
        }
    }

    /// Handles a request during a stream.
    fn handle(&mut self, req: Request) {
        match req {
            // The stream has started already.
            Request::Start(stream) => debug_assert!(stream <= self.stream),
            Request::Done { route, stream } => {
                debug_assert_eq!(stream, self.stream);
                self.ends[route].blocked = true;
                if self.ended() {
                    self.last = Some(route);
                } else {
                    self.reply(route);
                }
            }
        }
    }

    /// Handles the requests that are waiting.
    fn poll(&mut self) {
        while let Ok(req) = self.req_rx.try_recv() {
            self.handle(req);
        }
    }

    /// Waits between streams until a route pulls the next one or every
    /// route has sent done for it.  Returns false if the query was
    /// canceled or every route is gone.
    fn wait_for_stream(&mut self) -> bool {
        while !self.ended() {
            let req = select! {
                recv(self.req_rx) -> req => match req {
                    Ok(req) => req,
                    Err(_) => return false,
                },
                recv(self.rctx.done()) -> _ => return false,
            };
            match req {
                Request::Start(stream) => {
                    // A route's request can still be waiting when the
                    // stream it's for has ended.
                    if stream > self.finished {
                        self.begin(stream);
                        return true;
                    }
                }
                Request::Done { stream, .. } => {
                    self.begin(stream);
                    self.handle(req);
                }
            }
        }
        true
    }

    /// Makes `stream` the current stream if it isn't, unblocking the
    /// routes (Go's `unblockBranches`).
    fn begin(&mut self, stream: u64) {
        if stream == self.stream {
            return;
        }
        debug_assert!(stream > self.stream && self.finished == self.stream);
        self.stream = stream;
        for r in &mut self.ends {
            r.blocked = false;
        }
    }

    /// Ends the current stream, which has ended on every route, and in the
    /// parent.
    fn finish(&mut self) {
        self.finished = self.stream;
        if let Some(i) = self.last.take() {
            self.reply(i);
        }
    }

    fn reply(&self, i: usize) {
        let _ = self.ends[i].reply_tx.try_send(());
    }

    /// Whether every route that isn't gone has sent done for the current
    /// stream, and the stream hasn't ended yet.
    fn ended(&self) -> bool {
        self.stream != self.finished && self.ends.iter().all(|r| r.blocked || r.gone)
    }

    fn all_gone(&mut self) {
        for r in &mut self.ends {
            r.gone = true;
        }
    }
}

/// What the router's thread runs, until it starts.
struct Core<F> {
    parent: DeepDrop<BoxPuller>,
    forwarder: F,
    routes: Routes,
    failure: Failure,
    /// For tests: spawning the thread fails.
    #[cfg(test)]
    fail_spawn: bool,
}

/// The error that ended the router, which every route returns from then
/// on: its thread failed to start or panicked, or its parent failed when
/// passed done.
type Failure = Arc<OnceLock<Error>>;

/// Starts a router's thread once (Go's `once`).
trait Start: Send + Sync {
    /// Starts the thread if it hasn't started.
    fn start(&self) -> Result<()>;

    /// Takes done for `stream` from route `i` if the thread hasn't
    /// started, and returns what the route returns, or `None` if the
    /// thread has started (or failed to).  Once every route has sent done
    /// this way, the parent gets done here, so a router whose routes want
    /// nothing never pulls its parent for values.
    fn done_before_start(&self, i: usize, stream: u64) -> Option<Result<Option<Any>>>;
}

/// The state is `None` once the thread has started or failed to, or the
/// router has failed.
impl<F: Forwarder> Start for Mutex<Option<Core<F>>> {
    fn start(&self) -> Result<()> {
        // Hold the lock while spawning, so no route sees the router
        // started before it has.
        let mut state = self.lock().unwrap();
        let Some(core) = state.take() else {
            return Ok(());
        };
        let failure = core.failure.clone();
        #[cfg(test)]
        let spawned = if core.fail_spawn {
            drop(core);
            Err(std::io::Error::other("failed for a test"))
        } else {
            spawn(core)
        };
        #[cfg(not(test))]
        let spawned = spawn(core);
        spawned.map_err(|e| {
            failure
                .get_or_init(|| Error::new(format!("starting a router thread: {e}")))
                .clone()
        })
    }

    fn done_before_start(&self, i: usize, stream: u64) -> Option<Result<Option<Any>>> {
        let mut state = self.lock().unwrap();
        let core = state.as_mut()?;
        core.routes.begin(stream);
        core.routes.ends[i].blocked = true;
        if !core.routes.ended() {
            return Some(Ok(None));
        }
        // As in run_loop: every route has sent done, so send it upstream,
        // catching a panic as run does.  The lock is held across the pull,
        // as start holds it while spawning.  That's safe: the parent is
        // upstream of every route, so it never waits on this lock, and any
        // other route's consumer that waits on it would otherwise wait on
        // the parent anyway, since every route is blocked until the
        // parent's done is through.
        let res = catch_unwind(AssertUnwindSafe(|| core.parent.pull(true)))
            .unwrap_or_else(|panic| Err(Error::new(format!("panic: {}", panic_message(&panic)))));
        match res {
            Ok(_) => {
                core.routes.finish();
                Some(Ok(None))
            }
            Err(err) => {
                // As in run_loop, the router ends.
                let _ = core.failure.set(err.clone());
                *state = None;
                Some(Err(err))
            }
        }
    }
}

fn spawn<F: Forwarder>(core: Core<F>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("superdb-router".into())
        .spawn(move || run(core))
        .map(|_| ())
}

/// A router (Go's `router`): build it, add its routes, and pull them.
/// The thread starts at the first pull of any route.
pub(crate) struct Router<F> {
    rctx: Arc<Context>,
    stream: StreamCount,
    core: Arc<Mutex<Option<Core<F>>>>,
    req_tx: Sender<Request>,
    failure: Failure,
}

impl<F: Forwarder> Router<F> {
    /// Go's `newRouter`.  `stream` counts the streams of the flowgraph the
    /// router is in.
    pub(crate) fn new(
        rctx: &Arc<Context>,
        stream: &StreamCount,
        parent: BoxPuller,
        forwarder: F,
    ) -> Router<F> {
        // Unbounded, so that a route never waits to ask for a stream.  Each
        // route has at most two requests in it.
        let (req_tx, req_rx) = crossbeam_channel::unbounded();
        let failure = Failure::default();
        let routes = Routes {
            rctx: rctx.clone(),
            ends: Vec::new(),
            req_rx,
            stream: 0,
            finished: 0,
            last: None,
        };
        Router {
            rctx: rctx.clone(),
            stream: stream.clone(),
            core: Arc::new(Mutex::new(Some(Core {
                parent: DeepDrop::new(parent),
                forwarder,
                routes,
                failure: failure.clone(),
                #[cfg(test)]
                fail_spawn: false,
            }))),
            req_tx,
            failure,
        }
    }

    /// Calls `f` on the forwarder, which must not have started.
    pub(crate) fn with_forwarder<R>(&self, f: impl FnOnce(&mut F) -> R) -> R {
        let mut core = self.core.lock().unwrap();
        f(&mut core.as_mut().expect("router started").forwarder)
    }

    /// Makes the router's thread fail to start.
    #[cfg(test)]
    pub(crate) fn fail_spawn(&self) {
        if let Some(core) = &mut *self.core.lock().unwrap() {
            core.fail_spawn = true;
        }
    }

    /// Adds a route (Go's `addRoute`).  Routes are numbered from zero in
    /// the order they're added.
    pub(crate) fn add_route(&self) -> Route {
        let (tx, rx) = crossbeam_channel::bounded(0);
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        let mut state = self.core.lock().unwrap();
        let core = state.as_mut().expect("router started");
        let index = core.routes.ends.len();
        core.routes.ends.push(RouteEnd {
            tx,
            reply_tx,
            blocked: false,
            gone: false,
        });
        Route {
            rctx: self.rctx.clone(),
            stream: self.stream.clone(),
            start: self.core.clone(),
            failure: self.failure.clone(),
            rx,
            req_tx: self.req_tx.clone(),
            reply_rx,
            index,
            started: 0,
            ended: 0,
        }
    }
}

/// Go's `router.run`, which also catches a panic and reports it to the
/// routes.
fn run<F: Forwarder>(core: Core<F>) {
    let Core {
        mut parent,
        mut forwarder,
        mut routes,
        failure,
        ..
    } = core;
    let res = catch_unwind(AssertUnwindSafe(|| {
        run_loop(&mut parent, &mut forwarder, &mut routes)
    }))
    .unwrap_or_else(|panic| Err(Error::new(format!("panic: {}", panic_message(&panic)))));
    if let Err(err) = res {
        // The routes see it when `routes` is dropped.
        let _ = failure.set(err);
    }
}

/// Runs the router until the query is canceled or every route is gone, or
/// returns an error from passing done to the parent.
fn run_loop<F: Forwarder>(
    parent: &mut DeepDrop<BoxPuller>,
    forwarder: &mut F,
    routes: &mut Routes,
) -> Result<()> {
    while routes.wait_for_stream() {
        loop {
            routes.poll();
            if routes.ends.iter().all(|r| r.gone) {
                // No one is listening.
                return Ok(());
            }
            if routes.ended() {
                // Every route has sent done, so send it upstream.
                parent.pull(true)?;
                break;
            }
            let res = parent.pull(false);
            if let Ok(Some(vec)) = res {
                if !forwarder.forward(vec, routes) {
                    return Ok(());
                }
                continue;
            }
            let eos = matches!(res, Ok(None));
            for i in 0..routes.len() {
                if !routes.send(i, res.clone()) {
                    return Ok(());
                }
            }
            if eos {
                break;
            }
        }
        routes.finish();
    }
    Ok(())
}

/// One of a router's outputs (Go's `route`).
pub struct Route {
    rctx: Arc<Context>,
    /// The stream the route's consumer is on.
    stream: StreamCount,
    start: Arc<dyn Start>,
    failure: Failure,
    rx: Receiver<Msg>,
    req_tx: Sender<Request>,
    reply_rx: Receiver<()>,
    /// The route's number.
    index: usize,
    /// The last stream the route was pulled for a value of.
    started: u64,
    /// The last stream that ended on this route, by EOS or done.
    ended: u64,
}

impl Route {
    fn done(&mut self, stream: u64) -> Result<Option<Any>> {
        if self.ended == stream {
            return Ok(None);
        }
        self.ended = stream;
        if let Some(res) = self.start.done_before_start(self.index, stream) {
            return res;
        }
        let route = self.index;
        if self.req_tx.send(Request::Done { route, stream }).is_err() {
            // The router has ended, so there's nothing to stop.
            return Ok(None);
        }
        select! {
            // This fails only if the router ends.
            recv(self.reply_rx) -> _ => Ok(None),
            recv(self.rctx.done()) -> _ => Err(canceled()),
        }
    }

    /// The error when the router has ended.
    fn router_ended(&self) -> Error {
        if let Some(err) = self.failure.get() {
            return err.clone();
        }
        self.rctx
            .err()
            .err()
            .unwrap_or_else(|| Error::new("internal error: router has ended"))
    }
}

impl Puller for Route {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        let stream = self.stream.get();
        if done {
            return self.done(stream);
        }
        if let Some(err) = self.failure.get() {
            return Err(err.clone());
        }
        if self.ended == stream {
            return Ok(None);
        }
        if self.started != stream {
            self.start.start()?;
            if self.req_tx.send(Request::Start(stream)).is_err() {
                return Err(self.router_ended());
            }
            self.started = stream;
        }
        select! {
            recv(self.rx) -> res => match res {
                Ok(msg) => {
                    if matches!(msg, Ok(None)) {
                        self.ended = stream;
                    }
                    msg
                }
                Err(_) => Err(self.router_ended()),
            },
            recv(self.rctx.done()) -> _ => Err(canceled()),
        }
    }
}

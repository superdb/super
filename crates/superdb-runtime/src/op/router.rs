//! The router behind fork and switch (Go's `runtime/op/router.go`).
//!
//! A router pulls its parent from a thread of its own (Go's goroutine) and
//! hands each vector to a forwarder, which sends it, or parts of it, to the
//! router's routes.  Each route is a [`Puller`] that receives on a
//! rendezvous channel (Go's unbuffered channel), so the router runs at the
//! pace of its slowest consumer, as in Go.
//!
//! `done` works per route: a route pulled with `done` stops receiving
//! (it's blocked) until the end of the current stream, and once every
//! route is blocked the router passes `done` to its parent.  End of stream
//! goes to every route that isn't blocked, and unblocks them all.  Unlike
//! Go's, a route that has just returned end of stream ignores `done`, so
//! a consumer that passes it on between streams doesn't hang (see
//! port/DIVERGENCES.md, "runtime: done after EOS or head 0 in a branch
//! hangs a fork or switch").  And a route pulled with `done` before the
//! router's thread has started is blocked without starting it, so when
//! every route wants nothing (e.g., `fork (head 0) (head 0)`), the parent
//! gets `done` without first being pulled for values.
//!
//! The router doesn't buffer, so a consumer that waits for one route
//! before it reads another can hang (Go's fork into merge).  The
//! operators that read several parents ([`super::Merge`], [`super::Combine`]
//! and the joins) are the ones that keep reading, so the router needn't.
//!
//! Unlike Go's, a route that's dropped (its consumer is gone) is skipped
//! from then on, and the router's thread ends when every route is gone or
//! the query is canceled.  A panic in the router's thread becomes an error
//! on each route, as does a failure to start the thread.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};

use crossbeam_channel::{Receiver, Sender, select};
use superdb_vector::Any;

use crate::context::{Context, canceled};
use crate::error::{Error, Result};
use crate::op::mux::panic_message;
use crate::vio::{BoxPuller, Puller};

/// What a router does with each vector it pulls (Go's `forwarder`).
pub(crate) trait Forwarder: Send + 'static {
    /// Sends `vec`, or parts of it, to `routes`.  Returns false if the
    /// query was canceled, which ends the router.
    fn forward(&mut self, vec: Any, routes: &mut Routes) -> bool;
}

/// A message to a route: a vector, end of stream, or an error.
type Msg = Result<Option<Any>>;

/// The router's end of a route.
struct RouteEnd {
    tx: Sender<Msg>,
    done_rx: Receiver<()>,
    /// The route's consumer sent done (Go's `blocked`).
    blocked: bool,
    /// The route was dropped.
    gone: bool,
}

/// A router's routes, as its forwarder sees them.
pub(crate) struct Routes {
    rctx: Arc<Context>,
    ends: Vec<RouteEnd>,
    nblocked: usize,
    ngone: usize,
}

impl Routes {
    /// The number of routes.
    pub(crate) fn len(&self) -> usize {
        self.ends.len()
    }

    /// Sends `msg` to route `i` unless its consumer has sent done (Go's
    /// `route.send`).  Returns false if the query was canceled.
    pub(crate) fn send(&mut self, i: usize, msg: Msg) -> bool {
        let r = &mut self.ends[i];
        if r.blocked || r.gone {
            return true;
        }
        select! {
            send(r.tx, msg) -> res => {
                if res.is_err() {
                    r.gone = true;
                    self.ngone += 1;
                }
            }
            recv(r.done_rx) -> res => {
                if res.is_ok() {
                    r.blocked = true;
                    self.nblocked += 1;
                } else {
                    r.gone = true;
                    self.ngone += 1;
                }
            }
            recv(self.rctx.done()) -> _ => return false,
        }
        true
    }

    /// Sends `msg` to every route, ignoring done (as Go does with an error
    /// from passing done upstream).
    fn send_all_ignoring_done(&mut self, msg: &Msg) {
        for r in &self.ends {
            if r.gone {
                continue;
            }
            select! {
                send(r.tx, msg.clone()) -> _ => {}
                recv(self.rctx.done()) -> _ => return,
            }
        }
    }

    /// Go's `unblockBranches`.
    fn unblock(&mut self) {
        for r in &mut self.ends {
            r.blocked = false;
        }
        self.nblocked = 0;
    }
}

/// A value whose drop grows the stack as needed, for operators that hold
/// pullers nested as deeply as forks and switches nest (as rungen builds
/// them) and may be dropped before they run.
pub(crate) struct DeepDrop<T>(Option<T>);

impl<T> DeepDrop<T> {
    pub(crate) fn new(v: T) -> DeepDrop<T> {
        DeepDrop(Some(v))
    }

    pub(crate) fn take(&mut self) -> Option<T> {
        self.0.take()
    }
}

impl<T> std::ops::Deref for DeepDrop<T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.0.as_ref().expect("taken")
    }
}

impl<T> std::ops::DerefMut for DeepDrop<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.0.as_mut().expect("taken")
    }
}

impl<T> Drop for DeepDrop<T> {
    fn drop(&mut self) {
        if let Some(v) = self.0.take() {
            superdb_vector::stack::grow(|| drop(v))
        }
    }
}

/// What the router's thread runs, until it starts.
struct Core<F> {
    parent: DeepDrop<BoxPuller>,
    forwarder: F,
    routes: Routes,
    /// For tests: spawning the thread fails.
    #[cfg(test)]
    fail_spawn: bool,
}

/// A router's state: not started (with what its thread will run),
/// started, or failed (to start, or its parent failed when passed done
/// before it started).
enum State<F> {
    Ready(Core<F>),
    Started,
    Failed(Error),
}

/// Starts a router's thread once (Go's `once`).
trait Start: Send + Sync {
    /// Starts the thread if it hasn't started, and returns the error from
    /// starting it, on this call and every later one.
    fn start(&self) -> Result<()>;

    /// Takes done from route `i` if the thread hasn't started, and returns
    /// what the route returns, or `None` if the thread has started (or
    /// failed to).  Once every route has sent done this way, the parent
    /// gets done here, so a router whose routes want nothing never pulls
    /// its parent for values.  If that fails, the router fails: every
    /// route gets the error from then on.
    fn done_before_start(&self, i: usize) -> Option<Result<Option<Any>>>;
}

impl<F: Forwarder> Start for Mutex<State<F>> {
    fn start(&self) -> Result<()> {
        // Hold the lock while spawning, so no route sees the router
        // started before it has.
        let mut state = self.lock().unwrap();
        match std::mem::replace(&mut *state, State::Started) {
            State::Ready(core) => {
                #[cfg(test)]
                let spawned = if core.fail_spawn {
                    drop(core);
                    Err(std::io::Error::other("failed for a test"))
                } else {
                    std::thread::Builder::new()
                        .name("superdb-router".into())
                        .spawn(move || run(core))
                };
                #[cfg(not(test))]
                let spawned = std::thread::Builder::new()
                    .name("superdb-router".into())
                    .spawn(move || run(core));
                if let Err(e) = spawned {
                    // The core, and the routes' senders, are gone, so
                    // keep the error for the other routes.
                    let err = Error::new(format!("starting a router thread: {e}"));
                    *state = State::Failed(err.clone());
                    return Err(err);
                }
                Ok(())
            }
            State::Started => Ok(()),
            State::Failed(err) => {
                *state = State::Failed(err.clone());
                Err(err)
            }
        }
    }

    fn done_before_start(&self, i: usize) -> Option<Result<Option<Any>>> {
        let mut state = self.lock().unwrap();
        let State::Ready(core) = &mut *state else {
            return None;
        };
        let routes = &mut core.routes;
        if !routes.ends[i].blocked {
            routes.ends[i].blocked = true;
            routes.nblocked += 1;
        }
        if routes.nblocked < routes.len() {
            return Some(Ok(None));
        }
        // As in run_loop: every route has sent done, so send it upstream,
        // catching a panic as run does.  The lock is held across the pull,
        // as start holds it while spawning.  That's safe: the parent is
        // upstream of every route, so it never waits on this lock, and any
        // other route's consumer that waits on it would otherwise wait on
        // the parent anyway, since every route is blocked until the
        // parent's done is through.
        routes.unblock();
        let res = catch_unwind(AssertUnwindSafe(|| core.parent.pull(true)))
            .unwrap_or_else(|panic| Err(Error::new(format!("panic: {}", panic_message(&panic)))));
        match res {
            Ok(_) => Some(Ok(None)),
            Err(err) => {
                // As in run_loop, every route gets the error and the router
                // ends: each route's next start returns it.
                *state = State::Failed(err.clone());
                Some(Err(err))
            }
        }
    }
}

/// A router (Go's `router`): build it, add its routes, and pull them.
/// The thread starts at the first pull of any route.
pub(crate) struct Router<F> {
    rctx: Arc<Context>,
    core: Arc<Mutex<State<F>>>,
}

impl<F: Forwarder> Router<F> {
    /// Go's `newRouter`.
    pub(crate) fn new(rctx: &Arc<Context>, parent: BoxPuller, forwarder: F) -> Router<F> {
        let routes = Routes {
            rctx: rctx.clone(),
            ends: Vec::new(),
            nblocked: 0,
            ngone: 0,
        };
        Router {
            rctx: rctx.clone(),
            core: Arc::new(Mutex::new(State::Ready(Core {
                parent: DeepDrop::new(parent),
                forwarder,
                routes,
                #[cfg(test)]
                fail_spawn: false,
            }))),
        }
    }

    /// Calls `f` on the forwarder, which must not have started.
    pub(crate) fn with_forwarder<R>(&self, f: impl FnOnce(&mut F) -> R) -> R {
        match &mut *self.core.lock().unwrap() {
            State::Ready(core) => f(&mut core.forwarder),
            _ => panic!("router started"),
        }
    }

    /// Makes the router's thread fail to start.
    #[cfg(test)]
    pub(crate) fn fail_spawn(&self) {
        if let State::Ready(core) = &mut *self.core.lock().unwrap() {
            core.fail_spawn = true;
        }
    }

    /// Adds a route (Go's `addRoute`).  Routes are numbered from zero in
    /// the order they're added.
    pub(crate) fn add_route(&self) -> Route {
        let (tx, rx) = crossbeam_channel::bounded(0);
        let (done_tx, done_rx) = crossbeam_channel::bounded(0);
        let mut state = self.core.lock().unwrap();
        let State::Ready(core) = &mut *state else {
            panic!("router started");
        };
        let index = core.routes.ends.len();
        core.routes.ends.push(RouteEnd {
            tx,
            done_rx,
            blocked: false,
            gone: false,
        });
        Route {
            rctx: self.rctx.clone(),
            start: self.core.clone(),
            rx,
            done_tx,
            index,
            at_eos: false,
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
        ..
    } = core;
    let res = catch_unwind(AssertUnwindSafe(|| {
        run_loop(&mut parent, &mut forwarder, &mut routes)
    }));
    if let Err(panic) = res {
        let err = Error::new(format!("panic: {}", panic_message(&panic)));
        routes.send_all_ignoring_done(&Err(err));
    }
}

fn run_loop<F: Forwarder>(
    parent: &mut DeepDrop<BoxPuller>,
    forwarder: &mut F,
    routes: &mut Routes,
) {
    loop {
        if routes.ngone == routes.len() {
            // No one is listening.
            return;
        }
        if routes.nblocked + routes.ngone == routes.len() {
            // Every route has sent done, so send it upstream.
            if let Err(err) = parent.pull(true) {
                routes.send_all_ignoring_done(&Err(err));
                return;
            }
            routes.unblock();
        }
        let res = parent.pull(false);
        if let Ok(Some(vec)) = res {
            if !forwarder.forward(vec, routes) {
                return;
            }
            continue;
        }
        let eos = matches!(res, Ok(None));
        for i in 0..routes.len() {
            if !routes.send(i, res.clone()) {
                return;
            }
        }
        if eos {
            // EOS unblocks all routes.
            routes.unblock();
        }
    }
}

/// One of a router's outputs (Go's `route`).
pub struct Route {
    rctx: Arc<Context>,
    start: Arc<dyn Start>,
    rx: Receiver<Msg>,
    done_tx: Sender<()>,
    /// The route's number.
    index: usize,
    /// The last message this route returned was EOS.
    at_eos: bool,
}

impl Puller for Route {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done && let Some(res) = self.start.done_before_start(self.index) {
            return res;
        }
        self.start.start()?;
        if done {
            if self.at_eos {
                // Between streams there's nothing to stop.  (Go sends done
                // anyway, and hangs if the router is sending the next
                // stream to a route that isn't being pulled.)
                return Ok(None);
            }
            return select! {
                // A send fails only if the router has ended, when there's
                // nothing to stop.
                send(self.done_tx, ()) -> _ => Ok(None),
                recv(self.rctx.done()) -> _ => Err(canceled()),
            };
        }
        select! {
            recv(self.rx) -> res => match res {
                Ok(msg) => {
                    self.at_eos = matches!(msg, Ok(None));
                    msg
                }
                // The router ended after an error it already sent.  (Go's
                // route waits until the query is canceled.)
                Err(_) => {
                    self.start.start()?;
                    self.rctx.err()?;
                    Err(Error::new("internal error: router has ended"))
                }
            },
            recv(self.rctx.done()) -> _ => Err(canceled()),
        }
    }
}

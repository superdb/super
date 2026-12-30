//! The router behind fork and switch (Go's `runtime/op/router.go`), on
//! one thread (the `single-thread` feature; see router.rs for the
//! threaded one, whose behavior this follows).
//!
//! The router has no thread of its own.  Each route has a queue, and a
//! route pulled when its queue is empty pulls the router's parent itself,
//! once, and the forwarder sends the vector, or parts of it, to the
//! routes' queues, as the threaded router's loop does on its thread.  So
//! a route whose consumer pulls more slowly than another's (e.g., the
//! side of a join read second) has the vectors it hasn't taken queued,
//! where the threaded router would wait for it: what a branch hasn't
//! taken yet is held in memory.
//!
//! `done` works per route as in the threaded router: a route pulled with
//! `done` drops what it has queued of the current stream and is blocked
//! (sent nothing) until the end of the stream, and once every route is
//! blocked or gone, the router passes `done` to its parent and unblocks
//! them.  A route ignores `done` for a stream it has already ended (see
//! [`StreamCount`]).

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};

use superdb_vector::Any;

use crate::context::Context;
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

/// A route's queue and state.
struct RouteEnd {
    queue: VecDeque<Msg>,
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

    /// Queues `msg` for route `i` unless its consumer has sent done or
    /// it's gone (Go's `route.send`).  Returns false if the query was
    /// canceled.
    pub(crate) fn send(&mut self, i: usize, msg: Msg) -> bool {
        if self.rctx.err().is_err() {
            return false;
        }
        let r = &mut self.ends[i];
        if !r.blocked && !r.gone {
            r.queue.push_back(msg);
        }
        true
    }

    /// Sends `msg` to every route that isn't gone, ignoring done (as Go
    /// does with an error from passing done upstream).
    fn send_all_ignoring_done(&mut self, msg: &Msg) {
        for r in &mut self.ends {
            if !r.gone {
                r.queue.push_back(msg.clone());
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

    /// Marks route `i` blocked (it sent done), if it isn't.
    fn block(&mut self, i: usize) {
        if !self.ends[i].blocked {
            self.ends[i].blocked = true;
            self.nblocked += 1;
        }
    }
}

/// The router's parent, forwarder and routes.
struct Core<F> {
    parent: DeepDrop<BoxPuller>,
    forwarder: F,
    routes: Routes,
    /// The router has ended (as the threaded router's thread does): the
    /// query was canceled, its parent panicked, or it failed when passed
    /// done.
    ended: bool,
    /// The router has pulled its parent (the threaded router's thread
    /// has started).
    started: bool,
    /// The parent failed when passed done before the router pulled it
    /// (the threaded router's `State::Failed`): every pull returns this.
    failed: Option<Error>,
}

impl<F: Forwarder> Core<F> {
    /// One turn of the threaded router's loop (Go's `router.run`): passes
    /// done upstream if every route has sent it, else pulls the parent
    /// and sends what it returns to the routes.
    fn turn(&mut self) {
        let res = catch_unwind(AssertUnwindSafe(|| self.turn_inner()));
        if let Err(panic) = res {
            let err = Error::new(format!("panic: {}", panic_message(&panic)));
            self.routes.send_all_ignoring_done(&Err(err));
            self.ended = true;
        }
    }

    fn turn_inner(&mut self) {
        self.started = true;
        let routes = &mut self.routes;
        if routes.ngone == routes.len() {
            self.ended = true;
            return;
        }
        if routes.nblocked + routes.ngone == routes.len() {
            self.pass_done();
            return;
        }
        let res = self.parent.pull(false);
        if let Ok(Some(vec)) = res {
            if !self.forwarder.forward(vec, &mut self.routes) {
                self.ended = true;
            }
            return;
        }
        let eos = matches!(res, Ok(None));
        for i in 0..self.routes.len() {
            if !self.routes.send(i, res.clone()) {
                self.ended = true;
                return;
            }
        }
        if eos {
            // EOS unblocks all routes.
            self.routes.unblock();
        }
    }

    /// Every route has sent done (or is gone), so passes it upstream and
    /// unblocks them.  An error from that goes to every route.
    fn pass_done(&mut self) {
        let res = catch_unwind(AssertUnwindSafe(|| self.parent.pull(true)))
            .unwrap_or_else(|panic| Err(Error::new(format!("panic: {}", panic_message(&panic)))));
        match res {
            Ok(_) => self.routes.unblock(),
            Err(err) => {
                // As the threaded router's loop, which ends.
                self.routes.send_all_ignoring_done(&Err(err));
                self.ended = true;
            }
        }
    }

    /// Done from route `i` before the router has pulled its parent (the
    /// threaded router's `done_before_start`): once every route has sent
    /// it, the parent gets done here, and an error from that is the
    /// result of this pull and of every pull after it.
    fn done_before_start(&mut self, i: usize) -> Result<Option<Any>> {
        self.routes.block(i);
        if self.routes.nblocked < self.routes.len() {
            return Ok(None);
        }
        self.routes.unblock();
        let res = catch_unwind(AssertUnwindSafe(|| self.parent.pull(true)))
            .unwrap_or_else(|panic| Err(Error::new(format!("panic: {}", panic_message(&panic)))));
        match res {
            Ok(_) => Ok(None),
            Err(err) => {
                self.failed = Some(err.clone());
                Err(err)
            }
        }
    }
}

/// A router (Go's `router`): build it, add its routes, and pull them.
pub(crate) struct Router<F> {
    rctx: Arc<Context>,
    stream: StreamCount,
    core: Arc<Mutex<Core<F>>>,
}

impl<F: Forwarder> Router<F> {
    /// Go's `newRouter`.
    pub(crate) fn new(
        rctx: &Arc<Context>,
        stream: &StreamCount,
        parent: BoxPuller,
        forwarder: F,
    ) -> Router<F> {
        Router {
            rctx: rctx.clone(),
            stream: stream.clone(),
            core: Arc::new(Mutex::new(Core {
                parent: DeepDrop::new(parent),
                forwarder,
                routes: Routes {
                    rctx: rctx.clone(),
                    ends: Vec::new(),
                    nblocked: 0,
                    ngone: 0,
                },
                ended: false,
                started: false,
                failed: None,
            })),
        }
    }

    /// Calls `f` on the forwarder.
    pub(crate) fn with_forwarder<R>(&self, f: impl FnOnce(&mut F) -> R) -> R {
        f(&mut self.core.lock().unwrap().forwarder)
    }

    /// For the threaded router's tests: there's no thread to fail.
    #[cfg(test)]
    pub(crate) fn fail_spawn(&self) {}

    /// Adds a route (Go's `addRoute`).  Routes are numbered from zero in
    /// the order they're added.
    pub(crate) fn add_route(&self) -> Route {
        let mut core = self.core.lock().unwrap();
        let index = core.routes.ends.len();
        core.routes.ends.push(RouteEnd {
            queue: VecDeque::new(),
            blocked: false,
            gone: false,
        });
        let strong: Arc<Mutex<dyn RouterCore>> = self.core.clone();
        Route {
            rctx: self.rctx.clone(),
            stream: self.stream.clone(),
            core: strong,
            index,
            ended: 0,
        }
    }
}

/// A router's core as its routes see it.
trait RouterCore: Send {
    /// Pulls route `i`, whose current stream has ended if `ended`.
    fn pull(&mut self, i: usize, ended: bool, done: bool) -> Result<Option<Any>>;
    fn drop_route(&mut self, i: usize);
}

impl<F: Forwarder> RouterCore for Core<F> {
    fn pull(&mut self, i: usize, ended: bool, done: bool) -> Result<Option<Any>> {
        if ended && done {
            return Ok(None);
        }
        if let Some(err) = &self.failed {
            return Err(err.clone());
        }
        if ended {
            return Ok(None);
        }
        if done && !self.started {
            return self.done_before_start(i);
        }
        if done {
            // Drop what's queued of the current stream: up to and
            // including its end, if that's queued, else all of it, and
            // block the route until the stream ends.
            let q = &mut self.routes.ends[i].queue;
            match q.iter().position(|m| matches!(m, Ok(None))) {
                Some(k) => {
                    q.drain(..=k);
                }
                None => {
                    q.clear();
                    self.routes.block(i);
                    if self.routes.nblocked + self.routes.ngone == self.routes.len() {
                        self.pass_done();
                    }
                }
            }
            return Ok(None);
        }
        loop {
            if let Some(msg) = self.routes.ends[i].queue.pop_front() {
                return msg;
            }
            if self.ended {
                self.routes.rctx.err()?;
                return Err(Error::new("internal error: router has ended"));
            }
            self.routes.rctx.err()?;
            self.turn();
        }
    }

    fn drop_route(&mut self, i: usize) {
        let r = &mut self.routes.ends[i];
        if !r.gone {
            r.gone = true;
            r.queue.clear();
            if r.blocked {
                r.blocked = false;
                self.routes.nblocked -= 1;
            }
            self.routes.ngone += 1;
        }
    }
}

/// One of a router's outputs (Go's `route`).
pub struct Route {
    rctx: Arc<Context>,
    /// The stream the route's consumer is on.
    stream: StreamCount,
    core: Arc<Mutex<dyn RouterCore>>,
    /// The route's number.
    index: usize,
    /// The last stream that ended on this route, by EOS or done.
    ended: u64,
}

impl Puller for Route {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        self.rctx.err()?;
        let stream = self.stream.get();
        let ended = self.ended == stream;
        let res = self.core.lock().unwrap().pull(self.index, ended, done);
        if done || matches!(res, Ok(None)) {
            self.ended = stream;
        }
        res
    }
}

impl Drop for Route {
    fn drop(&mut self) {
        if let Ok(mut core) = self.core.lock() {
            core.drop_route(self.index);
        }
    }
}

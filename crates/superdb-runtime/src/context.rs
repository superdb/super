//! The context a query runs in (Go's `runtime.Context`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crossbeam_channel::{Receiver, Sender, TryRecvError};

use crate::error::{Error, Result};

/// The state shared by a query's operators: its type context and its
/// cancellation (Go's `runtime.Context`, which embeds a Go
/// `context.Context`).
///
/// Cancellation is a channel that nothing is ever sent on: canceling
/// drops its sender, so a receiver sees it disconnected.  That lets a
/// thread blocked in a crossbeam `select!` wake on cancellation as a
/// goroutine selects on `ctx.Done()`.
pub struct Context {
    /// The query's type context (Go's `Sctx`).
    pub sctx: superdb::Context,
    cancel_tx: Mutex<Option<Sender<()>>>,
    cancel_rx: Receiver<()>,
    unsupported: Mutex<Option<String>>,
    /// The bodies of recursive calls to user-defined functions compiled
    /// while the query runs (see [`Udf`](crate::expr::udf::Udf)).
    udf_bodies: AtomicUsize,
    /// Whether this is a context of [`Context::probe`].
    probing: bool,
}

impl Context {
    /// Returns a new context for a query whose types are in `sctx` (Go's
    /// `NewContext`).
    pub fn new(sctx: superdb::Context) -> Arc<Context> {
        let (tx, rx) = crossbeam_channel::bounded(0);
        Arc::new(Context {
            sctx,
            cancel_tx: Mutex::new(Some(tx)),
            cancel_rx: rx,
            unsupported: Mutex::new(None),
            udf_bodies: AtomicUsize::new(0),
            probing: false,
        })
    }

    /// A context with the same types for probing which casts succeed (a
    /// cast to a union tries each member).  A value a probing cast can't
    /// do because its code path isn't ported fails rather than making the
    /// whole cast unsupported where the cast supports that (see
    /// [`Context::probing`]); anything else unsupported is recorded in
    /// the probe, for [`Context::unsupported_in`] to pass on.
    pub(crate) fn probe(&self) -> Context {
        let (tx, rx) = crossbeam_channel::bounded(0);
        Context {
            sctx: self.sctx.clone(),
            cancel_tx: Mutex::new(Some(tx)),
            cancel_rx: rx,
            unsupported: Mutex::new(None),
            udf_bodies: AtomicUsize::new(0),
            probing: true,
        }
    }

    /// Whether this context is probing (see [`Context::probe`]).
    pub(crate) fn probing(&self) -> bool {
        self.probing
    }

    /// Records in this context what `probe` recorded as unsupported, if
    /// anything.
    pub(crate) fn unsupported_in(&self, probe: &Context) {
        if let Some(what) = probe.unsupported.lock().unwrap().as_deref() {
            self.unsupported(what);
        }
    }

    /// Counts a body of a recursive call compiled while the query runs.
    pub(crate) fn count_udf_body(&self) {
        self.udf_bodies.fetch_add(1, Ordering::Relaxed);
    }

    /// The number of bodies of recursive calls to user-defined functions
    /// compiled while the query ran, for tests: it grows with the depth
    /// of a recursion, not with its number of calls.
    pub fn udf_bodies_compiled(&self) -> usize {
        self.udf_bodies.load(Ordering::Relaxed)
    }

    /// Cancels the query (Go's `Cancel`).  Canceling again does nothing.
    pub fn cancel(&self) {
        self.cancel_tx.lock().unwrap().take();
    }

    /// A channel that becomes disconnected when the query is canceled (Go's
    /// `Done`), for use in `select!`.
    pub fn done(&self) -> &Receiver<()> {
        &self.cancel_rx
    }

    /// Returns an error if the query has been canceled (Go's `Err`).
    pub fn err(&self) -> Result<()> {
        match self.cancel_rx.try_recv() {
            Err(TryRecvError::Disconnected) => Err(canceled()),
            _ => Ok(()),
        }
    }

    /// Records that the query needs `what`, a part of Go's runtime that
    /// isn't ported yet.  An evaluator that reaches such a code path calls
    /// this and returns an error vector in place of the result, and
    /// [`Context::check_unsupported`] then fails the query, so an
    /// unported path never yields output that merely looks right.
    pub fn unsupported(&self, what: &str) {
        let mut u = self.unsupported.lock().unwrap();
        if u.is_none() {
            *u = Some(what.to_string());
        }
    }

    /// Returns an error if [`Context::unsupported`] has been called.
    pub fn check_unsupported(&self) -> Result<()> {
        match &*self.unsupported.lock().unwrap() {
            Some(what) => Err(unsupported_error(what)),
            None => Ok(()),
        }
    }
}

/// The error of a canceled query (Go's `context.Canceled`).
pub fn canceled() -> Error {
    Error::new("context canceled")
}

/// The error for a part of Go's runtime that isn't ported yet.
pub fn unsupported_error(what: &str) -> Error {
    Error::new(format!("not yet supported by the Rust runtime: {what}"))
}

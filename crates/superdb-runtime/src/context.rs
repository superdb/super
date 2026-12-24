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
    /// The values that subqueries evaluated several at a time.
    batched_subquery_rows: AtomicUsize,
    /// The most bytes of values that a step of a subquery got or gave for
    /// several values at a time.
    batched_subquery_bytes: AtomicUsize,
    /// Whether this is a context of [`Context::probe`].
    probing: bool,
    /// What [`Context::flush`] calls (Go's `flushers`).
    flushers: Mutex<Vec<Flusher>>,
    /// What [`Context::cancel`] calls, until it has (see
    /// [`Context::on_cancel`]); `None` once canceled.
    cancelers: Mutex<Option<Vec<Canceler>>>,
    /// The query's HTTP client, made when it first sends a request.
    #[cfg(feature = "http")]
    pub(crate) http: std::sync::OnceLock<Arc<crate::http::Client>>,
}

/// A function that stops work of a query blocked outside the runtime
/// (e.g., an HTTP request) when the query is canceled (see
/// [`Context::on_cancel`]).
pub type Canceler = Box<dyn FnOnce() + Send>;

/// A function that writes changes a query has made but not yet written to
/// a database (see [`Context::on_flush`]).
pub type Flusher = Arc<dyn Fn() -> Result<()> + Send + Sync>;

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
            batched_subquery_rows: AtomicUsize::new(0),
            batched_subquery_bytes: AtomicUsize::new(0),
            probing: false,
            flushers: Mutex::default(),
            cancelers: Mutex::new(Some(Vec::new())),
            #[cfg(feature = "http")]
            http: std::sync::OnceLock::new(),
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
            batched_subquery_rows: AtomicUsize::new(0),
            batched_subquery_bytes: AtomicUsize::new(0),
            probing: true,
            flushers: Mutex::default(),
            cancelers: Mutex::new(Some(Vec::new())),
            #[cfg(feature = "http")]
            http: std::sync::OnceLock::new(),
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

    /// Counts `n` values that a subquery evaluated at once.
    pub(crate) fn count_subquery_run(&self, n: u32) {
        if n > 1 {
            self.batched_subquery_rows
                .fetch_add(n as usize, Ordering::Relaxed);
        }
    }

    /// The number of values for which correlated subqueries were evaluated
    /// with others, not alone, for tests.
    pub fn batched_subquery_rows(&self) -> usize {
        self.batched_subquery_rows.load(Ordering::Relaxed)
    }

    /// Counts `size` bytes that a step of a subquery got, or its body gave,
    /// for `n` values at once.
    pub(crate) fn count_subquery_bytes(&self, n: u32, size: usize) {
        if n > 1 {
            self.batched_subquery_bytes
                .fetch_max(size, Ordering::Relaxed);
        }
    }

    /// The most bytes of values that a step of a subquery got, or its body
    /// gave, for several values at once, for tests (see
    /// [`Any::value_size`](superdb_vector::Any::value_size)).
    pub fn batched_subquery_bytes(&self) -> usize {
        self.batched_subquery_bytes.load(Ordering::Relaxed)
    }

    /// Registers `f` to write changes the query has made but not yet
    /// written to a database (e.g., rows buffered by `put`), which
    /// [`Context::flush`] does (Go's `OnFlush`).
    pub fn on_flush(&self, f: Flusher) {
        self.flushers.lock().unwrap().push(f);
    }

    /// Calls the functions registered by [`Context::on_flush`] in the order
    /// they were registered and returns the first error (Go's `Flush`).
    /// It's called when the query's output is done and by the load
    /// operator before it commits, so those changes are committed before
    /// the load's.
    pub fn flush(&self) -> Result<()> {
        let flushers = self.flushers.lock().unwrap().clone();
        for f in flushers {
            f()?;
        }
        Ok(())
    }

    /// Cancels the query (Go's `Cancel`), then calls the functions
    /// registered with [`Context::on_cancel`].  Canceling again does
    /// nothing.
    pub fn cancel(&self) {
        self.cancel_tx.lock().unwrap().take();
        let cancelers = self
            .cancelers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        for f in cancelers.into_iter().flatten() {
            f();
        }
    }

    /// Registers `f` to be called when the query is canceled, or calls it
    /// now if it has been (as Go's `context.AfterFunc`), so that work
    /// blocked outside the runtime, such as a read of an HTTP response,
    /// stops when the query does.
    pub fn on_cancel(&self, f: Canceler) {
        let mut cancelers = self.cancelers.lock().unwrap_or_else(|e| e.into_inner());
        match cancelers.as_mut() {
            Some(v) => v.push(f),
            None => {
                drop(cancelers);
                f();
            }
        }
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

/// The start of the message of [`unsupported_error`].
pub const UNSUPPORTED_PREFIX: &str = "not yet supported by the Rust runtime: ";

/// The error for a part of Go's runtime that isn't ported yet.
pub fn unsupported_error(what: &str) -> Error {
    Error::new(format!("{UNSUPPORTED_PREFIX}{what}"))
}

//! The hash join operator (Go's `runtime/op/hashjoin.go`).
//!
//! The join reads both parents at once until one of them ends (Go's
//! `pullRace`), builds a hash table from that side, which is then wholly
//! in memory, and probes it with the other side, which it streams.  The
//! build side doesn't spill, as Go's doesn't.  Reading both parents at
//! once is what keeps a join whose parents are branches of one fork from
//! hanging (PORT.md, "Buffering, not scheduling, prevents diamond
//! deadlocks").
//!
//! Go's full join emits the unmatched rows of only one side; this one
//! emits both (port/DIVERGENCES.md).

// With the single-thread feature, the threaded code here is unused.
#![cfg_attr(
    feature = "single-thread",
    allow(dead_code, unused_imports, unused_variables)
)]

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use superdb_vector::types::Type;
use superdb_vector::{APPLY_NONE, APPLY_RIP_UNIONS, Any, NoRip, NoneVec, Record, apply, pick};

use crate::context::Context;
use crate::error::{Error, Result};
use crate::expr::BoxEval;
use crate::expr::hashkey::HashKey;
use crate::op::jointable::JoinTables;
use crate::op::mux::catch_panic;
use crate::vhash::MISS;
use crate::vio::{BoxPuller, Puller};

/// Joins its parents' rows whose keys are equal (Go's `HashJoin`).
pub struct HashJoin {
    rctx: Arc<Context>,
    style: Style,
    left: BoxPuller,
    right: BoxPuller,
    left_key: BoxEval,
    right_key: BoxEval,
    left_alias: String,
    right_alias: String,
    /// State for the current run, reset at EOS.
    run: Option<JoinRun>,
}

/// A join's style, the `style` of a DAG join operator.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Style {
    /// Matched rows only.
    Inner,
    /// Matched rows and the left side's unmatched rows.
    Left,
    /// Matched rows and the right side's unmatched rows.
    Right,
    /// Matched rows and both sides' unmatched rows.
    Full,
    /// The left side's unmatched rows only.
    Anti,
    /// Every pair of rows (nested loop joins only).
    Cross,
}

impl Style {
    /// Parses a DAG join style.  Go's semantic pass writes "" for a join
    /// it treats as inner.
    pub fn parse(style: &str) -> Result<Style> {
        Ok(match style {
            "inner" | "" => Style::Inner,
            "left" => Style::Left,
            "right" => Style::Right,
            "full" => Style::Full,
            "anti" => Style::Anti,
            "cross" => Style::Cross,
            _ => return Err(Error::new(format!("unknown join style {style:?}"))),
        })
    }

    /// True if the join emits the left side's unmatched rows.
    pub fn keeps_left(self) -> bool {
        matches!(self, Style::Left | Style::Full | Style::Anti)
    }

    /// True if the join emits the right side's unmatched rows.
    pub fn keeps_right(self) -> bool {
        matches!(self, Style::Right | Style::Full)
    }
}

struct JoinRun {
    tables: JoinTables,
    /// The buffered side to probe with, with the parent it comes from:
    /// the left when the table is built from the right, and vice versa.
    probe: BufPuller,
    build_right: bool,
    /// Output not yet returned.
    out: VecDeque<Any>,
    drained_unmatched: bool,
}

impl HashJoin {
    /// Go's `NewHashJoin`.  A right join is a left join with its sides
    /// swapped, which [`HashJoin::emit`] swaps back.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        rctx: &Arc<Context>,
        style: Style,
        left: BoxPuller,
        right: BoxPuller,
        left_key: BoxEval,
        right_key: BoxEval,
        left_alias: &str,
        right_alias: &str,
    ) -> Result<HashJoin> {
        let (left, right, left_key, right_key) = if style == Style::Right {
            (right, left, right_key, left_key)
        } else {
            (left, right, left_key, right_key)
        };
        if style == Style::Cross {
            // Go panics.
            return Err(Error::new(
                "internal error: cross join not compatible with hash join",
            ));
        }
        Ok(HashJoin {
            rctx: rctx.clone(),
            style,
            left,
            right,
            left_key: Box::new(HashKey::new(rctx, left_key)),
            right_key: Box::new(HashKey::new(rctx, right_key)),
            left_alias: left_alias.to_string(),
            right_alias: right_alias.to_string(),
            run: None,
        })
    }

    /// True if the join emits the unmatched rows of its left parent,
    /// which is the query's right side for a right join.
    fn keeps_left(&self) -> bool {
        self.style.keeps_left() || self.style == Style::Right
    }

    /// True if the join emits the unmatched rows of its right parent.
    fn keeps_right(&self) -> bool {
        self.style == Style::Full
    }

    /// True if the join emits the unmatched rows of the side its tables
    /// are built from.
    fn keeps_build(&self, build_right: bool) -> bool {
        if build_right {
            self.keeps_right()
        } else {
            self.keeps_left()
        }
    }

    fn build_table(&mut self, mut left_buf: BufPuller, mut right_buf: BufPuller) -> Result<()> {
        let build_right = right_buf.eos;
        let (tables, probe) = if build_right {
            let mut tables =
                JoinTables::new(right_buf.vecs.make_contiguous(), &mut *self.right_key)?;
            if self.keeps_right() {
                tables.track_hits();
            }
            (tables, left_buf)
        } else {
            let mut tables = JoinTables::new(left_buf.vecs.make_contiguous(), &mut *self.left_key)?;
            if self.keeps_left() {
                tables.track_hits();
            }
            (tables, right_buf)
        };
        self.run = Some(JoinRun {
            tables,
            probe,
            build_right,
            out: VecDeque::new(),
            drained_unmatched: false,
        });
        Ok(())
    }

    fn next(&mut self) -> Result<Option<Any>> {
        loop {
            // Probing a batch whose keys match many build rows is long
            // work, so the join checks for cancellation before each one.
            self.rctx.err()?;
            let run = self.run.as_mut().expect("join run");
            if let Some(vec) = run.out.pop_front() {
                return Ok(Some(vec));
            }
            let build_right = run.build_right;
            let parent = if build_right {
                &mut self.left
            } else {
                &mut self.right
            };
            let Some(vec) = run.probe.pull(parent, false)? else {
                let drain = !run.drained_unmatched;
                run.drained_unmatched = true;
                if drain && self.keeps_build(build_right) {
                    self.drain_unmatched()?;
                    continue;
                }
                return Ok(None);
            };
            self.probe(&vec)?;
        }
    }

    /// Probes the tables with `vec`, from the left parent if the tables
    /// were built from the right parent and vice versa (Go's `probeLeft`
    /// and `probeRight`).
    fn probe(&mut self, vec: &Any) -> Result<()> {
        let build_right = self.run.as_ref().expect("join run").build_right;
        let (keeps_probe, keeps_build) = (
            self.keeps_build(!build_right),
            self.keeps_build(build_right),
        );
        let anti = self.style == Style::Anti;
        let keys = if build_right {
            self.left_key.eval(vec)
        } else {
            self.right_key.eval(vec)
        };
        let mut err: Option<Error> = None;
        // Rip the keys by type (and union member) and pick the rows that
        // go with each.  Output is queued by emit, so a None stands in for
        // Apply's.
        let mut pairs: Vec<(Option<Any>, Option<Any>)> = Vec::new();
        let run = self.run.as_mut().expect("join run");
        let rctx = &self.rctx;
        apply(
            APPLY_RIP_UNIONS,
            &mut |vecs: &[Any]| {
                let (keys, rows) = (&vecs[0], &vecs[1]);
                let none = Some(NoneVec::new(keys.len()).into());
                if err.is_some() {
                    return none;
                }
                // A row with a missing key is dropped, even by an outer
                // join, as in Go.
                if keys.typ() == Type::MISSING {
                    return none;
                }
                let Some(t) = run.tables.get_mut(&keys.typ()) else {
                    // No build row has a key of this type (or it's
                    // null).
                    if keeps_probe {
                        pairs.push(orient(build_right, Some(rows.clone()), None));
                    }
                    return none;
                };
                let ids = match t.hash.find(std::slice::from_ref(keys)) {
                    Ok(ids) => ids,
                    Err(e) => {
                        err = Some(e);
                        return none;
                    }
                };
                let (mut probe_idx, mut build_idx, mut unmatched) =
                    (Vec::new(), Vec::new(), Vec::new());
                let mut next_check = CANCEL_CHECK;
                for (i, &id) in ids.iter().enumerate() {
                    if id == MISS {
                        unmatched.push(i as u32);
                        continue;
                    }
                    if keeps_build && let Some(hits) = &mut t.hits {
                        hits[id as usize] = true;
                    }
                    if anti {
                        continue;
                    }
                    for &row in t.group(id) {
                        probe_idx.push(i as u32);
                        build_idx.push(row);
                    }
                    // A key matching many build rows makes this loop long
                    // (a batch times the matches), so it checks for
                    // cancellation now and then.
                    if probe_idx.len() >= next_check {
                        next_check = probe_idx.len() + CANCEL_CHECK;
                        if let Err(e) = rctx.err() {
                            err = Some(e);
                            return none;
                        }
                    }
                }
                if !probe_idx.is_empty() {
                    pairs.push(orient(
                        build_right,
                        Some(pick(rows, &probe_idx)),
                        Some(pick(&t.vec, &build_idx)),
                    ));
                }
                if !unmatched.is_empty() && keeps_probe {
                    pairs.push(orient(build_right, Some(pick(rows, &unmatched)), None));
                }
                none
            },
            vec![keys, NoRip { any: vec.clone() }.into()],
        );
        if let Some(err) = err {
            return Err(err);
        }
        for (l, r) in pairs {
            self.emit(l, r)?;
        }
        Ok(())
    }

    /// Emits the build rows that matched no probe row (Go's
    /// `drainUnmatched`).
    fn drain_unmatched(&mut self) -> Result<()> {
        let run = self.run.as_ref().expect("join run");
        let build_right = run.build_right;
        let mut pairs = Vec::new();
        for t in &run.tables.order {
            let index = t.unmatched();
            if !index.is_empty() {
                let rows = pick(&t.vec, &index);
                pairs.push(if build_right {
                    (None, Some(rows))
                } else {
                    (Some(rows), None)
                });
            }
        }
        for (l, r) in pairs {
            self.emit(l, r)?;
        }
        Ok(())
    }

    /// Queues records of `l` and `r`, the rows of the left and right
    /// parents, either of which may be absent (Go's `emit`).
    fn emit(&mut self, l: Option<Any>, r: Option<Any>) -> Result<()> {
        let (l, r) = if self.style == Style::Right {
            (r, l)
        } else {
            (l, r)
        };
        let mut names = Vec::new();
        let mut vecs = Vec::new();
        if let Some(l) = l {
            names.push(self.left_alias.as_str());
            vecs.push(l);
        }
        if let Some(r) = r {
            names.push(self.right_alias.as_str());
            vecs.push(r);
        }
        let out = make_records(&self.rctx, &names, vecs)?;
        self.run.as_mut().expect("join run").out.push_back(out);
        Ok(())
    }
}

/// Returns `(left, right)` for probe and build rows.
fn orient(build_right: bool, probe: Option<Any>, build: Option<Any>) -> (Option<Any>, Option<Any>) {
    if build_right {
        (probe, build)
    } else {
        (build, probe)
    }
}

/// Returns records whose fields are named `names` and hold `vecs`, which
/// may be Dynamics.  Go panics if the names aren't distinct
/// (`MustLookupTypeRecord`); this returns an error.
pub(crate) fn make_records(rctx: &Context, names: &[&str], vecs: Vec<Any>) -> Result<Any> {
    let mut err = None;
    let out = apply(
        APPLY_NONE,
        &mut |vecs: &[Any]| {
            let fields = names
                .iter()
                .zip(vecs)
                .map(|(name, vec)| superdb::Field::new(*name, vec.typ()))
                .collect();
            match rctx.sctx.lookup_type_record(fields) {
                Ok(typ) => Some(Record::new(typ, vecs.to_vec(), vecs[0].len()).into()),
                Err(e) => {
                    err.get_or_insert(Error::new(e.to_string()));
                    Some(NoneVec::new(vecs[0].len()).into())
                }
            }
        },
        vecs,
    );
    match err {
        Some(err) => Err(err),
        None => Ok(out.expect("records")),
    }
}

/// About how many pairs a probe finds between checks for cancellation.
const CANCEL_CHECK: usize = 1 << 16;

impl Puller for HashJoin {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.run = None;
            pass_done(&mut self.left, &mut self.right)?;
            return Ok(None);
        }
        if self.run.is_none() {
            // Read from both parents until one reaches EOS and build the
            // table from it.
            let (left_buf, right_buf) = pull_race(&self.rctx, &mut self.left, &mut self.right)?;
            self.build_table(left_buf, right_buf)?;
        }
        let res = self.next();
        if !matches!(res, Ok(Some(_))) {
            self.run = None;
        }
        res
    }
}

/// Pulls from `a` and `b` in turn, a vector at a time, until one reaches
/// EOS (Go's `pullRace`, on one thread: see the threaded one below, with
/// the single-thread feature).  So the side with fewer vectors ends
/// first, as the side that's quicker to read does when they race.
#[cfg(feature = "single-thread")]
pub(crate) fn pull_race(
    rctx: &Context,
    a: &mut BoxPuller,
    b: &mut BoxPuller,
) -> Result<(BufPuller, BufPuller)> {
    let (mut ba, mut bb) = (BufPuller::default(), BufPuller::default());
    loop {
        rctx.err()?;
        match catch_panic(|| a.pull(false))? {
            Some(vec) => ba.vecs.push_back(vec),
            None => {
                ba.eos = true;
                return Ok((ba, bb));
            }
        }
        rctx.err()?;
        match catch_panic(|| b.pull(false))? {
            Some(vec) => bb.vecs.push_back(vec),
            None => {
                bb.eos = true;
                return Ok((ba, bb));
            }
        }
    }
}

/// Pulls from `a` and `b` concurrently until one reaches EOS (Go's
/// `pullRace`).  It returns buffers of the vectors pulled from each, one
/// of which is at EOS (both may be).  `b` is pulled on a new thread, `a`
/// on this one.  If one fails, both are passed done, each on its thread: a
/// fork above them may be waiting to send to either.
#[cfg(not(feature = "single-thread"))]
pub(crate) fn pull_race(
    rctx: &Context,
    a: &mut BoxPuller,
    b: &mut BoxPuller,
) -> Result<(BufPuller, BufPuller)> {
    let race = Race::default();
    let (ra, rb) = std::thread::scope(|s| {
        let hb = spawn_race_thread(s, || pull_until_eos_or_done(rctx, &race, b))?;
        let ra = pull_until_eos_or_done(rctx, &race, a);
        let rb = hb.join().unwrap_or_else(|p| std::panic::resume_unwind(p));
        Ok::<_, Error>((ra, rb))
    })?;
    Ok((ra?, rb?))
}

#[cfg(not(feature = "single-thread"))]
fn spawn_race_thread<'scope, 'env, T: Send + 'scope>(
    s: &'scope std::thread::Scope<'scope, 'env>,
    f: impl FnOnce() -> T + Send + 'scope,
) -> Result<std::thread::ScopedJoinHandle<'scope, T>> {
    #[cfg(test)]
    if FAIL_SPAWN.get() {
        return Err(Error::new("starting a join thread: failed for a test"));
    }
    std::thread::Builder::new()
        .name("pull_race".into())
        .spawn_scoped(s, f)
        .map_err(|e| Error::new(format!("starting a join thread: {e}")))
}

#[cfg(test)]
thread_local! {
    /// For tests: pull_race fails to start its thread.
    pub(crate) static FAIL_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Passes done to `a` and `b`, the parents of a join, even if `a` fails, and
/// returns the first error.
pub(crate) fn pass_done(a: &mut BoxPuller, b: &mut BoxPuller) -> Result<()> {
    let ra = catch_panic(|| a.pull(true));
    let rb = catch_panic(|| b.pull(true));
    ra.and(rb).map(|_| ())
}

/// What the threads of [`pull_race`] share.
#[derive(Default)]
struct Race {
    /// One of them has reached EOS or failed, so the other should stop.
    over: AtomicBool,
    /// One of them has failed.  It's set before `over`.
    failed: AtomicBool,
}

#[cfg(not(feature = "single-thread"))]
fn pull_until_eos_or_done(
    rctx: &Context,
    race: &Race,
    parent: &mut BoxPuller,
) -> Result<BufPuller> {
    let mut b = BufPuller::default();
    while !race.over.load(Ordering::SeqCst) {
        rctx.err()?;
        // A panic must stop the other puller too.
        match catch_panic(|| parent.pull(false)) {
            Ok(Some(vec)) => b.vecs.push_back(vec),
            Ok(None) => {
                race.over.store(true, Ordering::SeqCst);
                b.eos = true;
                return Ok(b);
            }
            Err(err) => {
                // Stop the other puller, as Go's errgroup cancels its
                // context.
                race.failed.store(true, Ordering::SeqCst);
                race.over.store(true, Ordering::SeqCst);
                // The first error is the one to report.
                let _ = catch_panic(|| parent.pull(true));
                return Err(err);
            }
        }
    }
    if race.failed.load(Ordering::SeqCst) {
        let _ = catch_panic(|| parent.pull(true));
    }
    Ok(b)
}

/// The vectors [`pull_race`] pulled from a parent, then the rest of the
/// parent (Go's `bufPuller`, which holds its parent; this one is passed
/// it, so the join can keep owning its parents).
#[derive(Default)]
pub(crate) struct BufPuller {
    pub vecs: VecDeque<Any>,
    /// True if the parent reached EOS while racing.
    pub eos: bool,
    /// True once the parent has returned EOS or an error after racing.
    done: bool,
}

impl BufPuller {
    /// Returns the next buffered vector, then those of `parent` (Go's
    /// `Pull`).
    pub fn pull(&mut self, parent: &mut BoxPuller, done: bool) -> Result<Option<Any>> {
        if done {
            if !self.eos {
                return self.pull_parent(parent, true);
            }
            return Ok(None);
        }
        if let Some(vec) = self.vecs.pop_front() {
            return Ok(Some(vec));
        }
        if self.eos {
            return Ok(None);
        }
        self.pull_parent(parent, false)
    }

    fn pull_parent(&mut self, parent: &mut BoxPuller, done: bool) -> Result<Option<Any>> {
        if self.done {
            return Ok(None);
        }
        let res = parent.pull(done);
        if !matches!(res, Ok(Some(_))) {
            self.done = true;
        }
        res
    }
}

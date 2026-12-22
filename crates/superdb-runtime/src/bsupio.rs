//! Reading BSUP as vectors (Go's `sio/bsupio/reader.go`).
//!
//! Column frames are loaded straight into vectors by the BSUP vector
//! loader ([`superdb_vector::loader`]) with the scan's projection, so only
//! the data the query needs is read and decoded.  Row frames are built
//! into vectors from the bodies of their values.  A seekable input (a file
//! or bytes in memory) is read by random access ([`Seekable`]), and any
//! other a frame at a time ([`Stream`]).
//!
//! The scan's filters skip work, as in Go:
//!
//! - The meta filter is evaluated on the zone maps of each super frame of
//!   a seekable input, before any frame is read, and selects the column
//!   frames that might hold a match ([`Seekable::filter_frames`]).
//! - The search filter is evaluated on the strings of each column frame,
//!   and a frame none of whose strings might match is skipped before its
//!   other data is loaded.
//! - The data filter is applied to the values of each frame.  The
//!   compiler drops the `where` that it pushes down into a scan of BSUP
//!   files, so the reader must apply it.
//!
//! What's read and skipped is counted in the scan's meter (Go's
//! `vio.Progress`).
//!
//! Frames are decoded on several threads, as Go's reader decodes them on
//! the goroutines of the scan's concurrent pullers (see
//! [`Pushdown::concurrent_readers`]).  Go hands each puller the next
//! frame, so a parallelized query sees its frames in any order; Rust's
//! `super` queries aren't parallelized, so this reader decodes frames
//! concurrently but returns their vectors in order, and every query gets
//! the parallelism, not only those Go's optimizer parallelizes.  Table
//! scans read each object on one thread, as Go's do.  Each
//! frame's typedefs are its own (Go's `RowFrame.Deserialize` says so), so
//! frames decode independently into the query's type context, which is
//! safe to share between threads.
//!
//! Go's reader also loads unordered frames a vector at a time, an
//! optimization not ported yet.

use std::collections::{HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

use superdb::bsup::{ColFrame, Frame, FrameIter, OffsetsSeekable, Seekable, Stream};
use superdb::progress::{Meter, Progress, bump};
use superdb_sio::anyio::{Input, Source};
use superdb_vector::loader::FrameLoader;
use superdb_vector::projection::{Projection, ProjectionNode};
use superdb_vector::types::record_fields;
use superdb_vector::{Any, Dynamic, DynamicValueBuilder, Null, pick, uint_value, unbuildable};

use crate::context::{Context, unsupported_error};
use crate::error::{Error, Result};
use crate::expr::BoxEval;
use crate::op::filter::bool_mask;
use crate::search::SearchExpr;
use crate::vio::Puller;

/// What a scan needs of its inputs (the part of Go's `vio.Pushdown` that
/// the BSUP reader uses), how many threads read them, and the meter the
/// scan counts its work in (which Go passes alongside).  Other formats
/// read all of their data and leave filtering to the query.
#[derive(Clone, Default)]
pub struct Pushdown {
    /// The data the query needs.
    pub projection: Projection,
    /// The filter the compiler pushed into the scan, if any.
    pub data_filter: Option<DataFilter>,
    /// The number of threads that decode the frames of a BSUP input (Go's
    /// `concurrentReaders`, which Go passes beside its pushdown).  Zero
    /// and one decode them on the puller's thread.
    pub concurrent_readers: usize,
    /// Whether the query doesn't need the values in order (Go's
    /// `Unordered`), so a column frame's values may come in any order.
    pub unordered: bool,
    /// The filter on the zone maps of the frames, if any.
    pub meta_filter: Option<MetaFilter>,
    /// The filter on the strings of a column frame, if any.
    pub search_filter: Option<Arc<SearchExpr>>,
    /// The query's meter (Go's `progress`).
    pub progress: Arc<Meter>,
}
/// A scan's filter on the zone maps of the frames of its inputs (Go's
/// `MetaFilter`, a `vio.Filter`), which the compiler makes of its data
/// filter (see the optimizer's `pruner`).  It's true of a frame's zone map
/// record ({offset,min,max}) if the frame might hold a value that passes
/// the data filter.
#[derive(Clone)]
pub struct MetaFilter {
    /// The data the filter needs of the zone map records.
    pub projection: Projection,
    /// The negation of the filter (Go's `NewLogicalNot` of it), which is
    /// true only of the zone maps of frames with no match.  A frame whose
    /// zone map gives the filter an error or null (e.g., for a path with
    /// no zone map) is read.
    pub not_expr: Arc<Mutex<BoxEval>>,
    /// The paths of the values an `in` of the filter compares with a
    /// container literal, which a container there may equal, or `None` if
    /// they aren't known (so they may be any).
    pub in_paths: Option<Vec<Vec<String>>>,
}

/// A filter the compiler pushed into a scan (Go's `vio.Filter`).
#[derive(Clone)]
pub struct DataFilter {
    /// The data the filter needs.
    pub projection: Projection,
    /// Instances of the predicate, shared by the readers of the scan's
    /// inputs and their threads.  Evaluators may keep state, so each
    /// evaluation takes one of its own (Go compiles a filter for each
    /// concurrent puller).
    exprs: Arc<EvalPool>,
}

/// Evaluators of one expression, lent out one evaluation at a time.
struct EvalPool {
    free: Mutex<Vec<BoxEval>>,
    returned: Condvar,
}

/// An evaluator borrowed from an [`EvalPool`], given back when dropped
/// (even by a panic, so other threads don't wait for it forever).
struct Lent<'a> {
    pool: &'a EvalPool,
    eval: Option<BoxEval>,
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        if let Some(e) = self.eval.take() {
            lock(&self.pool.free).push(e);
            self.pool.returned.notify_one();
        }
    }
}

/// Locks `m`, whose data stays usable if a thread panicked holding it.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl DataFilter {
    /// A filter of the data in `projection` by `exprs`, instances of one
    /// predicate: as many as the threads that may evaluate it at once
    /// (more threads wait their turn).
    ///
    /// # Panics
    ///
    /// If `exprs` is empty.
    pub fn new(projection: Projection, exprs: Vec<BoxEval>) -> DataFilter {
        assert!(!exprs.is_empty(), "a data filter needs an evaluator");
        DataFilter {
            projection,
            exprs: Arc::new(EvalPool {
                free: Mutex::new(exprs),
                returned: Condvar::new(),
            }),
        }
    }

    /// Go's `evalDataFilter`: `None` if no value of `vec` passes the filter,
    /// or the slots of the values that pass, empty if they all do.
    fn eval(&self, vec: &Any) -> Option<Vec<u32>> {
        let pool = &*self.exprs;
        let mut lent = {
            let mut free = lock(&pool.free);
            loop {
                if let Some(e) = free.pop() {
                    break Lent {
                        pool,
                        eval: Some(e),
                    };
                }
                free = pool.returned.wait(free).unwrap_or_else(|e| e.into_inner());
            }
        };
        let mask = lent.eval.as_mut().expect("lent").eval(vec);
        drop(lent);
        let index = bool_mask(&mask);
        if index.is_empty() {
            None
        } else if index.len() == vec.len() as usize {
            Some(Vec::new())
        } else {
            Some(index)
        }
    }
}

/// The runtime's error for an error reading BSUP.
fn bsup_error(e: superdb::Error) -> Error {
    match e {
        superdb::Error::Unsupported(what) => unsupported_error(&what),
        e => Error::new(e.to_string()),
    }
}

/// A puller of the values of a BSUP input, a frame at a time (Go's
/// `bsupio.NewReader`).
pub struct Reader {
    rctx: Arc<Context>,
    state: State,
    /// A frame after which a thread panics outside of `catch_unwind` (see
    /// [`Shared::fault`]).
    #[cfg(test)]
    fault: Option<u64>,
}

enum State {
    /// Frames read and decoded on the puller's thread.
    Serial(Box<dyn FrameIter>, Decoder),
    /// Frames to decode on up to `readers` threads, none started yet (see
    /// [`Reader::start`]).
    Starting(Box<dyn FrameIter>, Decoder, usize, u64),
    /// Frames decoded on threads of their own.
    Concurrent(Concurrent),
    /// The frames have ended, failed, or been abandoned.
    Done,
}

impl Reader {
    /// A reader of `input` for a scan with `pushdown`.
    pub fn new(rctx: &Arc<Context>, input: Input, pushdown: Pushdown) -> Result<Reader> {
        let frames: Box<dyn FrameIter> = match input.into_source() {
            // A device has no size to read frames by (Go reads one at
            // offsets until it ends), so it's read as a stream.
            Source::Seek(r) if crate::exec::is_special_file(&*r) => Box::new(Stream::new(r)),
            Source::Seek(r) => {
                let r = crate::exec::read_at(r).map_err(|e| Error::new(e.to_string()))?;
                return Reader::from_seekable(rctx, Seekable::new(r), pushdown);
            }
            Source::Stream(r) => Box::new(Stream::new(r)),
        };
        Ok(Reader::from_frames(rctx, frames, pushdown))
    }

    /// A reader of the frames of `seekable` for a scan with `pushdown`,
    /// which reads only the frames its meta filter selects (e.g., of a
    /// table's data object).
    pub fn from_seekable(
        rctx: &Arc<Context>,
        seekable: Seekable,
        pushdown: Pushdown,
    ) -> Result<Reader> {
        let frames = filtered_seekable(&rctx.sctx, seekable, &pushdown)?;
        Ok(Reader::from_frames(rctx, frames, pushdown))
    }

    /// A reader of the frames of `frames` for a scan with `pushdown` (e.g.,
    /// of a table's data object, or of some of its frames), with
    /// `pushdown.concurrent_readers` threads decoding them.
    pub fn from_frames(
        rctx: &Arc<Context>,
        frames: Box<dyn FrameIter>,
        pushdown: Pushdown,
    ) -> Reader {
        Reader::with_budget(rctx, frames, pushdown, DEFAULT_BUDGET)
    }

    /// [`Reader::from_frames`] with a concurrent reader's frames bounded
    /// by `budget` bytes (see [`DEFAULT_BUDGET`]).
    fn with_budget(
        rctx: &Arc<Context>,
        frames: Box<dyn FrameIter>,
        pushdown: Pushdown,
        budget: u64,
    ) -> Reader {
        // Single-threaded, frames are read and decoded on the puller's
        // thread.
        let readers = if cfg!(feature = "single-thread") {
            1
        } else {
            pushdown.concurrent_readers
        };
        let decoder = Decoder::new(rctx, pushdown);
        let state = if readers > 1 {
            State::Starting(frames, decoder, readers, budget)
        } else {
            State::Serial(frames, decoder)
        };
        Reader {
            rctx: rctx.clone(),
            state,
            #[cfg(test)]
            fault: None,
        }
    }

    fn next(&mut self) -> Result<Option<Any>> {
        loop {
            return match &mut self.state {
                State::Serial(frames, decoder) => loop {
                    self.rctx.err()?;
                    let Some(frame) = frames.next_frame().map_err(bsup_error)? else {
                        return Ok(None);
                    };
                    if let Some(vec) = decoder.decode_counted(frame)? {
                        return Ok(Some(vec));
                    }
                },
                State::Starting(..) => match self.start()? {
                    Some(out) => Ok(out),
                    None => continue,
                },
                State::Concurrent(c) => c.next(&self.rctx),
                State::Done => Ok(None),
            };
        }
    }

    /// Starts a concurrent reader's threads, or doesn't need to.  A
    /// seekable input's first two frames are read here, which is cheap: if
    /// there's only one, it's decoded on the puller's thread, as most of a
    /// query's small files have one, and a thread costs more than its
    /// frame.  An input whose reads may block (a pipe) is read by a thread
    /// of its own (see [`Concurrent`]).  `Some` is the reader's result
    /// when it's done here, and `None` means the threads have started.
    fn start(&mut self) -> Result<Option<Option<Any>>> {
        let State::Starting(mut frames, decoder, readers, budget) =
            std::mem::replace(&mut self.state, State::Done)
        else {
            unreachable!("not starting")
        };
        let mut seed = Vec::new();
        let mut failed = None;
        if !frames.may_block() {
            self.rctx.err()?;
            let Some(first) = frames.next_frame().map_err(bsup_error)? else {
                return Ok(Some(None));
            };
            seed.push(first);
            match frames.next_frame() {
                Ok(None) => {
                    let frame = seed.pop().expect("first frame");
                    return Ok(Some(decoder.decode_counted(frame)?));
                }
                Ok(Some(second)) => seed.push(second),
                Err(e) => failed = Some(bsup_error(e)),
            }
        }
        let c = Concurrent::new(frames, decoder, readers, budget, seed, failed);
        #[cfg(test)]
        c.shared.fault.store(
            self.fault.unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::SeqCst,
        );
        self.state = State::Concurrent(c);
        Ok(None)
    }
}

impl Puller for Reader {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            // Dropping a concurrent reader stops and joins its threads.
            self.state = State::Done;
            return Ok(None);
        }
        let out = self.next();
        if !matches!(out, Ok(Some(_))) {
            self.state = State::Done;
        }
        out
    }
}

/// Decodes frames into the vectors a query needs: the part of a reader
/// that its threads share.
struct Decoder {
    rctx: Arc<Context>,
    pushdown: Pushdown,
    /// Go's `dfProjContainsProj`: whether the data the filter loads is
    /// all the data the query needs.
    filter_loads_all: bool,
}

impl Decoder {
    fn new(rctx: &Arc<Context>, pushdown: Pushdown) -> Decoder {
        let filter_loads_all = pushdown.data_filter.as_ref().is_some_and(|df| {
            !df.projection.has_types_anywhere() && df.projection.contains(&pushdown.projection)
        });
        Decoder {
            rctx: rctx.clone(),
            pushdown,
            filter_loads_all,
        }
    }

    /// The vector of the values of `frame` the query needs, or `None` if
    /// there are none (a control frame, a column frame the search filter
    /// skips, or no value passes the data filter), counting what's read
    /// and skipped in the scan's meter.
    fn decode_counted(&self, frame: Frame) -> Result<Option<Any>> {
        let progress = &self.pushdown.progress;
        self.decode(frame, progress, progress)
    }

    /// [`Decoder::decode_counted`], counting in `progress`, except for the
    /// bytes a column frame's loader reads of its sections, which the
    /// frame counts in `io` (see [`ColFrame::link_progress`]).
    fn decode(&self, frame: Frame, progress: &Arc<Meter>, io: &Arc<Meter>) -> Result<Option<Any>> {
        let sctx = &self.rctx.sctx;
        let (loaded, vec) = match frame {
            Frame::Column(f) => {
                f.link_progress(io);
                progress.add(&Progress {
                    bytes_scanned: f.size() as i64,
                    frames_scanned: 1,
                    meta_bytes_loaded: f.meta_size() as i64,
                    type_bytes_loaded: f.type_size() as i64,
                    ..Progress::default()
                });
                let loader = FrameLoader::new(sctx, f).map_err(bsup_error)?;
                if let Some(sf) = &self.pushdown.search_filter
                    && !sf.eval(&loader.strings().map_err(bsup_error)?)
                {
                    bump(&progress.frames_skipped_search_filter, 1);
                    return Ok(None);
                }
                let loaded = i64::from(loader.len());
                let vec = if self.pushdown.unordered {
                    self.load_unordered(&loader)
                } else {
                    self.load_and_filter(loader.len(), &|p| loader.load(p))
                };
                (loaded, vec.map_err(bsup_error)?)
            }
            Frame::Row(f) => {
                progress.add(&Progress {
                    bytes_scanned: f.size() as i64,
                    frames_scanned: 1,
                    type_bytes_loaded: f.type_size() as i64,
                    ..Progress::default()
                });
                if f.is_control() {
                    // Control messages are for readers of query results.
                    return Ok(None);
                }
                // Go's `RowFrame.Deserialize`: each value's body goes
                // straight into the builder, without making a value.
                let mut b = DynamicValueBuilder::new();
                // The last type checked by unbuildable, as runs
                // of values of one type are common.
                let mut checked: Option<superdb::Type> = None;
                f.read_values(sctx, |ty, body| -> superdb::Result<()> {
                    superdb::Value::check(sctx, ty, body)?;
                    if checked.as_ref() != Some(ty) {
                        if let Some(m) = unbuildable(ty) {
                            return Err(superdb::Error::Message(format!(
                                "bsup: can't read values of type {ty}: \
                                 no vector holds {m} there"
                            )));
                        }
                        checked = Some(ty.clone());
                    }
                    b.write(ty, body);
                    Ok(())
                })
                .map_err(bsup_error)?;
                let vec = b.build(sctx);
                (i64::from(vec.len()), self.filter(vec))
            }
        };
        let Some(vec) = vec else {
            bump(&progress.frames_skipped_data_filter, 1);
            bump(&progress.values_skipped_data_filter, loaded);
            return Ok(None);
        };
        let scanned = i64::from(vec.len());
        if loaded > scanned {
            bump(&progress.values_skipped_data_filter, loaded - scanned);
        }
        bump(&progress.values_scanned, scanned);
        Ok(if vec.is_empty() { None } else { Some(vec) })
    }

    /// The values of `vec` that pass the data filter, or `None` if none do
    /// (Go's handling of a row frame).
    fn filter(&self, vec: Any) -> Option<Any> {
        match &self.pushdown.data_filter {
            None => Some(vec),
            Some(df) => match df.eval(&vec)? {
                index if index.is_empty() => Some(vec),
                index => Some(pick(&vec, &index)),
            },
        }
    }

    /// Go's handling of a column frame for a scan whose values may come in
    /// any order (`unordered`): each vector of a dynamic root is loaded and
    /// filtered on its own, so the root's tags, which order its values,
    /// aren't read.  Go returns the vectors one at a time; here they're the
    /// values of one dynamic vector, by vector.
    fn load_unordered(&self, loader: &FrameLoader) -> superdb::Result<Option<Any>> {
        let mut vecs = Vec::new();
        for l in loader.unordered_loaders() {
            if let Some(vec) = self.load_and_filter(l.len(), &|p| l.load(p))? {
                vecs.push(vec);
            }
        }
        if vecs.len() <= 1 {
            return Ok(vecs.pop());
        }
        let mut tags = Vec::new();
        for (k, vec) in vecs.iter().enumerate() {
            tags.extend(std::iter::repeat_n(k as u32, vec.len() as usize));
        }
        Ok(Some(Dynamic::new(tags, vecs).into()))
    }

    /// Go's `loadAndFilter`: the data the query needs of the values of a
    /// column frame that pass the data filter, or `None` if none do: of
    /// `len` values, which `load` loads with a projection (of a frame, or
    /// of one of the vectors of its dynamic root).
    fn load_and_filter(
        &self,
        len: u32,
        load: &dyn Fn(&Projection) -> superdb::Result<Any>,
    ) -> superdb::Result<Option<Any>> {
        let load = |p: &Projection| -> superdb::Result<Any> {
            if p.is_empty() {
                // No data is needed, only the number of values.
                Ok(Null::new(len).into())
            } else {
                load(p)
            }
        };
        let mut filtered = None;
        let mut index = Vec::new();
        if let Some(df) = &self.pushdown.data_filter {
            let vec = load(&df.projection)?;
            match df.eval(&vec) {
                Some(i) => index = i,
                None => return Ok(None),
            }
            filtered = Some(vec);
        }
        let projection = &self.pushdown.projection;
        if projection.is_empty() {
            // The values are only counted.  The filter's vector won't do:
            // it may have only types, and an operator such as drop needs
            // the data of the values it's given (to defuse them).
            let n = match index.len() {
                0 => len,
                n => n as u32,
            };
            return Ok(Some(Null::new(n).into()));
        }
        let vec = match filtered {
            Some(vec) if self.filter_loads_all => vec,
            _ => load(projection)?,
        };
        if index.is_empty() {
            Ok(Some(vec))
        } else {
            Ok(Some(pick(&vec, &index)))
        }
    }
}

/// Go's `filteredSeekable`: the frames of `seekable` that the scan's meta
/// filter selects from the zone maps of its super frames, or all of its
/// frames if it has no meta filter or a super frame has no zone maps.
fn filtered_seekable(
    sctx: &superdb::Context,
    seekable: Seekable,
    pushdown: &Pushdown,
) -> Result<Box<dyn FrameIter>> {
    let Some(mf) = &pushdown.meta_filter else {
        return Ok(Box::new(seekable));
    };
    let mut skipped = 0;
    let mut err = None;
    let offs = seekable
        .filter_frames(
            |zone_maps, fused| match eval_meta_filter(sctx, mf, zone_maps, fused) {
                Ok((keep, n)) => {
                    skipped += n;
                    Ok(keep)
                }
                Err(e) => {
                    // An error of the runtime, kept to return as is.
                    err = Some(e);
                    Err(superdb::Error::Message("meta filter failed".into()))
                }
            },
        )
        .map_err(|e| err.take().unwrap_or_else(|| bsup_error(e)))?;
    let Some(offs) = offs else {
        return Ok(Box::new(seekable));
    };
    bump(&pushdown.progress.frames_skipped_meta_filter, skipped);
    Ok(Box::new(OffsetsSeekable::new(seekable, offs)))
}

/// The part of `projection`, a projection of zone map records, that
/// [`superdb::bsup::bounds_cover`] says may be used by the fused type
/// `fused`: all of it if the fused type covers all of its paths, and
/// otherwise the paths below `min` and `max` it covers (none without a
/// fused type).  A container may match at the paths of `in_paths` (all
/// paths if `None`).
fn covered_projection(
    projection: &Projection,
    fused: Option<&superdb::Type>,
    in_paths: Option<&[Vec<String>]>,
) -> Projection {
    use superdb::bsup::{bounds_cover, bounds_cover_all};
    // The part of `p`, at `path` below min or max, that's covered, or
    // `None` if none is.
    fn restrict(
        p: &Projection,
        fused: &superdb::Type,
        path: &mut Vec<String>,
        in_paths: Option<&[Vec<String>]>,
    ) -> Option<Projection> {
        let containers = in_paths.is_none_or(|ps| ps.contains(path));
        let bounds_cover = |path: &[String]| bounds_cover(fused, path, containers);
        if p.is_all() {
            return bounds_cover(path).then(Projection::all);
        }
        let mut nodes = Vec::new();
        for n in p.nodes() {
            if n.types.is_some() || n.assert {
                // A test of the bounds' types: kept only if everything
                // here is covered.
                return bounds_cover(path).then(|| p.clone());
            }
            path.push(n.name.clone());
            if let Some(proj) = restrict(&n.proj, fused, path, in_paths) {
                nodes.push(ProjectionNode::field(n.name.clone(), proj));
            }
            path.pop();
        }
        (!nodes.is_empty()).then(|| Projection::of(nodes))
    }
    let Some(fused) = fused else {
        return Projection::none();
    };
    if projection.is_all() {
        return if bounds_cover_all(fused, in_paths.is_none_or(|ps| !ps.is_empty())) {
            Projection::all()
        } else {
            Projection::none()
        };
    }
    let mut nodes = Vec::new();
    for n in projection.nodes() {
        match n.name.as_str() {
            "min" | "max" if n.types.is_none() && !n.assert => {
                if let Some(proj) = restrict(&n.proj, fused, &mut Vec::new(), in_paths) {
                    nodes.push(ProjectionNode::field(n.name.clone(), proj));
                }
            }
            _ => nodes.push(n.clone()),
        }
    }
    Projection::of(nodes)
}

/// The name of the field of a zone map record that holds its frame's
/// offset in its super frame (Go's `bsup.ZoneMapOffset`).
const ZONE_MAP_OFFSET: &str = "offset";

/// Go's `evalMetaFilter`: evaluates `mf` on the zone map records in
/// `zone_maps` (see [`superdb::bsup::ZoneMaps`]) and returns the offsets
/// of the frames that might hold values matching the filter, with the
/// number of frames skipped.  A frame is skipped only when the filter is
/// false of its zone map record, so frames whose zone maps are missing
/// (or give errors) are kept.
///
/// The filter sees only the bounds of the paths whose bounds cover every
/// value that might match (see [`superdb::bsup::bounds_cover`]), by the
/// super frame's fused type `fused` (a type value), as if the others had
/// none: e.g., a path that may hold a value of `super(all)`, whose bounds
/// are those of the path's other values.
fn eval_meta_filter(
    sctx: &superdb::Context,
    mf: &MetaFilter,
    zone_maps: Arc<ColFrame>,
    fused: &[u8],
) -> Result<(Vec<u64>, i64)> {
    let loader = FrameLoader::new(sctx, zone_maps).map_err(bsup_error)?;
    let fused = match fused {
        [] => None,
        // A fused type too deep to read (only in a browser, where the
        // limit is lower) covers no bounds, so no frame is skipped.
        b => match sctx.lookup_by_value(b) {
            Ok(t) => Some(t),
            Err(e) if e.to_string() == superdb::TYPE_TOO_DEEP => None,
            Err(e) => return Err(Error::new(format!("super footer fused type: {e}"))),
        },
    };
    let mut projection = covered_projection(&mf.projection, fused.as_ref(), mf.in_paths.as_deref());
    if !projection.is_all() {
        let mut nodes = projection.nodes().to_vec();
        nodes.push(ProjectionNode::field(ZONE_MAP_OFFSET, Projection::all()));
        projection = Projection::of(nodes);
    }
    let vec = loader.load(&projection).map_err(bsup_error)?;
    // The zone map records of a super frame have a single fused type, so
    // they load as a record vector.
    let Any::Record(rec) = &vec else {
        return Err(Error::new("BSUP zone maps section is not a record vector"));
    };
    let offs = record_fields(&rec.typ)
        .iter()
        .position(|f| f.name == ZONE_MAP_OFFSET && f.ty == superdb::Type::UINT64)
        .map(|k| &rec.fields[k])
        .ok_or_else(|| Error::new("BSUP zone map records have no uint64 offset"))?;
    let skip = mf
        .not_expr
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .eval(&vec);
    let skip = bool_mask(&skip);
    let mut keep = Vec::with_capacity(vec.len() as usize - skip.len());
    let mut skips = skip.iter().peekable();
    for slot in 0..vec.len() {
        if skips.next_if_eq(&&slot).is_none() {
            keep.push(uint_value(offs, slot));
        }
    }
    Ok((keep, skip.len() as i64))
}

/// The outcome of decoding a frame: its vector, if any, an error, or the
/// panic of the thread that decoded it, which the puller resumes.
type Outcome = std::thread::Result<Result<Option<Any>>>;

/// The bytes of memory that the frames a concurrent reader has read ahead
/// of the puller may take, by default: the frames being decoded and the
/// vectors decoded and not yet taken.  A frame the puller needs next is
/// read whatever its size, so a frame larger than this is read on its
/// own.  (Go bounds its frames by number: a channel of GOMAXPROCS frames
/// and a frame per reader.  Its peak memory reading large frames comes to
/// about as many decoded frames as readers.)
pub const DEFAULT_BUDGET: u64 = 256 << 20;

/// Frames decoded on up to `readers` threads and returned in order (the
/// concurrency of Go's dispatcher and its readers).
///
/// A seekable input's frames are read by the decoding threads, which take
/// turns reading the next frame from the frame iterator (cheap: a frame's
/// data is read at offsets as it's decoded), then decode it on their own.
/// An input whose reads may block, like a pipe, is read by a thread of its
/// own, which queues the frames it reads for the decoding threads: when
/// the reader stops, it doesn't wait for that thread, which may be
/// waiting for input the query will never use, and the thread ends when
/// its read does.
///
/// Decoding threads start as the puller needs them: while the puller
/// waits for a frame and every thread is busy, another starts, up to
/// `readers`.  A query that consumes its vectors faster than the threads
/// decode them gets more threads; one that consumes them more slowly, or a
/// small input, starts few.  They stay until the reader stops (done, the
/// end, an error, or dropping the reader), which stops them and joins
/// them; a thread decoding a frame finishes that frame first.
///
/// The frames read and not yet taken are bounded twice.  By number: one
/// more than the threads started, so each thread has about one frame
/// ahead of the puller, as each of Go's readers has the frame it decoded
/// until its puller takes it.  And by memory: no frame is read while the
/// frames read and not yet taken take `budget` bytes or more (see
/// [`Frames::charged`]).
///
/// The first error in frame order is returned after the frames before it,
/// and no frame is read after a frame fails (though frames after it may
/// have been read already).  A thread that panics leaves its panic as the
/// outcome of the frame it had, or of the next frame, which ends the
/// frames there, so the puller resumes the panic rather than wait.
struct Concurrent {
    shared: Arc<Shared>,
    /// Held by the decoding threads, so once it's gone they have ended.
    #[cfg_attr(not(test), allow(dead_code))]
    alive: Arc<()>,
}

struct Shared {
    decoder: Decoder,
    readers: usize,
    budget: u64,
    /// Whether reading a frame may block (see [`FrameIter::may_block`]):
    /// then the frames are read by a thread of their own.
    blocking: bool,
    alive: std::sync::Weak<()>,
    state: Mutex<Frames>,
    /// Signaled when a frame's outcome is ready or the frames end (the
    /// puller waits on it).
    ready: Condvar,
    /// Signaled when a decoding thread may have a frame to read or decode,
    /// or should stop.
    room: Condvar,
    /// Signaled when the thread that reads a blocking input may read the
    /// next frame, or should stop.
    more: Condvar,
    /// Signaled when the puller waits for a frame or the reader stops, if
    /// a decoding waits for its turn (see [`Shared::decode_in_order`]).
    turn: Condvar,
    /// For tests, the frame after whose reading a thread panics outside of
    /// `catch_unwind`, as a bug would, while it holds the frame iterator.
    #[cfg(test)]
    fault: std::sync::atomic::AtomicU64,
}

/// The state of a [`Concurrent`] reader.
struct Frames {
    /// The frame iterator, which a thread takes while it reads a frame, and
    /// which is dropped at the end.
    iter: Option<Box<dyn FrameIter>>,
    /// Whether a thread is reading a frame.
    reading: bool,
    /// Whether the thread that reads a blocking input has started.
    reader_started: bool,
    /// Frames read and not yet being decoded, with their sizes and the
    /// bytes charged for them, if they have been (see [`Frames::queue`]).
    queue: VecDeque<(u64, Frame, u64, Option<u64>)>,
    /// The number of the next frame to read.
    next: u64,
    /// The number of the frame at which reading stops: the number of
    /// frames, once the iterator ends, one past the first frame that
    /// fails, or the next frame when the query is canceled.
    end: u64,
    /// The number of the next frame the puller takes.
    taken: u64,
    /// The outcomes of frames decoded and not yet taken, by number, with
    /// the bytes charged for each.
    outcomes: HashMap<u64, (Outcome, u64)>,
    /// The bytes charged for the frames read and not yet taken: for a
    /// frame not yet decoded, its size and an estimate of its vector's;
    /// for a decoded frame, its vector's size ([`Any::heap_size`]).
    charged: u64,
    /// The sizes of the frames decoded so far and of their vectors, whose
    /// ratio estimates the size of a frame's vector before it's decoded.
    frame_bytes: u64,
    vector_bytes: u64,
    /// The most bytes charged at once, and the most for one frame (for
    /// tests).
    #[cfg_attr(not(test), allow(dead_code))]
    peak: u64,
    #[cfg_attr(not(test), allow(dead_code))]
    largest: u64,
    /// The number of decodings waiting for their turn (see
    /// [`Shared::decode_in_order`]).
    deferred: usize,
    /// Whether the reader has been stopped.
    stopped: bool,
    /// Whether the puller is waiting for a frame.
    waiting: bool,
    /// The decoding threads started and the number of them not decoding a
    /// frame.
    threads: Vec<JoinHandle<()>>,
    idle: usize,
}

impl Frames {
    /// The bytes to charge for a frame of `size` bytes until it's decoded.
    fn estimate(&self, size: u64) -> u64 {
        let vector = if self.frame_bytes == 0 {
            size
        } else {
            (size as f64 * self.vector_bytes as f64 / self.frame_bytes as f64) as u64
        };
        size.saturating_add(vector)
    }

    /// Charges `bytes` more.
    fn charge(&mut self, bytes: u64) {
        self.charged = self.charged.saturating_add(bytes);
        self.peak = self.peak.max(self.charged);
        self.largest = self.largest.max(bytes);
    }

    /// Queues frame `n`, just read, for decoding, and charges for it.  A
    /// frame read before the reader started isn't charged until it's
    /// taken to decode: it's a seekable input's frame, whose data is read
    /// as it's decoded.
    fn queue(&mut self, n: u64, frame: Frame, charge: bool) {
        let size = frame_size(&frame);
        let estimate = charge.then(|| self.estimate(size));
        if let Some(bytes) = estimate {
            self.charge(bytes);
        }
        self.queue.push_back((n, frame, size, estimate));
    }

    /// Whether a frame is queued that may be decoded now: one charged for,
    /// or else if the budget allows.
    fn has_queued(&self, budget: u64) -> bool {
        self.queue
            .front()
            .is_some_and(|(.., estimate)| estimate.is_some() || self.charged < budget)
    }
}

/// The size of `frame` in its input.
fn frame_size(frame: &Frame) -> u64 {
    match frame {
        Frame::Column(f) => f.size(),
        Frame::Row(f) => f.size(),
    }
}

/// What a thread has of the frames, which its panic leaves to the puller
/// (see [`Shared::bail`]).
#[derive(Clone, Copy)]
enum Role {
    /// Nothing.
    Idle,
    /// The frame iterator, reading frame `n`.
    Reading(u64),
    /// Frame `n`, decoding it.
    Decoding(u64),
}

impl Concurrent {
    /// A reader of `iter`, with `seed`, the frames read from it already,
    /// and `failed`, the error reading the frame after them, if any.
    fn new(
        iter: Box<dyn FrameIter>,
        decoder: Decoder,
        readers: usize,
        budget: u64,
        seed: Vec<Frame>,
        failed: Option<Error>,
    ) -> Concurrent {
        let alive = Arc::new(());
        let blocking = iter.may_block();
        let mut st = Frames {
            iter: Some(iter),
            reading: false,
            reader_started: false,
            queue: VecDeque::new(),
            next: 0,
            end: u64::MAX,
            taken: 0,
            outcomes: HashMap::new(),
            charged: 0,
            frame_bytes: 0,
            vector_bytes: 0,
            peak: 0,
            largest: 0,
            deferred: 0,
            stopped: false,
            waiting: false,
            threads: Vec::new(),
            idle: 0,
        };
        for frame in seed {
            let n = st.next;
            st.queue(n, frame, false);
            st.next += 1;
        }
        if let Some(e) = failed {
            st.outcomes.insert(st.next, (Ok(Err(e)), 0));
            st.next += 1;
            st.end = st.next;
        }
        Concurrent {
            shared: Arc::new(Shared {
                decoder,
                readers,
                budget,
                blocking,
                alive: Arc::downgrade(&alive),
                state: Mutex::new(st),
                ready: Condvar::new(),
                room: Condvar::new(),
                more: Condvar::new(),
                turn: Condvar::new(),
                #[cfg(test)]
                fault: std::sync::atomic::AtomicU64::new(u64::MAX),
            }),
            alive,
        }
    }

    /// The vector of the next frame that has one, in frame order.
    fn next(&mut self, rctx: &Context) -> Result<Option<Any>> {
        let shared = &self.shared;
        let mut st = shared.lock();
        if shared.blocking && !st.reader_started {
            st.reader_started = true;
            let reader = shared.clone();
            if let Err(e) = std::thread::Builder::new()
                .name("bsup stream reader".into())
                .spawn(move || reader.read_stream())
            {
                return Err(Error::new(format!("bsup: can't start a reader: {e}")));
            }
            // The thread isn't joined (see above).
        }
        loop {
            rctx.err()?;
            let taken = st.taken;
            if let Some((outcome, charge)) = st.outcomes.remove(&taken) {
                st.taken += 1;
                st.charged = st.charged.saturating_sub(charge);
                shared.wake_readers();
                match outcome {
                    Err(panic) => {
                        drop(st);
                        resume_unwind(panic)
                    }
                    Ok(Ok(None)) => continue,
                    Ok(out) => return out,
                }
            }
            if st.taken >= st.end {
                return Ok(None);
            }
            // The frame isn't ready.
            if let Err(e) = shared.grow(&mut st)
                && st.threads.is_empty()
                && shared.has_work(&st)
            {
                return Err(Error::new(format!("bsup: can't start a reader: {e}")));
            }
            st.waiting = true;
            if st.deferred > 0 {
                shared.turn.notify_all();
            }
            st = shared.ready.wait(st).unwrap_or_else(|e| e.into_inner());
            st.waiting = false;
        }
    }
}

impl Drop for Concurrent {
    /// Stops the threads and waits for the decoding threads to end.
    fn drop(&mut self) {
        let threads = {
            let mut st = self.shared.lock();
            st.stopped = true;
            st.iter = None;
            st.queue.clear();
            st.outcomes.clear();
            std::mem::take(&mut st.threads)
        };
        self.shared.room.notify_all();
        self.shared.more.notify_all();
        self.shared.turn.notify_all();
        for t in threads {
            // A thread's panic is in the outcome of its frame, so it isn't
            // lost unless the puller stopped before that frame.
            let _ = t.join();
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Frames> {
        lock(&self.state)
    }

    /// Whether a frame may be read now.  When no frame is read and not
    /// taken, nothing is charged, so the frame the puller needs is read
    /// whatever its size.
    fn may_read(&self, st: &Frames) -> bool {
        !st.reading
            && st.iter.is_some()
            && st.next < st.end
            && st.next < st.taken + st.threads.len() as u64 + 1
            && st.charged < self.budget
    }

    /// Whether a decoding thread has a frame to decode or read now.
    fn has_work(&self, st: &Frames) -> bool {
        st.has_queued(self.budget) || (!self.blocking && self.may_read(st))
    }

    /// Wakes a thread that may read or decode a frame, as the bytes charged
    /// or the frames taken have changed.
    fn wake_readers(&self) {
        self.room.notify_one();
        if self.blocking {
            self.more.notify_one();
        }
    }

    /// Starts another decoding thread if every thread is busy and another
    /// has a frame to read or decode.  The puller calls it when it waits
    /// for a frame, and a thread when it has read a frame while the puller
    /// waits, so the threads grow while they don't keep up with the
    /// puller.
    fn grow(self: &Arc<Shared>, st: &mut Frames) -> std::io::Result<()> {
        if st.idle == 0 && st.threads.len() < self.readers && self.has_work(st) {
            let shared = self.clone();
            let alive = self.alive.upgrade();
            let t = std::thread::Builder::new()
                .name("bsup reader".into())
                .spawn(move || {
                    let _alive = alive;
                    shared.work()
                })?;
            st.threads.push(t);
            st.idle += 1;
            // The window of frames to read has grown.
            if self.blocking {
                self.more.notify_one();
            }
        }
        Ok(())
    }

    /// Starts another decoding thread, when a frame has just been read or
    /// taken to decode, if the puller waits: up to two threads at first,
    /// so the first frames decode at once, and more once the puller has
    /// taken two frames.  Until then, its pace doesn't show: a query often
    /// takes its first vector into a buffer (e.g., a writer's frame) and
    /// asks for the next at once, however slowly it consumes them.  If no
    /// thread starts here, one starts when the puller waits next.
    fn grow_if_behind(self: &Arc<Shared>, st: &mut Frames) {
        if st.waiting && (st.taken > 1 || st.threads.len() < 2) {
            let _ = self.grow(st);
        }
    }

    /// The loop of a decoding thread, until the reader stops.  Its panics
    /// are left to the puller (see [`Shared::bail`]).
    fn work(self: Arc<Shared>) {
        let role = std::cell::Cell::new(Role::Idle);
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| self.work_frames(&role))) {
            self.bail(role.get(), panic, true);
        }
    }

    /// Reads a frame or takes one from the queue, decodes it, and leaves
    /// its outcome for the puller, until the reader stops.
    fn work_frames(self: &Arc<Shared>, role: &std::cell::Cell<Role>) {
        let mut st = self.lock();
        loop {
            // Wait for a frame.
            loop {
                // A thread stays until the reader stops, even after the
                // frames end: when a thread ends, the allocator abandons
                // the memory it allocated, which makes freeing the
                // vectors it decoded, after it ends, slower.
                if st.stopped {
                    st.idle -= 1;
                    return;
                }
                if self.has_work(&st) {
                    break;
                }
                st = self.room.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if !st.has_queued(self.budget) {
                if self.decoder.rctx.err().is_err() {
                    // The puller returns the error.
                    st.end = st.end.min(st.next);
                    self.ready.notify_one();
                    continue;
                }
                st = self.read_frame(st, role);
                continue;
            }
            let (n, frame, size, estimate) = st.queue.pop_front().expect("a queued frame");
            let estimate = estimate.unwrap_or_else(|| {
                let bytes = st.estimate(size);
                st.charge(bytes);
                bytes
            });
            role.set(Role::Decoding(n));
            st.idle -= 1;
            if self.has_work(&st) {
                self.room.notify_one();
            }
            self.grow_if_behind(&mut st);
            drop(st);
            let outcome = self.decode_in_order(n, frame);
            let charge = match &outcome {
                Some(Ok(Ok(Some(vec)))) => vec.heap_size() as u64,
                _ => 0,
            };
            st = self.lock();
            role.set(Role::Idle);
            st.idle += 1;
            st.charged = st.charged.saturating_sub(estimate);
            st.charge(charge);
            st.frame_bytes = st.frame_bytes.saturating_add(size);
            st.vector_bytes = st.vector_bytes.saturating_add(charge);
            self.wake_readers();
            let Some(outcome) = outcome else {
                continue;
            };
            if st.stopped {
                continue;
            }
            if !matches!(outcome, Ok(Ok(_))) {
                // No frame after the first that fails is read.
                st.end = st.end.min(n + 1);
            }
            st.outcomes.insert(n, (outcome, charge));
            self.ready.notify_one();
        }
    }

    /// Reads the next frame of a seekable input and queues it.
    fn read_frame<'a>(
        &'a self,
        mut st: MutexGuard<'a, Frames>,
        role: &std::cell::Cell<Role>,
    ) -> MutexGuard<'a, Frames> {
        let n = st.next;
        let Some(mut iter) = st.iter.take() else {
            return st;
        };
        role.set(Role::Reading(n));
        st.reading = true;
        drop(st);
        let read = catch_unwind(AssertUnwindSafe(|| iter.next_frame()));
        #[cfg(test)]
        if self.fault.load(std::sync::atomic::Ordering::SeqCst) == n {
            panic!("fault after reading frame {n}");
        }
        let mut st = self.lock();
        st.iter = Some(iter);
        st.reading = false;
        role.set(Role::Idle);
        self.room.notify_one();
        if !st.stopped {
            self.read(&mut st, n, read);
        }
        st
    }

    /// Records the result of reading frame `n`.
    fn read(
        &self,
        st: &mut Frames,
        n: u64,
        read: std::thread::Result<superdb::Result<Option<Frame>>>,
    ) {
        match read {
            Ok(Ok(Some(frame))) => {
                st.queue(n, frame, true);
                st.next = n + 1;
            }
            Ok(Ok(None)) => {
                st.end = st.end.min(n);
                self.ready.notify_one();
            }
            Ok(Err(e)) => {
                st.outcomes.insert(n, (Ok(Err(bsup_error(e))), 0));
                st.next = n + 1;
                st.end = st.end.min(n + 1);
                self.ready.notify_one();
            }
            Err(panic) => {
                st.outcomes.insert(n, (Err(panic), 0));
                st.next = n + 1;
                st.end = st.end.min(n + 1);
                self.ready.notify_one();
            }
        }
    }

    /// The loop of the thread that reads a blocking input: read the next
    /// frame while there's room, and queue it for the decoding threads,
    /// until the frames end or the reader stops.
    fn read_stream(self: Arc<Shared>) {
        let role = std::cell::Cell::new(Role::Idle);
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| self.read_frames(&role))) {
            self.bail(role.get(), panic, false);
        }
    }

    fn read_frames(self: &Arc<Shared>, role: &std::cell::Cell<Role>) {
        let mut st = self.lock();
        loop {
            loop {
                if st.stopped || st.next >= st.end {
                    // The iterator is dropped with the reader, or here
                    // once its frames end.
                    st.iter = None;
                    return;
                }
                if self.may_read(&st) {
                    break;
                }
                st = self.more.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if self.decoder.rctx.err().is_err() {
                st.end = st.end.min(st.next);
                self.ready.notify_one();
                continue;
            }
            let n = st.next;
            let mut iter = st.iter.take().expect("the frame iterator");
            role.set(Role::Reading(n));
            st.reading = true;
            drop(st);
            let read = catch_unwind(AssertUnwindSafe(|| iter.next_frame()));
            #[cfg(test)]
            if self.fault.load(std::sync::atomic::Ordering::SeqCst) == n {
                panic!("fault after reading frame {n}");
            }
            st = self.lock();
            st.iter = Some(iter);
            st.reading = false;
            role.set(Role::Idle);
            if st.stopped {
                continue;
            }
            self.read(&mut st, n, read);
            if !st.queue.is_empty() {
                self.room.notify_one();
                self.grow_if_behind(&mut st);
            }
        }
    }

    /// Leaves the panic of a thread to the puller: as the outcome of the
    /// frame the thread had, which ends the frames there, or else of the
    /// next frame, if it held the frame iterator.  A decoding thread that
    /// panics while it has no frame leaves the others to go on.
    fn bail(&self, role: Role, panic: Box<dyn std::any::Any + Send>, decoder: bool) {
        let mut st = self.lock();
        let n = match role {
            Role::Idle => {
                if decoder {
                    st.idle = st.idle.saturating_sub(1);
                }
                None
            }
            Role::Reading(n) => {
                if decoder {
                    st.idle = st.idle.saturating_sub(1);
                }
                st.reading = false;
                st.next = st.next.max(n + 1);
                Some(n)
            }
            Role::Decoding(n) => Some(n),
        };
        if let Some(n) = n {
            st.end = st.end.min(n + 1);
            if !st.stopped {
                st.outcomes.entry(n).or_insert((Err(panic), 0));
            }
        }
        drop(st);
        self.ready.notify_all();
        self.room.notify_all();
        self.more.notify_all();
        self.turn.notify_all();
    }

    /// Decodes frame `n`, binding the new names of named types when the
    /// puller waits for frame `n`, as reading the frames one at a time
    /// would bind them while it waits for that frame: if the frame would
    /// bind a name before then, the decoding is abandoned before anything
    /// is bound, and the frame is decoded again once the puller waits for
    /// it.  So names are bound in frame order, and in the order the query
    /// pulls the frames of its inputs when it reads several with one type
    /// context, whose first binding of a name stands.  Only the frames
    /// that bind new names wait; the rest decode at once.  `None` if the
    /// reader stops meanwhile.
    fn decode_in_order(self: &Arc<Shared>, n: u64, frame: Frame) -> Option<Outcome> {
        loop {
            let deferred = std::rc::Rc::new(std::cell::Cell::new(false));
            let check: superdb::DeclareCheck = {
                let (shared, deferred) = (self.clone(), deferred.clone());
                std::rc::Rc::new(move || {
                    // Once refused, a decoding is refused every name: it
                    // went on without the refused name (the loader leaves
                    // out a name it can't bind), so it mustn't bind others.
                    if !deferred.get() && shared.lock().wants(n) {
                        return Ok(());
                    }
                    deferred.set(true);
                    Err(superdb::Error::Message(
                        "bsup: named type bound out of frame order".into(),
                    ))
                })
            };
            let frame = frame.clone();
            // An abandoned decoding isn't counted, as it's done again,
            // except for the frame's typedefs section, which is read once
            // (it's kept with the frame).
            let (counts, io) = (Arc::new(Meter::default()), Arc::new(Meter::default()));
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                superdb::with_declare_check(&self.decoder.rctx.sctx, check, || {
                    self.decoder.decode(frame, &counts, &io)
                })
            }));
            let progress = &self.decoder.pushdown.progress;
            if !deferred.get() {
                progress.add(&counts.progress());
                progress.add(&io.progress());
                return Some(outcome);
            }
            bump(&progress.type_bytes_loaded, io.progress().type_bytes_loaded);
            let mut st = self.lock();
            st.deferred += 1;
            // Tests wait for a decoding to be abandoned.
            #[cfg(test)]
            self.ready.notify_all();
            while !st.stopped && !st.wants(n) {
                st = self.turn.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            st.deferred -= 1;
            if st.stopped {
                return None;
            }
        }
    }
}

impl Frames {
    /// Whether the puller waits for frame `n`.
    fn wants(&self, n: u64) -> bool {
        self.waiting && self.taken == n
    }
}

#[cfg(test)]
impl Reader {
    /// A token the decoding threads of a concurrent reader hold: once it's
    /// gone, they have all ended.
    fn threads(&self) -> Option<std::sync::Weak<()>> {
        match &self.state {
            State::Concurrent(c) => Some(Arc::downgrade(&c.alive)),
            _ => None,
        }
    }

    /// The state a concurrent reader's threads share.
    fn shared(&self) -> Option<Arc<Shared>> {
        match &self.state {
            State::Concurrent(c) => Some(c.shared.clone()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    //! Row frames read as vectors from the bodies of their values give the
    //! vectors that decoding the values, as the reader did before, gives.

    use super::*;
    use superdb::bsup::WriterOptions;
    use superdb_vector::to_values;

    const CORPUS: &str = include_str!("../../superdb-sio/tests/data/output_corpus.sup");

    /// Values beyond the corpus's: deeper nesting, unions of complex types,
    /// errors and named types inside containers, and type values of named
    /// types.
    const MORE: &str = r#"
type id=int64
{a:[error({x:1::id})],b:map{1::id:[set[2::id]]}}
[1::(int64|[string]|{a:id}),["x"]::(int64|[string]|{a:id}),{a:2::id}::(int64|[string]|{a:id})]
{t:<id>,ts:[<{x:id}>,<(int64|string)>]}
error([1,"a"])
type eid=error(id)
{e:error(1::id)::eid}
{u:null::(int64|string|null),o:{p?:none::id},o2:{p?:3::id}}
"#;

    fn parse(sctx: &superdb::Context, text: &str) -> Vec<superdb::Value> {
        let mut r = superdb::sup::Reader::new(sctx, text.as_bytes());
        let mut vals = Vec::new();
        while let Some(v) = r.read().expect("parses") {
            vals.push(v);
        }
        vals
    }

    /// The values as a BSUP file of row frames of `frame` values each,
    /// with a control frame after the first `control` values.
    fn rows(vals: &[superdb::Value], frame: usize, control: usize) -> Vec<u8> {
        let mut w = superdb::bsup::Writer::with_options(
            Vec::new(),
            WriterOptions {
                frame_values: frame,
                ..WriterOptions::default()
            },
        );
        for (i, v) in vals.iter().enumerate() {
            if i == control {
                w.write_control(&superdb::Value::String("ctl".into()))
                    .unwrap();
            }
            w.write_value(v).unwrap();
        }
        w.finish().unwrap()
    }

    /// The vectors of the row frames of `bytes` built as the reader did
    /// before: each value decoded, then written to the builder.
    fn by_values(sctx: &superdb::Context, bytes: &[u8]) -> superdb::Result<Vec<Any>> {
        let mut s = Seekable::new(Arc::new(bytes.to_vec()));
        let mut out = Vec::new();
        while let Some(frame) = s.next_frame()? {
            if let Frame::Row(f) = frame {
                if f.is_control() {
                    continue;
                }
                let mut b = DynamicValueBuilder::new();
                for v in &f.values(sctx)? {
                    b.write_value(sctx, v);
                }
                let vec = b.build(sctx);
                if !vec.is_empty() {
                    out.push(vec);
                }
            }
        }
        Ok(out)
    }

    /// The vectors the reader gives of `bytes`.
    fn by_reader(rctx: &Arc<Context>, bytes: &[u8]) -> Result<Vec<Any>> {
        let frames = Box::new(Seekable::new(Arc::new(bytes.to_vec())));
        let mut r = Reader::from_frames(rctx, frames, Pushdown::default());
        let mut out = Vec::new();
        while let Some(vec) = r.pull(false)? {
            out.push(vec);
        }
        Ok(out)
    }

    #[test]
    fn search_filter_skips_frames() {
        // Column frames of one value each; the search filter skips the
        // frames none of whose strings contain its pattern, and the
        // meter counts what's read and skipped as Go's reader does.
        let src = superdb::Context::new();
        let vals = parse(
            &src,
            "{s:\"abc\",n:1}\n{s:\"xbcx\",n:2}\n{s:\"zzz\",n:3}\n{n:4}",
        );
        let mut w = superdb::bsup::Writer::with_options(
            Vec::new(),
            WriterOptions {
                frame_values: 1,
                column_frames: true,
                ..WriterOptions::default()
            },
        );
        for v in &vals {
            w.write_value(v).unwrap();
        }
        let bytes = w.finish().unwrap();
        for (pattern, want) in [("bc", vec![1, 2]), ("zz", vec![3]), ("qq", vec![])] {
            let rctx = Context::new(superdb::Context::new());
            let pushdown = Pushdown {
                search_filter: Some(Arc::new(
                    SearchExpr::for_string(pattern.as_bytes()).unwrap(),
                )),
                ..Pushdown::default()
            };
            let progress = pushdown.progress.clone();
            let frames = Box::new(Seekable::new(Arc::new(bytes.clone())));
            let mut r = Reader::from_frames(&rctx, frames, pushdown);
            let mut got = Vec::new();
            while let Some(vec) = r.pull(false).unwrap() {
                for v in to_values(&vec).unwrap() {
                    let superdb::Value::Record(fields) = &v else {
                        panic!("not a record")
                    };
                    let n = fields.iter().find(|(k, _)| k == "n").unwrap();
                    got.push(match &n.1 {
                        superdb::Value::Int64(n) => *n,
                        _ => panic!("not an int64"),
                    });
                }
            }
            assert_eq!(got, want, "{pattern}");
            let p = progress.progress();
            assert_eq!(p.frames_scanned, 4, "{pattern}");
            assert_eq!(
                p.frames_skipped_search_filter,
                4 - want.len() as i64,
                "{pattern}"
            );
            assert_eq!(p.values_scanned, want.len() as i64, "{pattern}");
            assert!(p.meta_bytes_loaded > 0 && p.bytes_scanned > p.meta_bytes_loaded);
        }
    }

    /// The values of `vec` with their types (Debug shows them).
    fn show(vec: &Any) -> Vec<String> {
        to_values(vec)
            .unwrap()
            .iter()
            .map(|v| format!("{v:?}"))
            .collect()
    }

    #[test]
    fn same_as_values() {
        let src = superdb::Context::new();
        let mut vals = parse(&src, CORPUS);
        vals.extend(parse(&src, MORE));
        // One context read into by both paths, as a query's scan reads
        // all its files into one; each frame has its own typedefs.
        let rctx = Context::new(superdb::Context::new());
        let old = superdb::Context::new();
        let mut n = 0;
        for frame in [1, 2, 3, 7, 1000] {
            for control in [0, 5, vals.len()] {
                let bytes = rows(&vals, frame, control);
                let want = by_values(&old, &bytes).unwrap();
                let got = by_reader(&rctx, &bytes).unwrap();
                assert_eq!(want.len(), got.len(), "frame {frame}");
                for (w, g) in want.iter().zip(&got) {
                    // The same vector shape and types, not only values.
                    assert_eq!(w.kind(), g.kind(), "frame {frame}");
                    assert_eq!(show(w), show(g), "frame {frame}");
                }
                n += got.iter().map(|v| v.len() as usize).sum::<usize>();
            }
        }
        assert_eq!(n, vals.len() * 15);
    }

    #[test]
    fn malformed_bodies_fail() {
        // Bodies that don't decode are errors, as they were, and don't
        // reach the vector builder (whose builders panic on them).  Each
        // case changes a byte of a body found by the marker after it.
        let src = superdb::Context::new();
        // (value, marker, offset of the byte from the marker, its new value)
        let cases: &[(&str, isize, u8)] = &[
            // Invalid UTF-8 in a string.
            (r#"{s:"MARKER"}"#, 5, 0xff),
            // A bool body that isn't 0 or 1.
            (r#"{b:true,s:"MARKER"}"#, -2, 2),
            // A union tag out of range.
            (r#"{u:1::(int64|string),s:"MARKER"}"#, -4, 7),
            // A value of type any (ID 41), which no vector holds.
            (r#""MARKER""#, -2, 41),
        ];
        for (text, off, to) in cases {
            let vals = parse(&src, text);
            let mut bytes = rows(&vals, 1000, usize::MAX);
            let at = bytes
                .windows(6)
                .position(|w| w == b"MARKER")
                .expect("marker found");
            let at = (at as isize + off) as usize;
            bytes[at] = *to;
            let old = by_values(&superdb::Context::new(), &bytes);
            let rctx = Context::new(superdb::Context::new());
            let new = by_reader(&rctx, &bytes);
            let (Err(old), Err(new)) = (old, new) else {
                panic!("{text}: not an error");
            };
            assert_eq!(old.to_string(), new.to_string(), "{text}");
        }
    }

    #[test]
    fn check_agrees_with_decode() {
        // Value::check fails on a body, with the same error, if and only
        // if Value::decode does: each corpus value's body with each byte
        // changed in several ways, and cut short at each byte.
        let src = superdb::Context::new();
        let mut vals = parse(&src, CORPUS);
        vals.extend(parse(&src, MORE));
        let sctx = superdb::Context::new();
        let (mut ok, mut bad) = (0, 0);
        for v in &vals {
            let ty = v.typ(&sctx);
            let body = superdb_vector::types::encode_value(v);
            let mut bodies = Vec::new();
            for i in 0..body.len() {
                bodies.push(body[..i].to_vec());
                for to in [0, 1, 2, 3, 0x7f, 0x80, 0xff, body[i].wrapping_add(1)] {
                    let mut b = body.clone();
                    b[i] = to;
                    bodies.push(b);
                }
            }
            bodies.push(body);
            for b in &bodies {
                let check = superdb::Value::check(&sctx, &ty, b).map_err(|e| e.to_string());
                let decode = superdb::Value::decode(&sctx, &ty, b)
                    .map(|_| ())
                    .map_err(|e| e.to_string());
                assert_eq!(check, decode, "{v:?} {b:?}");
                if check.is_ok() {
                    ok += 1;
                } else {
                    bad += 1;
                }
            }
        }
        assert!(ok > 100 && bad > 100, "{ok} {bad}");
    }

    #[test]
    fn unbuildable_types_fail() {
        // A typedef table whose union has a member twice is malformed, and
        // a union with a member of a type that has no values yet can't be
        // built: both are errors, where the vector builders panicked.  The
        // union int64|string is typedef 4 (union), 2 members, IDs 8 and 29.
        let src = superdb::Context::new();
        let vals = parse(&src, r#"{u:1::(int64|string)}"#);
        for (to, want) in [(8, "malformed BSUP"), (9, "no vector holds int128")] {
            let mut bytes = rows(&vals, 1000, usize::MAX);
            let at = bytes
                .windows(4)
                .position(|w| w == [4, 2, 8, 29])
                .expect("union typedef found");
            bytes[at + 3] = to;
            let rctx = Context::new(superdb::Context::new());
            let err = by_reader(&rctx, &bytes).expect_err("an error");
            assert!(err.to_string().contains(want), "{to}: {err}");
        }
        // An empty array of any, which no vector holds though the value's
        // body (no elements) is fine.  [int64] is typedef 1 (array) of 8.
        let vals = parse(&src, "[]::[int64]");
        let mut bytes = rows(&vals, 1000, usize::MAX);
        let at = bytes
            .windows(2)
            .rposition(|w| w == [1, 8])
            .expect("array typedef found");
        bytes[at + 1] = 41;
        let rctx = Context::new(superdb::Context::new());
        let err = by_reader(&rctx, &bytes).expect_err("an error");
        assert!(err.to_string().contains("no vector holds any"), "{err}");
    }

    #[test]
    fn corrupt_row_frames_dont_panic() {
        // Randomly corrupted files of row frames (bytes changed, cut short,
        // or a type ID pointed elsewhere) are read or fail, never panic.
        use crate::vhash::tests::Rng;
        let src = superdb::Context::new();
        let mut vals = parse(&src, CORPUS);
        vals.extend(parse(&src, MORE));
        let files: Vec<Vec<u8>> = [1, 3, 1000]
            .iter()
            .map(|&frame| rows(&vals, frame, 5))
            .collect();
        let mut rng = Rng(0xd1b54a32d192ed03);
        let cases = superdb_testutil::scaled(3000, 100_000);
        for case in 0..cases {
            let mut bytes = rng.pick(&files).clone();
            for _ in 0..rng.below(3) + 1 {
                let at = rng.below(bytes.len());
                bytes[at] = match rng.below(4) {
                    // Small values are type IDs, tags and lengths.
                    0 => rng.below(64) as u8,
                    1 => bytes[at].wrapping_add(1),
                    2 => bytes[at].wrapping_sub(1),
                    _ => rng.next() as u8,
                };
            }
            if rng.below(8) == 0 {
                bytes.truncate(rng.below(bytes.len()));
            }
            let rctx = Context::new(superdb::Context::new());
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = by_reader(&rctx, &bytes);
            }));
            assert!(r.is_ok(), "case {case} panicked on {bytes:?}");
        }
    }

    /// What a reader gives of a file: each vector's kind and values with
    /// their types, then the error that ended it, if any, or the panic.
    #[derive(Debug, PartialEq)]
    struct Read {
        vecs: Vec<(String, Vec<String>)>,
        end: Option<String>,
    }

    /// Reads `bytes` with `readers` threads and `pushdown`, as a seekable
    /// file or as a stream.
    fn read_with(bytes: &[u8], readers: usize, pushdown: &Pushdown, stream: bool) -> Read {
        read_with_budget(bytes, readers, pushdown, stream, DEFAULT_BUDGET).0
    }

    /// [`read_with`] with a budget of `budget` bytes, and the most bytes
    /// charged at once and for one frame.
    fn read_with_budget(
        bytes: &[u8],
        readers: usize,
        pushdown: &Pushdown,
        stream: bool,
        budget: u64,
    ) -> (Read, (u64, u64)) {
        let rctx = Context::new(superdb::Context::new());
        let pushdown = Pushdown {
            concurrent_readers: readers,
            ..pushdown.clone()
        };
        let frames: Box<dyn FrameIter> = if stream {
            Box::new(Stream::new(std::io::Cursor::new(bytes.to_vec())))
        } else {
            Box::new(Seekable::new(Arc::new(bytes.to_vec())))
        };
        let mut r = Reader::with_budget(&rctx, frames, pushdown, budget);
        // The reader starts its threads on the first pull and drops them at
        // the end, so its state is held here once it has some.
        let mut shared = None;
        let mut threads = None;
        let mut out = Read {
            vecs: Vec::new(),
            end: None,
        };
        loop {
            let pulled = catch_unwind(AssertUnwindSafe(|| r.pull(false)));
            if shared.is_none() {
                shared = r.shared();
                threads = r.threads();
            }
            match pulled {
                Ok(Ok(Some(vec))) => out.vecs.push((format!("{:?}", vec.kind()), show(&vec))),
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    out.end = Some(e.to_string());
                    break;
                }
                Err(p) => {
                    let msg = p
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()));
                    out.end = Some(format!("panic: {msg:?}"));
                    break;
                }
            }
        }
        let charges = shared.map_or((0, 0), |s| {
            let st = s.lock();
            (st.peak, st.largest)
        });
        drop(r);
        if let Some(t) = threads {
            assert!(t.upgrade().is_none(), "reader threads still running");
        }
        (out, charges)
    }

    /// The values as BSUP column frames of at most `cap` values, pushed
    /// `push` values at a time.
    fn cols(sctx: &superdb::Context, vals: &[superdb::Value], cap: u64, push: usize) -> Vec<u8> {
        let mut w = superdb_vector::bsup::ColumnWriter::with_cap(Vec::new(), cap);
        for chunk in vals.chunks(push.max(1)) {
            if let Some(vec) = superdb_vector::from_values(sctx, chunk) {
                w.push(&vec).unwrap();
            }
        }
        w.close().unwrap()
    }

    /// Values whose named types are defined differently from MORE's, so
    /// files that follow it rebind the names.
    const REBOUND: &str = r#"
type id=string
{a:["x"::id],b:map{"k"::id:[set["y"::id]]}}
type eid=error(id)
{e:error("z"::id)::eid}
"#;

    /// A filter of values by their text, which keeps about half.
    struct HalfFilter;

    impl crate::expr::Evaluator for HalfFilter {
        fn eval(&mut self, this: &Any) -> Any {
            let sctx = superdb::Context::new();
            let keep: Vec<superdb::Value> = to_values(this)
                .unwrap()
                .iter()
                .map(|v| {
                    let h = format!("{v:?}")
                        .bytes()
                        .fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
                    superdb::Value::Bool(h % 2 == 0)
                })
                .collect();
            superdb_vector::from_values(&sctx, &keep).unwrap()
        }
    }

    fn half_filter(readers: usize) -> DataFilter {
        DataFilter::new(
            Projection::all(),
            (0..readers)
                .map(|_| Box::new(HalfFilter) as BoxEval)
                .collect(),
        )
    }

    #[test]
    fn concurrent_same_as_serial() {
        // Random files of row frames, column frames and control frames,
        // with named types rebound from file to file and with corrupted
        // bytes, read with one thread and with several, as files and as
        // streams, with and without pushdown: the same vectors, in the
        // same order, and the same error.
        use crate::vhash::tests::Rng;
        let src = superdb::Context::new();
        let mut vals = parse(&src, CORPUS);
        vals.extend(parse(&src, MORE));
        let src2 = superdb::Context::new();
        let rebound = parse(&src2, REBOUND);
        let pushdowns = [
            Pushdown::default(),
            Pushdown {
                projection: Projection::new(&[vec!["a".into()]]),
                ..Pushdown::default()
            },
            Pushdown {
                data_filter: Some(half_filter(3)),
                ..Pushdown::default()
            },
        ];
        let mut rng = Rng(0x9e3779b97f4a7c15);
        let cases = superdb_testutil::scaled(150, 3000);
        let mut errors = 0;
        for case in 0..cases {
            let mut bytes = Vec::new();
            for _ in 0..rng.below(4) + 1 {
                let (sctx, vals) = if rng.below(3) == 0 {
                    (&src2, &rebound)
                } else {
                    (&src, &vals)
                };
                let frame = *rng.pick(&[1, 2, 3, 7, 1000]);
                bytes.extend(match rng.below(3) {
                    0 => cols(sctx, vals, frame as u64, rng.below(5) + 1),
                    _ => rows(vals, frame, rng.below(vals.len() + 1)),
                });
            }
            if rng.below(2) == 0 {
                for _ in 0..rng.below(3) + 1 {
                    let at = rng.below(bytes.len());
                    bytes[at] = match rng.below(3) {
                        0 => rng.below(64) as u8,
                        1 => bytes[at].wrapping_add(1),
                        _ => rng.next() as u8,
                    };
                }
                if rng.below(8) == 0 {
                    bytes.truncate(rng.below(bytes.len()));
                }
            }
            let pushdown = rng.pick(&pushdowns);
            let stream = rng.below(4) == 0;
            let want = read_with(&bytes, 1, pushdown, stream);
            for readers in [2, 5] {
                let got = read_with(&bytes, readers, pushdown, stream);
                assert_eq!(want, got, "case {case} with {readers} readers");
            }
            errors += usize::from(want.end.is_some());
        }
        // The cases test errors and values both.
        assert!(errors > cases / 10 && errors < cases * 9 / 10, "{errors}");
    }

    #[test]
    fn first_error_in_frame_order_wins() {
        // Frames 1 and 3 (of one value each) fail differently; frame 1's
        // error comes after frame 0's vector, however the threads race.
        let src = superdb::Context::new();
        let vals = parse(
            &src,
            r#"{s:"MARKER0"} {s:"MARKER1"} {s:"MARKER2"} {s:"MARKER3"}"#,
        );
        let mut bytes = rows(&vals, 1, usize::MAX);
        let mark = |b: &[u8], n: u8| {
            b.windows(7)
                .position(|w| w == [b'M', b'A', b'R', b'K', b'E', b'R', b'0' + n])
                .unwrap()
        };
        let at = mark(&bytes, 1);
        bytes[at] = 0xff; // invalid UTF-8
        let at = mark(&bytes, 3);
        bytes[at - 2] = 41; // a value of type any
        let want = read_with(&bytes, 1, &Pushdown::default(), false);
        assert_eq!(want.vecs.len(), 1);
        assert!(want.end.as_ref().unwrap().contains("UTF-8"), "{want:?}");
        for _ in 0..50 {
            assert_eq!(want, read_with(&bytes, 4, &Pushdown::default(), false));
        }
    }

    /// Frames of `n` row frames, counting the frames read.
    fn counted(n: usize) -> (Box<dyn FrameIter>, Arc<std::sync::atomic::AtomicUsize>) {
        struct Counted(Seekable, Arc<std::sync::atomic::AtomicUsize>);
        impl FrameIter for Counted {
            fn may_block(&self) -> bool {
                self.0.may_block()
            }
            fn next_frame(&mut self) -> superdb::Result<Option<Frame>> {
                self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.0.next_frame()
            }
            fn fused_type(
                &mut self,
                sctx: &superdb::Context,
            ) -> superdb::Result<Option<superdb::Type>> {
                self.0.fused_type(sctx)
            }
        }
        let src = superdb::Context::new();
        let vals: Vec<_> = (0..n as i64).map(superdb::Value::Int64).collect();
        let bytes = rows(&vals, 1, usize::MAX);
        let _ = src;
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let frames = Counted(Seekable::new(Arc::new(bytes)), count.clone());
        (Box::new(frames), count)
    }

    #[test]
    #[cfg_attr(feature = "single-thread", ignore = "tests the reader threads")]
    fn stopping_ends_the_threads() {
        // Done, cancellation and dropping the reader partway each stop the
        // reader's threads and wait for them to end.
        for how in ["done", "cancel", "drop"] {
            let rctx = Context::new(superdb::Context::new());
            let (frames, _) = counted(1000);
            let pushdown = Pushdown {
                concurrent_readers: 4,
                ..Pushdown::default()
            };
            let mut r = Reader::from_frames(&rctx, frames, pushdown);
            assert!(r.pull(false).unwrap().is_some());
            assert!(r.pull(false).unwrap().is_some());
            let threads = r.threads().unwrap();
            assert!(threads.upgrade().is_some());
            match how {
                "done" => {
                    assert!(r.pull(true).unwrap().is_none());
                    assert!(r.pull(false).unwrap().is_none());
                }
                "cancel" => {
                    rctx.cancel();
                    let err = r.pull(false).expect_err("canceled");
                    assert_eq!(err.to_string(), "context canceled");
                }
                _ => drop(r),
            }
            assert!(threads.upgrade().is_none(), "{how}: threads still running");
        }
    }

    #[test]
    fn frames_in_flight_are_bounded() {
        // With 3 threads, at most 6 frames are read and not yet taken
        // (plus the read that finds the end), however long the puller
        // waits.  The wait only gives the threads time to read ahead.
        let rctx = Context::new(superdb::Context::new());
        let (frames, count) = counted(100);
        let pushdown = Pushdown {
            concurrent_readers: 3,
            ..Pushdown::default()
        };
        let mut r = Reader::from_frames(&rctx, frames, pushdown);
        for taken in 1..=5 {
            assert!(r.pull(false).unwrap().is_some());
            std::thread::sleep(std::time::Duration::from_millis(20));
            let read = count.load(std::sync::atomic::Ordering::SeqCst);
            assert!(read <= taken + 6, "{read} frames read, {taken} taken");
        }
        let mut n = 5;
        while r.pull(false).unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, 100);
    }

    #[test]
    #[cfg_attr(feature = "single-thread", ignore = "tests the reader threads")]
    fn frames_in_flight_are_bounded_by_bytes() {
        // Row frames of 2000 int64s, each about 10 KB in the file and 16 KB
        // as a vector, read by 8 threads with budgets of no frame, of about
        // two frames, and of about five.  The bytes charged exceed the
        // budget by at most a frame or two: a frame is read only while the
        // budget isn't spent, and a vector may come out larger than its
        // estimate.  A frame larger than the budget is read on its own: with
        // a budget of one byte, one frame at a time is read and decoded
        // (without the budget, the threads have several at once).
        let vals: Vec<_> = (0..100_000i64).map(superdb::Value::Int64).collect();
        let bytes = rows(&vals, 2000, usize::MAX);
        let want = read_with(&bytes, 1, &Pushdown::default(), false);
        assert_eq!(want.vecs.len(), 50);
        for budget in [1, 40_000, 100_000] {
            for _ in 0..20 {
                let (got, (peak, largest)) =
                    read_with_budget(&bytes, 8, &Pushdown::default(), false, budget);
                assert_eq!(want, got);
                assert!(largest >= 16_000, "{largest}");
                if budget == 1 {
                    // One frame at a time.
                    assert!(peak <= largest, "{peak} > {largest}");
                } else {
                    assert!(peak < budget + 2 * largest, "{peak} for {budget}");
                }
            }
        }
    }

    /// Runs `f` on a thread of its own and returns its result, failing if
    /// it doesn't return within a long time (the hang the test checks for).
    fn without_hanging<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(std::time::Duration::from_secs(60))
            .unwrap_or_else(|_| panic!("{what} hung"))
    }

    /// An input that gives `first`, then waits until `gate` is dropped,
    /// then gives `rest`: a pipe that stalls.
    struct Stall {
        first: std::io::Cursor<Vec<u8>>,
        gate: std::sync::mpsc::Receiver<()>,
        rest: std::io::Cursor<Vec<u8>>,
    }

    impl std::io::Read for Stall {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.first.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            let _ = self.gate.recv();
            self.rest.read(buf)
        }
    }

    #[test]
    #[cfg_attr(feature = "single-thread", ignore = "tests the reader threads")]
    fn stopping_doesnt_wait_for_a_stalled_stream() {
        // A query that stops after the first frame of a pipe that then
        // stalls (`head 1` of a slow producer) returns at once, though a
        // thread waits to read the next frame.
        use superdb::Value::Int64;
        for how in ["done", "drop"] {
            let (release, gate) = std::sync::mpsc::channel::<()>();
            let input = Stall {
                first: std::io::Cursor::new(rows(&[Int64(1)], 1, usize::MAX)),
                gate,
                rest: std::io::Cursor::new(rows(&[Int64(2), Int64(3)], 1, usize::MAX)),
            };
            let got = without_hanging("stopping", move || {
                let rctx = Context::new(superdb::Context::new());
                let pushdown = Pushdown {
                    concurrent_readers: 4,
                    ..Pushdown::default()
                };
                let mut r = Reader::from_frames(&rctx, Box::new(Stream::new(input)), pushdown);
                let first = show(&r.pull(false).unwrap().unwrap());
                let threads = r.threads().expect("a concurrent reader");
                if how == "done" {
                    assert!(r.pull(true).unwrap().is_none());
                }
                drop(r);
                assert!(
                    threads.upgrade().is_none(),
                    "decoding threads still running"
                );
                first
            });
            assert_eq!(got, ["Int64(1)"]);
            drop(release);
        }
    }

    #[test]
    #[cfg_attr(feature = "single-thread", ignore = "tests the reader threads")]
    fn a_threads_panic_reaches_the_puller() {
        // A thread that panics while it holds the frame iterator, outside
        // of the reader's catch_unwind (as a bug would), ends the frames:
        // the puller gets the frames before, then the panic, rather than
        // wait forever, and the other threads don't panic.
        let vals: Vec<_> = (0..8i64).map(superdb::Value::Int64).collect();
        let bytes = rows(&vals, 1, usize::MAX);
        for stream in [false, true] {
            let bytes = bytes.clone();
            let (got, end) = without_hanging("the puller", move || {
                let rctx = Context::new(superdb::Context::new());
                let pushdown = Pushdown {
                    concurrent_readers: 3,
                    ..Pushdown::default()
                };
                let frames: Box<dyn FrameIter> = if stream {
                    Box::new(Stream::new(std::io::Cursor::new(bytes)))
                } else {
                    Box::new(Seekable::new(Arc::new(bytes)))
                };
                let mut r = Reader::from_frames(&rctx, frames, pushdown);
                r.fault = Some(3);
                let mut got = 0;
                let end = loop {
                    match catch_unwind(AssertUnwindSafe(|| r.pull(false))) {
                        Ok(Ok(Some(_))) => got += 1,
                        Ok(Ok(None)) => break "end".to_string(),
                        Ok(Err(e)) => break e.to_string(),
                        Err(p) => {
                            break p.downcast_ref::<String>().cloned().unwrap_or_default();
                        }
                    }
                };
                (got, end)
            });
            assert_eq!(got, 3, "stream {stream}");
            assert_eq!(end, "fault after reading frame 3", "stream {stream}");
        }
    }

    #[test]
    #[cfg_attr(feature = "single-thread", ignore = "tests the reader threads")]
    fn one_frame_starts_no_threads() {
        // A seekable input of one frame is decoded on the puller's thread;
        // one of two frames starts threads.
        let vals: Vec<_> = (0..4i64).map(superdb::Value::Int64).collect();
        for (frame, threads) in [(4, false), (2, true)] {
            let rctx = Context::new(superdb::Context::new());
            let pushdown = Pushdown {
                concurrent_readers: 8,
                ..Pushdown::default()
            };
            let bytes = rows(&vals, frame, usize::MAX);
            let frames = Box::new(Seekable::new(Arc::new(bytes)));
            let mut r = Reader::from_frames(&rctx, frames, pushdown);
            assert!(r.pull(false).unwrap().is_some());
            assert_eq!(r.threads().is_some(), threads, "frames of {frame}");
            while r.pull(false).unwrap().is_some() {}
        }
    }

    #[test]
    fn unordered_frames_skip_the_tags() {
        // A frame of records of two types has a dynamic root.  A scan
        // whose values may come in any order loads each type's vector on
        // its own, as Go does, without the root's tags segment (the
        // difference in bytes loaded, whatever the projection), and gets
        // the same values.
        let sctx = superdb::Context::new();
        let mut text = String::new();
        for i in 0..50 {
            text += &format!("{{x:{i},s:\"a{i}\"}} {{x:\"b{i}\",s:\"c{i}\"}} ");
        }
        let vals = parse(&sctx, &text);
        let bytes = cols(&sctx, &vals, 1000, 1000);
        let read = |unordered: bool, projection: Projection| {
            let rctx = Context::new(superdb::Context::new());
            let pushdown = Pushdown {
                unordered,
                projection,
                ..Pushdown::default()
            };
            let progress = pushdown.progress.clone();
            let frames = Box::new(Seekable::new(Arc::new(bytes.clone())));
            let mut r = Reader::from_frames(&rctx, frames, pushdown);
            let mut out = Vec::new();
            while let Some(vec) = r.pull(false).unwrap() {
                out.extend(show(&vec));
            }
            out.sort();
            (out, progress.progress())
        };
        let mut tags = Vec::new();
        let only_s = Projection::new(&[superdb_vector::projection::dotted("s")]);
        for projection in [Projection::all(), only_s] {
            let (ordered, op) = read(false, projection.clone());
            let (unordered, up) = read(true, projection.clone());
            assert_eq!(ordered, unordered, "{projection:?}");
            assert_eq!(ordered.len(), 100);
            assert_eq!(op.values_scanned, up.values_scanned);
            tags.push(op.data_bytes_loaded - up.data_bytes_loaded);
        }
        assert!(tags[0] > 0 && tags[0] == tags[1], "{tags:?}");
    }

    #[test]
    fn redecoded_frames_count_once() {
        // Frames after the first each bind a new name, so threads that
        // decode them ahead of the puller abandon them and decode them
        // again in turn; the meter counts each frame once, as a serial
        // read does.
        let sctx = superdb::Context::new();
        let mut text = String::new();
        for i in 0..8 {
            text += &format!("type n{i}=int64 {{x:{i}::n{i},s:\"v{i}\"}} ");
        }
        let vals = parse(&sctx, &text);
        let files = [
            ("rows", rows(&vals, 1, usize::MAX)),
            ("cols", cols(&sctx, &vals, 1, 1)),
        ];
        for (kind, bytes) in &files {
            let read = |readers: usize| {
                let rctx = Context::new(superdb::Context::new());
                let pushdown = Pushdown {
                    concurrent_readers: readers,
                    ..Pushdown::default()
                };
                let progress = pushdown.progress.clone();
                let frames = Box::new(Seekable::new(Arc::new(bytes.clone())));
                let mut r = Reader::from_frames(&rctx, frames, pushdown);
                let mut n = r.pull(false).unwrap().map_or(0, |v| v.len());
                // The threads decode ahead, and a decoding binding a name
                // is abandoned (the second frame binds n1) before the
                // puller pulls again.
                if let Some(shared) = r.shared() {
                    let mut st = shared.lock();
                    while st.deferred == 0 {
                        st = shared.ready.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                }
                while let Some(vec) = r.pull(false).unwrap() {
                    n += vec.len();
                }
                assert_eq!(n, 8, "{kind}");
                progress.progress()
            };
            let want = read(1);
            assert_eq!((want.frames_scanned, want.values_scanned), (8, 8), "{kind}");
            for _ in 0..10 {
                assert_eq!(read(4).fields(), want.fields(), "{kind}");
            }
        }
    }

    #[test]
    fn readers_sharing_a_context_bind_names_in_pull_order() {
        // Two inputs read with one type context define the named type `id`
        // differently, A in its second frame and B in its first.  A query
        // that pulls A's first frame, then B, then the rest of A, gets
        // what reading each frame as it's pulled gives (B's `id` stands
        // and A's second frame fails), however far A's threads decode
        // ahead while B is pulled.
        let a = rows(
            &parse(&superdb::Context::new(), "type id=int64 1 2::id 3"),
            1,
            usize::MAX,
        );
        let b = rows(
            &parse(&superdb::Context::new(), r#"type id=string "s"::id"#),
            1,
            usize::MAX,
        );
        let read = |readers: usize| {
            let rctx = Context::new(superdb::Context::new());
            let pushdown = Pushdown {
                concurrent_readers: readers,
                ..Pushdown::default()
            };
            let open = |bytes: &Vec<u8>| {
                let frames = Box::new(Seekable::new(Arc::new(bytes.clone())));
                Reader::from_frames(&rctx, frames, pushdown.clone())
            };
            let (mut ra, mut rb) = (open(&a), open(&b));
            let mut out = Vec::new();
            let pull = |r: &mut Reader, out: &mut Vec<String>| match r.pull(false) {
                Ok(Some(vec)) => {
                    out.extend(show(&vec));
                    true
                }
                Ok(None) => false,
                Err(e) => {
                    out.push(e.to_string());
                    false
                }
            };
            pull(&mut ra, &mut out);
            // Time for A's threads to decode ahead.
            std::thread::sleep(std::time::Duration::from_millis(10));
            while pull(&mut rb, &mut out) {}
            while pull(&mut ra, &mut out) {}
            out
        };
        let want = read(1);
        assert!(want.iter().any(|s| s.contains("redefined")), "{want:?}");
        for _ in 0..20 {
            assert_eq!(want, read(4));
        }
    }
}

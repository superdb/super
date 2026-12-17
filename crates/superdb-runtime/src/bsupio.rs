//! Reading BSUP as vectors (Go's `sio/bsupio/reader.go`).
//!
//! Column frames are loaded straight into vectors by the BSUP vector
//! loader ([`superdb_vector::loader`]) with the scan's projection, so only
//! the data the query needs is read and decoded.  Row frames are decoded
//! into values and built into vectors.  A seekable input (a file or bytes
//! in memory) is read by random access ([`Seekable`]), and any other a frame
//! at a time ([`Stream`]).
//!
//! The scan's data filter is applied here, as in Go: the compiler drops
//! the `where` that it pushes down into a scan of BSUP files, so the
//! reader must apply it.  Go's reader also takes the scan's search filter,
//! which skips column frames with no match before the data filter runs,
//! reads frames on a goroutine of its own for several concurrent pullers,
//! and loads unordered frames a vector at a time.  Those are optimizations
//! not ported yet: this reader reads the frames in order on the puller's
//! thread.

use std::sync::{Arc, Mutex};

use superdb::bsup::{Frame, FrameIter, ReadAt, SeekReadAt, Seekable, Stream};
use superdb_sio::anyio::{Input, Source};
use superdb_vector::loader::FrameLoader;
use superdb_vector::projection::Projection;
use superdb_vector::{Any, DynamicValueBuilder, Null, pick};

use crate::context::{Context, unsupported_error};
use crate::error::{Error, Result};
use crate::expr::BoxEval;
use crate::op::filter::bool_mask;
use crate::vio::Puller;

/// What a scan needs of its inputs (the part of Go's `vio.Pushdown` that
/// the BSUP reader uses).  Other formats read all of their data and leave
/// filtering to the query.
#[derive(Clone, Default)]
pub struct Pushdown {
    /// The data the query needs.
    pub projection: Projection,
    /// The filter the compiler pushed into the scan, if any.
    pub data_filter: Option<DataFilter>,
}

/// A filter the compiler pushed into a scan (Go's `vio.Filter`).
#[derive(Clone)]
pub struct DataFilter {
    /// The data the filter needs.
    pub projection: Projection,
    /// The predicate, shared by the readers of the scan's inputs, which
    /// read one at a time.
    pub expr: Arc<Mutex<BoxEval>>,
}

impl DataFilter {
    /// Go's `evalDataFilter`: `None` if no value of `vec` passes the filter,
    /// or the slots of the values that pass, empty if they all do.
    fn eval(&self, vec: &Any) -> Option<Vec<u32>> {
        let mask = self
            .expr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .eval(vec);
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
    /// The frames, until they're read to their end or fail.
    frames: Option<Box<dyn FrameIter>>,
    pushdown: Pushdown,
    /// Go's `dfProjContainsProj`: whether the data the filter loads is
    /// all the data the query needs.
    filter_loads_all: bool,
}

impl Reader {
    /// A reader of `input` for a scan with `pushdown`.
    pub fn new(rctx: &Arc<Context>, input: Input, pushdown: Pushdown) -> Result<Reader> {
        let frames: Box<dyn FrameIter> = match input.into_source() {
            Source::Seek(r) => {
                let r: Arc<dyn ReadAt> =
                    Arc::new(SeekReadAt::new(r).map_err(|e| Error::new(e.to_string()))?);
                Box::new(Seekable::new(r))
            }
            Source::Stream(r) => Box::new(Stream::new(r)),
        };
        Ok(Reader::from_frames(rctx, frames, pushdown))
    }

    /// A reader of the frames of `frames` for a scan with `pushdown` (e.g.,
    /// of a table's data object, or of some of its frames).
    pub fn from_frames(
        rctx: &Arc<Context>,
        frames: Box<dyn FrameIter>,
        pushdown: Pushdown,
    ) -> Reader {
        let filter_loads_all = pushdown.data_filter.as_ref().is_some_and(|df| {
            !df.projection.has_types_anywhere() && df.projection.contains(&pushdown.projection)
        });
        Reader {
            rctx: rctx.clone(),
            frames: Some(frames),
            pushdown,
            filter_loads_all,
        }
    }

    fn next(&mut self) -> Result<Option<Any>> {
        let sctx = &self.rctx.sctx;
        loop {
            self.rctx.err()?;
            let Some(frames) = &mut self.frames else {
                return Ok(None);
            };
            let frame = match frames.next_frame().map_err(bsup_error)? {
                Some(f) => f,
                None => {
                    self.frames = None;
                    return Ok(None);
                }
            };
            let vec = match frame {
                Frame::Column(f) => {
                    let loader = FrameLoader::new(sctx, f).map_err(bsup_error)?;
                    match self.load_and_filter(&loader).map_err(bsup_error)? {
                        Some(vec) => vec,
                        None => continue,
                    }
                }
                // Control messages are for readers of query results.
                Frame::Row(f) if f.is_control() => continue,
                Frame::Row(f) => match self.build_and_filter(f.values(sctx).map_err(bsup_error)?) {
                    Some(vec) => vec,
                    None => continue,
                },
            };
            if !vec.is_empty() {
                return Ok(Some(vec));
            }
        }
    }
}

impl Reader {
    /// A vector of `values` that pass the data filter, or `None` if none
    /// do (Go's handling of a row frame).
    fn build_and_filter(&self, values: Vec<superdb::Value>) -> Option<Any> {
        let sctx = &self.rctx.sctx;
        let mut b = DynamicValueBuilder::new();
        for v in &values {
            b.write_value(sctx, v);
        }
        let vec = b.build(sctx);
        match &self.pushdown.data_filter {
            None => Some(vec),
            Some(df) => match df.eval(&vec)? {
                index if index.is_empty() => Some(vec),
                index => Some(pick(&vec, &index)),
            },
        }
    }

    /// Go's `loadAndFilter`: the data the query needs of the values of a
    /// column frame that pass the data filter, or `None` if none do.
    fn load_and_filter(&self, loader: &FrameLoader) -> superdb::Result<Option<Any>> {
        let load = |p: &Projection| -> superdb::Result<Any> {
            if p.is_empty() {
                // No data is needed, only the number of values.
                Ok(Null::new(loader.len()).into())
            } else {
                loader.load(p)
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
        if projection.is_empty() && !index.is_empty() {
            // A new vector is cheaper than a pick.
            return Ok(Some(Null::new(index.len() as u32).into()));
        }
        let vec = match filtered {
            Some(vec) if projection.is_empty() || self.filter_loads_all => vec,
            _ => load(projection)?,
        };
        if index.is_empty() {
            Ok(Some(vec))
        } else {
            Ok(Some(pick(&vec, &index)))
        }
    }
}

impl Puller for Reader {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.frames = None;
            return Ok(None);
        }
        let out = self.next();
        if out.is_err() {
            self.frames = None;
        }
        out
    }
}

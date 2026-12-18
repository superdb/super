//! Reading BSUP as vectors (Go's `sio/bsupio/reader.go`).
//!
//! Column frames are loaded straight into vectors by the BSUP vector
//! loader ([`superdb_vector::loader`]) with the scan's projection, so only
//! the data the query needs is read and decoded.  Row frames are built
//! into vectors from the bodies of their values.  A seekable input (a file or bytes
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
use superdb_vector::{Any, DynamicValueBuilder, Null, pick, unbuildable};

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
                Frame::Row(f) => {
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
                    match self.filter(b.build(sctx)) {
                        Some(vec) => vec,
                        None => continue,
                    }
                }
            };
            if !vec.is_empty() {
                return Ok(Some(vec));
            }
        }
    }
}

impl Reader {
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
}

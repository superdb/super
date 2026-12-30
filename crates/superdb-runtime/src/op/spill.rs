//! Spilling a sort to disk: an external merge sort (Go's
//! `runtime/sam/op/spill`: `merge.go`, `file.go` and `peeker.go`).
//!
//! A [`MergeSort`] writes "runs", files of values in sorted order, then
//! reads them back a chunk at a time and merges them.  Each run is a
//! temporary file that's removed from its directory as soon as it's
//! created, so the system frees it when the sort lets go of it or the
//! process ends, however it ends (Go's runs are files in a temporary
//! directory that its `Cleanup` removes).  As in Go, a run is BSUP, here of column frames: each chunk of a
//! run is a frame, encoded from the sorted vector and read back as a
//! vector.  The merge picks its output from the runs' chunks.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::collections::binary_heap::{BinaryHeap, PeekMut};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, ErrorKind, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

use superdb::bsup::Stream;
use superdb_vector::bsup::{WriterOpts, new_writer};
use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::{Any, pick, type_at, type_at_is_dynamic};

use crate::bsupio::{self, Pushdown};
use crate::context::Context;
use crate::error::{Error, Result};
use crate::expr::sortcmp::{Comparator, SortKeys};
use crate::op::sort::gather;
use crate::vio::Puller;

/// The prefix of the name of a run's file (Go's `TempPrefix`, for its
/// directory).
const TEMP_PREFIX: &str = "super-spill-";

/// The most values in a chunk of a run, and in a vector that
/// [`MergeSort::next`] returns.
const CHUNK_VALUES: usize = 8192;
/// The bounds of the bytes of memory of the values of a chunk (see
/// [`chunk_bytes`]).
const MIN_CHUNK_BYTES: usize = 4 << 20;
const MAX_CHUNK_BYTES: usize = 16 << 20;

/// About the most bytes of memory of the values in a chunk, or in a
/// vector [`MergeSort::next`] returns, for a sort that holds `mem_max`
/// bytes in memory (a larger value is a chunk of its own).  A chunk is a
/// frame of a run, and each frame costs a lot for values of many columns
/// (frames of 1 MiB of records of 500 columns took twice as long to
/// write as frames of 16 MiB), while the merge holds a chunk of each run
/// in memory.
pub(crate) fn chunk_bytes(mem_max: usize) -> usize {
    (mem_max / 8).clamp(MIN_CHUNK_BYTES, MAX_CHUNK_BYTES)
}

/// The number of values of about `row_bytes` each in a chunk of about
/// `chunk_bytes`: at least one and at most [`CHUNK_VALUES`].
pub(crate) fn chunk_rows(chunk_bytes: usize, row_bytes: usize) -> usize {
    (chunk_bytes / row_bytes.max(1)).clamp(1, CHUNK_VALUES)
}

/// An external merge sort (Go's `MergeSort`).  Dropping it frees its
/// files.
pub(crate) struct MergeSort {
    rctx: Arc<Context>,
    /// About the most bytes of memory of a chunk.
    chunk_bytes: usize,
    /// The directory the runs' files are created in.
    dir: PathBuf,
    /// The runs written and not yet opened for merging, whose files have
    /// no names.
    files: Vec<File>,
    runs: Vec<Run>,
}

/// A run being read back (Go's `peeker`).
struct Run {
    reader: bsupio::Reader,
    /// The values read but not yet merged, and their sort keys.
    chunk: Any,
    keys: SortKeys,
    pos: u32,
    /// About the bytes of memory of each value of the chunk.
    row_bytes: usize,
    /// The chunk's index in the sources of the vector being merged, if
    /// it's one of them.
    source: Option<u32>,
    /// The order in which the run was written, which keeps the merge
    /// stable.
    ordinal: usize,
}

impl MergeSort {
    /// A merge sort whose runs' chunks hold about `chunk_bytes` of
    /// values each and whose runs' files are made in `dir` (Go's
    /// `NewMergeSort`).
    pub(crate) fn new(rctx: &Arc<Context>, chunk_bytes: usize, dir: PathBuf) -> MergeSort {
        MergeSort {
            rctx: rctx.clone(),
            chunk_bytes,
            dir,
            files: Vec::new(),
            runs: Vec::new(),
        }
    }

    /// The number of runs written.
    #[cfg(test)]
    pub(crate) fn nruns(&self) -> usize {
        self.files.len() + self.runs.len()
    }

    /// Writes the values of `vec`, which are in sorted order and take
    /// about `row_bytes` of memory each, as a run of column frames, or of
    /// row frames, as Go writes its runs, if they have more columns than
    /// a frame has values (see [`leaf_columns`]) or can't be encoded as
    /// columns (e.g., values nested nearly as deeply as values may be,
    /// whose vectors nest more deeply than a column frame may).
    pub(crate) fn write_run(&mut self, vec: &Any, row_bytes: usize) -> Result<()> {
        if vec.is_empty() {
            return Ok(());
        }
        let mut file = temp_file(&self.dir)?;
        let chunk = chunk_rows(self.chunk_bytes, row_bytes);
        // A column frame costs something for each column of each type of
        // its values, a row frame for each value, so values of more
        // columns than a frame has values (e.g., wide records of many
        // types) go in row frames.
        let rows = leaf_columns(vec, chunk) > chunk;
        match write_frames(&self.rctx, &file, vec, chunk, rows) {
            Ok(()) => {}
            Err(e) if self.rctx.err().is_err() => return Err(e),
            Err(_) if !rows => {
                file.set_len(0).map_err(spill_err)?;
                file.seek(SeekFrom::Start(0)).map_err(spill_err)?;
                write_frames(&self.rctx, &file, vec, chunk, true)?;
            }
            Err(e) => return Err(e),
        }
        file.seek(SeekFrom::Start(0)).map_err(spill_err)?;
        self.files.push(file);
        Ok(())
    }

    /// Opens the runs to merge them.  The runs keep their sort keys as
    /// `cmp` evaluates them.
    pub(crate) fn start_merge(&mut self, cmp: &mut Comparator) -> Result<()> {
        for (ordinal, file) in std::mem::take(&mut self.files).into_iter().enumerate() {
            let frames = Box::new(Stream::new(BufReader::new(file)));
            let mut reader = bsupio::Reader::from_frames(&self.rctx, frames, Pushdown::default());
            let Some(chunk) = next_chunk(&mut reader)? else {
                continue;
            };
            let keys = cmp.eval(&chunk);
            self.runs.push(Run {
                reader,
                row_bytes: row_bytes(&chunk),
                chunk,
                keys,
                pos: 0,
                source: None,
                ordinal,
            });
        }
        Ok(())
    }

    /// Returns the next vector of merged values, or `None` once all have
    /// been (Go's `Read`, a vector at a time): a gather from the chunks
    /// of the runs.
    pub(crate) fn next(&mut self, cmp: &mut Comparator) -> Result<Option<Any>> {
        // The chunks the values come from, and the (chunk, slot) of each.
        let mut sources: Vec<Any> = Vec::new();
        let mut rows: Vec<(u32, u32)> = Vec::new();
        let mut nbytes = 0;
        self.runs.retain(|run| run.pos < run.chunk.len());
        // Evaluating a chunk's keys borrows the comparator mutably, which
        // the heap's comparisons share.
        let cmp = RefCell::new(cmp);
        let mut heap: BinaryHeap<HeapRun> = self
            .runs
            .iter_mut()
            .map(|run| {
                run.source = None;
                HeapRun { run, cmp: &cmp }
            })
            .collect();
        while rows.len() < CHUNK_VALUES && nbytes < self.chunk_bytes {
            let Some(mut top) = heap.peek_mut() else {
                break;
            };
            let run = &mut *top.run;
            let source = *run.source.get_or_insert_with(|| {
                sources.push(run.chunk.clone());
                (sources.len() - 1) as u32
            });
            rows.push((source, run.pos));
            nbytes += run.row_bytes;
            run.pos += 1;
            if run.pos < run.chunk.len() {
                // Dropping `top` restores the heap's order.
                continue;
            }
            // The run has no value to compare until its next chunk is read.
            let run = PeekMut::pop(top).run;
            if let Some(chunk) = next_chunk(&mut run.reader)? {
                run.keys = cmp.borrow_mut().eval(&chunk);
                run.row_bytes = row_bytes(&chunk);
                run.chunk = chunk;
                run.pos = 0;
                run.source = None;
                heap.push(HeapRun { run, cmp: &cmp });
            }
        }
        if rows.is_empty() {
            return Ok(None);
        }
        let sources: Vec<&Any> = sources.iter().collect();
        Ok(Some(gather(&sources, &rows)))
    }
}

/// A run with a value, in the heap of a merge.  The greatest is the run
/// whose value comes first: by the sort keys, then by the order of the
/// runs.
struct HeapRun<'a, 'c> {
    run: &'a mut Run,
    cmp: &'a RefCell<&'c mut Comparator>,
}

impl Ord for HeapRun<'_, '_> {
    fn cmp(&self, other: &Self) -> Ordering {
        let (a, b) = (&*self.run, &*other.run);
        self.cmp
            .borrow()
            .compare(&b.keys, b.pos, &a.keys, a.pos)
            .then_with(|| b.ordinal.cmp(&a.ordinal))
    }
}

impl PartialOrd for HeapRun<'_, '_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for HeapRun<'_, '_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for HeapRun<'_, '_> {}

/// Writes the values of `vec` to `file` as BSUP, in frames of `chunk`
/// values, each of which is a chunk read back: column frames, or row
/// frames if `rows`.  Stops if the query is canceled.
fn write_frames(rctx: &Context, file: &File, vec: &Any, chunk: usize, rows: bool) -> Result<()> {
    let opts = WriterOpts {
        frame_cap: chunk as u64,
        rows,
    };
    let mut w = new_writer(BufWriter::new(file), opts);
    let n = vec.len();
    let mut off = 0;
    while off < n {
        rctx.err()?;
        let end = (off + chunk as u32).min(n);
        let index: Vec<u32> = (off..end).collect();
        w.push(&pick(vec, &index)).map_err(bsup_err)?;
        off = end;
    }
    let w = w.close().map_err(bsup_err)?;
    w.into_inner().map_err(|e| spill_err(e.into_error()))?;
    Ok(())
}

/// The number of columns, counting the leaves of the types of the values
/// of `vec` (each type once), or about it, up to more than `limit`.
fn leaf_columns(vec: &Any, limit: usize) -> usize {
    // A type's hash and equality don't change (its interior mutability is
    // a cache).
    #[allow(clippy::mutable_key_type)]
    let mut types: HashSet<Type> = HashSet::new();
    match vec {
        Any::Dynamic(d) => types.extend(d.values.iter().map(|v| v.typ())),
        _ if type_at_is_dynamic(vec) => types.extend((0..vec.len()).map(|i| type_at(vec, i))),
        _ => {
            types.insert(vec.typ());
        }
    }
    let mut n = 0;
    let mut todo: Vec<&Type> = types.iter().collect();
    while let Some(t) = todo.pop() {
        if n > limit {
            break;
        }
        match view(t) {
            TypeView::Record(fields) => todo.extend(fields.iter().map(|f| &f.ty)),
            TypeView::Union(ts) => todo.extend(ts),
            TypeView::Map(k, v) => todo.extend([k, v]),
            TypeView::Array(t)
            | TypeView::Set(t)
            | TypeView::Error(t)
            | TypeView::Named(_, t)
            | TypeView::Ref(_, t)
            | TypeView::Super(t)
            | TypeView::Option(t) => todo.push(t),
            _ => n += 1,
        }
    }
    n
}

/// The next chunk of a run, or `None` at its end.
fn next_chunk(reader: &mut bsupio::Reader) -> Result<Option<Any>> {
    loop {
        match reader.pull(false)? {
            Some(vec) if vec.is_empty() => continue,
            res => return Ok(res),
        }
    }
}

/// About the bytes of memory of each value of `chunk`, which isn't empty.
fn row_bytes(chunk: &Any) -> usize {
    chunk.heap_size() / chunk.len() as usize
}

fn bsup_err(e: superdb::Error) -> Error {
    Error::new(format!("sort spill: {e}"))
}

fn spill_err(e: io::Error) -> Error {
    Error::new(format!("sort spill: {e}"))
}

/// Creates a file for a run in `dir`, open for writing and reading, and
/// removes its name, so the file goes away once it's closed, even if the
/// process is killed.
fn temp_file(dir: &Path) -> Result<File> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    loop {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let n = COUNT.fetch_add(1, AtomicOrdering::Relaxed);
        let path = dir.join(format!("{TEMP_PREFIX}{}-{n}-{nanos}", std::process::id()));
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                fs::remove_file(&path).map_err(spill_err)?;
                return Ok(file);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(spill_err(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use superdb_dag::{Nulls, Which};

    use super::*;
    use crate::expr::This;
    use crate::expr::sortcmp::SortExpr;
    use crate::op::testing::{int_values, ints, rctx};

    /// Merges runs of different lengths and of several chunks, over
    /// several calls of `next`, some of which start with a run used up.
    #[test]
    fn merges_runs_of_many_chunks() {
        let rctx = rctx();
        let exprs = vec![SortExpr::new(Box::new(This), Which::Asc, Nulls::Last)];
        let mut cmp = Comparator::new(&rctx, exprs);
        // Chunks of 8 values.
        let mut ms = MergeSort::new(&rctx, 64, std::env::temp_dir());
        let mut want = Vec::new();
        for (len, step) in [(100, 1), (1, 7), (57, 3), (8, 20), (200, 1)] {
            let vals: Vec<i64> = (0..len).map(|i| i * step).collect();
            ms.write_run(&ints(&vals), 8).unwrap();
            want.extend(vals);
        }
        want.sort();
        ms.start_merge(&mut cmp).unwrap();
        let mut got = Vec::new();
        let mut nvecs = 0;
        while let Some(vec) = ms.next(&mut cmp).unwrap() {
            got.extend(int_values(&vec));
            nvecs += 1;
        }
        assert_eq!(got, want);
        assert!(nvecs > 10, "{nvecs} vectors");
    }
}

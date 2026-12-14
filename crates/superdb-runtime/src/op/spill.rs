//! Spilling a sort to disk: an external merge sort (Go's
//! `runtime/sam/op/spill`: `merge.go`, `file.go` and `peeker.go`).
//!
//! A [`MergeSort`] writes "runs", files of values in sorted order, to a
//! temporary directory, then reads them back a chunk at a time and merges
//! them.  Go writes the runs as BSUP.  Here a run is private to the
//! process that writes it, so it holds each value as the index of its
//! type in a table kept in memory and its body, which needs no type
//! encoding and holds values of any depth.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, ErrorKind, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

use superdb_vector::scode::Builder;
use superdb_vector::types::{Context as TypeContext, Type};
use superdb_vector::{Any, DynamicValueBuilder, value_at};

use crate::error::{Error, Result};
use crate::expr::sortcmp::{Comparator, SortKeys};

/// The prefix of the name of the temporary directory (Go's `TempPrefix`).
const TEMP_PREFIX: &str = "super-spill-";

/// The most values in a chunk read back from a run, and in a vector
/// that [`MergeSort::next`] returns.
const CHUNK_VALUES: usize = 1024;
/// The most bytes of value bodies in a chunk or returned vector (a
/// larger value is a chunk of its own).
const CHUNK_BYTES: usize = 1 << 20;

/// An external merge sort (Go's `MergeSort`).  Dropping it removes its
/// files.
pub(crate) struct MergeSort {
    dir: PathBuf,
    /// The types of the values in the runs, by index.
    types: Vec<Type>,
    type_ids: HashMap<Type, u64>,
    /// The run being written.
    writer: Option<BufWriter<File>>,
    /// The number of runs written (Go's `nspill`).
    nspill: usize,
    runs: Vec<Run>,
    /// The runs with a value, as a binary heap ordered by [`less`].
    heap: Vec<usize>,
}

/// A run being read back (Go's `peeker`).
struct Run {
    reader: BufReader<File>,
    /// The values read but not yet merged, and their sort keys.
    chunk: Any,
    keys: SortKeys,
    pos: u32,
    /// The order in which the run was written, which keeps the merge
    /// stable.
    ordinal: usize,
}

impl MergeSort {
    /// Creates a temporary directory for the runs (Go's `NewMergeSort`).
    pub(crate) fn new() -> Result<MergeSort> {
        Ok(MergeSort {
            dir: temp_dir()?,
            types: Vec::new(),
            type_ids: HashMap::new(),
            writer: None,
            nspill: 0,
            runs: Vec::new(),
            heap: Vec::new(),
        })
    }

    /// The temporary directory of the runs.
    #[cfg(test)]
    pub(crate) fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    /// Appends a value to the run being written, whose values must be
    /// given in sorted order, beginning a new run if none is.
    pub(crate) fn write(&mut self, typ: &Type, body: &[u8]) -> Result<()> {
        if self.writer.is_none() {
            let path = self.dir.join(self.nspill.to_string());
            self.writer = Some(BufWriter::new(File::create(path).map_err(spill_err)?));
        }
        let id = match self.type_ids.get(typ) {
            Some(&id) => id,
            None => {
                let id = self.types.len() as u64;
                self.types.push(typ.clone());
                self.type_ids.insert(typ.clone(), id);
                id
            }
        };
        let w = self.writer.as_mut().unwrap();
        let mut head = Vec::with_capacity(20);
        put_uvarint(&mut head, id);
        put_uvarint(&mut head, body.len() as u64);
        w.write_all(&head).map_err(spill_err)?;
        w.write_all(body).map_err(spill_err)
    }

    /// Ends the run being written, if any.
    pub(crate) fn end_run(&mut self) -> Result<()> {
        if let Some(w) = self.writer.take() {
            w.into_inner().map_err(|e| spill_err(e.into_error()))?;
            self.nspill += 1;
        }
        Ok(())
    }

    /// Opens the runs to merge them.  The runs keep their sort keys as
    /// `cmp` evaluates them.
    pub(crate) fn start_merge(&mut self, cmp: &mut Comparator, sctx: &TypeContext) -> Result<()> {
        self.end_run()?;
        for ordinal in 0..self.nspill {
            let file = File::open(self.dir.join(ordinal.to_string())).map_err(spill_err)?;
            let mut reader = BufReader::new(file);
            let Some(chunk) = read_chunk(&mut reader, &self.types, sctx)? else {
                continue;
            };
            let keys = cmp.eval(&chunk);
            self.runs.push(Run {
                reader,
                chunk,
                keys,
                pos: 0,
                ordinal,
            });
            let i = self.runs.len() - 1;
            self.heap_push(cmp, i);
        }
        Ok(())
    }

    /// Returns the next vector of merged values, or `None` once all have
    /// been (Go's `Read`, a vector at a time).
    pub(crate) fn next(&mut self, cmp: &mut Comparator, sctx: &TypeContext) -> Result<Option<Any>> {
        let mut b = DynamicValueBuilder::new();
        let mut scratch = Builder::new();
        let (mut n, mut nbytes) = (0, 0);
        while n < CHUNK_VALUES && nbytes < CHUNK_BYTES {
            let Some(&i) = self.heap.first() else {
                break;
            };
            let run = &mut self.runs[i];
            let (typ, body) = value_at(&mut scratch, &run.chunk, run.pos);
            b.write(&typ, body);
            n += 1;
            nbytes += body.len();
            run.pos += 1;
            if run.pos < run.chunk.len() {
                self.fix_first(cmp);
                continue;
            }
            match read_chunk(&mut run.reader, &self.types, sctx)? {
                Some(chunk) => {
                    run.keys = cmp.eval(&chunk);
                    run.chunk = chunk;
                    run.pos = 0;
                    self.fix_first(cmp);
                }
                None => self.heap_pop(cmp),
            }
        }
        if n == 0 {
            return Ok(None);
        }
        Ok(Some(b.build(sctx)))
    }

    /// Go's `Less`: by the sort keys, then by the order of the runs.
    fn less(&self, cmp: &Comparator, i: usize, j: usize) -> bool {
        let (a, b) = (&self.runs[i], &self.runs[j]);
        match cmp.compare(&a.keys, a.pos, &b.keys, b.pos) {
            std::cmp::Ordering::Equal => a.ordinal < b.ordinal,
            o => o.is_lt(),
        }
    }

    // The heap operations are Go's container/heap, step for step, since
    // with comparisons that aren't transitive (see stable_sort in
    // sort.rs) the order of the merge depends on them.

    /// Go's `heap.Push`.
    fn heap_push(&mut self, cmp: &Comparator, run: usize) {
        self.heap.push(run);
        self.up(cmp, self.heap.len() - 1);
    }

    /// Go's `heap.Pop`, discarding the run.
    fn heap_pop(&mut self, cmp: &Comparator) {
        let n = self.heap.len() - 1;
        self.heap.swap(0, n);
        self.down(cmp, 0, n);
        self.heap.pop();
    }

    /// Go's `heap.Fix` of the first run.
    fn fix_first(&mut self, cmp: &Comparator) {
        let n = self.heap.len();
        if !self.down(cmp, 0, n) {
            self.up(cmp, 0);
        }
    }

    /// Go's `up`.
    fn up(&mut self, cmp: &Comparator, mut j: usize) {
        while j > 0 {
            let i = (j - 1) / 2;
            if !self.less(cmp, self.heap[j], self.heap[i]) {
                break;
            }
            self.heap.swap(i, j);
            j = i;
        }
    }

    /// Go's `down`: reports whether the run at `i0` moved.
    fn down(&mut self, cmp: &Comparator, i0: usize, n: usize) -> bool {
        let mut i = i0;
        loop {
            let j1 = 2 * i + 1;
            if j1 >= n {
                break;
            }
            let mut j = j1;
            let j2 = j1 + 1;
            if j2 < n && self.less(cmp, self.heap[j2], self.heap[j1]) {
                j = j2;
            }
            if !self.less(cmp, self.heap[j], self.heap[i]) {
                break;
            }
            self.heap.swap(i, j);
            i = j;
        }
        i > i0
    }
}

impl Drop for MergeSort {
    /// Go's `Cleanup`.
    fn drop(&mut self) {
        self.writer = None;
        self.runs.clear();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Reads up to a chunk of values from a run, or `None` at its end.
fn read_chunk(r: &mut impl Read, types: &[Type], sctx: &TypeContext) -> Result<Option<Any>> {
    let mut b = DynamicValueBuilder::new();
    let (mut n, mut nbytes) = (0, 0);
    let mut body = Vec::new();
    while n < CHUNK_VALUES && nbytes < CHUNK_BYTES {
        let Some(id) = read_uvarint(r)? else {
            break;
        };
        let typ = usize::try_from(id)
            .ok()
            .and_then(|id| types.get(id))
            .ok_or_else(|| Error::new("sort spill: corrupt run file"))?;
        let len = read_uvarint(r)?.ok_or_else(|| Error::new("sort spill: truncated run file"))?;
        body.clear();
        r.take(len).read_to_end(&mut body).map_err(spill_err)?;
        if body.len() as u64 != len {
            return Err(Error::new("sort spill: truncated run file"));
        }
        b.write(typ, &body);
        n += 1;
        nbytes += body.len();
    }
    if n == 0 {
        return Ok(None);
    }
    Ok(Some(b.build(sctx)))
}

fn put_uvarint(b: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        b.push(v as u8 | 0x80);
        v >>= 7;
    }
    b.push(v as u8);
}

/// Reads a uvarint, or `None` at the end of `r`.
fn read_uvarint(r: &mut impl Read) -> Result<Option<u64>> {
    let (mut v, mut shift) = (0u64, 0);
    loop {
        let mut byte = [0u8];
        match r.read_exact(&mut byte) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof && shift == 0 => return Ok(None),
            Err(e) => return Err(spill_err(e)),
        }
        if shift > 63 {
            return Err(Error::new("sort spill: corrupt run file"));
        }
        v |= u64::from(byte[0] & 0x7f) << shift;
        if byte[0] < 0x80 {
            return Ok(Some(v));
        }
        shift += 7;
    }
}

fn spill_err(e: io::Error) -> Error {
    Error::new(format!("sort spill: {e}"))
}

/// Creates a new temporary directory (Go's `TempDir`, `os.MkdirTemp`).
fn temp_dir() -> Result<PathBuf> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir();
    loop {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let n = COUNT.fetch_add(1, AtomicOrdering::Relaxed);
        let dir = base.join(format!("{TEMP_PREFIX}{}-{n}-{nanos}", std::process::id()));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(spill_err(e)),
        }
    }
}

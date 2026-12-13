//! Batching the values of a JSON stream (Go's `sio/jsonio/stream.go`).
//!
//! Go reads batches in a goroutine so that parsing overlaps reading.  The
//! Rust reader is synchronous, so the stream reads each batch when the
//! reader asks for it.

use std::io::{self, Read};

use super::valreader::ValReader;

/// The raw bytes of a batch of values (Go's `vector.BytesTable` as the
/// stream uses it): value `i` is `bytes[offsets[i]..offsets[i+1]]`.
#[derive(Default)]
pub(crate) struct BytesTable {
    pub bytes: Vec<u8>,
    pub offsets: Vec<usize>,
}

impl BytesTable {
    fn new() -> BytesTable {
        BytesTable {
            bytes: Vec::new(),
            offsets: vec![0],
        }
    }

    pub fn len(&self) -> usize {
        self.offsets.len() - 1
    }

    pub fn get(&self, i: usize) -> &[u8] {
        &self.bytes[self.offsets[i]..self.offsets[i + 1]]
    }

    fn append(&mut self, b: &[u8]) {
        self.bytes.extend_from_slice(b);
        self.offsets.push(self.bytes.len());
    }
}

/// A batch of values read by [`Stream`].
pub(crate) struct Batch {
    pub table: BytesTable,
    /// The line number of the start of `table` (of the whitespace before
    /// its first value).  Go uses the line of the first value, which counts
    /// newlines before it only when they're in the read buffer.
    pub start: usize,
    /// The error that ended the batch, after the values in `table`.  (Go
    /// discards the batch's values with the error; see
    /// port/DIVERGENCES.md.)
    pub err: Option<io::Error>,
}

pub(crate) struct Stream<R> {
    r: ValReader<R>,
    input_cap: usize,
    byte_cap: usize,
    done: bool,
}

impl<R: Read> Stream<R> {
    pub fn new(r: R, input_cap: usize, byte_cap: usize) -> Stream<R> {
        Stream {
            r: ValReader::new(r),
            input_cap,
            byte_cap,
            done: false,
        }
    }

    /// Returns the next batch, or `None` at the end of the input.  After a
    /// batch with an error, the stream ends.
    pub fn next(&mut self) -> Option<Batch> {
        if self.done {
            return None;
        }
        let batch = read_batch(&mut self.r, self.input_cap, self.byte_cap);
        if !matches!(batch, Some(Batch { err: None, .. })) {
            self.done = true;
        }
        batch
    }
}

/// Reads values from `r` until the batch holds `input_cap` values or at
/// least `byte_cap` bytes, whichever comes first, or until an error.  A
/// batch always holds at least one value or an error so a value larger
/// than `byte_cap` is still read.
fn read_batch<R: Read>(r: &mut ValReader<R>, input_cap: usize, byte_cap: usize) -> Option<Batch> {
    let mut table = BytesTable::new();
    let start = r.position_line();
    let mut err = None;
    for _ in 0..input_cap {
        match r.next() {
            Ok(Some(b)) => table.append(b),
            Ok(None) => break,
            Err(e) => {
                err = Some(e);
                break;
            }
        }
        if table.bytes.len() >= byte_cap {
            break;
        }
    }
    if table.len() == 0 && err.is_none() {
        return None;
    }
    Some(Batch { table, start, err })
}

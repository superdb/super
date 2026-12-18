//! Batching the values of a JSON stream (Go's `sio/jsonio/stream.go`).
//!
//! Go reads batches in a goroutine so that parsing overlaps reading.  The
//! stream reads each batch when it's asked for one: the runtime's reader
//! asks on a thread of its own, as Go does, and [`super::Reader`] as it
//! reads.

use std::io::{self, Read};

use super::valreader::ValReader;

/// The raw bytes of a batch of values (Go's `vector.BytesTable` as the
/// stream uses it): value `i` is `bytes[offsets[i]..offsets[i+1]]`.
#[derive(Default)]
pub struct BytesTable {
    pub bytes: Vec<u8>,
    pub offsets: Vec<usize>,
}

impl BytesTable {
    /// A table with room for about `bytes` bytes of values.
    fn with_capacity(bytes: usize) -> BytesTable {
        BytesTable {
            bytes: Vec::with_capacity(bytes),
            offsets: vec![0],
        }
    }

    pub fn len(&self) -> usize {
        self.offsets.len() - 1
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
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
pub struct Batch {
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

/// The values of a JSON stream in batches (Go's `stream`).
pub struct Stream<R> {
    r: ValReader<R>,
    input_cap: usize,
    byte_cap: usize,
    done: bool,
    /// The size of the last batch, which the next is likely near.
    last_size: usize,
    /// Tables of batches that were used and given back (see
    /// [`Stream::recycle`]), for the next batches.
    spares: Vec<BytesTable>,
    /// A batch that [`Stream::next_buffered`] began but couldn't fill from
    /// the values read already, which the next batch continues.
    partial: Option<Batch>,
}

impl<R: Read> Stream<R> {
    /// A stream of batches of at most `input_cap` values or at least
    /// `byte_cap` bytes, whichever comes first.
    pub fn new(r: R, input_cap: usize, byte_cap: usize) -> Stream<R> {
        Stream {
            r: ValReader::new(r),
            input_cap,
            byte_cap,
            done: false,
            last_size: 0,
            spares: Vec::new(),
            partial: None,
        }
    }

    /// Gives back the table of a batch that was used, so a later batch
    /// reuses its memory.  A reader whose batches are used on other
    /// threads gives them back to the thread that reads, which saves
    /// allocating and freeing a buffer of up to the byte cap a batch:
    /// across threads, the allocator holds freed memory for a while, and
    /// that was much of the memory the reader used.
    pub fn recycle(&mut self, mut table: BytesTable) {
        if self.spares.len() < MAX_SPARES {
            table.bytes.clear();
            table.offsets.clear();
            table.offsets.push(0);
            self.spares.push(table);
        }
    }
}

/// The most tables [`Stream::recycle`] keeps.
const MAX_SPARES: usize = 8;

impl<R: Read> Stream<R> {
    /// Like [`next`](Iterator::next), but never waits for the input: it
    /// returns the next batch only if its values are read already, or
    /// else `None` (also at the end of the input).  The batches are the
    /// same as [`next`](Iterator::next)'s: a batch it can't fill, it
    /// keeps, and the next call continues.
    pub fn next_buffered(&mut self) -> Option<Batch> {
        self.next_batch(false)
    }

    fn next_batch(&mut self, may_fill: bool) -> Option<Batch> {
        if self.done {
            return None;
        }
        let batch = match self.partial.take() {
            Some(b) => b,
            None => {
                // Room for a little more than the last batch saves growing
                // the table (and copying it) as it fills.
                let cap =
                    (self.last_size + self.last_size / 8).min(self.byte_cap + self.byte_cap / 8);
                let table = match self.spares.pop() {
                    Some(mut t) => {
                        t.bytes.reserve(cap);
                        t
                    }
                    None => BytesTable::with_capacity(cap),
                };
                Batch {
                    table,
                    start: self.r.position_line(),
                    err: None,
                }
            }
        };
        let (batch, full) = read_batch(&mut self.r, self.input_cap, self.byte_cap, batch, may_fill);
        if !full && !may_fill && !self.r.at_end() {
            // The batch waits for more input.
            self.partial = Some(batch);
            return None;
        }
        // A batch that isn't full is the last, as is one with an error.
        if !full || batch.err.is_some() {
            self.done = true;
        }
        if batch.table.is_empty() && batch.err.is_none() {
            self.recycle(batch.table);
            return None;
        }
        self.last_size = batch.table.bytes.len();
        Some(batch)
    }
}

impl<R: Read> Iterator for Stream<R> {
    type Item = Batch;

    /// Returns the next batch, or `None` at the end of the input.  After a
    /// batch with an error, the stream ends.
    fn next(&mut self) -> Option<Batch> {
        self.next_batch(true)
    }
}

/// Reads values from `r` into `batch` until it holds `input_cap` values or
/// at least `byte_cap` bytes, whichever comes first, or until an error or
/// the end of the input.  A batch always holds at least one value or an
/// error so a value larger than `byte_cap` is still read.  Unless
/// `may_fill`, only values in `r`'s buffer are read.  Returns the batch
/// and whether it's full: whether it reached a cap or an error (and not
/// the end of the input or of the values read).
fn read_batch<R: Read>(
    r: &mut ValReader<R>,
    input_cap: usize,
    byte_cap: usize,
    mut batch: Batch,
    may_fill: bool,
) -> (Batch, bool) {
    let table = &mut batch.table;
    while table.len() < input_cap && (table.is_empty() || table.bytes.len() < byte_cap) {
        let next = if may_fill {
            r.next()
        } else {
            r.next_buffered()
        };
        match next {
            Ok(Some(b)) => table.append(b),
            Ok(None) => return (batch, false),
            Err(e) => {
                batch.err = Some(e);
                return (batch, true);
            }
        }
    }
    (batch, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads its input in chunks of varying sizes.
    struct Chunked(Vec<u8>, usize, u64);

    impl Read for Chunked {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.2 ^= self.2 << 13;
            self.2 ^= self.2 >> 7;
            self.2 ^= self.2 << 17;
            let n = (1 + self.2 as usize % 70_000)
                .min(buf.len())
                .min(self.0.len() - self.1);
            buf[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
            self.1 += n;
            Ok(n)
        }
    }

    // Batches have -inputcap values (but the last), whether they're read
    // with next or next_buffered, in any mix, on input that spans many
    // buffers: next_buffered keeps a batch it can't fill for the next call.
    #[test]
    fn batches_are_full_however_read() {
        let input: Vec<u8> = (0..60_000)
            .flat_map(|i| format!("{{\"a\":{i},\"s\":\"{}\"}}\n", "x".repeat(i % 97)).into_bytes())
            .collect();
        assert!(input.len() > 3 << 20);
        for cap in [1, 2, 3, 7, 100, 1000, 7000] {
            let mut want = None;
            for mix in 0..3u64 {
                let r = Chunked(input.clone(), 0, 0x9e37_79b9 + mix);
                let mut s = Stream::new(r, cap, 1 << 30);
                let mut batches = Vec::new();
                let mut values = Vec::new();
                let mut k = mix;
                loop {
                    k = k.wrapping_mul(6364136223846793005).wrapping_add(1);
                    // Mix 0 reads with next only.
                    let batch = if mix > 0 && k >> 62 != 0 {
                        match s.next_buffered() {
                            Some(b) => b,
                            None => continue,
                        }
                    } else {
                        match s.next() {
                            Some(b) => b,
                            None => break,
                        }
                    };
                    assert!(batch.err.is_none());
                    batches.push((batch.table.len(), batch.start));
                    for i in 0..batch.table.len() {
                        values.extend_from_slice(batch.table.get(i));
                    }
                }
                let (last, rest) = batches.split_last().expect("batches");
                assert!(
                    rest.iter().all(|&(n, _)| n == cap) && last.0 <= cap,
                    "cap {cap} mix {mix}: sizes {:?}",
                    batches
                        .iter()
                        .map(|b| b.0)
                        .filter(|&n| n != cap)
                        .collect::<Vec<_>>()
                );
                // The values are the input, but the newline at its end.
                assert!(
                    values == input[..input.len() - 1],
                    "cap {cap} mix {mix}: values differ"
                );
                match &want {
                    None => want = Some(batches),
                    Some(w) => assert!(*w == batches, "cap {cap} mix {mix}: batches differ"),
                }
            }
        }
    }
}

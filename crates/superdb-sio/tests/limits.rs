//! Readers on large inputs: they stream, so reading one value reads
//! little of an input and reading a whole input takes memory bounded by
//! its largest value, not its size; and their time grows no faster than
//! the input.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use superdb::Context;
use superdb_sio::anyio::{self, Input, ReaderOpts};
use superdb_testutil::cputime::thread_cpu_time;

/// An allocator that tracks the bytes this thread has allocated and not
/// freed, and the most it has had at once.
struct Tracking;

thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn grow(n: isize) {
    let live = LIVE.with(|l| {
        l.set(l.get() + n);
        l.get()
    });
    PEAK.with(|p| p.set(p.get().max(live)));
}

unsafe impl GlobalAlloc for Tracking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        grow(layout.size() as isize);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        grow(-(layout.size() as isize));
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        grow(new_size as isize - layout.size() as isize);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: Tracking = Tracking;

/// The most bytes this thread had allocated at once while running `f`,
/// beyond what it had before.
fn peak_bytes<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let base = LIVE.with(Cell::get);
    PEAK.with(|p| p.set(base));
    let t = f();
    (t, (PEAK.with(Cell::get) - base).max(0) as usize)
}

/// An input of `head` followed by `row` repeated `n` times, made as it's
/// read, which counts the bytes read from it.
struct Rows {
    head: Vec<u8>,
    row: Vec<u8>,
    n: u64,
    /// The bytes of the current piece (the head or a row) not yet read.
    pending: io::Cursor<Vec<u8>>,
    read: Arc<AtomicU64>,
}

impl Rows {
    fn new(head: &str, row: &str, n: u64) -> (Rows, Arc<AtomicU64>) {
        let read = Arc::new(AtomicU64::new(0));
        let rows = Rows {
            head: head.as_bytes().to_vec(),
            row: row.as_bytes().to_vec(),
            n,
            pending: io::Cursor::new(Vec::new()),
            read: read.clone(),
        };
        (rows, read)
    }
}

impl Read for Rows {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.pending.read(b)?;
            if n > 0 || b.is_empty() {
                self.read.fetch_add(n as u64, Ordering::Relaxed);
                return Ok(n);
            }
            if !self.head.is_empty() {
                self.pending = io::Cursor::new(std::mem::take(&mut self.head));
            } else if self.n > 0 {
                self.n -= 1;
                // Many rows at a time, so reading is quick.
                let k = self.n.min(1000);
                self.n -= k;
                self.pending = io::Cursor::new(self.row.repeat(k as usize + 1));
            } else {
                return Ok(0);
            }
        }
    }
}

/// A row of each format, and its header, if any, for the inputs here.
const FORMATS: &[(&str, &str, &str)] = &[
    ("csv", "a,b,c\n", "1,hello,\"x,y\"\n"),
    ("tsv", "a\tb\tc\n", "1\thello\tx y\n"),
    ("json", "", "{\"a\":1,\"b\":\"hello\",\"c\":[1,2]}\n"),
    ("sup", "", "{a:1,b:\"hello\",c:[1,2]}\n"),
    (
        "zeek",
        "#separator \\x09\n#fields\ta\tb\n#types\tint\tstring\n",
        "1\thello\n",
    ),
];

/// Reading the first value of a large input, with its format detected,
/// reads only the start of it.  (A query with `head 1` stops pulling
/// after its first batch.)
#[test]
fn first_value_reads_little() {
    for &(format, head, row) in FORMATS {
        // About 1 GiB.
        let (rows, read) = Rows::new(head, row, (1 << 30) / row.len() as u64);
        let sctx = Context::new();
        let mut r = anyio::new_reader(&sctx, Input::from_reader(rows), &ReaderOpts::default())
            .unwrap_or_else(|e| panic!("{format}: {e}"));
        assert!(r.read().unwrap().is_some(), "{format}");
        let n = read.load(Ordering::Relaxed);
        assert!(n < 2 << 20, "{format}: read {n} bytes for one value");
    }
}

/// The most memory reading all of an input of about `size` bytes
/// takes, as a stream or gzipped.
fn read_all_peak(head: &str, row: &str, size: u64, how: &str) -> usize {
    let n = size / row.len() as u64;
    let (rows, _) = Rows::new(head, row, n);
    let input = if how == "gzip" {
        Input::from_reader(gzipped(rows))
    } else {
        Input::from_reader(rows)
    };
    let (count, peak) = peak_bytes(|| {
        let sctx = Context::new();
        let input = anyio::gunzip(input).unwrap();
        let mut r = anyio::new_reader(&sctx, input, &ReaderOpts::default()).unwrap();
        let mut count = 0u64;
        while r.read().unwrap().is_some() {
            count += 1;
        }
        count
    });
    assert_eq!(count, n, "{how} {row:?}");
    peak
}

/// Reading a whole input takes memory that doesn't grow with it (the
/// JSON reader's batches of 10,240 values aside), whether it's a stream
/// or gzipped.
#[test]
fn memory_is_bounded() {
    for &(format, head, row) in FORMATS {
        for how in ["stream", "gzip"] {
            let small = read_all_peak(head, row, 4 << 20, how);
            let large = read_all_peak(head, row, 16 << 20, how);
            assert!(
                large < 16 << 20 && large < small + small / 2 + (1 << 20),
                "{format} {how}: peak of {small} bytes reading 4 MiB, {large} reading 16 MiB"
            );
        }
    }
}

/// The gzip of `r`, made as it's read (on another thread).
fn gzipped(mut r: impl Read + Send + 'static) -> impl Read + Send {
    let (mut rd, wr) = io::pipe().unwrap();
    std::thread::spawn(move || {
        let mut w = flate2::write::GzEncoder::new(wr, flate2::Compression::fast());
        let mut buf = vec![0; 64 << 10];
        loop {
            let n = r.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            if w.write_all(&buf[..n]).is_err() {
                return;
            }
        }
        let _ = w.finish();
    });
    let reader = std::iter::from_fn(move || {
        let mut buf = vec![0; 64 << 10];
        match rd.read(&mut buf) {
            Ok(0) | Err(_) => None,
            Ok(n) => {
                buf.truncate(n);
                Some(buf)
            }
        }
    });
    ChunkReader(reader.fuse(), io::Cursor::new(Vec::new()))
}

/// A reader of chunks of bytes.
struct ChunkReader<I>(I, io::Cursor<Vec<u8>>);

impl<I: Iterator<Item = Vec<u8>>> Read for ChunkReader<I> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.1.read(b)?;
            if n > 0 || b.is_empty() {
                return Ok(n);
            }
            match self.0.next() {
                Some(c) => self.1 = io::Cursor::new(c),
                None => return Ok(0),
            }
        }
    }
}

/// The CPU time to read a CSV whose second line is one field of `n` bytes,
/// at best of three tries.
fn time_long_field(n: usize) -> Duration {
    let data = format!("a\n{}\n", "x".repeat(n));
    (0..3)
        .map(|_| {
            let data = data.clone();
            let start = thread_cpu_time();
            let sctx = Context::new();
            let opts = ReaderOpts {
                format: "csv".into(),
                ..ReaderOpts::default()
            };
            let mut r = anyio::new_reader(&sctx, Input::from_bytes(data), &opts).unwrap();
            assert!(r.read().unwrap().is_some());
            thread_cpu_time() - start
        })
        .min()
        .unwrap()
}

/// A long CSV field takes time in proportion to its length, and not
/// much.  (Each read of the CSV preprocessor once moved what was left of
/// a field to the front of its buffer, which is quadratic in the field's
/// length.)
#[test]
fn long_csv_field_scales() {
    let small = time_long_field(1 << 20);
    let large = time_long_field(8 << 20);
    // Linear is 8 times; quadratic is 64.
    assert!(
        large <= small * 24 + Duration::from_millis(50),
        "1 MiB field: {small:?}, 8 MiB field: {large:?}"
    );
    // And the cost per byte is small: a 1 MiB field takes about 30 ms in
    // a debug build, where it took 2.4 s when each character's
    // printability check rebuilt a table and each failed number parse
    // built an error message.
    assert!(small < Duration::from_millis(400), "1 MiB field: {small:?}");
}

/// A value of 8 MiB at the start of a stream is detected, as Go's
/// detection, which replays up to about 10.4 MB of a stream, detects it.
#[test]
fn large_first_value_on_a_stream() {
    let s = "x".repeat(8 << 20);
    for (format, data) in [
        ("json", format!("\"{s}\"\n")),
        ("sup", format!("\"{s}\"::string\n")),
    ] {
        let sctx = Context::new();
        let input = Input::from_reader(io::Cursor::new(data.into_bytes()));
        let mut r = anyio::new_reader(&sctx, input, &ReaderOpts::default())
            .unwrap_or_else(|e| panic!("{format}: {e}"));
        assert!(r.read().unwrap().is_some(), "{format}");
    }
}

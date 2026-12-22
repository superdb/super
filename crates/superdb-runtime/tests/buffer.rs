//! An input read into memory (`exec::Buffer`, which `super -static`
//! reads standard input into) is read without copying it as it grows,
//! and reads back as it was read.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::{Read, Seek, SeekFrom};

use superdb_runtime::exec::Buffer;

/// An allocator that counts the bytes this thread has allocated, which
/// includes what reallocations move (mimalloc keeps what they free
/// resident for a while).
struct Counting;

thread_local! {
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
}

fn count(n: usize) {
    ALLOCATED.with(|a| a.set(a.get() + n));
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// A stream of `n` bytes that can't say how long it is, as a pipe can't.
fn stream(n: usize) -> impl Read {
    std::io::repeat(7).take(n as u64)
}

/// Reading 64 MiB allocates little more than 64 MiB, where reading it
/// into a growing `Vec` allocates about twice that.
#[test]
fn reads_without_regrowing() {
    let n = 64 << 20;
    let r = stream(n);
    let before = ALLOCATED.with(Cell::get);
    let b = Buffer::read_from(r).unwrap();
    let allocated = ALLOCATED.with(Cell::get) - before;
    assert_eq!(b.len(), n as u64);
    assert!(
        allocated < n + (2 << 20),
        "{allocated} bytes allocated to read {n}"
    );
}

/// The bytes read back as they were read, across chunks and after
/// seeks, as a `Cursor` reads them.
#[test]
fn reads_and_seeks_as_a_cursor() {
    for n in [0, 1, (1 << 20) - 1, 1 << 20, (1 << 20) + 1, (3 << 20) + 5] {
        let want: Vec<u8> = (0..n).map(|i: usize| (i * 7 + i / 251) as u8).collect();
        let b = Buffer::read_from(&want[..]).unwrap();
        assert_eq!(b.len(), n as u64);
        assert_eq!(b.is_empty(), n == 0);
        assert!(b.starts_with(&want[..n.min(3)]));
        assert_eq!(
            b.starts_with(&[1, 2, 3, 4]),
            want.starts_with(&[1, 2, 3, 4])
        );

        let mut got = Vec::new();
        b.reader().read_to_end(&mut got).unwrap();
        assert!(got == want, "{n} bytes read back");

        let mut r = b.reader();
        let mut c = std::io::Cursor::new(&want);
        for from in [
            SeekFrom::Start((n / 2) as u64),
            SeekFrom::Current(-1),
            SeekFrom::End(-3),
            SeekFrom::Start(n as u64 + 10),
            SeekFrom::Current(-((n as i64) + 20)),
            SeekFrom::End(0),
            SeekFrom::Start(0),
        ] {
            let pos = r.seek(from).map_err(|e| e.to_string());
            let want_pos = c.seek(from).map_err(|e| e.to_string());
            assert_eq!(pos, want_pos, "{n} bytes: seek {from:?}");
            if pos.is_ok() {
                let (mut got, mut wanted) = (Vec::new(), Vec::new());
                (&mut r).take(5).read_to_end(&mut got).unwrap();
                (&mut c).take(5).read_to_end(&mut wanted).unwrap();
                assert_eq!(got, wanted, "{n} bytes: after seek {from:?}");
            }
        }
    }
}

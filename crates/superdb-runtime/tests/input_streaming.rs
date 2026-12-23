//! The runtime reads an input a batch at a time as a query pulls it, so
//! pulling one batch of a large file reads little of it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::Write;

use superdb_runtime::exec::Environment;
use superdb_runtime::vio::Puller;

/// An allocator that tracks the most bytes this thread has had
/// allocated at once.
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

/// Opening a 64 MiB CSV file and pulling its first batch takes a small
/// part of that in memory, with the format given or detected.
#[test]
fn first_batch_of_a_large_file() {
    let path = std::env::temp_dir().join(format!(
        "superdb-input-streaming-{}.csv",
        std::process::id()
    ));
    {
        let mut f = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
        f.write_all(b"a,b,c\n").unwrap();
        let row = b"1,hello,\"x,y\"\n";
        for _ in 0..(64 << 20) / row.len() {
            f.write_all(row).unwrap();
        }
    }
    let env = Environment::new();
    let path_str = path.to_str().unwrap();
    for format in ["csv", "auto"] {
        let base = LIVE.with(Cell::get);
        PEAK.with(|p| p.set(base));
        let rctx = superdb_runtime::Context::new(superdb::Context::new());
        let mut p = env.open(&rctx, path_str, format, "").unwrap();
        assert!(p.pull(false).unwrap().is_some());
        let peak = PEAK.with(Cell::get) - base;
        p.pull(true).unwrap();
        assert!(
            peak < 4 << 20,
            "{format}: peak of {peak} bytes for one batch"
        );
    }
    std::fs::remove_file(&path).unwrap();
}

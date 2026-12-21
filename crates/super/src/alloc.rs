//! The global allocator and its settings.
//!
//! `super` uses mimalloc rather than the system allocator: query output
//! is made of many small values (records of strings, say), and glibc's
//! malloc and free took half the time to make and write them (as
//! crates/super/tests/output_bench.rs measures).  It runs with the
//! settings it ships with: port/notes/memory.md has the measurements of
//! the others tried, none of which saved memory without costing more
//! than 3% in time somewhere.
//!
//! Features for measurement (`cargo xtask bench`, port/notes/memory.md):
//! - `heap-stats` wraps the allocator in a counter of live bytes, and at
//!   exit writes the peak to the file `$SUPER_HEAP_STATS` names.
//! - `alloc-no-thp` turns off transparent huge pages ([`init`]), the
//!   setting that saves the most memory (see its notes below).
//! - `alloc-system` and `alloc-jemalloc` use those allocators instead
//!   (jemalloc with a background thread purging and 100 ms decay).

#[cfg(feature = "alloc-system")]
use std::alloc::System;

#[cfg(not(any(feature = "alloc-system", feature = "alloc-jemalloc")))]
type Inner = mimalloc::MiMalloc;
#[cfg(not(any(feature = "alloc-system", feature = "alloc-jemalloc")))]
const INNER: Inner = mimalloc::MiMalloc;
#[cfg(feature = "alloc-jemalloc")]
type Inner = tikv_jemallocator::Jemalloc;
#[cfg(feature = "alloc-jemalloc")]
const INNER: Inner = tikv_jemallocator::Jemalloc;
#[cfg(feature = "alloc-system")]
type Inner = System;
#[cfg(feature = "alloc-system")]
const INNER: Inner = System;

#[cfg(not(feature = "heap-stats"))]
#[global_allocator]
static GLOBAL: Inner = INNER;

#[cfg(feature = "heap-stats")]
#[global_allocator]
static GLOBAL: Counting<Inner> = Counting::new(INNER);

/// Sets the allocator's options.  Call it first thing in main, before
/// any other thread starts.
pub fn init() {
    #[cfg(all(
        feature = "alloc-no-thp",
        not(any(feature = "alloc-system", feature = "alloc-jemalloc"))
    ))]
    mimalloc_options::set();
    #[cfg(feature = "heap-stats")]
    heap_stats::register();
}

/// mimalloc's options, set in code so users need no environment
/// variables.  mimalloc v3 (libmimalloc-sys's default) numbers its
/// options as in its mimalloc.h; libmimalloc-sys names only v2's.
#[cfg(all(
    feature = "alloc-no-thp",
    not(any(feature = "alloc-system", feature = "alloc-jemalloc"))
))]
mod mimalloc_options {
    use libmimalloc_sys::{mi_option_set, mi_option_t};

    // From mimalloc v3's `mi_option_e`.
    #[cfg(test)]
    const PURGE_DELAY: mi_option_t = 15;
    const ALLOW_THP: mi_option_t = 43;

    /// The options set, and their values.
    ///
    /// - No transparent huge pages.  mimalloc asks for them on its arenas
    ///   (madvise MADV_HUGEPAGE), and where the kernel grants them on
    ///   request (`/sys/kernel/mm/transparent_hugepage/enabled` of
    ///   `madvise`, as Ubuntu ships, or `always`), memory is resident in
    ///   2 MiB units: Parquet's decode threads, whose buffers another
    ///   thread frees, peak at up to 7 times the live heap, and small
    ///   queries at 2 to 4 times what they do without.  But a query that
    ///   fills a large heap quickly takes a page fault per 4 KiB instead
    ///   of per 2 MiB: `count() by v` over 5M values is 40% slower.  So
    ///   it's off by default.  Linux only; no effect elsewhere.
    pub(super) const SETTINGS: &[(mi_option_t, i64)] = &[(ALLOW_THP, 0)];

    pub fn set() {
        for &(opt, val) in SETTINGS {
            // SAFETY: mi_option_set only stores the value, and it's
            // called before any other thread starts.
            unsafe { mi_option_set(opt, val as _) };
        }
        // mimalloc reads allow_thp when it starts, before main, to make
        // this call itself (and advises its first arena for huge pages
        // before that).  Setting the option here stops further advice;
        // this stops the kernel giving the process huge pages at all,
        // already advised ranges included.  Children inherit it.
        #[cfg(target_os = "linux")]
        // SAFETY: PR_SET_THP_DISABLE takes integer arguments only.
        unsafe {
            libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use libmimalloc_sys::mi_option_get;

        /// The option numbers are v3's (whose defaults are purge_delay
        /// 1000 ms and allow_thp 1, where v2's options 15 and 43 are
        /// use_numa_nodes and out of range), and set() sets them.  It
        /// fails if MIMALLOC_ALLOW_THP or MIMALLOC_PURGE_DELAY is set.
        #[test]
        fn sets_v3_options() {
            unsafe {
                assert_eq!(libmimalloc_sys::mi_version() / 10000, 3);
                assert_eq!(mi_option_get(PURGE_DELAY), 1000);
                assert_eq!(mi_option_get(ALLOW_THP), 1);
            }
            set();
            for &(opt, val) in SETTINGS {
                assert_eq!(unsafe { mi_option_get(opt) } as i64, val, "option {opt}");
            }
            assert_eq!(unsafe { mi_option_get(ALLOW_THP) }, 0);
            #[cfg(target_os = "linux")]
            assert_eq!(
                unsafe { libc::prctl(libc::PR_GET_THP_DISABLE, 0, 0, 0, 0) },
                1
            );
        }
    }
}

#[cfg(feature = "heap-stats")]
use counting::Counting;

#[cfg(feature = "heap-stats")]
mod counting {
    use std::alloc::{GlobalAlloc, Layout};
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering::Relaxed;

    /// A global allocator that counts live bytes and keeps their peak.
    pub struct Counting<A> {
        inner: A,
    }

    static LIVE: AtomicUsize = AtomicUsize::new(0);
    pub static PEAK: AtomicUsize = AtomicUsize::new(0);

    impl<A> Counting<A> {
        pub const fn new(inner: A) -> Self {
            Counting { inner }
        }
    }

    fn grow(n: usize) {
        let live = LIVE.fetch_add(n, Relaxed) + n;
        if live > PEAK.load(Relaxed) {
            PEAK.fetch_max(live, Relaxed);
        }
    }

    fn shrink(n: usize) {
        LIVE.fetch_sub(n, Relaxed);
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The test binary's allocator is the counter: a block counts
        /// while it's live and its size stays in the peak.
        #[test]
        fn counts_live_bytes_and_peak() {
            const N: usize = 64 << 20;
            let before = LIVE.load(Relaxed);
            let mut v = vec![0u8; N];
            v[N - 1] = 1;
            assert!(LIVE.load(Relaxed) >= before + N);
            assert!(PEAK.load(Relaxed) >= before + N);
            v.resize(2 * N, 0);
            assert!(PEAK.load(Relaxed) >= before + 2 * N);
            drop(v);
            // Other tests may allocate meanwhile, but not 64 MiB.
            assert!(LIVE.load(Relaxed) < before + N);
        }
    }

    // SAFETY: every call goes to the inner allocator unchanged; the counts
    // are only bookkeeping.
    unsafe impl<A: GlobalAlloc> GlobalAlloc for Counting<A> {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let p = unsafe { self.inner.alloc(layout) };
            if !p.is_null() {
                grow(layout.size());
            }
            p
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let p = unsafe { self.inner.alloc_zeroed(layout) };
            if !p.is_null() {
                grow(layout.size());
            }
            p
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { self.inner.dealloc(ptr, layout) };
            shrink(layout.size());
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let p = unsafe { self.inner.realloc(ptr, layout, new_size) };
            if !p.is_null() {
                if new_size > layout.size() {
                    grow(new_size - layout.size());
                } else {
                    shrink(layout.size() - new_size);
                }
            }
            p
        }
    }
}

#[cfg(feature = "heap-stats")]
mod heap_stats {
    use std::sync::atomic::Ordering::Relaxed;

    /// Writes the peak at exit, however the process exits (main's return
    /// or std::process::exit both run atexit handlers).
    pub fn register() {
        // SAFETY: report is an extern "C" fn with no arguments.
        unsafe {
            libc::atexit(report);
        }
    }

    extern "C" fn report() {
        let Some(path) = std::env::var_os("SUPER_HEAP_STATS") else {
            return;
        };
        let line = format!("peak_live_bytes {}\n", super::counting::PEAK.load(Relaxed));
        let _ = std::fs::write(path, line);
    }
}

/// jemalloc's settings, read by jemalloc at its first allocation: a
/// background thread purges, and dirty and muzzy pages decay in 100 ms.
#[cfg(feature = "alloc-jemalloc")]
#[allow(non_upper_case_globals)]
#[unsafe(export_name = "_rjem_malloc_conf")]
pub static malloc_conf: &[u8] = b"background_thread:true,dirty_decay_ms:100,muzzy_decay_ms:100\0";

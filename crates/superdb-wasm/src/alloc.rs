//! The module's allocator: the system allocator, which remembers the size
//! of the last allocation that failed, so that when the module traps after
//! running out of memory (an allocation that fails aborts), the JavaScript
//! that restarts it can say so (see js/restart.js).  An allocation that
//! fails and is handled (`try_reserve`) is forgotten with
//! [`forget_failure`].

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use wasm_bindgen::prelude::*;

/// How many more bytes the last allocation that failed needed, or 0.
static FAILED: AtomicUsize = AtomicUsize::new(0);

struct Alloc;

#[global_allocator]
static ALLOC: Alloc = Alloc;

fn note(p: *mut u8, size: usize) -> *mut u8 {
    if p.is_null() {
        FAILED.store(size.max(1), Ordering::Relaxed);
    }
    p
}

unsafe impl GlobalAlloc for Alloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(unsafe { System.alloc(layout) }, layout.size())
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note(unsafe { System.alloc_zeroed(layout) }, layout.size())
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        note(p, new_size.saturating_sub(layout.size()))
    }
}

/// Forgets an allocation that failed and was handled.
pub fn forget_failure() {
    FAILED.store(0, Ordering::Relaxed);
}

/// How many more bytes the last allocation that failed since the last
/// call needed, or 0.
/// (Not part of the API: js/restart.js calls it after a trap.)
#[doc(hidden)]
#[wasm_bindgen(js_name = allocFailed)]
pub fn alloc_failed() -> f64 {
    FAILED.swap(0, Ordering::Relaxed) as f64
}

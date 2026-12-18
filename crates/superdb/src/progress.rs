//! How much a query has scanned (Go's `vector/vio/progress.go`).
//!
//! A query's scans share one [`Meter`], which they add to as they read,
//! from any thread, and which [`Meter::progress`] reads as a
//! [`Progress`].  The BSUP reader counts the frames it reads and skips,
//! and a column frame linked to a meter (see
//! [`ColFrame::link_progress`](crate::bsup::ColFrame::link_progress))
//! counts the bytes its loader reads of its data and typedefs sections.

use std::sync::atomic::{AtomicI64, Ordering};

/// How much a query has scanned (Go's `vio.Progress`).  `super -stats`
/// prints it, in this order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    /// The sizes of the frames read.
    pub bytes_scanned: i64,
    /// The values the frames read passed on.
    pub values_scanned: i64,
    /// The frames read.
    pub frames_scanned: i64,
    /// The column frames skipped by the search filter.
    pub frames_skipped_search_filter: i64,
    /// The frames skipped by the meta filter.
    pub frames_skipped_meta_filter: i64,
    /// The frames none of whose values passed the data filter.
    pub frames_skipped_data_filter: i64,
    /// The values that didn't pass the data filter.
    pub values_skipped_data_filter: i64,
    /// The bytes of column frames' vector typedefs and locators read.
    pub meta_bytes_loaded: i64,
    /// The bytes of column frames' data sections read.
    pub data_bytes_loaded: i64,
    /// The bytes of frames' typedefs sections read.
    pub type_bytes_loaded: i64,
}

impl Progress {
    /// Go's `Progress.Add` on a copy: adds the counts of `p` to these.
    pub fn add(&mut self, p: &Progress) {
        self.bytes_scanned += p.bytes_scanned;
        self.values_scanned += p.values_scanned;
        self.frames_scanned += p.frames_scanned;
        self.frames_skipped_search_filter += p.frames_skipped_search_filter;
        self.frames_skipped_meta_filter += p.frames_skipped_meta_filter;
        self.frames_skipped_data_filter += p.frames_skipped_data_filter;
        self.values_skipped_data_filter += p.values_skipped_data_filter;
        self.meta_bytes_loaded += p.meta_bytes_loaded;
        self.data_bytes_loaded += p.data_bytes_loaded;
        self.type_bytes_loaded += p.type_bytes_loaded;
    }

    /// The counts with their names, in the order Go marshals them.
    pub fn fields(&self) -> [(&'static str, i64); 10] {
        [
            ("bytes_scanned", self.bytes_scanned),
            ("values_scanned", self.values_scanned),
            ("frames_scanned", self.frames_scanned),
            (
                "frames_skipped_search_filter",
                self.frames_skipped_search_filter,
            ),
            (
                "frames_skipped_meta_filter",
                self.frames_skipped_meta_filter,
            ),
            (
                "frames_skipped_data_filter",
                self.frames_skipped_data_filter,
            ),
            (
                "values_skipped_data_filter",
                self.values_skipped_data_filter,
            ),
            ("meta_bytes_loaded", self.meta_bytes_loaded),
            ("data_bytes_loaded", self.data_bytes_loaded),
            ("type_bytes_loaded", self.type_bytes_loaded),
        ]
    }
}

/// The counts of a [`Progress`] that scans add to as they run (Go's
/// `*vio.Progress`, whose fields are updated atomically).
#[derive(Debug, Default)]
pub struct Meter {
    /// The sizes of the frames read.
    pub bytes_scanned: AtomicI64,
    /// The values the frames read passed on.
    pub values_scanned: AtomicI64,
    /// The frames read.
    pub frames_scanned: AtomicI64,
    /// The column frames skipped by the search filter.
    pub frames_skipped_search_filter: AtomicI64,
    /// The frames skipped by the meta filter.
    pub frames_skipped_meta_filter: AtomicI64,
    /// The frames none of whose values passed the data filter.
    pub frames_skipped_data_filter: AtomicI64,
    /// The values that didn't pass the data filter.
    pub values_skipped_data_filter: AtomicI64,
    /// The bytes of column frames' vector typedefs and locators read.
    pub meta_bytes_loaded: AtomicI64,
    /// The bytes of column frames' data sections read.
    pub data_bytes_loaded: AtomicI64,
    /// The bytes of frames' typedefs sections read.
    pub type_bytes_loaded: AtomicI64,
}

/// Adds `n` to the count `c`.
pub fn bump(c: &AtomicI64, n: i64) {
    c.fetch_add(n, Ordering::Relaxed);
}

impl Meter {
    /// Go's `Progress.Add`.
    pub fn add(&self, p: &Progress) {
        bump(&self.bytes_scanned, p.bytes_scanned);
        bump(&self.values_scanned, p.values_scanned);
        bump(&self.frames_scanned, p.frames_scanned);
        bump(
            &self.frames_skipped_search_filter,
            p.frames_skipped_search_filter,
        );
        bump(
            &self.frames_skipped_meta_filter,
            p.frames_skipped_meta_filter,
        );
        bump(
            &self.frames_skipped_data_filter,
            p.frames_skipped_data_filter,
        );
        bump(
            &self.values_skipped_data_filter,
            p.values_skipped_data_filter,
        );
        bump(&self.meta_bytes_loaded, p.meta_bytes_loaded);
        bump(&self.data_bytes_loaded, p.data_bytes_loaded);
        bump(&self.type_bytes_loaded, p.type_bytes_loaded);
    }

    /// Go's `Progress.Copy`: the counts so far.
    pub fn progress(&self) -> Progress {
        let load = |c: &AtomicI64| c.load(Ordering::Relaxed);
        Progress {
            bytes_scanned: load(&self.bytes_scanned),
            values_scanned: load(&self.values_scanned),
            frames_scanned: load(&self.frames_scanned),
            frames_skipped_search_filter: load(&self.frames_skipped_search_filter),
            frames_skipped_meta_filter: load(&self.frames_skipped_meta_filter),
            frames_skipped_data_filter: load(&self.frames_skipped_data_filter),
            values_skipped_data_filter: load(&self.values_skipped_data_filter),
            meta_bytes_loaded: load(&self.meta_bytes_loaded),
            data_bytes_loaded: load(&self.data_bytes_loaded),
            type_bytes_loaded: load(&self.type_bytes_loaded),
        }
    }
}

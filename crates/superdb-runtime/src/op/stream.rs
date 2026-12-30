//! [`StreamCount`], the number of the stream a flowgraph is on.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// The number of the stream that a query's flowgraph, or the body of a
/// subquery, is on.  A query has just one stream, but a subquery's body
/// has one for each value the subquery evaluates, and the subquery
/// advances the count at the start of each.
///
/// The count tells the routes of a fork or switch what a done is for.
/// Operators pass done to their parents without knowing whether a parent's
/// stream has already ended, so a route that gets done after the end of a
/// stream can't otherwise tell one that ends that stream again (e.g., from
/// a join whose parent is at EOS) from one that skips the next stream
/// (e.g., from `head 0`).
///
/// This works because nothing between two streams is pulled: when a body
/// ends a stream, the threads in it are waiting for the next one to start.
#[derive(Clone)]
pub struct StreamCount(Arc<AtomicU64>);

impl Default for StreamCount {
    fn default() -> StreamCount {
        StreamCount::new()
    }
}

impl StreamCount {
    /// Returns a count at the first stream, which is number 1.
    pub fn new() -> StreamCount {
        StreamCount(Arc::new(AtomicU64::new(1)))
    }

    /// Starts the next stream.
    pub(crate) fn advance(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn get(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

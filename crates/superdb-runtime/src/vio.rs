//! The operator protocol (Go's `vector/vio`).

use std::collections::VecDeque;

use superdb_vector::{Any, unlabel};

use crate::error::Result;

/// A source of vectors: a runtime operator or a reader (Go's
/// `vio.Puller`).
///
/// `pull(false)` returns the next vector or `None` at end of stream
/// (EOS).  `pull(true)` tells the puller to stop early: it returns EOS
/// and passes `done` upstream.  EOS isn't final.  After EOS, whether
/// natural or from `done`, an operator that processes pulled data answers
/// the next pull as if it were starting over, which is how a subquery
/// reuses one pipeline for several streams.  A source of data (e.g., a
/// scan) keeps returning EOS once it has.
///
/// Pullers are `Send` so that a thread can drive them where Go drives
/// one from a goroutine.
pub trait Puller: Send {
    /// Returns the next vector, `None` at end of stream, or an error.
    fn pull(&mut self, done: bool) -> Result<Option<Any>>;

    /// Does one step of a leaf that the mux pumps, and returns whether
    /// there may be more.  Single-threaded, the mux calls this rather than
    /// `pull`, which for an output operator returns only at end of stream.
    #[cfg(feature = "single-thread")]
    fn pump(&mut self) -> Result<bool> {
        Ok(self.pull(false)?.is_some())
    }
}

impl<P: Puller + ?Sized> Puller for Box<P> {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        (**self).pull(done)
    }

    #[cfg(feature = "single-thread")]
    fn pump(&mut self) -> Result<bool> {
        (**self).pump()
    }
}

/// A boxed puller, as operators hold their parents.
pub type BoxPuller = Box<dyn Puller>;

/// A puller of a fixed list of vectors (Go's `vio.NewPuller`).  Once it
/// has returned them all, it returns EOS.
pub struct VecPuller {
    vecs: VecDeque<Any>,
}

impl VecPuller {
    /// Returns a puller of `vecs`.
    pub fn new(vecs: Vec<Any>) -> VecPuller {
        VecPuller { vecs: vecs.into() }
    }
}

impl Puller for VecPuller {
    // Like Go's, it ignores done.
    fn pull(&mut self, _done: bool) -> Result<Option<Any>> {
        Ok(self.vecs.pop_front())
    }
}

/// A sink of vectors (Go's `vio.Pusher`), e.g., an output writer.
pub trait Pusher {
    /// Writes `vec`.
    fn push(&mut self, vec: &Any) -> Result<()>;
}

/// Pulls `src` until EOS and pushes each vector to `dst`, skipping
/// control vectors and the end-of-channel markers of labeled vectors and
/// unlabeling the others (Go's `vio.Copy`).
pub fn copy(dst: &mut dyn Pusher, src: &mut dyn Puller) -> Result<()> {
    loop {
        let Some(vec) = src.pull(false)? else {
            return Ok(());
        };
        if matches!(vec, Any::Control(_)) {
            continue;
        }
        let (vec, _) = unlabel(&vec);
        if let Some(vec) = vec {
            dst.push(vec)?;
        }
    }
}

/// One path's handle on a parent shared by the paths of a scatter, which
/// take turns pulling it (Go shares the `vio.Puller` itself, which its
/// parent locks, as the slicer does).  A path's done isn't passed to the
/// parent, which the other paths still pull, until every path has sent
/// done (Go's slicer ignores done).
pub struct SharedPuller {
    shared: std::sync::Arc<std::sync::Mutex<Shared>>,
    done: bool,
}

struct Shared {
    parent: BoxPuller,
    paths: usize,
    /// The number of paths that have sent done since they last pulled.
    done: usize,
}

impl SharedPuller {
    /// Shares `p` among `paths` paths, returning a handle for each.
    pub fn new(p: BoxPuller, paths: usize) -> Vec<SharedPuller> {
        let shared = std::sync::Arc::new(std::sync::Mutex::new(Shared {
            parent: p,
            paths,
            done: 0,
        }));
        (0..paths)
            .map(|_| SharedPuller {
                shared: shared.clone(),
                done: false,
            })
            .collect()
    }
}

impl Puller for SharedPuller {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if !done {
            if self.done {
                self.done = false;
                s.done -= 1;
            }
            return s.parent.pull(false);
        }
        if !self.done {
            self.done = true;
            s.done += 1;
            if s.done == s.paths {
                return s.parent.pull(true);
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A parent that, like a slicer, stops at done.
    struct Stops(VecDeque<Any>);

    impl Puller for Stops {
        fn pull(&mut self, done: bool) -> Result<Option<Any>> {
            if done {
                self.0.clear();
                return Ok(None);
            }
            Ok(self.0.pop_front())
        }
    }

    fn vec(n: i64) -> Any {
        superdb_vector::from_values(&superdb::Context::new(), &[superdb::Value::Int64(n)]).unwrap()
    }

    /// One path's done leaves the shared parent to the other paths; it
    /// reaches the parent when every path has sent done.
    #[test]
    fn shared_puller_done_waits_for_every_path() {
        let parent = Stops((1..=4).map(vec).collect());
        let mut paths = SharedPuller::new(Box::new(parent), 2);
        let mut b = paths.pop().unwrap();
        let mut a = paths.pop().unwrap();
        assert!(a.pull(false).unwrap().is_some());
        assert!(a.pull(true).unwrap().is_none());
        assert!(a.pull(true).unwrap().is_none());
        assert!(b.pull(false).unwrap().is_some());
        assert!(b.pull(false).unwrap().is_some());
        assert!(b.pull(true).unwrap().is_none());
        // Both have sent done, so the parent has stopped.
        assert!(a.pull(false).unwrap().is_none());
    }
}

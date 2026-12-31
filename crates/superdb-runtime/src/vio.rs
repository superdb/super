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
/// An operator that stops pulling a parent before EOS, even because of an
/// error, must pass it `done`, or a fork or switch upstream may wait for it
/// forever.  An operator pulled with `done` before its first pull of a
/// stream must pass it on too, to skip that stream.  If it can't tell which
/// stream the `done` is for, it passes it on, since the branches of a fork
/// or switch ignore `done` for a stream that has already ended.  What drives a pipeline through several streams must
/// count them (see [`StreamCount`](crate::op::StreamCount)) if it has a fork
/// or switch, whose branches return EOS until the count advances.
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
/// done (Go's slicer ignores done).  End of stream goes to every path that
/// hasn't sent done: it isn't final, so a path that pulled the parent again
/// for its own would start the parent's next stream.
pub struct SharedPuller {
    shared: std::sync::Arc<std::sync::Mutex<Shared>>,
    path: usize,
}

struct Shared {
    parent: BoxPuller,
    /// Each path's place in the parent's current stream.
    paths: Vec<PathState>,
}

#[derive(Clone, Copy, PartialEq)]
enum PathState {
    /// The path may pull the current stream.
    Open,
    /// The path has sent done since it last pulled.
    Done,
    /// The stream ended on another path's pull, and this path hasn't been
    /// told.
    Ended,
}

impl SharedPuller {
    /// Shares `p` among `paths` paths, returning a handle for each.
    pub fn new(p: BoxPuller, paths: usize) -> Vec<SharedPuller> {
        let shared = std::sync::Arc::new(std::sync::Mutex::new(Shared {
            parent: p,
            paths: vec![PathState::Open; paths],
        }));
        (0..paths)
            .map(|path| SharedPuller {
                shared: shared.clone(),
                path,
            })
            .collect()
    }
}

impl Puller for SharedPuller {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if s.paths[self.path] == PathState::Ended {
            s.paths[self.path] = PathState::Open;
            return Ok(None);
        }
        if done {
            s.paths[self.path] = PathState::Done;
            if s.paths.iter().any(|&p| p != PathState::Done) {
                return Ok(None);
            }
            // Every path is in the parent's next stream.
            s.paths.fill(PathState::Open);
            return s.parent.pull(true);
        }
        s.paths[self.path] = PathState::Open;
        let vec = s.parent.pull(false)?;
        if vec.is_none() {
            for (i, p) in s.paths.iter_mut().enumerate() {
                match *p {
                    PathState::Open if i != self.path => *p = PathState::Ended,
                    PathState::Done => *p = PathState::Open,
                    _ => {}
                }
            }
        }
        Ok(vec)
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

    /// A parent of several streams, each a list of vectors.
    struct Streams(VecDeque<VecDeque<Any>>);

    impl Puller for Streams {
        fn pull(&mut self, done: bool) -> Result<Option<Any>> {
            let vec = self.0.front_mut().expect("no more streams").pop_front();
            if done || vec.is_none() {
                self.0.pop_front();
                return Ok(None);
            }
            Ok(vec)
        }
    }

    /// Every path gets the end of each stream, and none pulls the parent's
    /// next stream for it.
    #[test]
    fn shared_puller_ends_each_stream_on_every_path() {
        let streams = [2, 0, 1].map(|n| (0..n).map(vec).collect());
        let mut paths = SharedPuller::new(Box::new(Streams(streams.into())), 3);
        for n in [2, 0, 1] {
            let mut got = 0;
            for p in &mut paths {
                while p.pull(false).unwrap().is_some() {
                    got += 1;
                }
            }
            assert_eq!(got, n);
        }
    }

    /// A path that sent done before the stream ended goes on to the next
    /// stream, while the others get the end of the first.
    #[test]
    fn shared_puller_done_then_end_of_stream() {
        let streams = [1, 1].map(|n| (0..n).map(vec).collect());
        let mut paths = SharedPuller::new(Box::new(Streams(streams.into())), 3);
        assert!(paths[0].pull(true).unwrap().is_none());
        assert!(paths[1].pull(false).unwrap().is_some());
        assert!(paths[1].pull(false).unwrap().is_none());
        assert!(paths[0].pull(false).unwrap().is_some());
        assert!(paths[2].pull(false).unwrap().is_none());
        assert!(paths[2].pull(false).unwrap().is_none());
    }
}

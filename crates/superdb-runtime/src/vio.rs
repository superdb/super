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
}

impl<P: Puller + ?Sized> Puller for Box<P> {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        (**self).pull(done)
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

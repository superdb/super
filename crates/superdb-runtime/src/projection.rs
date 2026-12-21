//! A puller of the projection of one BSUP column frame.
//!
//! Go source: `runtime/projection.go`.  Go's `NewProjection` wraps the
//! puller in a materializer for its sequence runtime; the vector runtime
//! uses [`Projection`] directly (Go's `NewVectorProjection`).

use superdb_vector::Any;
use superdb_vector::loader::FrameLoader;
use superdb_vector::projection::{self, Path};

use crate::error::Result;
use crate::vio::Puller;

/// Go's `Projection`: pulls the projection of a frame's values once.
pub struct Projection {
    loader: Option<FrameLoader>,
    projection: projection::Projection,
}

impl Projection {
    /// Go's `NewVectorProjection`: the projection of `loader`'s frame on
    /// `paths`, or all of it if `paths` is empty.
    pub fn new(loader: FrameLoader, paths: &[Path]) -> Projection {
        Projection {
            loader: Some(loader),
            projection: projection::Projection::new(paths),
        }
    }
}

impl Puller for Projection {
    fn pull(&mut self, _done: bool) -> Result<Option<Any>> {
        match self.loader.take() {
            Some(loader) => Ok(Some(loader.load(&self.projection)?)),
            None => Ok(None),
        }
    }
}

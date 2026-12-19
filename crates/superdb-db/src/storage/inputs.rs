//! Remote inputs of queries, read through a storage engine (Go's
//! `anyio.Open` of a URI with the engine's scheme).

use std::sync::Arc;

use superdb_runtime::exec::RemoteInputs;
use superdb_sio::anyio::Input;

use super::{Engine, SeekableReader, Uri, new_remote_engine};

/// Opens a query's remote inputs (`s3://...`) with a storage engine, for
/// the runtime's `Environment::remote`.
pub struct EngineInputs(pub Arc<dyn Engine>);

impl EngineInputs {
    /// Inputs read through Go's remote engine (HTTP, HTTPS and S3).
    pub fn remote() -> Arc<dyn RemoteInputs> {
        Arc::new(EngineInputs(Arc::new(new_remote_engine())))
    }
}

impl RemoteInputs for EngineInputs {
    fn open(&self, uri: &Uri) -> superdb_runtime::Result<Input> {
        let err = |e: crate::Error| superdb_runtime::Error::new(e.message().to_string());
        let r = self.0.get(uri).map_err(err)?;
        // An object read at offsets by many threads at once (S3's): BSUP's
        // decoding threads read it without taking turns.
        if let Some(r) = r.shared() {
            return Ok(Input::from_seekable(superdb::bsup::ReadAtReader::new(r)));
        }
        // A reader that can seek reads seekable formats in place (BSUP's
        // frames, Parquet); else the input is a stream.
        let mut r = SeekableReader::new(r).map_err(err)?;
        match std::io::Seek::seek(&mut r, std::io::SeekFrom::Start(0)) {
            Ok(_) => Ok(Input::from_seekable(r)),
            Err(_) => Ok(Input::from_reader(r)),
        }
    }
}

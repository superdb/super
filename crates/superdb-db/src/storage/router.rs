//! The engine that picks an engine by URI scheme (Go's `storage.Router`).

use std::collections::HashMap;
use std::sync::Arc;

use super::{Engine, FileSystem, Info, Reader, S3Engine, Scheme, StdioEngine, Uri, Writer};
use crate::error::{Error, Result};

/// An [`Engine`] that sends each call to the engine enabled for the URI's
/// scheme, and fails for a scheme that isn't enabled.
#[derive(Clone, Default)]
pub struct Router {
    engines: HashMap<Scheme, Arc<dyn Engine>>,
}

/// A router for the remote schemes: HTTP, HTTPS and S3 (Go's
/// `NewRemoteEngine`).
pub fn new_remote_engine() -> Router {
    let mut r = Router::new();
    r.enable(Scheme::Http);
    r.enable(Scheme::Https);
    r.enable(Scheme::S3);
    r
}

/// A router for local files and standard I/O as well as the remote
/// schemes (Go's `NewLocalEngine`).
pub fn new_local_engine() -> Router {
    let mut r = new_remote_engine();
    r.enable(Scheme::File);
    r.enable(Scheme::Stdio);
    r
}

impl Router {
    /// Returns a router with no scheme enabled (Go's `NewRouter`).
    pub fn new() -> Router {
        Router::default()
    }

    /// Enables `scheme` with its standard engine (Go's `Enable`).  The
    /// HTTP engine isn't ported yet: its schemes get an engine that fails
    /// every call as not yet supported.
    pub fn enable(&mut self, scheme: Scheme) {
        let engine: Arc<dyn Engine> = match scheme {
            Scheme::File => Arc::new(FileSystem::new()),
            Scheme::Stdio => Arc::new(StdioEngine::new()),
            Scheme::S3 => Arc::new(S3Engine::new()),
            Scheme::Http | Scheme::Https => Arc::new(Unported(scheme)),
        };
        self.set(scheme, engine);
    }

    /// Enables `scheme` with `engine`, e.g., a [`MockEngine`] in a test or
    /// the S3 engine.
    ///
    /// [`MockEngine`]: super::MockEngine
    pub fn set(&mut self, scheme: Scheme, engine: Arc<dyn Engine>) {
        self.engines.insert(scheme, engine);
    }

    fn lookup(&self, uri: &Uri) -> Result<&dyn Engine> {
        let scheme = Scheme::of(uri);
        match self.engines.get(&scheme) {
            Some(e) => Ok(e.as_ref()),
            // Go also has "unknown scheme", for schemes it doesn't know,
            // but a Uri has only the schemes Go knows.
            None => Err(Error::other(format!("scheme \"{scheme}\" not allowed"))),
        }
    }
}

impl Engine for Router {
    fn get(&self, uri: &Uri) -> Result<Box<dyn Reader>> {
        self.lookup(uri)?.get(uri)
    }

    fn get_all(&self, uri: &Uri) -> Result<Vec<u8>> {
        self.lookup(uri)?.get_all(uri)
    }

    fn get_replaced(&self, uri: &Uri) -> Result<Vec<u8>> {
        self.lookup(uri)?.get_replaced(uri)
    }

    fn put(&self, uri: &Uri) -> Result<Box<dyn Writer>> {
        self.lookup(uri)?.put(uri)
    }

    fn put_if_not_exists(&self, uri: &Uri, data: &[u8]) -> Result<()> {
        self.lookup(uri)?.put_if_not_exists(uri, data)
    }

    fn get_versioned(&self, uri: &Uri) -> Result<(Vec<u8>, super::Version)> {
        self.lookup(uri)?.get_versioned(uri)
    }

    fn replace_if(&self, uri: &Uri, data: &[u8], version: &super::Version) -> Result<()> {
        self.lookup(uri)?.replace_if(uri, data, version)
    }

    fn delete(&self, uri: &Uri) -> Result<()> {
        self.lookup(uri)?.delete(uri)
    }

    fn delete_by_prefix(&self, uri: &Uri) -> Result<()> {
        self.lookup(uri)?.delete_by_prefix(uri)
    }

    fn exists(&self, uri: &Uri) -> Result<bool> {
        self.lookup(uri)?.exists(uri)
    }

    fn size(&self, uri: &Uri) -> Result<u64> {
        self.lookup(uri)?.size(uri)
    }

    fn list(&self, uri: &Uri) -> Result<Vec<Info>> {
        self.lookup(uri)?.list(uri)
    }
}

/// The placeholder for an engine the port doesn't have yet.
struct Unported(Scheme);

impl Unported {
    fn err(&self) -> Error {
        Error::other(format!("{} storage is not yet supported", self.0))
    }
}

impl Engine for Unported {
    fn get(&self, _: &Uri) -> Result<Box<dyn Reader>> {
        Err(self.err())
    }

    fn put(&self, _: &Uri) -> Result<Box<dyn Writer>> {
        Err(self.err())
    }

    fn put_if_not_exists(&self, _: &Uri, _: &[u8]) -> Result<()> {
        Err(self.err())
    }

    fn delete(&self, _: &Uri) -> Result<()> {
        Err(self.err())
    }

    fn delete_by_prefix(&self, _: &Uri) -> Result<()> {
        Err(self.err())
    }

    fn exists(&self, _: &Uri) -> Result<bool> {
        Err(self.err())
    }

    fn size(&self, _: &Uri) -> Result<u64> {
        Err(self.err())
    }

    fn list(&self, _: &Uri) -> Result<Vec<Info>> {
        Err(self.err())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::MockEngine;

    #[test]
    fn routes_by_scheme() {
        let u = |s| Uri::parse(s).unwrap();
        let mut r = Router::new();
        assert_eq!(
            r.exists(&u("/x")).unwrap_err().to_string(),
            r#"scheme "file" not allowed"#
        );
        let mock = Arc::new(MockEngine::new());
        r.set(Scheme::S3, mock.clone());
        crate::storage::put(&r, &u("s3://b/k"), b"v").unwrap();
        assert_eq!(crate::storage::get(&*mock, &u("s3://b/k")).unwrap(), b"v");
        let local = new_local_engine();
        assert!(local.exists(&u("stdio:stdout")).unwrap());
        assert_eq!(
            local.get(&u("https://h/x")).err().unwrap().to_string(),
            "https storage is not yet supported"
        );
    }
}

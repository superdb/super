//! An engine that wraps another and injects faults, for tests.

use std::sync::Arc;

use super::{Engine, Info, Reader, Uri, Writer};
use crate::error::{Error, ErrorKind, Result};

type PutHook = dyn Fn(&dyn Engine, &Uri, &[u8]) -> Option<Result<()>> + Send + Sync;
type GetHook = dyn Fn(&dyn Engine, &Uri) -> Option<Error> + Send + Sync;
type WriteHook = dyn Fn(&Uri) -> Option<Error> + Send + Sync;
type ReplaceHook =
    dyn Fn(&dyn Engine, &Uri, &[u8], &super::Version) -> Option<Result<()>> + Send + Sync;

/// An engine that passes calls to `inner`, except the put-if-not-exists
/// calls its put hook answers, the gets its get hook fails and the
/// (plain) puts its write hook fails.
pub(crate) struct Faulty {
    inner: Arc<dyn Engine>,
    put: Box<PutHook>,
    get: Box<GetHook>,
    write: Box<WriteHook>,
    delete: Box<WriteHook>,
    replace: Box<ReplaceHook>,
    list: Box<WriteHook>,
}

impl Faulty {
    pub(crate) fn new(
        inner: Arc<dyn Engine>,
        put: impl Fn(&dyn Engine, &Uri, &[u8]) -> Option<Result<()>> + Send + Sync + 'static,
    ) -> Faulty {
        Faulty {
            inner,
            put: Box::new(put),
            get: Box::new(|_, _| None),
            write: Box::new(|_| None),
            delete: Box::new(|_| None),
            replace: Box::new(|_, _, _, _| None),
            list: Box::new(|_| None),
        }
    }

    /// An engine whose put-if-not-exists calls for URIs `lose` picks
    /// write the object and then fail with [`ErrorKind::Exists`], as the
    /// S3 client's retry of a put whose response was lost does.
    pub(crate) fn losing(
        inner: Arc<dyn Engine>,
        lose: impl Fn(&Uri) -> bool + Send + Sync + 'static,
    ) -> Faulty {
        Faulty::new(inner, move |e, uri, data| {
            lose(uri).then(|| {
                e.put_if_not_exists(uri, data)?;
                Err(exists(uri))
            })
        })
    }

    /// Fails the gets `f` picks (given the engine underneath).
    pub(crate) fn failing_gets(
        mut self,
        f: impl Fn(&dyn Engine, &Uri) -> Option<Error> + Send + Sync + 'static,
    ) -> Faulty {
        self.get = Box::new(f);
        self
    }

    /// Answers the conditional replaces `f` picks (given the engine
    /// underneath).
    pub(crate) fn replacing(
        mut self,
        f: impl Fn(&dyn Engine, &Uri, &[u8], &super::Version) -> Option<Result<()>>
        + Send
        + Sync
        + 'static,
    ) -> Faulty {
        self.replace = Box::new(f);
        self
    }

    /// Fails the lists `f` picks.
    pub(crate) fn failing_lists(
        mut self,
        f: impl Fn(&Uri) -> Option<Error> + Send + Sync + 'static,
    ) -> Faulty {
        self.list = Box::new(f);
        self
    }

    /// Fails the deletes `f` picks.
    pub(crate) fn failing_deletes(
        mut self,
        f: impl Fn(&Uri) -> Option<Error> + Send + Sync + 'static,
    ) -> Faulty {
        self.delete = Box::new(f);
        self
    }

    /// Fails the plain puts `f` picks.
    pub(crate) fn failing_writes(
        mut self,
        f: impl Fn(&Uri) -> Option<Error> + Send + Sync + 'static,
    ) -> Faulty {
        self.write = Box::new(f);
        self
    }
}

/// A get hook that fails the first `n` gets of objects that `pick`
/// picks and that exist (as a read back after a put does), as a lost
/// connection does.
pub(crate) fn fail_reads(
    n: usize,
    pick: impl Fn(&Uri) -> bool + Send + Sync + 'static,
) -> impl Fn(&dyn Engine, &Uri) -> Option<Error> + Send + Sync + 'static {
    let left = std::sync::atomic::AtomicUsize::new(n);
    move |e, uri| {
        (pick(uri)
            && e.exists(uri).unwrap_or(false)
            && left
                .try_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |l| l.checked_sub(1),
                )
                .is_ok())
        .then(|| Error::other(format!("{uri}: connection reset by peer")))
    }
}

pub(crate) fn exists(uri: &Uri) -> Error {
    Error::new(
        ErrorKind::Exists,
        format!("{uri}: At least one of the pre-conditions you specified did not hold"),
    )
}

impl Engine for Faulty {
    fn get(&self, uri: &Uri) -> Result<Box<dyn Reader>> {
        if let Some(e) = (self.get)(&*self.inner, uri) {
            return Err(e);
        }
        self.inner.get(uri)
    }
    fn get_replaced(&self, uri: &Uri) -> Result<Vec<u8>> {
        if let Some(e) = (self.get)(&*self.inner, uri) {
            return Err(e);
        }
        self.inner.get_replaced(uri)
    }
    fn put(&self, uri: &Uri) -> Result<Box<dyn Writer>> {
        if let Some(e) = (self.write)(uri) {
            return Err(e);
        }
        self.inner.put(uri)
    }
    fn put_if_not_exists(&self, uri: &Uri, data: &[u8]) -> Result<()> {
        match (self.put)(&*self.inner, uri, data) {
            Some(r) => r,
            None => self.inner.put_if_not_exists(uri, data),
        }
    }
    fn get_versioned(&self, uri: &Uri) -> Result<(Vec<u8>, super::Version)> {
        if let Some(e) = (self.get)(&*self.inner, uri) {
            return Err(e);
        }
        self.inner.get_versioned(uri)
    }

    fn replace_if(&self, uri: &Uri, data: &[u8], version: &super::Version) -> Result<()> {
        if let Some(r) = (self.replace)(&*self.inner, uri, data, version) {
            return r;
        }
        if let Some(e) = (self.write)(uri) {
            return Err(e);
        }
        self.inner.replace_if(uri, data, version)
    }

    fn delete(&self, uri: &Uri) -> Result<()> {
        if let Some(e) = (self.delete)(uri) {
            return Err(e);
        }
        self.inner.delete(uri)
    }
    fn delete_by_prefix(&self, uri: &Uri) -> Result<()> {
        self.inner.delete_by_prefix(uri)
    }
    fn exists(&self, uri: &Uri) -> Result<bool> {
        self.inner.exists(uri)
    }
    fn size(&self, uri: &Uri) -> Result<u64> {
        self.inner.size(uri)
    }
    fn list(&self, uri: &Uri) -> Result<Vec<Info>> {
        if let Some(e) = (self.list)(uri) {
            return Err(e);
        }
        self.inner.list(uri)
    }
}

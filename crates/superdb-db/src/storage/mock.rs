//! An in-memory engine for tests (in place of Go's gomock-generated
//! `storage/mock.MockEngine`).
//!
//! Go's mock engine is an expectation mock: a test lists the calls it
//! expects and their results.  This one is a working engine that keeps
//! objects in memory, records the calls made to it, and fails the calls a
//! test picks.  That covers what Go's mock is for (checking which objects
//! a writer puts) and also lets journal and commit tests run against
//! storage that behaves like S3: no directories, and exclusive
//! put-if-not-exists.

use std::collections::BTreeMap;
use std::io::{self, Cursor, Read, Write};
use std::sync::{Arc, Mutex};

use super::{Engine, Info, Reader, Uri, Writer};
use crate::error::{Error, ErrorKind, Result};

/// An [`Engine`] method, as [`MockEngine`] records calls and picks the
/// ones to fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Get,
    Put,
    /// A put's writer being closed, which is when the object appears.
    Close,
    PutIfNotExists,
    Delete,
    DeleteByPrefix,
    Exists,
    Size,
    List,
}

/// A test's choice of calls to fail: given a call, the error to fail it
/// with, or `None` to let it run.
type FailFn = dyn Fn(Op, &Uri) -> Option<Error> + Send + Sync;

/// An engine that keeps objects in memory, keyed by URI text.
#[derive(Clone, Default)]
pub struct MockEngine {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
    calls: Mutex<Vec<(Op, String)>>,
    fail: Mutex<Option<Arc<FailFn>>>,
    /// The readers open now and the most open at once.
    readers: Arc<Mutex<(usize, usize)>>,
}

impl MockEngine {
    /// Returns an empty engine.
    pub fn new() -> MockEngine {
        MockEngine::default()
    }

    /// The calls made so far, with their URIs, in order.
    pub fn calls(&self) -> Vec<(Op, String)> {
        self.inner.calls.lock().unwrap().clone()
    }

    /// The URIs of the objects stored, sorted.
    pub fn keys(&self) -> Vec<String> {
        self.inner.objects.lock().unwrap().keys().cloned().collect()
    }

    /// Fails each call for which `f` returns an error, with that error,
    /// from now on (replacing any earlier choice).  `f` may itself call the
    /// engine, e.g., as another writer that gets in just before a call.
    pub fn fail_when(&self, f: impl Fn(Op, &Uri) -> Option<Error> + Send + Sync + 'static) {
        *self.inner.fail.lock().unwrap() = Some(Arc::new(f));
    }

    /// The most readers (from `get`) open at once so far.
    pub fn max_open_readers(&self) -> usize {
        self.inner.readers.lock().unwrap().1
    }

    /// Records a call and returns the error to fail it with, if any.
    fn call(&self, op: Op, uri: &Uri) -> Result<()> {
        self.inner.calls.lock().unwrap().push((op, uri.to_string()));
        let fail = self.inner.fail.lock().unwrap().clone();
        match fail {
            Some(f) => f(op, uri).map_or(Ok(()), Err),
            None => Ok(()),
        }
    }
}

/// `uri` as a directory prefix: with one trailing separator, the one
/// [`Uri::join`] puts between it and a name (a backslash for a Windows
/// path).
fn dir_prefix(uri: &Uri) -> String {
    let mut s = uri.join("x").to_string();
    s.pop();
    s
}

/// Whether `c` separates a key's path elements.
fn is_sep(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

impl Engine for MockEngine {
    fn get(&self, uri: &Uri) -> Result<Box<dyn Reader>> {
        self.call(Op::Get, uri)?;
        match self.inner.objects.lock().unwrap().get(&uri.to_string()) {
            Some(b) => {
                let readers = self.inner.readers.clone();
                {
                    let mut r = readers.lock().unwrap();
                    r.0 += 1;
                    r.1 = r.1.max(r.0);
                }
                Ok(Box::new(MockReader(Cursor::new(b.clone()), readers)))
            }
            None => Err(Error::not_exist()),
        }
    }

    fn put(&self, uri: &Uri) -> Result<Box<dyn Writer>> {
        self.call(Op::Put, uri)?;
        Ok(Box::new(MockWriter {
            engine: self.clone(),
            uri: uri.clone(),
            buf: Vec::new(),
        }))
    }

    fn put_if_not_exists(&self, uri: &Uri, data: &[u8]) -> Result<()> {
        self.call(Op::PutIfNotExists, uri)?;
        let key = uri.to_string();
        let mut objects = self.inner.objects.lock().unwrap();
        if objects.contains_key(&key) {
            return Err(Error::new(
                ErrorKind::Exists,
                format!("open {key}: file exists"),
            ));
        }
        objects.insert(key, data.to_vec());
        Ok(())
    }

    fn replace_if(&self, uri: &Uri, data: &[u8], version: &super::Version) -> Result<()> {
        self.call(Op::Put, uri)?;
        let key = uri.to_string();
        let mut objects = self.inner.objects.lock().unwrap();
        match objects.get(&key) {
            Some(b) if super::Version::of(b) == *version => {
                objects.insert(key, data.to_vec());
                Ok(())
            }
            _ => Err(super::changed(uri)),
        }
    }

    fn delete(&self, uri: &Uri) -> Result<()> {
        self.call(Op::Delete, uri)?;
        match self.inner.objects.lock().unwrap().remove(&uri.to_string()) {
            Some(_) => Ok(()),
            None => Err(Error::not_exist()),
        }
    }

    /// Deletes the object at `uri` and every object under it as a
    /// directory: what the file and S3 engines both do for a prefix that
    /// ends at a path element.
    fn delete_by_prefix(&self, uri: &Uri) -> Result<()> {
        self.call(Op::DeleteByPrefix, uri)?;
        let key = uri.to_string();
        let prefix = dir_prefix(uri);
        self.inner
            .objects
            .lock()
            .unwrap()
            .retain(|k, _| *k != key && !k.starts_with(&prefix));
        Ok(())
    }

    fn exists(&self, uri: &Uri) -> Result<bool> {
        self.call(Op::Exists, uri)?;
        Ok(self
            .inner
            .objects
            .lock()
            .unwrap()
            .contains_key(&uri.to_string()))
    }

    fn size(&self, uri: &Uri) -> Result<u64> {
        self.call(Op::Size, uri)?;
        match self.inner.objects.lock().unwrap().get(&uri.to_string()) {
            Some(b) => Ok(b.len() as u64),
            None => Err(Error::not_exist()),
        }
    }

    /// Lists the objects directly under `uri`, and, as size-0 entries, the
    /// names of the "directories" that hold deeper objects.  A prefix with
    /// nothing under it is [`ErrorKind::NotExist`], as a missing directory
    /// is for the file engine.
    fn list(&self, uri: &Uri) -> Result<Vec<Info>> {
        self.call(Op::List, uri)?;
        let prefix = dir_prefix(uri);
        let mut infos: BTreeMap<String, u64> = BTreeMap::new();
        for (k, v) in self.inner.objects.lock().unwrap().iter() {
            let Some(rest) = k.strip_prefix(&prefix) else {
                continue;
            };
            match rest.split_once(is_sep) {
                Some((dir, _)) => infos.entry(dir.to_string()).or_insert(0),
                None => infos.entry(rest.to_string()).or_insert(v.len() as u64),
            };
        }
        if infos.is_empty() {
            return Err(Error::not_exist());
        }
        Ok(infos
            .into_iter()
            .map(|(name, size)| Info { name, size })
            .collect())
    }
}

struct MockReader(Cursor<Vec<u8>>, Arc<Mutex<(usize, usize)>>);

impl Drop for MockReader {
    fn drop(&mut self) {
        self.1.lock().unwrap().0 -= 1;
    }
}

impl Read for MockReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Reader for MockReader {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let b = self.0.get_ref();
        let start = (offset as usize).min(b.len());
        let n = buf.len().min(b.len() - start);
        buf[..n].copy_from_slice(&b[start..start + n]);
        Ok(n)
    }

    fn size(&self) -> Result<u64> {
        Ok(self.0.get_ref().len() as u64)
    }
}

/// A put in progress: the bytes are stored on close.
struct MockWriter {
    engine: MockEngine,
    uri: Uri,
    buf: Vec<u8>,
}

impl Write for MockWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Writer for MockWriter {
    fn close(self: Box<Self>) -> Result<()> {
        self.engine.call(Op::Close, &self.uri)?;
        self.engine
            .inner
            .objects
            .lock()
            .unwrap()
            .insert(self.uri.to_string(), self.buf);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{get, put};

    fn u(s: &str) -> Uri {
        Uri::parse(s).unwrap()
    }

    #[test]
    fn stores_and_records() {
        let m = MockEngine::new();
        put(&m, &u("s3://b/dir/conn.sup"), b"1").unwrap();
        put(&m, &u("s3://b/dir/http.sup"), b"22").unwrap();
        put(&m, &u("s3://b/dir/sub/x"), b"333").unwrap();
        assert_eq!(get(&m, &u("s3://b/dir/http.sup")).unwrap(), b"22");
        let names: Vec<_> = m
            .list(&u("s3://b/dir"))
            .unwrap()
            .into_iter()
            .map(|i| (i.name, i.size))
            .collect();
        assert_eq!(
            names,
            [
                ("conn.sup".into(), 1),
                ("http.sup".into(), 2),
                ("sub".into(), 0)
            ]
        );
        assert_eq!(
            m.calls()[..2],
            [
                (Op::Put, "s3://b/dir/conn.sup".to_string()),
                (Op::Close, "s3://b/dir/conn.sup".to_string())
            ]
        );
        m.delete_by_prefix(&u("s3://b/dir/sub")).unwrap();
        assert_eq!(m.keys(), ["s3://b/dir/conn.sup", "s3://b/dir/http.sup"]);
        assert!(m.delete(&u("s3://b/nope")).unwrap_err().is_not_exist());
        assert!(m.list(&u("s3://b/nope")).unwrap_err().is_not_exist());
    }

    #[test]
    fn put_is_all_or_nothing() {
        let m = MockEngine::new();
        let mut w = m.put(&u("/x")).unwrap();
        w.write_all(b"partial").unwrap();
        drop(w);
        assert!(!m.exists(&u("/x")).unwrap());
        m.put_if_not_exists(&u("/x"), b"a").unwrap();
        let e = m.put_if_not_exists(&u("/x"), b"b").unwrap_err();
        assert!(e.is_exists());
        assert_eq!(get(&m, &u("/x")).unwrap(), b"a");
    }

    #[test]
    // Unix paths (/j/HEAD is c:\\j\\HEAD on Windows).
    #[cfg(unix)]
    fn fails_on_request() {
        let m = MockEngine::new();
        m.fail_when(|op, uri| {
            (op == Op::Close && uri.to_string().ends_with("HEAD"))
                .then(|| Error::other("disk full"))
        });
        put(&m, &u("/j/1.bsup"), b"1").unwrap();
        assert_eq!(
            put(&m, &u("/j/HEAD"), b"1").unwrap_err().to_string(),
            "disk full"
        );
        assert_eq!(m.keys(), ["/j/1.bsup"]);
    }
}

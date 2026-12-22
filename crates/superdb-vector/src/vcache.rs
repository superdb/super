//! The vector cache: BSUP objects read once into frame loaders and kept
//! in memory for later projections.
//!
//! Go source: `runtime/vcache/cache.go`, `runtime/vcache/object.go`.
//! Go's cache keeps a storage engine but reads every object with a local
//! engine; here the caller says how to open an object.  As in Go, an
//! object is read whole when fetched and never evicted.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};

use superdb::bsup::{Frame, FrameIter, ReadAt, Seekable};
use superdb::{Context, Error, Result};

use crate::loader::FrameLoader;

/// A cache of objects by key (Go's `Cache`, keyed by object ID).
pub struct Cache<K> {
    objects: Mutex<HashMap<K, Arc<Object>>>,
    /// A lock for each key, held while its object is read, so an object
    /// is read once however many callers fetch it at once.
    locks: Mutex<HashMap<K, Arc<Mutex<()>>>>,
}

impl<K: Eq + Hash + Clone> Default for Cache<K> {
    fn default() -> Self {
        Cache {
            objects: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
        }
    }
}

impl<K: Eq + Hash + Clone> Cache<K> {
    /// Go's `NewCache`.
    pub fn new() -> Cache<K> {
        Cache::default()
    }

    /// Go's `Fetch`: the object `key`, read from the reader `open`
    /// returns if it isn't cached.
    pub fn fetch(
        &self,
        key: &K,
        open: impl FnOnce() -> Result<Arc<dyn ReadAt>>,
    ) -> Result<Arc<Object>> {
        if let Some(o) = self.cached(key) {
            return Ok(o);
        }
        let key_lock = lock(&self.locks)
            .entry(key.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        let _held = key_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(o) = self.cached(key) {
            return Ok(o);
        }
        let sctx = Context::new();
        let object = Arc::new(Object::new(&sctx, &mut Seekable::new(open()?))?);
        lock(&self.objects).insert(key.clone(), object.clone());
        Ok(object)
    }

    fn cached(&self, key: &K) -> Option<Arc<Object>> {
        lock(&self.objects).get(key).cloned()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A BSUP object read into memory as a loader for each of its frames
/// (Go's `Object`), whose vectors have types in its context.
pub struct Object {
    sctx: Context,
    loaders: Vec<FrameLoader>,
}

impl Object {
    /// Go's `NewObject`: reads every frame of `frames`, which must all be
    /// column frames.
    pub fn new(sctx: &Context, frames: &mut dyn FrameIter) -> Result<Object> {
        let mut loaders = Vec::new();
        while let Some(frame) = frames.next_frame()? {
            let Frame::Column(frame) = frame else {
                return Err(Error::Message("encountered non-column data".into()));
            };
            loaders.push(FrameLoader::new(sctx, frame)?);
        }
        Ok(Object {
            sctx: sctx.clone(),
            loaders,
        })
    }

    /// Go's `Sctx`: the context of the vectors the loaders load.
    pub fn sctx(&self) -> &Context {
        &self.sctx
    }

    /// Go's `Loaders`.
    pub fn loaders(&self) -> &[FrameLoader] {
        &self.loaders
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::projection::{Projection, dotted};

    use superdb::bsup::{Writer, WriterOptions};

    /// A BSUP file of the SUP values `sup`, in column frames of `cap`
    /// values or, if `cap` is 0, in row frames.
    fn bsup(sup: &str, cap: usize) -> Arc<dyn ReadAt> {
        let sctx = Context::new();
        let mut w = Writer::with_options(
            Vec::new(),
            WriterOptions {
                column_frames: cap > 0,
                frame_values: cap.max(1),
                ..WriterOptions::default()
            },
        );
        for v in sup.split_whitespace() {
            w.write_value(&superdb::sup::parse_value(&sctx, v).unwrap())
                .unwrap();
        }
        Arc::new(w.finish().unwrap())
    }

    #[test]
    fn fetch_reads_an_object_once() {
        let cache = Cache::new();
        let opens = AtomicUsize::new(0);
        let file = bsup("{a:1,b:2} {a:3,b:4} {a:5,b:6}", 2);
        let open = || {
            opens.fetch_add(1, Ordering::SeqCst);
            Ok(file.clone())
        };
        let o = cache.fetch(&1, open).unwrap();
        let again = cache.fetch(&1, open).unwrap();
        assert!(Arc::ptr_eq(&o, &again));
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert_eq!(o.loaders().len(), 2);
        let proj = Projection::new(&[dotted("b")]);
        let vals: Vec<String> = o
            .loaders()
            .iter()
            .flat_map(|l| crate::to_values(&l.load(&proj).unwrap()).unwrap())
            .map(|v| v.to_string())
            .collect();
        assert_eq!(vals, ["{b:2}", "{b:4}", "{b:6}"]);
        cache.fetch(&2, open).unwrap();
        assert_eq!(opens.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn fetch_rejects_row_frames() {
        let file = bsup("1 2", 0);
        let err = Cache::new().fetch(&0, || Ok(file)).err().unwrap();
        assert_eq!(err.to_string(), "encountered non-column data");
    }
}

//! A bounded cache that drops its least recently used entries, standing
//! in for Go's ARC caches (of tables, commit objects, paths and
//! snapshots), which nothing can tell apart from it.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::Mutex;

/// A bounded cache that drops its least recently used entries.
pub(crate) struct Lru<K, V> {
    cap: usize,
    inner: Mutex<LruInner<K, V>>,
}

struct LruInner<K, V> {
    map: HashMap<K, (V, u64)>,
    order: VecDeque<(K, u64)>,
    tick: u64,
}

impl<K: Clone + Eq + Hash, V: Clone> Lru<K, V> {
    pub(crate) fn new(cap: usize) -> Lru<K, V> {
        Lru {
            cap,
            inner: Mutex::new(LruInner {
                map: HashMap::new(),
                order: VecDeque::new(),
                tick: 0,
            }),
        }
    }

    pub(crate) fn get(&self, k: &K) -> Option<V> {
        let mut inner = self.inner.lock().unwrap();
        inner.tick += 1;
        let tick = inner.tick;
        let v = {
            let (v, t) = inner.map.get_mut(k)?;
            *t = tick;
            v.clone()
        };
        inner.order.push_back((k.clone(), tick));
        inner.compact();
        Some(v)
    }

    pub(crate) fn add(&self, k: K, v: V) {
        let mut inner = self.inner.lock().unwrap();
        inner.tick += 1;
        let tick = inner.tick;
        inner.map.insert(k.clone(), (v, tick));
        inner.order.push_back((k, tick));
        while inner.map.len() > self.cap {
            let Some((k, t)) = inner.order.pop_front() else {
                break;
            };
            // An entry is current only if its tick is the key's latest.
            if inner.map.get(&k).is_some_and(|(_, latest)| *latest == t) {
                inner.map.remove(&k);
            }
        }
        inner.compact();
    }

    pub(crate) fn remove(&self, k: &K) {
        // The key's entries in the order queue go stale and are dropped by
        // add or compact.
        self.inner.lock().unwrap().map.remove(k);
    }

    pub(crate) fn purge(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.map.clear();
        inner.order.clear();
    }
}

impl<K: Clone + Eq + Hash, V> LruInner<K, V> {
    /// Drops stale entries from the order queue when it has grown well
    /// past the map, so repeated gets don't grow it without bound.
    fn compact(&mut self) {
        if self.order.len() > 4 * self.map.len() + 64 {
            let map = &self.map;
            self.order
                .retain(|(k, t)| map.get(k).is_some_and(|(_, latest)| latest == t));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_evicts_least_recent() {
        let c = Lru::new(2);
        c.add(1, "a");
        c.add(2, "b");
        assert_eq!(c.get(&1), Some("a"));
        c.add(3, "c");
        assert_eq!(c.get(&2), None);
        assert_eq!(c.get(&1), Some("a"));
        assert_eq!(c.get(&3), Some("c"));
        for _ in 0..1000 {
            c.get(&1);
        }
        assert!(c.inner.lock().unwrap().order.len() < 100);
        c.remove(&3);
        assert_eq!(c.get(&3), None);
        c.add(4, "d");
        assert_eq!(c.get(&1), Some("a"));
        c.purge();
        assert_eq!(c.get(&1), None);
    }
}

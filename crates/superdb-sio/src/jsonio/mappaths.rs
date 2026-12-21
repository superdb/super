//! The paths of JSON objects read as maps (Go's
//! `sio/jsonio/jsonvec/mappaths.go`).
//!
//! Go detects maps on the fused `jsonvec` values of a batch.  The Rust
//! builder builds values one at a time, so it keeps the statistics that
//! detection needs in a tree of the same paths ([`Stats`]), which the
//! builder fills in as it goes.

use std::collections::HashMap;

/// The minimum number of distinct keys (Go's `MinMapKeys`).
pub const MIN_MAP_KEYS: usize = 64;
/// The minimum number of objects, so a lone object with many keys, which
/// could as well be a wide record, isn't taken for a map (Go's
/// `MinMapObjects`).
pub const MIN_MAP_OBJECTS: usize = 2;
/// The maximum fraction of the objects that a key appears in on average
/// (unless keys appear only once on average) (Go's `MaxMapKeyFraction`).
pub const MAX_MAP_KEY_FRACTION: f64 = 0.1;

/// A tree of the paths into JSON values (through object keys, array
/// elements, and map values) whose objects are maps.  The default has no
/// maps.
#[derive(Clone, Debug, Default)]
pub struct MapPaths {
    pub(crate) root: Option<PathNode>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PathNode {
    is_map: bool,
    fields: HashMap<Vec<u8>, PathNode>,
    /// The node for the elements of an array.
    elem: Option<Box<PathNode>>,
    /// The node for the values of a map.
    val: Option<Box<PathNode>>,
}

impl PathNode {
    pub fn is_map(&self) -> bool {
        self.is_map
    }

    pub fn field(&self, name: &[u8]) -> Option<&PathNode> {
        if self.is_map {
            return self.val.as_deref();
        }
        self.fields.get(name)
    }

    pub fn elem(&self) -> Option<&PathNode> {
        self.elem.as_deref()
    }
}

/// An element of a path: a key, an array's elements, or a map's values.
#[derive(Clone, Debug)]
pub enum PathElem {
    Key(Vec<u8>),
    Elem,
    Val,
}

impl MapPaths {
    /// Returns the number of map paths.
    pub fn len(&self) -> usize {
        self.root.as_ref().map_or(0, count_maps)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Adds `path` as a path whose objects are maps.
    pub fn add(&mut self, path: &[PathElem]) {
        let mut n = self.root.get_or_insert_with(PathNode::default);
        for e in path {
            n = match e {
                PathElem::Elem => n.elem.get_or_insert_with(Box::default),
                PathElem::Val => n.val.get_or_insert_with(Box::default),
                PathElem::Key(k) => n.fields.entry(k.clone()).or_default(),
            };
        }
        n.is_map = true;
    }

    /// Adds to the map paths the paths of the records in `stats` that look
    /// like maps, i.e., that are at least `MIN_MAP_OBJECTS` objects with at
    /// least `MIN_MAP_KEYS` distinct keys, each of which appears in at most
    /// `MAX_MAP_KEY_FRACTION` of the objects on average (or in only one
    /// object on average), and reports whether it added any.
    pub(crate) fn detect(&mut self, stats: &Stats) -> bool {
        let n = self.len();
        self.detect_node(stats, 0, &mut Vec::new());
        self.len() > n
    }

    fn detect_node(&mut self, stats: &Stats, idx: usize, path: &mut Vec<PathElem>) {
        let node = &stats.nodes[idx];
        // The record at this path, if objects here were read as records.
        if node.rows > 0 {
            if looks_like_map(node) {
                self.add(path);
            } else {
                for (name, &child) in &node.fields {
                    path.push(PathElem::Key(name.clone()));
                    self.detect_node(stats, child, path);
                    path.pop();
                }
            }
        }
        if let Some(elem) = node.elem {
            path.push(PathElem::Elem);
            self.detect_node(stats, elem, path);
            path.pop();
        }
        if let Some(val) = node.val {
            path.push(PathElem::Val);
            self.detect_node(stats, val, path);
            path.pop();
        }
    }
}

fn count_maps(n: &PathNode) -> usize {
    let mut count =
        n.elem.as_deref().map_or(0, count_maps) + n.val.as_deref().map_or(0, count_maps);
    if n.is_map {
        count += 1;
    }
    count + n.fields.values().map(count_maps).sum::<usize>()
}

fn looks_like_map(r: &StatsNode) -> bool {
    let keys = r.fields.len();
    if keys < MIN_MAP_KEYS || r.rows < MIN_MAP_OBJECTS {
        return false;
    }
    // avg is the average number of objects each key appears in.
    let avg = r.present as f64 / keys as f64;
    avg <= f64::max(1.0, MAX_MAP_KEY_FRACTION * r.rows as f64)
}

/// What map detection needs to know about the values of a batch at each
/// path: for the objects read as records there, how many there are
/// (`rows`), their distinct keys (`fields`), and the number of keys in all
/// of them (`present`).  These are the `rows`, `LUT` and `present` of Go's
/// fused `jsonvec.Record` at the path.
pub(crate) struct Stats {
    pub nodes: Vec<StatsNode>,
}

#[derive(Default)]
pub(crate) struct StatsNode {
    pub rows: usize,
    pub present: usize,
    pub fields: HashMap<Vec<u8>, usize>,
    pub elem: Option<usize>,
    pub val: Option<usize>,
}

impl Stats {
    pub fn new() -> Stats {
        Stats {
            nodes: vec![StatsNode::default()],
        }
    }

    fn new_node(&mut self) -> usize {
        self.nodes.push(StatsNode::default());
        self.nodes.len() - 1
    }

    pub fn field(&mut self, idx: usize, name: &[u8]) -> usize {
        if let Some(&c) = self.nodes[idx].fields.get(name) {
            return c;
        }
        let c = self.new_node();
        self.nodes[idx].fields.insert(name.to_vec(), c);
        c
    }

    pub fn elem(&mut self, idx: usize) -> usize {
        if let Some(c) = self.nodes[idx].elem {
            return c;
        }
        let c = self.new_node();
        self.nodes[idx].elem = Some(c);
        c
    }

    pub fn val(&mut self, idx: usize) -> usize {
        if let Some(c) = self.nodes[idx].val {
            return c;
        }
        let c = self.new_node();
        self.nodes[idx].val = Some(c);
        c
    }
}

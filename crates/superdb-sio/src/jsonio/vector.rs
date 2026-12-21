//! Building a batch of JSON values straight into vectors (Go's
//! `sio/jsonio/jsonvec`).
//!
//! As in Go, the parser's callbacks build the whole batch into one tree of
//! builders that fuses the values: a record builder has a column for every
//! field any of its values has, a value whose kinds differ becomes a union
//! builder with a builder for each kind, and an array's elements (or a
//! map's values) are one builder.  Materializing (see `Mat`) then makes
//! the vectors.  Where the values' own types differ from the fused type,
//! the vector is a super vector: its values have the fused type, and their
//! own types (their *subtypes*) are entered as IDs in a typedefs table,
//! which is mapped into the query's context only if an operator asks for
//! them (see [`TypesLoader`]).  So a batch whose values have a thousand
//! types costs about what one of a single type does, and a query that
//! doesn't look at the types, such as `count()`, never creates them.
//! Writers and operators defuse super vectors, so the values and their
//! types are what the value reader ([`super::Reader`]) reads.
//!
//! In Go the tree is one of interface values that replace each other (a
//! value becomes a union when a second kind arrives).  Here the builders
//! are nodes in a vector (a `Tree`) and refer to each other by index, and
//! a node that becomes a union does so in place: its builder moves to a new
//! node, which the union's builder refers to.
//!
//! The names and strings are converted as the value reader converts them
//! (see [`super::builder`]): a key's bytes as a string (invalid UTF-8 as
//! U+FFFD), and a string's also in Unicode NFC.
//!
//! With a projection (see [`VectorBuilder::with_projection`]), as in Go's
//! `projBuilder`, only the projected keys of objects are built: the value
//! of any other key isn't, and the parser skips its objects and arrays by
//! counting brackets (sonic's `skipFast`).  For `count()`, which projects
//! nothing, every value is an empty record.
//!
//! A projection may have guards (see [`Projection::guard`]), which put and
//! rename need: all of a value that isn't a record, or that has a field a
//! rename would overwrite.  Before a value is built, a quick pass over the
//! paths the guards check (see [`Guards`]) decides whether one fires, and
//! if one does, the whole value is built, as without a projection.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::{Arc, OnceLock};

use superdb::{
    Context, FIRST_COMPLEX_ID, Field, Primitive, TYPEDEF_ARRAY, TYPEDEF_MAP, TYPEDEF_RECORD,
    TYPEDEF_SUPER, TYPEDEF_UNION, Type, TypeDefs, TypeDefsBuilder, TypeIdMap,
};
use superdb_vector::bitvec::Bits;
use superdb_vector::projection::{Projection, ProjectionNode};
use superdb_vector::{
    Any, Array, Bool, BytesTable, Empty, Float, Int, Map, NoneVec, Null, Record, Rle, StringVec,
    Super, TypesLoader, Union,
};

use super::builder::to_string;
use super::mappaths::{MapPaths, PathNode, Stats};
use super::reader::preorder_err;
use super::stream::{Batch, BytesTable as BytesTable2};
use super::{Error, go_quote};
use crate::sonic::ParsingError;
use crate::sonic::visitor::{Visitor, preorder};

/// The FxHash function (rustc's), which is much faster than SipHash on
/// the small integer keys here (names and columns as numbers).  Keys made
/// of the input's bytes are hashed with the standard library's SipHash,
/// whose random keys resist inputs crafted to collide.
#[derive(Default, Clone, Copy)]
struct Fx(u64);

impl Fx {
    #[inline]
    fn add(&mut self, w: u64) {
        self.0 = (self.0.rotate_left(5) ^ w).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

impl Hasher for Fx {
    #[inline]
    fn write(&mut self, mut b: &[u8]) {
        while b.len() >= 8 {
            self.add(u64::from_le_bytes(b[..8].try_into().unwrap()));
            b = &b[8..];
        }
        if b.len() >= 4 {
            self.add(u64::from(u32::from_le_bytes(b[..4].try_into().unwrap())));
            b = &b[4..];
        }
        for &c in b {
            self.add(u64::from(c));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }

    /// The low bits of the state depend only on the low bits of what was
    /// added last, and the table picks buckets by the low bits, so the
    /// state is mixed (as rustc-hash 2 does).
    #[inline]
    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }
}

type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<Fx>>;

/// No node, column, or tag.
const NO: u32 = u32::MAX;

/// The kinds of a union builder's members (Go's `vector.Kind`s as a
/// union's lookup table keys them).
const K_NULL: usize = 0;
const K_BOOL: usize = 1;
const K_INT: usize = 2;
const K_FLOAT: usize = 3;
const K_STRING: usize = 4;
const K_RECORD: usize = 5;
const K_ARRAY: usize = 6;
const K_MAP: usize = 7;
const KINDS: usize = 8;

/// The names of keys, as numbers, which last from batch to batch (the
/// tree, which refers to them, lasts for one), until there are more than
/// [`MAX_NAMES`].  A key's bytes as read and as converted by [`to_string`]
/// are each mapped to its number: keys are the same name if they're the
/// same when converted.
#[derive(Default)]
struct Names {
    raw: HashMap<Box<[u8]>, u32>,
    conv: HashMap<Box<str>, u32>,
    names: Vec<Box<str>>,
}

/// The most names [`Names`] keeps from batch to batch: on input whose keys
/// keep changing (e.g., IDs as keys), it would otherwise grow without
/// bound.
const MAX_NAMES: usize = 1 << 16;

impl Names {
    /// Forgets the names if there are more than [`MAX_NAMES`].  Call only
    /// when no tree refers to them.
    fn bound(&mut self) {
        if self.names.len() > MAX_NAMES {
            *self = Names::default();
        }
    }

    /// The number of the name of key `raw`.
    fn name(&mut self, raw: &[u8]) -> u32 {
        if let Some(&n) = self.raw.get(raw) {
            return n;
        }
        let conv = to_string(raw);
        let n = match self.conv.get(conv.as_str()) {
            Some(&n) => n,
            None => {
                let n = self.names.len() as u32;
                self.names.push(conv.clone().into_boxed_str());
                self.conv.insert(conv.into_boxed_str(), n);
                n
            }
        };
        self.raw.insert(raw.into(), n);
        n
    }
}

/// A node's builder (Go's `jsonvec.Value`s).
enum Val {
    /// No value yet (Go's `Unknown`).
    Unknown,
    /// The element of empty arrays only (Go's `None`), which has no values.
    None,
    Null(u32),
    Bool(Bits),
    Int(Vec<i64>),
    Float(Vec<f64>),
    Str(BytesTable),
    Record(Box<Rec>),
    Array(Box<Arr>),
    Map(Box<MapB>),
    Union(Box<Uni>),
}

impl Val {
    fn len(&self) -> u32 {
        match self {
            Val::Unknown | Val::None => 0,
            Val::Null(n) => *n,
            Val::Bool(b) => b.len(),
            Val::Int(v) => v.len() as u32,
            Val::Float(v) => v.len() as u32,
            Val::Str(t) => t.len(),
            Val::Record(r) => r.tags.len() as u32,
            Val::Array(a) => a.offsets.len() as u32 - 1,
            Val::Map(m) => m.offsets.len() as u32 - 1,
            Val::Union(u) => u.tags.len() as u32,
        }
    }

    /// The kind of a builder that isn't unknown, none, or a union.
    fn kind(&self) -> usize {
        match self {
            Val::Null(_) => K_NULL,
            Val::Bool(_) => K_BOOL,
            Val::Int(_) => K_INT,
            Val::Float(_) => K_FLOAT,
            Val::Str(_) => K_STRING,
            Val::Record(_) => K_RECORD,
            Val::Array(_) => K_ARRAY,
            Val::Map(_) => K_MAP,
            Val::Unknown | Val::None | Val::Union(_) => unreachable!("kind of a union member"),
        }
    }

    /// An empty builder of `kind`, as Go's `NewUnion` makes for its members.
    fn empty(kind: usize) -> Val {
        match kind {
            K_NULL => Val::Null(0),
            K_BOOL => Val::Bool(Bits::default()),
            K_INT => Val::Int(Vec::new()),
            K_FLOAT => Val::Float(Vec::new()),
            K_STRING => Val::Str(BytesTable::new_empty(0)),
            K_RECORD => Val::Record(Box::default()),
            K_ARRAY => Val::Array(Box::new(Arr::new())),
            K_MAP => Val::Map(Box::new(MapB::new())),
            _ => unreachable!("kind {kind}"),
        }
    }
}

/// A record builder (Go's `Record`): a column for each field name, in
/// order of first appearance, with the runs of rows that have it, and the
/// order of each row's fields as a tag.
struct Rec {
    /// Each column's node and name.
    fields: Vec<u32>,
    names: Vec<u32>,
    /// Each column's key as first read, the column that followed each
    /// column last time (or `NO`), and the first column last time, which
    /// predict a row's columns without hashing.
    raw: Vec<Box<[u8]>>,
    succ: Vec<u32>,
    first: u32,
    /// The column of each name.
    lut: FxMap<u32, u32>,
    /// The rows that have each column (Go's `RLEs`).
    rles: Vec<Rle>,
    /// The row each column was last seen in, to find duplicates.
    seen: Vec<u32>,
    rows: u32,
    /// Each row's permutation of columns (Go's `tags`), the permutations
    /// by tag, and the tags by permutation.
    tags: Vec<u32>,
    perms: Vec<Box<[u32]>>,
    perm_tags: FxMap<Box<[u32]>, u32>,
    /// The current row's columns, and its last one.
    scratch: Vec<u32>,
    last: u32,
}

impl Default for Rec {
    fn default() -> Rec {
        Rec {
            fields: Vec::new(),
            names: Vec::new(),
            raw: Vec::new(),
            succ: Vec::new(),
            first: NO,
            lut: FxMap::default(),
            rles: Vec::new(),
            seen: Vec::new(),
            rows: 0,
            tags: Vec::new(),
            perms: Vec::new(),
            perm_tags: FxMap::default(),
            scratch: Vec::new(),
            last: NO,
        }
    }
}

impl Rec {
    fn begin(&mut self) {
        self.rows += 1;
        self.scratch.clear();
        self.last = NO;
    }

    /// The column of key `raw`, or its name's number if it's new.
    #[inline]
    fn column(&self, raw: &[u8], names: &mut Names) -> Result<u32, u32> {
        let guess = if self.last == NO {
            self.first
        } else {
            self.succ[self.last as usize]
        };
        if guess != NO && *self.raw[guess as usize] == *raw {
            return Ok(guess);
        }
        let name = names.name(raw);
        self.lut.get(&name).copied().ok_or(name)
    }

    fn add_column(&mut self, name: u32, raw: &[u8], node: u32) -> u32 {
        let col = self.fields.len() as u32;
        self.fields.push(node);
        self.names.push(name);
        self.raw.push(raw.into());
        self.succ.push(NO);
        self.lut.insert(name, col);
        self.rles.push(Rle::new());
        self.seen.push(0);
        col
    }

    /// Go's `Record.Field` for column `col`: its node, or `None` if the
    /// row has it already.
    #[inline]
    fn field(&mut self, col: u32) -> Option<u32> {
        if self.last == NO {
            self.first = col;
        } else {
            self.succ[self.last as usize] = col;
        }
        self.last = col;
        let c = col as usize;
        if self.seen[c] == self.rows {
            return None;
        }
        self.seen[c] = self.rows;
        self.scratch.push(col);
        self.rles[c].touch(self.tags.len() as u32);
        Some(self.fields[c])
    }

    fn end(&mut self) {
        let tag = match self.tags.last() {
            Some(&t) if *self.perms[t as usize] == *self.scratch => t,
            _ => match self.perm_tags.get(self.scratch.as_slice()) {
                Some(&t) => t,
                None => {
                    let t = self.perms.len() as u32;
                    let perm: Box<[u32]> = self.scratch.as_slice().into();
                    self.perms.push(perm.clone());
                    self.perm_tags.insert(perm, t);
                    t
                }
            },
        };
        self.tags.push(tag);
    }
}

/// An array builder (Go's `Array`).
struct Arr {
    offsets: Vec<u32>,
    inner: u32,
}

impl Arr {
    fn new() -> Arr {
        Arr {
            offsets: vec![0],
            inner: NO,
        }
    }
}

/// A map builder (Go's `Map`): an object whose keys are a map's.
struct MapB {
    offsets: Vec<u32>,
    keys: BytesTable,
    /// The node of every key's value.
    elem: u32,
    /// The keys of the current object, to find duplicates.
    seen: HashSet<Box<[u8]>>,
}

impl MapB {
    fn new() -> MapB {
        MapB {
            offsets: vec![0],
            keys: BytesTable::new_empty(0),
            elem: NO,
            seen: HashSet::new(),
        }
    }
}

/// A union builder (Go's `Union`): a member for each kind, in order of
/// first appearance (each value's tag), and whether there's a none.
struct Uni {
    tags: Vec<u32>,
    /// Each kind's tag (or `NO`) and member node.
    lut: [u32; KINDS],
    kids: [u32; KINDS],
    n: u32,
    none: bool,
    /// Whether the object being built is a map.
    in_map: bool,
}

impl Uni {
    fn new() -> Uni {
        Uni {
            tags: Vec::new(),
            lut: [NO; KINDS],
            kids: [NO; KINDS],
            n: 0,
            none: false,
            in_map: false,
        }
    }

    fn touch(&mut self, kind: usize) {
        let mut tag = self.lut[kind];
        if tag == NO {
            tag = self.n;
            self.lut[kind] = tag;
            self.n += 1;
        }
        self.tags.push(tag);
    }
}

/// The builders of a batch.
#[derive(Default)]
struct Tree {
    vals: Vec<Val>,
}

/// A duplicate key.
struct Dup;

impl Tree {
    fn reset(&mut self) {
        self.vals.clear();
        self.vals.push(Val::Unknown);
    }

    fn add(&mut self, v: Val) -> u32 {
        self.vals.push(v);
        (self.vals.len() - 1) as u32
    }

    fn len(&self, id: u32) -> u32 {
        self.vals[id as usize].len()
    }

    /// Go's `ToUnion`: turns the builder of `id` into a union whose only
    /// member (or none) it is.
    fn make_union(&mut self, id: u32) {
        let old = std::mem::replace(&mut self.vals[id as usize], Val::Unknown);
        let mut u = Uni::new();
        if let Val::None = old {
            u.none = true;
        } else {
            let kind = old.kind();
            let n = old.len();
            u.lut[kind] = 0;
            u.n = 1;
            u.tags = vec![0; n as usize];
            u.kids[kind] = self.add(old);
        }
        self.vals[id as usize] = Val::Union(Box::new(u));
    }

    /// The member of kind `kind` of union `id`, which is made if it's new.
    fn kid(&mut self, id: u32, kind: usize) -> u32 {
        let Val::Union(u) = &self.vals[id as usize] else {
            unreachable!("not a union")
        };
        let kid = u.kids[kind];
        if kid != NO {
            return kid;
        }
        let kid = self.add(Val::empty(kind));
        let Val::Union(u) = &mut self.vals[id as usize] else {
            unreachable!()
        };
        u.kids[kind] = kid;
        kid
    }

    fn touch(&mut self, id: u32, kind: usize) {
        let Val::Union(u) = &mut self.vals[id as usize] else {
            unreachable!("not a union")
        };
        u.touch(kind);
    }

    /// Adds a primitive value of `kind` to `id` with `add`.
    #[inline]
    fn prim(&mut self, id: u32, kind: usize, add: impl FnOnce(&mut Val)) {
        let v = &mut self.vals[id as usize];
        match v {
            Val::Unknown => {
                *v = Val::empty(kind);
                add(v);
            }
            Val::Union(_) => {
                let kid = self.kid(id, kind);
                add(&mut self.vals[kid as usize]);
                self.touch(id, kind);
            }
            Val::None => {
                self.make_union(id);
                self.prim(id, kind, add);
            }
            v if v.kind() == kind => add(v),
            _ => {
                self.make_union(id);
                self.prim(id, kind, add);
            }
        }
    }

    fn on_null(&mut self, id: u32) {
        self.prim(id, K_NULL, |v| {
            if let Val::Null(n) = v {
                *n += 1;
            }
        });
    }

    fn on_bool(&mut self, id: u32, b: bool) {
        self.prim(id, K_BOOL, |v| {
            if let Val::Bool(bits) = v {
                bits.append(b);
            }
        });
    }

    fn on_int(&mut self, id: u32, i: i64) {
        self.prim(id, K_INT, |v| {
            if let Val::Int(vals) = v {
                vals.push(i);
            }
        });
    }

    fn on_float(&mut self, id: u32, f: f64) {
        self.prim(id, K_FLOAT, |v| {
            if let Val::Float(vals) = v {
                vals.push(f);
            }
        });
    }

    fn on_string(&mut self, id: u32, s: &[u8]) {
        self.prim(id, K_STRING, |v| {
            if let Val::Str(t) = v {
                t.append(s);
            }
        });
    }

    /// Go's `OnNone`, for the element of an empty array.
    fn on_none(&mut self, id: u32) {
        match &mut self.vals[id as usize] {
            v @ Val::Unknown => *v = Val::None,
            Val::None => {}
            Val::Union(u) => u.none = true,
            _ => {
                self.make_union(id);
                self.on_none(id);
            }
        }
    }

    /// Starts a container of `kind` in `id`: makes `id` one (or a union
    /// with one), and returns the container's node.
    fn begin(&mut self, id: u32, kind: usize) -> u32 {
        let v = &mut self.vals[id as usize];
        match v {
            Val::Unknown => {
                *v = Val::empty(kind);
                id
            }
            Val::Union(u) => {
                if kind == K_RECORD {
                    u.in_map = false;
                } else if kind == K_MAP {
                    u.in_map = true;
                }
                let kid = self.kid(id, kind);
                self.touch(id, kind);
                kid
            }
            Val::None => {
                self.make_union(id);
                self.begin(id, kind)
            }
            v if v.kind() == kind => id,
            _ => {
                self.make_union(id);
                self.begin(id, kind)
            }
        }
    }

    fn begin_record(&mut self, id: u32) {
        let r = self.begin(id, K_RECORD);
        let Val::Record(r) = &mut self.vals[r as usize] else {
            unreachable!()
        };
        r.begin();
    }

    fn begin_map(&mut self, id: u32) {
        let m = self.begin(id, K_MAP);
        let Val::Map(m) = &mut self.vals[m as usize] else {
            unreachable!()
        };
        m.seen.clear();
    }

    fn begin_array(&mut self, id: u32) {
        self.begin(id, K_ARRAY);
    }

    /// The record or map being built in `id`.
    fn object(&self, id: u32) -> u32 {
        match &self.vals[id as usize] {
            Val::Union(u) => {
                if u.in_map {
                    u.kids[K_MAP]
                } else {
                    u.kids[K_RECORD]
                }
            }
            _ => id,
        }
    }

    /// The array in `id`.
    fn array(&self, id: u32) -> u32 {
        match &self.vals[id as usize] {
            Val::Union(u) => u.kids[K_ARRAY],
            _ => id,
        }
    }

    /// Go's `Field`: the node of the value of key `raw` of the object
    /// being built in `id`.
    fn field(&mut self, id: u32, raw: &[u8], names: &mut Names) -> Result<u32, Dup> {
        let obj = self.object(id);
        match &mut self.vals[obj as usize] {
            Val::Record(r) => {
                let col = match r.column(raw, names) {
                    Ok(col) => col,
                    Err(name) => {
                        let node = self.add(Val::Unknown);
                        let Val::Record(r) = &mut self.vals[obj as usize] else {
                            unreachable!()
                        };
                        r.add_column(name, raw, node)
                    }
                };
                let Val::Record(r) = &mut self.vals[obj as usize] else {
                    unreachable!()
                };
                r.field(col).ok_or(Dup)
            }
            Val::Map(m) => {
                let key = to_string(raw);
                if !m.seen.insert(key.as_bytes().into()) {
                    return Err(Dup);
                }
                m.keys.append(key.as_bytes());
                if m.elem != NO {
                    return Ok(m.elem);
                }
                let elem = self.add(Val::Unknown);
                let Val::Map(m) = &mut self.vals[obj as usize] else {
                    unreachable!()
                };
                m.elem = elem;
                Ok(elem)
            }
            _ => unreachable!("key outside an object"),
        }
    }

    fn end_object(&mut self, id: u32) {
        let obj = self.object(id);
        match &mut self.vals[obj as usize] {
            Val::Record(r) => r.end(),
            Val::Map(m) => {
                let n = m.keys.len();
                m.offsets.push(n);
            }
            _ => unreachable!("end outside an object"),
        }
    }

    /// Go's `EnterArray`: the node of the elements of the array in `id`,
    /// which is made if it's new.
    fn enter_array(&mut self, id: u32) -> u32 {
        let a = self.array(id);
        let Val::Array(arr) = &self.vals[a as usize] else {
            unreachable!("not an array")
        };
        if arr.inner != NO {
            return arr.inner;
        }
        let inner = self.add(Val::Unknown);
        let Val::Array(arr) = &mut self.vals[a as usize] else {
            unreachable!()
        };
        arr.inner = inner;
        inner
    }

    /// Go's `EndArray`.
    fn end_array(&mut self, id: u32, inner: u32) {
        let a = self.array(id);
        let off = self.len(inner);
        let Val::Array(arr) = &self.vals[a as usize] else {
            unreachable!("not an array")
        };
        if off == *arr.offsets.last().unwrap() {
            // An empty array.
            self.on_none(inner);
        }
        let Val::Array(arr) = &mut self.vals[a as usize] else {
            unreachable!()
        };
        arr.offsets.push(off);
    }

    fn take(&mut self, id: u32) -> Val {
        std::mem::replace(&mut self.vals[id as usize], Val::Unknown)
    }
}

/// The paths of a projection as a trie (Go's `jsonvec.trie`): the
/// children of each name, and whether a path ends here.
#[derive(Default)]
struct Trie {
    children: HashMap<Box<[u8]>, Trie>,
    leaf: bool,
}

impl Trie {
    fn new(paths: &[Vec<String>]) -> Trie {
        let mut root = Trie::default();
        for path in paths {
            let mut n = &mut root;
            for name in path {
                n = n.children.entry(name.as_bytes().into()).or_default();
            }
            n.leaf = true;
        }
        root
    }
}

/// The guards of a projection as a trie of the paths they check: all of a
/// value is built if the value at a `non_record` node isn't an object, or
/// if there's a value at an `exists` node (the end of a guard's has-path).
/// Arrays are passed through, as the projection passes through them, so a
/// check may fire for a value it needn't, which builds more than needed
/// but is correct.
#[derive(Default)]
struct Guards {
    children: HashMap<Box<[u8]>, Guards>,
    non_record: bool,
    exists: bool,
    /// At the root, when the only `non_record` is the root's: the quoted
    /// last names of the `exists` paths.  A value in which none of them
    /// appears, and no backslash (an escape could spell one), has none of
    /// the paths, so it's not walked (rename's paths are rarely there).
    needles: Option<Vec<memchr::memmem::Finder<'static>>>,
}

impl Guards {
    /// The guards of `p`, if it has any.
    fn of(p: &Projection) -> Option<Guards> {
        let mut g = Guards::default();
        g.add(p);
        if !g.prune() {
            return None;
        }
        let mut names = Vec::new();
        if !g.exists && g.children.iter().all(|(k, c)| c.names(k, &mut names)) {
            g.needles = Some(
                names
                    .into_iter()
                    .map(|n| memchr::memmem::Finder::new(&n).into_owned())
                    .collect(),
            );
        }
        Some(g)
    }

    /// Adds the quoted names of the `exists` nodes at or below this one
    /// (named `name`) to `out`; false if one below the root is
    /// `non_record`, or a name could be written another way than as its
    /// bytes (with a quote, backslash or control character, or U+FFFD,
    /// which a key with invalid UTF-8 becomes).
    fn names(&self, name: &[u8], out: &mut Vec<Vec<u8>>) -> bool {
        if self.non_record {
            return false;
        }
        if self.exists {
            let plain = std::str::from_utf8(name).is_ok_and(|n| {
                !n.contains('\u{fffd}') && !n.chars().any(|c| c == '"' || c == '\\' || c < ' ')
            });
            if !plain {
                return false;
            }
            out.push([b"\"", name, b"\""].concat());
        }
        self.children.iter().all(|(k, c)| c.names(k, out))
    }

    fn add(&mut self, p: &Projection) {
        if let Some(guard) = p.guard() {
            self.non_record |= guard.non_record;
            for path in &guard.has {
                self.at(path).exists = true;
            }
            self.add(&guard.inner);
            return;
        }
        for n in p.nodes() {
            if !n.types && !n.assert {
                self.at(std::slice::from_ref(&n.name)).add(&n.proj);
            }
        }
    }

    fn at(&mut self, path: &[String]) -> &mut Guards {
        path.iter().fold(self, |n, name| {
            n.children.entry(name.as_bytes().into()).or_default()
        })
    }

    /// Drops the nodes that check nothing; true if this one checks
    /// anything.
    fn prune(&mut self) -> bool {
        self.children.retain(|_, c| c.prune());
        self.non_record || self.exists || !self.children.is_empty()
    }

    /// True if a guard fires for the JSON value `v` (or if `v` isn't
    /// valid, so that building all of it finds the error).
    fn fire(&self, v: &[u8]) -> bool {
        if self.children.is_empty() && !self.exists {
            // Only whether the value is an object (put's usual guard).
            return self.non_record && !is_object(v);
        }
        if let Some(needles) = &self.needles {
            if self.non_record && !is_object(v) {
                return true;
            }
            // A key with an escape may spell a name another way.
            if memchr::memchr(b'\\', v).is_none() && !needles.iter().any(|f| f.find(v).is_some()) {
                return false;
            }
        }
        let mut c = Check {
            next: Some(self),
            frames: Vec::new(),
            skipping: false,
        };
        preorder(v, &mut c).is_err()
    }
}

/// True if the JSON value `v` is an object (if it begins with `{`).
fn is_object(v: &[u8]) -> bool {
    v.iter()
        .find(|c| !matches!(c, b' ' | b'\t' | b'\r' | b'\n'))
        == Some(&b'{')
}

/// Why a [`Check`] stops: a guard fired, or the value isn't valid.
struct Fired;

impl From<ParsingError> for Fired {
    fn from(_: ParsingError) -> Fired {
        Fired
    }
}

/// The parser's callbacks for [`Guards::fire`], which skip what no guard
/// checks and stop with [`Fired`] when one fires.
struct Check<'a> {
    /// The node of the value about to begin.
    next: Option<&'a Guards>,
    /// Each open object's or array's node and whether it's an array.
    frames: Vec<(Option<&'a Guards>, bool)>,
    skipping: bool,
}

impl<'a> Check<'a> {
    /// Begins a value, which is an object if `object`, and returns its
    /// node.
    fn begin(&mut self, object: bool) -> Result<Option<&'a Guards>, Fired> {
        let n = match self.frames.last() {
            Some(&(n, true)) => n,
            _ => self.next,
        };
        if let Some(g) = n
            && (g.exists || (g.non_record && !object))
        {
            return Err(Fired);
        }
        Ok(n)
    }

    fn scalar(&mut self) -> Result<(), Fired> {
        self.begin(false).map(|_| ())
    }

    fn open(&mut self, object: bool) -> Result<(), Fired> {
        let n = self.begin(object)?;
        self.skipping = n.is_none_or(|g| g.children.is_empty());
        self.frames.push((n, !object));
        Ok(())
    }

    fn close(&mut self) -> Result<(), Fired> {
        self.frames.pop();
        self.skipping = false;
        Ok(())
    }
}

impl Visitor for Check<'_> {
    type Error = Fired;

    fn on_null(&mut self) -> Result<(), Fired> {
        self.scalar()
    }

    fn on_bool(&mut self, _: bool) -> Result<(), Fired> {
        self.scalar()
    }

    fn on_string(&mut self, _: &[u8]) -> Result<(), Fired> {
        self.scalar()
    }

    fn on_int64(&mut self, _: i64) -> Result<(), Fired> {
        self.scalar()
    }

    fn on_float64(&mut self, _: f64) -> Result<(), Fired> {
        self.scalar()
    }

    fn on_object_begin(&mut self) -> Result<(), Fired> {
        self.open(true)
    }

    fn on_object_key(&mut self, raw: &[u8]) -> Result<(), Fired> {
        let parent = self.frames.last().and_then(|f| f.0);
        // Looked up as the builder's trie looks up keys.
        self.next = parent.and_then(|g| {
            if std::str::from_utf8(raw).is_ok() {
                g.children.get(raw)
            } else {
                g.children.get(to_string(raw).as_bytes())
            }
        });
        Ok(())
    }

    fn on_object_end(&mut self) -> Result<(), Fired> {
        self.close()
    }

    fn on_array_begin(&mut self) -> Result<(), Fired> {
        self.open(false)
    }

    fn on_array_end(&mut self) -> Result<(), Fired> {
        self.close()
    }

    fn skip(&self) -> bool {
        self.skipping
    }
}

/// `p` without its guards: each guarded projection as its inner one.
fn without_guards(p: &Projection) -> Projection {
    if let Some(g) = p.guard() {
        return without_guards(&g.inner);
    }
    if p.is_all() {
        return Projection::all();
    }
    Projection::of(
        p.nodes()
            .iter()
            .map(|n| ProjectionNode {
                proj: without_guards(&n.proj),
                ..n.clone()
            })
            .collect(),
    )
}

/// An open object or array, for map paths and map detection.
struct Frame<'m> {
    is_map: bool,
    is_array: bool,
    /// The map path node and statistics node.
    path: Option<&'m PathNode>,
    stats: usize,
    /// The current key as read.
    key: Vec<u8>,
}

/// The parser's callbacks (Go's `jsonvec.builder`).
struct Parse<'a, 'm> {
    tree: &'a mut Tree,
    names: &'a mut Names,
    /// The nodes of the values being built, innermost last (`NO` between
    /// an object's keys).
    stack: &'a mut Vec<u32>,
    /// The open objects and arrays, if there are map paths or statistics.
    frames: Vec<Frame<'m>>,
    maps: Option<&'m PathNode>,
    stats: Option<&'a mut Stats>,
    /// A string's conversion.
    buf: String,
    /// With a projection (Go's `projBuilder`), the trie of each open
    /// object's keys (`None` once a key isn't projected), whether the
    /// current key's value isn't projected (so it isn't built), and whether
    /// to skip the object or array just begun.
    proj: Option<&'a Trie>,
    tries: Vec<Option<&'a Trie>>,
    nop: bool,
    skipping: bool,
}

impl<'m> Parse<'_, 'm> {
    #[inline]
    fn top(&self) -> u32 {
        *self.stack.last().unwrap()
    }

    fn tracking(&self) -> bool {
        self.stats.is_some() || self.maps.is_some()
    }

    /// The map path node and statistics node of the value about to begin
    /// (as in [`super::builder`]).
    fn child(&mut self) -> (Option<&'m PathNode>, usize) {
        match self.frames.last() {
            None => (self.maps, 0),
            Some(f) if f.is_array => {
                let node = f.path.and_then(PathNode::elem);
                let stats = match &mut self.stats {
                    Some(s) => s.elem(f.stats),
                    None => 0,
                };
                (node, stats)
            }
            Some(f) => {
                let node = f.path.and_then(|n| n.field(&f.key));
                let stats = match &mut self.stats {
                    Some(s) if f.is_map => s.val(f.stats),
                    Some(s) => s.field(f.stats, &f.key),
                    None => 0,
                };
                (node, stats)
            }
        }
    }
}

impl Visitor for Parse<'_, '_> {
    type Error = Error;

    fn on_null(&mut self) -> Result<(), Error> {
        if self.nop {
            return Ok(());
        }
        let t = self.top();
        self.tree.on_null(t);
        Ok(())
    }

    fn on_bool(&mut self, v: bool) -> Result<(), Error> {
        if self.nop {
            return Ok(());
        }
        let t = self.top();
        self.tree.on_bool(t, v);
        Ok(())
    }

    fn on_string(&mut self, v: &[u8]) -> Result<(), Error> {
        if self.nop {
            return Ok(());
        }
        let t = self.top();
        if v.is_ascii() {
            self.tree.on_string(t, v);
        } else {
            // Go's String.OnString puts strings (but not keys) in NFC.
            self.buf = superdb::nfc(&to_string(v)).into_owned();
            self.tree.on_string(t, self.buf.as_bytes());
        }
        Ok(())
    }

    fn on_int64(&mut self, v: i64) -> Result<(), Error> {
        if self.nop {
            return Ok(());
        }
        let t = self.top();
        self.tree.on_int(t, v);
        Ok(())
    }

    fn on_float64(&mut self, v: f64) -> Result<(), Error> {
        if self.nop {
            return Ok(());
        }
        let t = self.top();
        self.tree.on_float(t, v);
        Ok(())
    }

    fn on_object_begin(&mut self) -> Result<(), Error> {
        if self.proj.is_some() {
            self.tries.push(None);
            if self.nop {
                self.skipping = true;
                return Ok(());
            }
        }
        let t = self.top();
        let mut is_map = false;
        if self.tracking() {
            let (path, stats) = self.child();
            is_map = path.is_some_and(PathNode::is_map);
            if !is_map && let Some(s) = &mut self.stats {
                s.nodes[stats].rows += 1;
            }
            self.frames.push(Frame {
                is_map,
                is_array: false,
                path,
                stats,
                key: Vec::new(),
            });
        }
        if is_map {
            self.tree.begin_map(t);
        } else {
            self.tree.begin_record(t);
        }
        self.stack.push(NO);
        Ok(())
    }

    fn on_object_key(&mut self, raw: &[u8]) -> Result<(), Error> {
        if self.proj.is_some() {
            self.tries.pop();
            let t = self
                .tries
                .last()
                .copied()
                .flatten()
                .expect("the trie of a projected object");
            // A key is looked up as its name, converted as the builder
            // converts it (invalid UTF-8 as U+FFFD), since the projection's
            // paths are names.  (Go looks up the key's bytes, so a key with
            // invalid UTF-8 is never projected; see DIVERGENCES.md.)
            let next = if t.leaf {
                Some(t)
            } else if std::str::from_utf8(raw).is_ok() {
                t.children.get(raw)
            } else {
                t.children.get(to_string(raw).as_bytes())
            };
            self.tries.push(next);
            self.nop = next.is_none();
            if self.nop {
                return Ok(());
            }
        }
        self.stack.pop();
        let t = self.top();
        let res = self.tree.field(t, raw, self.names);
        if let Some(f) = self.frames.last_mut() {
            if !f.is_map
                && let Some(s) = &mut self.stats
            {
                // Go's Record.Field adds the key to the record's keys
                // before its duplicate check.
                s.field(f.stats, raw);
                if res.is_ok() {
                    s.nodes[f.stats].present += 1;
                }
            }
            f.key.clear();
            f.key.extend_from_slice(raw);
        }
        match res {
            Ok(node) => {
                self.stack.push(node);
                Ok(())
            }
            Err(Dup) => Err(Error::new(format!("duplicate field {}", go_quote(raw)))),
        }
    }

    fn on_object_end(&mut self) -> Result<(), Error> {
        if self.proj.is_some() {
            self.tries.pop();
            self.skipping = false;
            if let Some(Some(_)) = self.tries.last() {
                self.nop = false;
            }
            if self.nop {
                return Ok(());
            }
        }
        self.stack.pop();
        let t = self.top();
        self.tree.end_object(t);
        if self.tracking() {
            self.frames.pop();
        }
        Ok(())
    }

    fn on_array_begin(&mut self) -> Result<(), Error> {
        if self.nop {
            self.skipping = true;
            return Ok(());
        }
        let t = self.top();
        if self.tracking() {
            let (path, stats) = self.child();
            self.frames.push(Frame {
                is_map: false,
                is_array: true,
                path,
                stats,
                key: Vec::new(),
            });
        }
        self.tree.begin_array(t);
        let inner = self.tree.enter_array(t);
        self.stack.push(inner);
        Ok(())
    }

    fn on_array_end(&mut self) -> Result<(), Error> {
        if self.nop {
            self.skipping = false;
            return Ok(());
        }
        let inner = self.stack.pop().unwrap();
        let t = self.top();
        self.tree.end_array(t, inner);
        if self.tracking() {
            self.frames.pop();
        }
        Ok(())
    }

    fn skip(&self) -> bool {
        self.skipping
    }
}

/// Runs `f` with stack to spare: values nest up to 4096 deep.
#[inline]
fn grow<R>(f: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(128 * 1024, 2 << 20, f)
}

/// What the subtypes of a batch's super vectors share: the batch's
/// typedefs table, set once it's complete, and its mapping into the
/// query's context, made when first needed (Go's `materializer.typeIDMap`).
struct Shared {
    sctx: Context,
    defs: OnceLock<Arc<TypeDefs>>,
    map: OnceLock<Arc<TypeIdMap>>,
}

/// Go's `subtypesLoader`.
struct Loader {
    shared: Arc<Shared>,
    subtypes: Arc<Vec<u32>>,
}

impl TypesLoader for Loader {
    fn load(&self) -> (Arc<TypeIdMap>, Vec<u32>) {
        let s = &self.shared;
        let map = s.map.get_or_init(|| {
            let defs = s.defs.get().expect("a batch's typedefs").clone();
            Arc::new(TypeIdMap::new(&s.sctx, defs))
        });
        (map.clone(), self.subtypes.as_ref().clone())
    }
}

/// A vector's subtypes, as IDs in the batch's typedefs table, if it has
/// any (if it's of a super type or has one below it).
type Ids = Option<Arc<Vec<u32>>>;

/// Go's `materializer`: makes the vectors of a tree.
struct Mat<'a> {
    sctx: &'a Context,
    names: &'a Names,
    tree: &'a mut Tree,
    defs: TypeDefsBuilder,
    /// The IDs of the types entered with `lookup_type`.
    ids: HashMap<Type, u32>,
    shared: Arc<Shared>,
    /// The types of the table's IDs in a context of their own, as made
    /// (only for unions of subtypes) by `type_of`.
    scratch: Option<Context>,
    types: Vec<Option<Type>>,
    /// Makes plain fused vectors (see [`VectorBuilder::set_plain`]).
    plain: bool,
}

impl Mat<'_> {
    fn value(&mut self, id: u32) -> (Any, Ids) {
        grow(|| match self.tree.take(id) {
            Val::Unknown => unreachable!("a value without a builder"),
            // A bare none is only the element of empty arrays, so it has no
            // values.
            Val::None => (NoneVec::new(0).into(), None),
            Val::Null(n) => (Null::new(n).into(), None),
            Val::Bool(bits) => (Bool::new(bits).into(), None),
            Val::Int(v) => (Int::new(Type::INT64, v).into(), None),
            Val::Float(v) => (Float::new(Type::FLOAT64, v).into(), None),
            Val::Str(t) => (StringVec::new(t).into(), None),
            Val::Union(u) => self.union(*u),
            Val::Array(a) => self.array(*a),
            Val::Record(r) => self.record(*r),
            Val::Map(m) => self.map(*m),
        })
    }

    /// A super vector of `vals` whose fused type is `typ`.
    fn fuse(&self, typ: &Type, vals: Any, subtypes: &Arc<Vec<u32>>) -> Any {
        let loader = Arc::new(Loader {
            shared: self.shared.clone(),
            subtypes: subtypes.clone(),
        });
        let typ = self.sctx.must_lookup_type_super(typ);
        Super::with_loader(self.sctx, typ, loader, vals).into()
    }

    fn union(&mut self, u: Uni) -> (Any, Ids) {
        if self.plain {
            return (self.plain_union(u), None);
        }
        let mut members = vec![NO; u.n as usize];
        for k in 0..KINDS {
            if u.lut[k] != NO {
                members[u.lut[k] as usize] = u.kids[k];
            }
        }
        let mut types = Vec::with_capacity(members.len() + 1);
        let mut vecs = Vec::with_capacity(members.len() + 1);
        let mut dynamic = Vec::with_capacity(members.len());
        let mut fixed = Vec::with_capacity(members.len());
        for m in members {
            let (vec, ids) = self.value(m);
            let t = vec.typ();
            fixed.push(if ids.is_none() {
                self.lookup_type(&t)
            } else {
                0
            });
            dynamic.push(ids);
            types.push(t);
            vecs.push(vec);
        }
        if u.none {
            types.push(Type::MISSING);
            vecs.push(Empty::new(Type::MISSING).into());
        }
        let utyp = self
            .sctx
            .must_lookup_type_union(&superdb::unique_types(types));
        let mut next = vec![0usize; dynamic.len()];
        let subtypes: Vec<u32> = u
            .tags
            .iter()
            .map(|&tag| {
                let t = tag as usize;
                match &dynamic[t] {
                    Some(ids) => {
                        next[t] += 1;
                        ids[next[t] - 1]
                    }
                    None => fixed[t],
                }
            })
            .collect();
        let subtypes = Arc::new(subtypes);
        let vec = Union::new(utyp.clone(), u.tags, vecs);
        (self.fuse(&utyp, vec.into(), &subtypes), Some(subtypes))
    }

    /// A union of a plain fused vector: its members' vectors, and
    /// `missing` if it has a none.
    fn plain_union(&mut self, u: Uni) -> Any {
        let mut members = vec![NO; u.n as usize];
        for k in 0..KINDS {
            if u.lut[k] != NO {
                members[u.lut[k] as usize] = u.kids[k];
            }
        }
        let mut types = Vec::with_capacity(members.len() + 1);
        let mut vecs = Vec::with_capacity(members.len() + 1);
        for m in members {
            let (vec, _) = self.value(m);
            types.push(vec.typ());
            vecs.push(vec);
        }
        if u.none {
            types.push(Type::MISSING);
            vecs.push(Empty::new(Type::MISSING).into());
        }
        let utyp = self
            .sctx
            .must_lookup_type_union(&superdb::unique_types(types));
        Union::new(utyp, u.tags, vecs).into()
    }

    fn array(&mut self, a: Arr) -> (Any, Ids) {
        let (inner, ids) = self.value(a.inner);
        let typ = self.sctx.lookup_type_array(&inner.typ());
        let n = a.offsets.len() - 1;
        let Some(ids) = ids else {
            // The elements have one type.
            return (Array::new(typ, a.offsets, inner).into(), None);
        };
        let subtypes: Vec<u32> = (0..n)
            .map(|k| {
                let elems = &ids[a.offsets[k] as usize..a.offsets[k + 1] as usize];
                let elem = self.elems_id(elems);
                self.defs.bind_type_wrapped(TYPEDEF_ARRAY, elem)
            })
            .collect();
        let subtypes = Arc::new(subtypes);
        let vec = Array::new(typ.clone(), a.offsets, inner);
        (self.fuse(&typ, vec.into(), &subtypes), Some(subtypes))
    }

    /// Go's `mapValue`: as for an array, if the values have more than one
    /// type, each map's subtype has the union of its values' types.
    fn map(&mut self, m: MapB) -> (Any, Ids) {
        let (inner, ids) = if m.elem == NO {
            // Every map is empty.
            (NoneVec::new(0).into(), None)
        } else {
            self.value(m.elem)
        };
        let typ = self.sctx.lookup_type_map(&Type::STRING, &inner.typ());
        let keys: Any = StringVec::new(m.keys).into();
        let Some(ids) = ids else {
            return (Map::new(typ, m.offsets, keys, inner).into(), None);
        };
        let n = m.offsets.len() - 1;
        let subtypes: Vec<u32> = (0..n)
            .map(|k| {
                let vals = &ids[m.offsets[k] as usize..m.offsets[k + 1] as usize];
                let val = self.elems_id(vals);
                self.defs.bind_type_map(Type::STRING.id(), val)
            })
            .collect();
        let subtypes = Arc::new(subtypes);
        let vec = Map::new(typ.clone(), m.offsets, keys, inner);
        (self.fuse(&typ, vec.into(), &subtypes), Some(subtypes))
    }

    /// The ID of the element type of a container whose elements have
    /// subtypes `ids` (Go's `arrayID` and `mapID`): none if there are
    /// none, the type if they're all the same, or else their union.
    fn elems_id(&mut self, ids: &[u32]) -> u32 {
        let Some(&first) = ids.first() else {
            return Type::NONE.id();
        };
        if ids.iter().all(|&id| id == first) {
            return first;
        }
        self.union_id(ids)
    }

    /// Go's `unionID`: the ID of the union of the types of `ids`, whose
    /// members are in canonical order.
    fn union_id(&mut self, ids: &[u32]) -> u32 {
        let mut uniq: Vec<u32> = ids.to_vec();
        uniq.sort_unstable();
        uniq.dedup();
        let mut members: Vec<(Type, u32)> =
            uniq.into_iter().map(|id| (self.type_of(id), id)).collect();
        members.sort_by(|a, b| superdb::compare_types(&a.0, &b.0));
        let ids: Vec<u32> = members.into_iter().map(|(_, id)| id).collect();
        self.defs.bind_type_union(&ids)
    }

    /// The type of `id` in the table, in the scratch context.
    fn type_of(&mut self, id: u32) -> Type {
        if id < FIRST_COMPLEX_ID {
            let p = Primitive::from_id(id).expect("a primitive type ID");
            return Type::Primitive(p);
        }
        let slot = (id - FIRST_COMPLEX_ID) as usize;
        if let Some(Some(t)) = self.types.get(slot) {
            return t.clone();
        }
        let def = self
            .defs
            .type_defs()
            .serialization(id)
            .expect("a typedef")
            .to_vec();
        let mut c = Uvarints(&def[1..]);
        let typ = grow(|| match def[0] {
            TYPEDEF_RECORD => {
                let n = c.next();
                let fields = (0..n)
                    .map(|_| {
                        let name = c.name();
                        Field::new(&name, self.type_of(c.next() as u32))
                    })
                    .collect();
                self.scratch().must_lookup_type_record(fields)
            }
            TYPEDEF_ARRAY => {
                let inner = self.type_of(c.next() as u32);
                self.scratch().lookup_type_array(&inner)
            }
            TYPEDEF_MAP => {
                let k = self.type_of(c.next() as u32);
                let v = self.type_of(c.next() as u32);
                self.scratch().lookup_type_map(&k, &v)
            }
            TYPEDEF_UNION => {
                let n = c.next();
                let types: Vec<Type> = (0..n).map(|_| self.type_of(c.next() as u32)).collect();
                self.scratch().must_lookup_type_union(&types)
            }
            TYPEDEF_SUPER => {
                let inner = self.type_of(c.next() as u32);
                self.scratch().must_lookup_type_super(&inner)
            }
            code => unreachable!("typedef {code} in a JSON batch's table"),
        });
        if self.types.len() <= slot {
            self.types.resize(slot + 1, None);
        }
        self.types[slot] = Some(typ.clone());
        typ
    }

    fn scratch(&mut self) -> &Context {
        self.scratch.get_or_insert_with(Context::new)
    }

    /// Go's `TypeDefsEncoder.LookupType` for the types of the vectors
    /// here: the ID of `t` in the table, which is entered if it's new.
    fn lookup_type(&mut self, t: &Type) -> u32 {
        if let Type::Primitive(_) = t {
            return t.id();
        }
        if let Some(&id) = self.ids.get(t) {
            return id;
        }
        let id = grow(|| match t {
            Type::Record(r) => {
                let ids: Vec<u32> = r.iter().map(|f| self.lookup_type(&f.ty)).collect();
                let names: Vec<&str> = r.iter().map(|f| f.name.as_str()).collect();
                self.defs.bind_type_record(&names, &ids)
            }
            Type::Array(inner) => {
                let id = self.lookup_type(inner);
                self.defs.bind_type_wrapped(TYPEDEF_ARRAY, id)
            }
            Type::Map(kv) => {
                let k = self.lookup_type(&kv.0);
                let v = self.lookup_type(&kv.1);
                self.defs.bind_type_map(k, v)
            }
            Type::Union(types) => {
                let ids: Vec<u32> = types.iter().map(|t| self.lookup_type(t)).collect();
                self.defs.bind_type_union(&ids)
            }
            Type::Super(inner) => {
                let id = self.lookup_type(inner);
                self.defs.bind_type_wrapped(TYPEDEF_SUPER, id)
            }
            _ => unreachable!("type {t} of a JSON vector"),
        });
        self.ids.insert(t.clone(), id);
        id
    }

    fn record(&mut self, r: Rec) -> (Any, Ids) {
        if self.plain {
            return (self.plain_record(r), None);
        }
        // Unless each row's fields are in the order of the fused record's,
        // the record is a super value whose subtypes have each row's order.
        let fuse_here = !r.perms.iter().all(|p| p.windows(2).all(|w| w[0] < w[1]));
        let mut need_ids = fuse_here;
        let n = r.tags.len() as u32;
        let ncols = r.fields.len();
        let mut vecs = Vec::with_capacity(ncols);
        let mut fields = Vec::with_capacity(ncols);
        let mut dynamic: Vec<Ids> = Vec::with_capacity(ncols);
        let mut fixed = vec![0u32; ncols];
        for (i, (rle, &node)) in r.rles.into_iter().zip(&r.fields).enumerate() {
            let runs = rle.end(n);
            let (mut vec, ids) = self.value(node);
            if ids.is_none() {
                fixed[i] = self.lookup_type(&vec.typ());
            } else {
                need_ids = true;
            }
            if !runs.is_empty() {
                need_ids = true;
                vec = self.missing(vec, ids.as_deref(), fixed[i], n, &runs);
            }
            dynamic.push(ids);
            let name = &*self.names.names[r.names[i] as usize];
            fields.push(Field::new(name, vec.typ()));
            vecs.push(vec);
        }
        let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        let subtypes = need_ids.then(|| {
            Arc::new(record_subtypes(
                &mut self.defs,
                &r.perms,
                &names,
                &dynamic,
                &fixed,
                &r.tags,
            ))
        });
        let typ = self.sctx.must_lookup_type_record(fields);
        let vec: Any = Record::new(typ.clone(), vecs, n).into();
        match subtypes {
            None => (vec, None),
            // The fields are in a consistent order and those that vary
            // carry their own super values, so the record isn't fused, but
            // enclosing super values need each row's own type.
            Some(s) if !fuse_here => (vec, Some(s)),
            Some(s) => (self.fuse(&typ, vec, &s), Some(s)),
        }
    }

    /// A record of a plain fused vector: a field that some rows don't have
    /// is a union with `missing`, which is missing in those rows.
    fn plain_record(&mut self, r: Rec) -> Any {
        let n = r.tags.len() as u32;
        let mut vecs = Vec::with_capacity(r.fields.len());
        let mut fields = Vec::with_capacity(r.fields.len());
        for (i, (rle, &node)) in r.rles.into_iter().zip(&r.fields).enumerate() {
            let runs = rle.end(n);
            let (mut vec, _) = self.value(node);
            if !runs.is_empty() {
                vec = Union::none_rle(self.sctx, vec, n, &runs)
                    .expect("runs of a record's field")
                    .into();
            }
            let name = &*self.names.names[r.names[i] as usize];
            fields.push(Field::new(name, vec.typ()));
            vecs.push(vec);
        }
        let typ = self.sctx.must_lookup_type_record(fields);
        Record::new(typ, vecs, n).into()
    }

    /// Go's `missing`: a field that some rows don't have (per `runs`) as
    /// `super((T|none))`, whose subtype is none where it's absent (so
    /// defusing drops the field) and otherwise the field's subtype.
    fn missing(
        &mut self,
        vec: Any,
        ids: Option<&Vec<u32>>,
        fixed: u32,
        n: u32,
        runs: &[u32],
    ) -> Any {
        let vec = match &vec {
            // Flatten to a single super((T1|...|none)) as the fuser does.
            Any::Super(s) => s.values.clone(),
            _ => vec,
        };
        let u = Union::none_rle(self.sctx, vec, n, runs).expect("runs of a record's field");
        // The tags index the union's vectors, not its type's members.
        let missing = u
            .values()
            .iter()
            .position(|v| v.typ() == Type::MISSING)
            .expect("a missing member") as u32;
        let mut next = 0;
        let subtypes: Vec<u32> = u
            .tags()
            .iter()
            .map(|&tag| {
                if tag == missing {
                    Type::MISSING.id()
                } else if let Some(ids) = ids {
                    next += 1;
                    ids[next - 1]
                } else {
                    fixed
                }
            })
            .collect();
        let typ = u.typ.clone();
        self.fuse(&typ, u.into(), &Arc::new(subtypes))
    }
}

/// Go's `makeRecordSubtypes`: the ID of each row's own record type, whose
/// fields are those of its permutation, each of its column's subtype in
/// that row.
fn record_subtypes(
    defs: &mut TypeDefsBuilder,
    perms: &[Box<[u32]>],
    names: &[&str],
    dynamic: &[Ids],
    fixed: &[u32],
    tags: &[u32],
) -> Vec<u32> {
    let perm_names: Vec<Vec<&str>> = perms
        .iter()
        .map(|p| p.iter().map(|&c| names[c as usize]).collect())
        .collect();
    // A permutation whose columns have no subtypes has one type.
    let mut same: Vec<Option<u32>> = vec![None; perms.len()];
    let is_fixed: Vec<bool> = perms
        .iter()
        .map(|p| p.iter().all(|&c| dynamic[c as usize].is_none()))
        .collect();
    let mut next = vec![0usize; dynamic.len()];
    let mut scratch = Vec::new();
    tags.iter()
        .map(|&tag| {
            let t = tag as usize;
            if let Some(id) = same[t] {
                return id;
            }
            scratch.clear();
            for &c in perms[t].iter() {
                let c = c as usize;
                match &dynamic[c] {
                    Some(ids) => {
                        scratch.push(ids[next[c]]);
                        next[c] += 1;
                    }
                    None => scratch.push(fixed[c]),
                }
            }
            let id = defs.bind_type_record(&perm_names[t], &scratch);
            if is_fixed[t] {
                same[t] = Some(id);
            }
            id
        })
        .collect()
}

/// A reader of the uvarints and names of a typedef.
struct Uvarints<'a>(&'a [u8]);

impl Uvarints<'_> {
    fn next(&mut self) -> u64 {
        let mut v = 0u64;
        let mut shift = 0;
        loop {
            let b = self.0[0];
            self.0 = &self.0[1..];
            v |= u64::from(b & 0x7f) << shift;
            if b < 0x80 {
                return v;
            }
            shift += 7;
        }
    }

    fn name(&mut self) -> String {
        let n = self.next() as usize;
        let s = String::from_utf8_lossy(&self.0[..n]).into_owned();
        self.0 = &self.0[n..];
        s
    }
}

/// Builds batches of JSON values into vectors.  A builder keeps the names
/// of the keys it has seen from batch to batch, so each parallel reader
/// has its own.
pub struct VectorBuilder {
    sctx: Context,
    /// The paths of the data to build, if not all of it.
    proj: Option<Trie>,
    /// The projection's guards, if it has any: a value for which one fires
    /// is built whole.
    guards: Option<Guards>,
    names: Names,
    tree: Tree,
    stack: Vec<u32>,
    /// Builds plain fused vectors (see [`set_plain`](Self::set_plain)).
    plain: bool,
    /// Finds more map paths than those given to [`build`](Self::build)
    /// (see [`set_detect_maps`](Self::set_detect_maps)).
    detect_maps: bool,
    /// The subtypes of the last vector built, for tests.
    #[cfg(test)]
    last: Option<(Arc<Shared>, Arc<Vec<u32>>)>,
}

impl VectorBuilder {
    /// A builder whose vectors' types are in `sctx`.
    pub fn new(sctx: &Context) -> VectorBuilder {
        VectorBuilder::with_projection(sctx, &Projection::all())
    }

    /// A builder of only the data in `projection` (as Go's reader takes
    /// it, without type-only nodes), whose vectors' types are in `sctx`.
    /// Only the projected keys of objects are built, and the values of
    /// other keys are skipped without being checked further, as in Go:
    /// splitting the input into values has checked their syntax, but not
    /// their strings' escapes, numbers' range, or keys' uniqueness.
    pub fn with_projection(sctx: &Context, projection: &Projection) -> VectorBuilder {
        let proj = without_guards(projection).no_types();
        let proj = (!proj.is_all()).then(|| Trie::new(&proj.paths()));
        let guards = proj.as_ref().and_then(|_| Guards::of(projection));
        VectorBuilder {
            sctx: sctx.clone(),
            proj,
            guards,
            names: Names::default(),
            tree: Tree::default(),
            stack: Vec::new(),
            plain: false,
            detect_maps: true,
            #[cfg(test)]
            last: None,
        }
    }

    /// Builds plain fused vectors: vectors of the fused type of the
    /// values, without what makes them super vectors, i.e., the values'
    /// own types (their subtypes), the typedefs table they refer to, and
    /// each row's order of its record's fields.  A field that some rows
    /// don't have is still a union with `missing`, and values of several
    /// kinds are still a union, so which rows have a field and the kind of
    /// each value are kept.  An empty array's element type is the fused
    /// element type of the arrays.
    pub fn set_plain(&mut self, plain: bool) {
        self.plain = plain;
    }

    /// Whether [`build`](Self::build) finds more map paths than it's given
    /// (by default it does): without, the objects at the given paths are
    /// maps, and all others are records.
    pub fn set_detect_maps(&mut self, detect: bool) {
        self.detect_maps = detect;
    }

    /// Builds the values of `batch` and returns their vector (`None` if
    /// there are none) and the error, if any, after them: an error in a
    /// value, which ends the values, or else the batch's own.  (Go
    /// discards a batch with an error; see port/DIVERGENCES.md.)  The
    /// objects at the paths of `maps` are built as maps; if more objects
    /// look like maps (see [`MapPaths`]), their paths are added to `maps`
    /// and the batch is built again (as [`super::Reader`] does).
    pub fn build(
        &mut self,
        batch: &Batch,
        maps: Option<&mut MapPaths>,
    ) -> (Option<Any>, Option<Error>) {
        self.names.bound();
        let (n, err) = self.build_tree(batch, maps);
        let vec = (n > 0).then(|| self.materialize());
        (vec, err)
    }

    /// Builds the values of `batch` into the tree, as for
    /// [`build`](Self::build), and returns how many there are and the
    /// error after them.
    fn build_tree(
        &mut self,
        batch: &Batch,
        mut maps: Option<&mut MapPaths>,
    ) -> (usize, Option<Error>) {
        let table = &batch.table;
        let mut n = table.len();
        let mut err = None;
        loop {
            let mut stats = maps
                .as_ref()
                .filter(|_| self.detect_maps)
                .map(|_| Stats::new());
            self.tree.reset();
            let failed = {
                let root = maps.as_deref().and_then(|m| m.root.as_ref());
                self.values(table, n, root, stats.as_mut())
            };
            if let Some((i, e)) = failed {
                // The values before the bad one are built again, without
                // what the bad one built.
                err = Some(preorder_err(i, batch.start, table, e));
                n = i;
                continue;
            }
            if let (Some(m), Some(stats)) = (maps.as_deref_mut(), &stats) {
                let mut more = m.clone();
                if more.detect(stats) {
                    // More objects look like maps: build the batch again
                    // with them as maps.
                    *m = more;
                    continue;
                }
            }
            let err = err.or_else(|| batch.err.as_ref().map(|e| Error::new(e.to_string())));
            return (n, err);
        }
    }

    /// Builds the first `n` values of `table` into the tree, after the
    /// values in it.  Returns the index and error of a value that fails.
    fn values(
        &mut self,
        table: &BytesTable2,
        n: usize,
        maps: Option<&PathNode>,
        stats: Option<&mut Stats>,
    ) -> Option<(usize, Error)> {
        let mut p = Parse {
            tree: &mut self.tree,
            names: &mut self.names,
            stack: &mut self.stack,
            frames: Vec::new(),
            maps,
            stats,
            buf: String::new(),
            proj: self.proj.as_ref(),
            tries: Vec::new(),
            nop: false,
            skipping: false,
        };
        let (proj, guards) = (self.proj.as_ref(), self.guards.as_ref());
        for i in 0..n {
            p.stack.clear();
            p.stack.push(0);
            p.frames.clear();
            p.tries.clear();
            p.proj = proj.filter(|_| !guards.is_some_and(|g| g.fire(table.get(i))));
            if let Some(root) = p.proj {
                p.tries.push(Some(root));
            }
            p.nop = false;
            p.skipping = false;
            if let Err(e) = preorder(table.get(i), &mut p) {
                return Some((i, e));
            }
        }
        None
    }

    /// Go's `Materialize`.
    fn materialize(&mut self) -> Any {
        let shared = Arc::new(Shared {
            sctx: self.sctx.clone(),
            defs: OnceLock::new(),
            map: OnceLock::new(),
        });
        let mut m = Mat {
            sctx: &self.sctx,
            names: &self.names,
            tree: &mut self.tree,
            defs: TypeDefsBuilder::new(),
            ids: HashMap::new(),
            shared: shared.clone(),
            scratch: None,
            types: Vec::new(),
            plain: self.plain,
        };
        let (vec, _ids) = m.value(0);
        let defs = std::mem::take(&mut m.defs);
        drop(m);
        let _ = shared.defs.set(Arc::new(defs.into_type_defs()));
        #[cfg(test)]
        {
            self.last = _ids.map(|ids| (shared, ids));
        }
        vec
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::jsonio::{Reader, ReaderOpts, Stream};

    /// A small xorshift generator, so the cases are reproducible.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }

        fn chance(&mut self, pct: usize) -> bool {
            self.below(100) < pct
        }

        fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
            &xs[self.below(xs.len())]
        }
    }

    /// Numbers that are ints, floats, or neither in interesting ways.
    const NUMBERS: &[&str] = &[
        "0",
        "-0",
        "1",
        "-1",
        "42",
        "9223372036854775807",
        "-9223372036854775808",
        "9223372036854775808",
        "-9223372036854775809",
        "18446744073709551616",
        "1.0",
        "-0.0",
        "0.5",
        "1e3",
        "1E-3",
        "-2.5e+10",
        "1e308",
        "4.9e-324",
        "123456789012345678901234567890",
        "0.1000000000000000055511151231257827",
    ];

    /// String contents (between the quotes), including escapes, surrogates,
    /// invalid UTF-8, and text that NFC changes.
    const STRINGS: &[&[u8]] = &[
        b"",
        b"a",
        b"key1",
        b"hello world",
        b"\\\"\\\\\\/\\b\\f\\n\\r\\t",
        b"\\u0041\\u00e9",
        b"\\ud83d\\ude00",
        b"\\ud83d",
        b"\\ude00x",
        b"\\u0000",
        b"e\\u0301",
        b"e\xcc\x81",
        b"\xc3\xa9",
        b"\xff",
        b"a\xfe\xff",
        b"\xf0\x9f",
        b"\xef\xbf\xbd",
        b"\xe2\x84\xab",
        b"\x01\x1f",
    ];

    /// Keys, some of which collide once converted (see `to_string`).
    const KEYS: &[&[u8]] = &[
        b"a",
        b"b",
        b"c",
        b"k",
        b"s",
        b"v",
        b"",
        b"\xff",
        b"\xfe",
        b"\xef\xbf\xbd",
        b"A\\u0301",
        b"\\u0061",
        b"long_key_name_x",
    ];

    struct Gen {
        rng: Rng,
        out: Vec<u8>,
    }

    impl Gen {
        fn ws(&mut self) {
            if self.rng.chance(10) {
                let w = *self.rng.pick(&[&b" "[..], b"\n", b"\t", b"\r\n", b"  \n "]);
                self.out.extend_from_slice(w);
            }
        }

        fn value(&mut self, depth: usize) {
            self.ws();
            let r = self.rng.below(100);
            match r {
                _ if depth > 5 => self.scalar(),
                0..=34 => self.scalar(),
                35..=59 => self.object(depth),
                60..=79 => self.array(depth),
                80..=82 => self.map_like(depth),
                83 if self.rng.chance(20) => self.deep(),
                _ => self.scalar(),
            }
            self.ws();
        }

        fn scalar(&mut self) {
            match self.rng.below(7) {
                0 => self.out.extend_from_slice(b"null"),
                1 => self.out.extend_from_slice(if self.rng.chance(50) {
                    b"true"
                } else {
                    b"false"
                }),
                2 | 3 => {
                    let n = *self.rng.pick(NUMBERS);
                    self.out.extend_from_slice(n.as_bytes())
                }
                4 => {
                    let n = self.rng.next() as i64 >> self.rng.below(64);
                    self.out.extend_from_slice(n.to_string().as_bytes())
                }
                _ => self.string(),
            }
        }

        fn string(&mut self) {
            self.out.push(b'"');
            let s = *self.rng.pick(STRINGS);
            self.out.extend_from_slice(s);
            self.out.push(b'"');
        }

        fn key(&mut self, k: &[u8]) {
            self.ws();
            self.out.push(b'"');
            self.out.extend_from_slice(k);
            self.out.extend_from_slice(b"\":");
        }

        fn object(&mut self, depth: usize) {
            self.out.push(b'{');
            let n = self.rng.below(5);
            let mut used = Vec::new();
            for i in 0..n {
                if i > 0 {
                    self.out.push(b',');
                }
                // Mostly distinct keys, sometimes a duplicate.
                let mut k = *self.rng.pick(KEYS);
                if used.contains(&k) && !self.rng.chance(3) {
                    k = b"zz";
                    if used.contains(&k) {
                        break;
                    }
                }
                used.push(k);
                self.key(k);
                self.value(depth + 1);
            }
            self.ws();
            self.out.push(b'}');
        }

        /// An object with many keys, which -json.maps may take for a map.
        fn map_like(&mut self, depth: usize) {
            self.out.push(b'{');
            let n = 60 + self.rng.below(10);
            let base = self.rng.below(1000);
            for i in 0..n {
                if i > 0 {
                    self.out.push(b',');
                }
                let k = format!("m{}", base + i * (1 + self.rng.below(3)));
                if self.rng.chance(1) {
                    self.key(b"\xff");
                } else {
                    self.key(k.as_bytes());
                }
                if self.rng.chance(80) {
                    self.scalar();
                } else {
                    self.value(depth + 1);
                }
            }
            self.out.push(b'}');
        }

        fn array(&mut self, depth: usize) {
            self.out.push(b'[');
            let n = self.rng.below(5);
            for i in 0..n {
                if i > 0 {
                    self.out.push(b',');
                }
                self.value(depth + 1);
            }
            self.ws();
            self.out.push(b']');
        }

        /// Deeply nested arrays or objects, sometimes deeper than the
        /// parser allows.
        fn deep(&mut self) {
            let n = *self.rng.pick(&[10, 100, 4095, 4097]);
            let obj = self.rng.chance(50);
            for _ in 0..n {
                self.out
                    .extend_from_slice(if obj { b"{\"a\":" } else { b"[" });
            }
            self.scalar();
            for _ in 0..n {
                self.out.push(if obj { b'}' } else { b']' });
            }
        }

        /// A document: values one after another, maybe with an error.
        fn document(&mut self) -> Vec<u8> {
            self.out.clear();
            let n = self.rng.below(40);
            for _ in 0..n {
                if self.rng.chance(2) {
                    // Garbage or a truncated value.
                    let junk = *self.rng.pick(&[
                        &b"x"[..],
                        b"{\"a\":",
                        b"[1,]",
                        b"{\"a\" 1}",
                        b"\"\\x\"",
                        b"tru",
                        b"1.",
                        b"-",
                        b"{\"a\":1}}",
                        b"]",
                    ]);
                    self.out.extend_from_slice(junk);
                    self.out.push(b'\n');
                    continue;
                }
                self.value(0);
                self.out.push(b'\n');
            }
            std::mem::take(&mut self.out)
        }
    }

    /// What reading `input` gives: each batch's values, as each value
    /// and its type in SUP, or an error.
    type Outcome = Vec<Result<Vec<(String, String)>, String>>;

    fn describe(sctx: &Context, vals: &[superdb::Value]) -> Vec<(String, String)> {
        vals.iter()
            .map(|v| (v.to_string(), v.typ(sctx).to_string()))
            .collect()
    }

    /// The value reader's values, a batch at a time.
    fn by_values(sctx: &Context, input: &[u8], cap: usize, opts: &ReaderOpts) -> Outcome {
        let mut r = Reader::new(input, cap, opts.clone());
        let mut out = Vec::new();
        loop {
            match r.pull() {
                Ok(Some(vals)) => {
                    if vals.is_empty() {
                        continue;
                    }
                    out.push(Ok(describe(sctx, &vals)));
                }
                Ok(None) => return out,
                Err(e) => {
                    out.push(Err(e.to_string()));
                    return out;
                }
            }
        }
    }

    /// The values of the vectors that a [`VectorBuilder`] builds from the
    /// batches of a [`Stream`], defused, as writers defuse them.
    fn by_vectors(sctx: &Context, input: &[u8], cap: usize, opts: &ReaderOpts) -> Outcome {
        by_vectors_of(sctx, input, cap, opts, &Projection::all())
    }

    fn by_vectors_of(
        sctx: &Context,
        input: &[u8],
        cap: usize,
        opts: &ReaderOpts,
        projection: &Projection,
    ) -> Outcome {
        let cap = if cap == 0 {
            super::super::DEFAULT_INPUT_CAP
        } else {
            cap
        };
        let byte_cap = if opts.input_cap_bytes == 0 {
            super::super::DEFAULT_BYTE_CAP
        } else {
            opts.input_cap_bytes
        };
        let s = Stream::new(input, cap, byte_cap);
        let mut b = VectorBuilder::with_projection(sctx, projection);
        let mut maps = opts.maps.then(MapPaths::default);
        let mut out = Vec::new();
        for batch in s {
            let (vec, err) = b.build(&batch, maps.as_mut());
            if let Some(vec) = vec {
                let vals: Vec<superdb::Value> = superdb_vector::to_values(&vec)
                    .expect("values of a vector")
                    .iter()
                    .map(|v| v.defuse(sctx).expect("defused value"))
                    .collect();
                let mut got = describe(sctx, &vals);
                // Each value's type as its subtype says (rather than as its
                // defused value has it).
                if let Some((shared, ids)) = b.last.take() {
                    let loader = Arc::new(Loader {
                        shared,
                        subtypes: ids,
                    });
                    let types = superdb_vector::TypeValue::with_loader(sctx, loader);
                    for (slot, g) in got.iter_mut().enumerate() {
                        let t = types.value(slot as u32).to_string();
                        assert_eq!(t, g.1, "subtype of value {slot}: {}", g.0);
                    }
                }
                out.push(Ok(got));
            }
            if let Some(e) = err {
                out.push(Err(e.to_string()));
                return out;
            }
        }
        out
    }

    fn check(seed: u64, input: &[u8]) {
        let mut rng = Rng(seed | 1);
        for _ in 0..3 {
            let cap = *rng.pick(&[0, 1, 2, 3, 7, 1000]);
            let opts = ReaderOpts {
                input_cap_bytes: *rng.pick(&[0, 1, 50, 300]),
                maps: rng.chance(30),
            };
            let sctx = Context::new();
            let want = by_values(&sctx, input, cap, &opts);
            let got = by_vectors(&sctx, input, cap, &opts);
            if want != got {
                for (i, (w, g)) in want.iter().zip(got.iter()).enumerate() {
                    if w != g {
                        panic!(
                            "seed {seed} cap {cap} {opts:?}: batch {i} differs\ninput: {}\nwant {w:#?}\ngot {g:#?}",
                            String::from_utf8_lossy(input)
                        );
                    }
                }
                panic!(
                    "seed {seed} cap {cap} {opts:?}: {} batches, want {}\ninput: {}",
                    got.len(),
                    want.len(),
                    String::from_utf8_lossy(input)
                );
            }
        }
    }

    /// `v` with only the data in `t`, as a projection builds it: only the
    /// projected fields of records, through arrays.
    fn cut(sctx: &Context, v: &superdb::Value, t: &Trie) -> superdb::Value {
        use superdb::Value;
        match v {
            Value::Record(fields) if !t.leaf => Value::Record(
                fields
                    .iter()
                    .filter_map(|(k, v)| {
                        let c = t.children.get(k.as_bytes())?;
                        Some((k.clone(), cut(sctx, v, c)))
                    })
                    .collect(),
            ),
            Value::Array(_, elems) => {
                let elems = elems
                    .iter()
                    .map(|e| match e {
                        Value::Union(_, inner) => cut(sctx, inner, t),
                        e => cut(sctx, e, t),
                    })
                    .collect();
                let (typ, elems) = super::super::builder::elements(sctx, elems);
                Value::Array(typ, elems)
            }
            v => v.clone(),
        }
    }

    // With a projection, the vectors have the values of the value reader
    // with only the projected data.  Data that isn't projected is skipped
    // without being checked, so only inputs without errors are compared.
    fn check_projection(seed: u64, input: &[u8]) {
        let mut rng = Rng(seed | 1);
        let paths: &[&[&[&str]]] = &[
            &[],
            &[&["a"]],
            &[&["a", "b"]],
            &[&["b"], &["c", "a"]],
            &[&["a"], &["a", "c"]],
            &[&["k", "v"], &["s"]],
            &[&["\u{fffd}"], &["a", "\u{fffd}"]],
        ];
        for _ in 0..2 {
            let p = *rng.pick(paths);
            let paths: Vec<Vec<String>> = p
                .iter()
                .map(|p| p.iter().map(|s| s.to_string()).collect())
                .collect();
            let projection = if paths.is_empty() {
                Projection::none()
            } else {
                Projection::new(&paths)
            };
            let cap = *rng.pick(&[0, 1, 3, 1000]);
            let opts = ReaderOpts::default();
            let sctx = Context::new();
            let want = by_values(&sctx, input, cap, &opts);
            if want.iter().any(Result::is_err) {
                continue;
            }
            // The projection's paths (e.g., a and a.c are a.c).
            let trie = Trie::new(&projection.paths());
            let want: Outcome = {
                let mut r = Reader::new(input, cap, opts.clone());
                let mut out = Vec::new();
                while let Some(vals) = r.pull().expect("values") {
                    if vals.is_empty() {
                        continue;
                    }
                    let vals: Vec<_> = vals.iter().map(|v| cut(&sctx, v, &trie)).collect();
                    out.push(Ok(describe(&sctx, &vals)));
                }
                out
            };
            let got = by_vectors_of(&sctx, input, cap, &opts, &projection);
            assert_eq!(
                want,
                got,
                "seed {seed} cap {cap} projection {paths:?}\ninput: {}",
                String::from_utf8_lossy(input)
            );
        }
    }

    // On input whose keys keep changing, the names are forgotten once
    // there are too many, between batches, and the values stay right.
    #[test]
    fn names_are_bounded() {
        let sctx = Context::new();
        let mut b = VectorBuilder::new(&sctx);
        let mut most = 0;
        for i in 0..40 {
            // One value per batch with 2000 keys of its own.
            let keys: Vec<String> = (0..2000)
                .map(|j| format!("\"k{}\":{j}", i * 2000 + j))
                .collect();
            let input = format!("{{{}}}", keys.join(","));
            let mut s = Stream::new(input.as_bytes(), 1 << 20, 1 << 30);
            let batch = s.next().expect("a batch");
            let (vec, err) = b.build(&batch, None);
            assert!(err.is_none());
            let vals = superdb_vector::to_values(&vec.expect("a vector")).expect("values");
            let val = vals[0].defuse(&sctx).expect("defused");
            let superdb::Value::Record(fields) = &val else {
                panic!("not a record");
            };
            assert_eq!(fields.len(), 2000);
            assert_eq!(fields[1999].0, format!("k{}", i * 2000 + 1999));
            most = most.max(b.names.names.len());
        }
        assert!(most <= MAX_NAMES + 2000, "{most} names");
    }

    #[test]
    fn projections() {
        let cases: u64 = superdb_testutil::scaled(400, 20000);
        for seed in 1..=cases {
            let mut g = Gen {
                rng: Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15)),
                out: Vec::new(),
            };
            let input = g.document();
            check_projection(seed, &input);
        }
        // The containers in the values of keys that aren't projected are
        // skipped without being checked, and those keys aren't checked for
        // duplicates, as in Go.  (Their strings and numbers are parsed.)
        let input = br#"{"a":1,"b":[1e400,"\x",{"c":1,"c":2}],"b":2}"#;
        let sctx = Context::new();
        let got = by_vectors_of(
            &sctx,
            input,
            0,
            &ReaderOpts::default(),
            &Projection::new(&[vec!["a".to_string()]]),
        );
        assert_eq!(
            got,
            vec![Ok(vec![("{a:1}".to_string(), "{a:int64}".to_string())])]
        );
        // A key with invalid UTF-8 is projected by its name, as converted.
        let got = by_vectors_of(
            &sctx,
            b"{\"a\xff\":1,\"b\":2}",
            0,
            &ReaderOpts::default(),
            &Projection::new(&[vec!["a\u{fffd}".to_string()]]),
        );
        let want = by_values(&sctx, b"{\"a\xff\":1}", 0, &ReaderOpts::default());
        assert_eq!(got, want);
        assert_eq!(want[0].as_ref().map(Vec::len), Ok(1));
    }

    // A value for which a guard fires is built whole (put and rename need
    // all of it); others only as projected.
    #[test]
    fn guards() {
        let p = |s: &str| s.split('.').map(str::to_string).collect::<Vec<_>>();
        let g = Guards::of(
            &Projection::new(&[p("x")])
                .insert_guard(&[], true, vec![p("b")])
                .insert_guard(&p("a"), true, vec![p("c.d")]),
        )
        .unwrap();
        for (v, want) in [
            (r#"{"x":1}"#, false),
            (r#" {"x":1,"y":{"b":1}}"#, false),
            (r#"{"b":null}"#, true),
            (r#"[{"x":1}]"#, true),
            ("1", true),
            (r#"{"a":{"c":1}}"#, false),
            (r#"{"a":{"c":{"d":1}}}"#, true),
            (r#"{"a":5}"#, true),
            // Arrays are passed through, so this fires though rename
            // wouldn't need it to.
            (r#"{"a":{"c":[{"d":1}]}}"#, true),
            (r#"{"a":{"c":[1,{"e":1}]}}"#, false),
            // Not valid: built whole, which finds the error.
            (r#"{"b""#, true),
        ] {
            assert_eq!(g.fire(v.as_bytes()), want, "{v}");
        }
        assert!(g.needles.is_none(), "a non_record below the root");
        // Rename's guard (with put's): the needle prefilter, which falls
        // back to the walk where a key may be spelled with an escape.
        let g = Guards::of(&Projection::new(&[p("x")]).insert_guard(
            &[],
            true,
            vec![p("b"), p("a/c.d")],
        ))
        .unwrap();
        assert_eq!(g.needles.as_ref().map(Vec::len), Some(2));
        for (v, want) in [
            (r#"{"x":1}"#, false),
            (r#"[{"b":1}]"#, true),
            // The needle is there, but not as a key.
            (r#"{"x":"b","y":{"b":1}}"#, false),
            (r#"{"b":1}"#, true),
            (r#"{"\u0062":1}"#, true),
            (r#"{"a\/c":{"d":1}}"#, true),
            (r#"{"a\/c":{"e":1}}"#, false),
        ] {
            assert_eq!(g.fire(v.as_bytes()), want, "{v}");
        }
        // A name a key with invalid UTF-8 may become: no prefilter.
        let g =
            Guards::of(&Projection::new(&[p("x")]).insert_guard(&[], false, vec![p("b\u{fffd}")]))
                .unwrap();
        assert!(g.needles.is_none());
        assert!(g.fire(b"{\"b\xff\":1}"));
        // Only put's guard: whether the value is an object.
        let g = Guards::of(&Projection::new(&[p("x")]).insert_guard(&[], true, vec![])).unwrap();
        for (v, want) in [(" \n{\"y\":1}", false), ("[1]", true), ("null", true)] {
            assert_eq!(g.fire(v.as_bytes()), want, "{v}");
        }
        let sctx = Context::new();
        let got = by_vectors_of(
            &sctx,
            br#"{"x":1,"y":2} {"x":1,"b":2} [{"x":1,"y":2}]"#,
            0,
            &ReaderOpts::default(),
            &Projection::new(&[p("x")]).insert_guard(&[], true, vec![p("b")]),
        );
        let vals: Vec<_> = got[0]
            .as_ref()
            .unwrap()
            .iter()
            .map(|v| v.0.as_str())
            .collect();
        assert_eq!(vals, ["{x:1}", "{x:1,b:2}", "[{x:1,y:2}]"]);
    }

    // The vector builder's vectors, defused, are the values of the value
    // reader, with their types, batch by batch, with the same errors.
    #[test]
    fn same_as_values() {
        let cases: u64 = superdb_testutil::scaled(400, 20000);
        for seed in 1..=cases {
            let mut g = Gen {
                rng: Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15)),
                out: Vec::new(),
            };
            let input = g.document();
            check(seed, &input);
        }
    }

    // Hand-picked inputs.
    #[test]
    fn same_as_values_examples() {
        let inputs: &[&[u8]] = &[
            b"",
            b"\n\n",
            b"{}",
            b"[]",
            b"[[]]",
            b"[[],[1]]",
            b"[1,\"a\",1.5,null,true,{},[]]",
            b"[1,\"a\"]\n[\"a\",1]\n[1]\n",
            b"[[1],[\"a\"],[1,\"a\"]]",
            b"{\"a\":1}{\"a\":\"x\"}{\"a\":1}",
            b"{\"a\":1,\"b\":2}{\"b\":2,\"a\":1}",
            b"{\"a\":{\"b\":[{\"c\":1},{\"c\":\"x\"},{\"d\":null}]}}",
            b"{\"a\":1,\"a\":2}",
            b"1\n2\n{\"a\":1,\"a\":2}\n4\n",
            b"{\"\xff\":1,\"\xfe\":2}",
            b"{\"a\xff\":1,\"a\xef\xbf\xbd\":2}",
            b"\"e\\u0301\"\n{\"e\\u0301\":\"e\\u0301\"}",
            b"-0\n0\n-0.0\n1e400\n",
            b"9223372036854775807 9223372036854775808 -9223372036854775809",
            b"1\nx\n3\n",
            b"[1,\n\"\\x\"]",
            b"{\"a\":[1,2,3],\"b\":[\"x\"]}\n{\"a\":[],\"b\":[1.5,null]}",
        ];
        for (i, input) in inputs.iter().enumerate() {
            check(i as u64 + 1, input);
        }
    }

    // Maps, including maps of maps and arrays of maps.
    #[test]
    fn same_as_values_maps() {
        let obj = |p: &str, v: &str| {
            let mut s = String::from("{");
            for i in 0..70 {
                if i > 0 {
                    s.push(',');
                }
                s.push_str(&format!("\"{p}{i}\":{v}"));
            }
            s.push('}');
            s
        };
        let inner = obj("i", "1");
        let mut input = String::new();
        for k in 0..4 {
            input.push_str(&obj(&format!("k{k}_"), &inner));
            input.push('\n');
            input.push_str(&format!("[{},{}]\n", obj("x", "\"s\""), obj("y", "2.5")));
            input.push_str(&format!(
                "{{\"m\":{}}}\n",
                obj(&format!("z{k}"), "[1,\"a\"]")
            ));
        }
        for seed in 1..20 {
            check(seed, input.as_bytes());
        }
    }

    /// A plain fused vector has the fused type, without super values, and
    /// keeps which rows have each field and each value's kind.
    #[test]
    fn plain() {
        let sctx = Context::new();
        let input = br#"{"a":1,"c":[]} {"b":"x","a":null} {"a":2,"c":[1,"y"]}"#;
        let mut b = VectorBuilder::new(&sctx);
        b.set_plain(true);
        let batch = Stream::new(&input[..], 100, 1 << 20).next().unwrap();
        let vec = b.build(&batch, None).0.unwrap();
        assert_eq!(
            vec.typ().to_string(),
            "{a:int64|null,c:missing|[int64|string|missing],b:string|missing}"
        );
        let Any::Record(r) = &vec else {
            panic!("not a record")
        };
        let Any::Union(c) = &r.fields[1] else {
            panic!("not a union")
        };
        assert_eq!(c.tags(), [0, 1, 0]);
        let Any::Union(a) = &r.fields[0] else {
            panic!("not a union")
        };
        assert_eq!(a.len(), 3);
    }
}

//! The builders of a batch, the parser's callbacks that fill them, and the
//! vectors they make.
//!
//! As in the fused reader (`superdb_sio::jsonio::VectorBuilder`), the
//! builders are nodes in a vector that refer to each other by index, and
//! each is made when the first value arrives at its position.  Unlike the
//! fused reader's, a node's type is fixed by its plan: a record node has a
//! column for each field of its type, a union node a builder for each of
//! its members, and a leaf node the scalars that arrive, kept by kind and
//! cast to its type when the batch is done.
//!
//! A value whose cast wouldn't come out as a value of its position's type
//! (a type mismatch, an absent field that isn't optional, a null where the
//! type doesn't admit one, a union member that only a value-by-value cast
//! can pick, or a scalar whose cast fails) makes its row *bad*: the rest of
//! the row is parsed only to check it (as the fused reader would, for the
//! same errors), and the batch is built again without the row, which is
//! read by the slow path (see [`super::TypedBuilder`]).

use std::collections::{HashMap, HashSet};

use superdb::Type;
use superdb_sio::Error;
use superdb_sio::jsonio::{go_quote, to_string, value_type};
use superdb_sio::sonic::visitor::Visitor;
use superdb_vector::bitvec::Bits;
use superdb_vector::types::{OPTION_NONE_TAG, OPTION_SOME_TAG};
use superdb_vector::{
    Any, Array, Bool, BytesTable, Dynamic, Empty, Float, Int, Map, Named, NoneVec, Null, OptionVec,
    Record, StringVec, Union, merge_same_types, normalize_set, pick, scode, type_at,
};

use super::plan::{
    K_BOOL, K_FLOAT, K_INT, K_NULL, K_STRING, Plan, PlanId, Plans, SCALARS, member_for,
};
use super::shape::{Hasher, Keys, Shape};
use crate::context::Context;
use crate::expr::cast::cast;

/// No node.
const NO: u32 = u32::MAX;

/// No kind (of a leaf with no values).
const NO_KIND: u8 = u8::MAX;

/// The builders of a batch.
#[derive(Default)]
pub(super) struct Tree {
    nodes: Vec<Node>,
}

struct Node {
    plan: PlanId,
    b: B,
}

/// A node's builder.
enum B {
    Leaf(Box<Leaf>),
    /// The inner node of a named type.
    Named(u32),
    Record(Box<Rec>),
    Array(Box<Arr>),
    Map(Box<MapB>),
    Option(Box<Opt>),
    Union(Box<Uni>),
    /// A leaf's vector, once cast (see [`materialize`]).
    Done(Any),
}

/// The scalars of a leaf, by kind, in the order they arrived (`tags`, once
/// a second kind arrives).
struct Leaf {
    len: u32,
    nulls: u32,
    bools: Bits,
    ints: Vec<i64>,
    floats: Vec<f64>,
    strs: BytesTable,
    /// The row of each value of a kind that must be cast, so that a value
    /// whose cast fails makes its row bad.
    rows: [Vec<u32>; SCALARS],
    first: u8,
    tags: Option<Vec<u8>>,
}

impl Leaf {
    fn new() -> Leaf {
        Leaf {
            len: 0,
            nulls: 0,
            bools: Bits::default(),
            ints: Vec::new(),
            floats: Vec::new(),
            strs: BytesTable::new_empty(0),
            rows: Default::default(),
            first: NO_KIND,
            tags: None,
        }
    }

    #[inline]
    fn tag(&mut self, k: usize) {
        let k = k as u8;
        match &mut self.tags {
            Some(tags) => tags.push(k),
            None if self.first == k => {}
            None if self.first == NO_KIND => self.first = k,
            None => {
                let mut tags = vec![self.first; self.len as usize];
                tags.push(k);
                self.tags = Some(tags);
            }
        }
        self.len += 1;
    }
}

/// A record builder: a column (node) for each field of its type.
struct Rec {
    fields: Vec<u32>,
    /// The row each field was last seen in, to find duplicates and absent
    /// fields, and how many the current row has.
    seen: Vec<u32>,
    nseen: u32,
    rows: u32,
    /// The field that followed each field last time and the first field
    /// last time, which predict a row's keys without hashing.
    succ: Vec<u32>,
    first: u32,
    last: u32,
    /// The keys of the current row that aren't fields, to find
    /// duplicates.
    extra: Keys2,
}

impl Rec {
    fn new(n: usize) -> Rec {
        Rec {
            fields: vec![NO; n],
            seen: vec![0; n],
            nseen: 0,
            rows: 0,
            succ: vec![NO; n],
            first: NO,
            last: NO,
            extra: Keys2::default(),
        }
    }
}

/// The names of an object's keys, to find duplicates (as the fused reader
/// finds them: after conversion, so keys that differ only in invalid UTF-8
/// are the same).
#[derive(Default)]
struct Keys2 {
    list: Vec<String>,
    set: Option<HashSet<String>>,
}

/// The number of keys an object has before its duplicate check hashes
/// them (as the fused reader's).
const SEEN_MIN: usize = 16;

impl Keys2 {
    fn clear(&mut self) {
        self.list.clear();
        self.set = None;
    }

    /// Adds `name`; false if it's there already.
    fn insert(&mut self, name: String) -> bool {
        if let Some(set) = &mut self.set {
            return set.insert(name);
        }
        if self.list.contains(&name) {
            return false;
        }
        self.list.push(name);
        if self.list.len() >= SEEN_MIN {
            self.set = Some(self.list.drain(..).collect());
        }
        true
    }
}

struct Arr {
    offsets: Vec<u32>,
    elem: u32,
}

/// A map builder: an object's keys and values as a map's entries, sorted
/// as the cast sorts them (by their keys' tagged encodings).
struct MapB {
    offsets: Vec<u32>,
    key: u32,
    val: u32,
    entries: u32,
    keys: Keys2,
    /// The current object's entries' keys (encoded) and indexes.
    scratch: Vec<(Vec<u8>, u32)>,
    /// The entries in sorted order, and whether that isn't their order.
    perm: Vec<u32>,
    permuted: bool,
}

struct Opt {
    tags: Vec<u32>,
    inner: u32,
    nones: u32,
}

struct Uni {
    tags: Vec<u32>,
    members: Vec<u32>,
}

impl Tree {
    /// Empties the tree, leaving the root, a node of plan 0.
    pub(super) fn reset(&mut self, plans: &Plans) {
        self.nodes.clear();
        self.add(plans, 0);
    }

    fn add(&mut self, plans: &Plans, plan: PlanId) -> u32 {
        let b = match plans.get(plan) {
            Plan::Leaf { .. } => B::Leaf(Box::new(Leaf::new())),
            Plan::Named { .. } => B::Named(NO),
            Plan::Record { fields, .. } => B::Record(Box::new(Rec::new(fields.len()))),
            Plan::Array { .. } => B::Array(Box::new(Arr {
                offsets: vec![0],
                elem: NO,
            })),
            Plan::Map { .. } => B::Map(Box::new(MapB {
                offsets: vec![0],
                key: NO,
                val: NO,
                entries: 0,
                keys: Keys2::default(),
                scratch: Vec::new(),
                perm: Vec::new(),
                permuted: false,
            })),
            Plan::Option { .. } => B::Option(Box::new(Opt {
                tags: Vec::new(),
                inner: NO,
                nones: 0,
            })),
            Plan::Union { members, .. } => B::Union(Box::new(Uni {
                tags: Vec::new(),
                members: vec![NO; members.len()],
            })),
        };
        self.nodes.push(Node { plan, b });
        (self.nodes.len() - 1) as u32
    }

    /// The child of `id` in the slot `slot` picks, made with plan `plan`
    /// if it's new.
    #[inline]
    fn child(
        &mut self,
        plans: &Plans,
        id: u32,
        plan: PlanId,
        slot: impl Fn(&mut B) -> &mut u32,
    ) -> u32 {
        let c = *slot(&mut self.nodes[id as usize].b);
        if c != NO {
            return c;
        }
        let c = self.add(plans, plan);
        *slot(&mut self.nodes[id as usize].b) = c;
        c
    }

    /// The number of values in node `id`.
    fn len(&self, mut id: u32) -> u32 {
        loop {
            if id == NO {
                return 0;
            }
            return match &self.nodes[id as usize].b {
                B::Leaf(l) => l.len,
                B::Named(inner) => {
                    id = *inner;
                    continue;
                }
                B::Record(r) => r.rows,
                B::Array(a) => a.offsets.len() as u32 - 1,
                B::Map(m) => m.offsets.len() as u32 - 1,
                B::Option(o) => o.tags.len() as u32,
                B::Union(u) => u.tags.len() as u32,
                B::Done(v) => v.len(),
            };
        }
    }
}

/// The union choices for records and arrays, by union plan and shape,
/// which last from batch to batch.
pub(super) struct Choices {
    map: HashMap<(PlanId, Shape), Option<u32>>,
    hasher: Hasher,
    /// How many shapes were looked up and how many weren't there.
    pub lookups: u64,
    pub misses: u64,
}

/// The most choices [`Choices`] keeps: on input whose shapes keep
/// changing, it would otherwise grow without bound.
const MAX_CHOICES: usize = 1 << 16;

impl Choices {
    pub(super) fn new() -> Choices {
        Choices {
            map: HashMap::new(),
            hasher: Hasher::new(Keys::new()),
            lookups: 0,
            misses: 0,
        }
    }
}

/// Where a value goes.
#[derive(Clone, Copy)]
enum Target {
    Node(u32),
    /// Nowhere: it's only checked.
    Sink,
}

/// An open object or array.
enum Frame {
    Rec(u32),
    Arr {
        arr: u32,
        elem: u32,
    },
    Map(u32),
    /// An object that isn't built, whose keys are checked for duplicates.
    Sink(Keys2),
    /// An array that isn't built.
    SinkArr,
}

/// The parser's callbacks, which build one row (one JSON value) at a time.
pub(super) struct Parse<'a> {
    plans: &'a Plans,
    tree: &'a mut Tree,
    choices: &'a mut Choices,
    sctx: &'a superdb::Context,
    /// The current row's index in the batch, and whether it's bad.
    row: u32,
    bad: bool,
    frames: Vec<Frame>,
    /// Where the value of the key just read goes.
    pending: Target,
    /// Where the object or array about to begin goes (see
    /// [`Visitor::on_container`]).
    resolved: Target,
    /// A string's conversion.
    buf: String,
    /// A key's tagged encoding.
    enc: Vec<u8>,
}

/// Where [`Parse::resolve`] puts a value.
enum Place {
    /// In this record, array, map or leaf node.
    Node(u32),
    /// It was a none, which is placed already.
    Done,
    /// Nowhere: the row is bad.
    Bad,
}

impl<'a> Parse<'a> {
    pub(super) fn new(
        plans: &'a Plans,
        tree: &'a mut Tree,
        choices: &'a mut Choices,
        sctx: &'a superdb::Context,
    ) -> Parse<'a> {
        Parse {
            plans,
            tree,
            choices,
            sctx,
            row: 0,
            bad: false,
            frames: Vec::new(),
            pending: Target::Sink,
            resolved: Target::Sink,
            buf: String::new(),
            enc: Vec::new(),
        }
    }

    /// Builds row `row`, the JSON value `json`.  Returns false if the row
    /// is bad (and partly built), or the error in it.
    pub(super) fn row(&mut self, row: u32, json: &[u8]) -> Result<bool, Error> {
        self.row = row;
        self.bad = false;
        self.frames.clear();
        self.pending = Target::Sink;
        superdb_sio::sonic::visitor::preorder(json, self)?;
        Ok(!self.bad)
    }

    fn fail(&mut self) {
        self.bad = true;
    }

    /// Where the next value goes.
    #[inline]
    fn target(&self) -> Target {
        if self.bad {
            return Target::Sink;
        }
        match self.frames.last() {
            None => Target::Node(0),
            Some(Frame::Arr { elem, .. }) => Target::Node(*elem),
            Some(_) => self.pending,
        }
    }

    /// Follows a value of kind `kind` (a scalar kind, or `None` for a
    /// record or array whose JSON is `src`) from node `id` through named,
    /// option and union nodes to the node that builds it, adding the tags
    /// on the way.
    fn resolve(&mut self, mut id: u32, kind: Option<usize>, src: &[u8]) -> Place {
        loop {
            let plan_id = self.tree.nodes[id as usize].plan;
            match self.plans.get(plan_id) {
                Plan::Named { inner, .. } => {
                    if kind == Some(K_NULL) {
                        return Place::Bad;
                    }
                    id = self.tree.child(self.plans, id, *inner, |b| match b {
                        B::Named(c) => c,
                        _ => unreachable!(),
                    });
                }
                Plan::Option {
                    inner,
                    null_is_none,
                    ..
                } => {
                    let B::Option(o) = &mut self.tree.nodes[id as usize].b else {
                        unreachable!()
                    };
                    if kind == Some(K_NULL) && *null_is_none {
                        o.tags.push(OPTION_NONE_TAG);
                        o.nones += 1;
                        return Place::Done;
                    }
                    o.tags.push(OPTION_SOME_TAG);
                    id = self.tree.child(self.plans, id, *inner, |b| match b {
                        B::Option(o) => &mut o.inner,
                        _ => unreachable!(),
                    });
                }
                Plan::Union {
                    members,
                    scalars,
                    container,
                    ..
                } => {
                    let m = match kind {
                        Some(k) => scalars[k],
                        None => container.or_else(|| self.decide(plan_id, src)),
                    };
                    let Some(m) = m else {
                        return Place::Bad;
                    };
                    let B::Union(u) = &mut self.tree.nodes[id as usize].b else {
                        unreachable!()
                    };
                    u.tags.push(m);
                    let plan = members[m as usize];
                    id = self.tree.child(self.plans, id, plan, |b| match b {
                        B::Union(u) => &mut u.members[m as usize],
                        _ => unreachable!(),
                    });
                }
                _ => return Place::Node(id),
            }
        }
    }

    /// The member of the union of plan `plan` that the record or array in
    /// `src` is cast to (`None` if the cast picks it value by value).
    fn decide(&mut self, plan: PlanId, src: &[u8]) -> Option<u32> {
        let c = &mut *self.choices;
        // An invalid value is left to the parse to find.
        let shape = c.hasher.shape(src)?;
        c.lookups += 1;
        if let Some(&m) = c.map.get(&(plan, shape)) {
            return m;
        }
        c.misses += 1;
        let typ = value_type(self.sctx, src).ok()?;
        let m = member_for(&typ, self.plans.get(plan).typ());
        if c.map.len() >= MAX_CHOICES {
            c.map.clear();
        }
        c.map.insert((plan, shape), m);
        m
    }

    /// Adds a scalar of kind `k` to where it goes, with `add`.
    #[inline]
    fn scalar(&mut self, target: Target, k: usize, add: impl FnOnce(&mut Leaf)) {
        let Target::Node(id) = target else {
            return;
        };
        let id = match self.resolve(id, Some(k), &[]) {
            Place::Node(id) => id,
            Place::Done => return,
            Place::Bad => return self.fail(),
        };
        let node = &mut self.tree.nodes[id as usize];
        let (
            B::Leaf(l),
            Plan::Leaf {
                ident, null_bad, ..
            },
        ) = (&mut node.b, self.plans.get(node.plan))
        else {
            // A scalar where a record, array or map goes.
            return self.fail();
        };
        if k == K_NULL && *null_bad {
            return self.fail();
        }
        l.tag(k);
        add(l);
        if !ident[k] {
            l.rows[k].push(self.row);
        }
    }

    /// A none for an absent field of node `id`, whose type is an option
    /// (or a named one).
    fn push_none(&mut self, mut id: u32) {
        loop {
            let plan_id = self.tree.nodes[id as usize].plan;
            match self.plans.get(plan_id) {
                Plan::Named { inner, .. } => {
                    id = self.tree.child(self.plans, id, *inner, |b| match b {
                        B::Named(c) => c,
                        _ => unreachable!(),
                    });
                }
                Plan::Option { .. } => {
                    let B::Option(o) = &mut self.tree.nodes[id as usize].b else {
                        unreachable!()
                    };
                    o.tags.push(OPTION_NONE_TAG);
                    o.nones += 1;
                    return;
                }
                _ => unreachable!("a none for a type that isn't an option"),
            }
        }
    }

    /// Ends the record of node `id`: an absent field is a none if its type
    /// is an option, else the row is bad.
    fn end_record(&mut self, id: u32) {
        let Plan::Record {
            fields, optional, ..
        } = self.plans.get(self.tree.nodes[id as usize].plan)
        else {
            unreachable!()
        };
        let B::Record(r) = &self.tree.nodes[id as usize].b else {
            unreachable!()
        };
        if self.bad || r.nseen as usize == fields.len() {
            return;
        }
        for i in 0..fields.len() {
            let B::Record(r) = &self.tree.nodes[id as usize].b else {
                unreachable!()
            };
            if r.seen[i] == r.rows {
                continue;
            }
            if !optional[i] {
                return self.fail();
            }
            let f = self.tree.child(self.plans, id, fields[i], |b| match b {
                B::Record(r) => &mut r.fields[i],
                _ => unreachable!(),
            });
            self.push_none(f);
        }
    }

    fn dup(raw: &[u8]) -> Error {
        Error::new(format!("duplicate field {}", go_quote(raw)))
    }
}

impl Visitor for Parse<'_> {
    type Error = Error;

    fn on_null(&mut self) -> Result<(), Error> {
        let t = self.target();
        self.scalar(t, K_NULL, |l| l.nulls += 1);
        Ok(())
    }

    fn on_bool(&mut self, v: bool) -> Result<(), Error> {
        let t = self.target();
        self.scalar(t, K_BOOL, |l| l.bools.append(v));
        Ok(())
    }

    fn on_string(&mut self, v: &[u8]) -> Result<(), Error> {
        let t = self.target();
        if let Target::Sink = t {
            return Ok(());
        }
        // Strings (but not keys) are in Unicode NFC, as the fused reader
        // puts them.
        let mut buf = std::mem::take(&mut self.buf);
        let s = if v.is_ascii() {
            v
        } else {
            buf = superdb::nfc(&to_string(v)).into_owned();
            buf.as_bytes()
        };
        self.scalar(t, K_STRING, |l| l.strs.append(s));
        self.buf = buf;
        Ok(())
    }

    fn on_int64(&mut self, v: i64) -> Result<(), Error> {
        let t = self.target();
        self.scalar(t, K_INT, |l| l.ints.push(v));
        Ok(())
    }

    fn on_float64(&mut self, v: f64) -> Result<(), Error> {
        let t = self.target();
        self.scalar(t, K_FLOAT, |l| l.floats.push(v));
        Ok(())
    }

    fn on_container(&mut self, src: &[u8]) -> Result<(), Error> {
        self.resolved = match self.target() {
            Target::Sink => Target::Sink,
            Target::Node(id) => match self.resolve(id, None, src) {
                Place::Node(id) => Target::Node(id),
                Place::Done => unreachable!("a none for a container"),
                Place::Bad => {
                    self.fail();
                    Target::Sink
                }
            },
        };
        Ok(())
    }

    fn on_object_begin(&mut self) -> Result<(), Error> {
        let frame = match std::mem::replace(&mut self.resolved, Target::Sink) {
            Target::Node(id) if !self.bad => {
                let node = &mut self.tree.nodes[id as usize];
                match (&mut node.b, self.plans.get(node.plan)) {
                    (B::Record(r), _) => {
                        r.rows += 1;
                        r.nseen = 0;
                        r.last = NO;
                        r.extra.clear();
                        Frame::Rec(id)
                    }
                    (B::Map(m), Plan::Map { string_keys, .. }) if *string_keys => {
                        m.keys.clear();
                        m.scratch.clear();
                        Frame::Map(id)
                    }
                    _ => {
                        self.fail();
                        Frame::Sink(Keys2::default())
                    }
                }
            }
            _ => Frame::Sink(Keys2::default()),
        };
        self.frames.push(frame);
        Ok(())
    }

    fn on_object_key(&mut self, raw: &[u8]) -> Result<(), Error> {
        let bad = self.bad;
        match self.frames.last_mut().expect("a key in an object") {
            Frame::Rec(id) => {
                let id = *id;
                let Plan::Record {
                    fields, names, lut, ..
                } = self.plans.get(self.tree.nodes[id as usize].plan)
                else {
                    unreachable!()
                };
                let B::Record(r) = &mut self.tree.nodes[id as usize].b else {
                    unreachable!()
                };
                let guess = if r.last == NO {
                    r.first
                } else {
                    r.succ[r.last as usize]
                };
                let col = if guess != NO && *names[guess as usize] == *raw {
                    Some(guess)
                } else if std::str::from_utf8(raw).is_ok() {
                    lut.get(raw).copied()
                } else {
                    lut.get(to_string(raw).as_bytes()).copied()
                };
                let Some(col) = col else {
                    if !r.extra.insert(to_string(raw)) {
                        return Err(Self::dup(raw));
                    }
                    self.pending = Target::Sink;
                    return Ok(());
                };
                let c = col as usize;
                if r.seen[c] == r.rows {
                    return Err(Self::dup(raw));
                }
                r.seen[c] = r.rows;
                r.nseen += 1;
                if r.last == NO {
                    r.first = col;
                } else {
                    r.succ[r.last as usize] = col;
                }
                r.last = col;
                self.pending = if bad {
                    Target::Sink
                } else {
                    Target::Node(self.tree.child(self.plans, id, fields[c], |b| match b {
                        B::Record(r) => &mut r.fields[c],
                        _ => unreachable!(),
                    }))
                };
            }
            Frame::Map(id) => {
                let id = *id;
                let name = to_string(raw);
                let B::Map(m) = &mut self.tree.nodes[id as usize].b else {
                    unreachable!()
                };
                if !m.keys.insert(name.clone()) {
                    return Err(Self::dup(raw));
                }
                if bad {
                    self.pending = Target::Sink;
                    return Ok(());
                }
                // The cast sorts a map's entries by their keys' tagged
                // encodings.
                self.enc.clear();
                scode::append(&mut self.enc, name.as_bytes());
                m.scratch.push((self.enc.clone(), m.entries));
                m.entries += 1;
                let Plan::Map { key, val, .. } = self.plans.get(self.tree.nodes[id as usize].plan)
                else {
                    unreachable!()
                };
                let (key, val) = (*key, *val);
                let k = self.tree.child(self.plans, id, key, |b| match b {
                    B::Map(m) => &mut m.key,
                    _ => unreachable!(),
                });
                // Keys are names, which aren't put in NFC.
                self.scalar(Target::Node(k), K_STRING, |l| {
                    l.strs.append(name.as_bytes())
                });
                self.pending = Target::Node(self.tree.child(self.plans, id, val, |b| match b {
                    B::Map(m) => &mut m.val,
                    _ => unreachable!(),
                }));
            }
            Frame::Sink(keys) => {
                if !keys.insert(to_string(raw)) {
                    return Err(Self::dup(raw));
                }
                self.pending = Target::Sink;
            }
            Frame::Arr { .. } | Frame::SinkArr => unreachable!("a key in an array"),
        }
        Ok(())
    }

    fn on_object_end(&mut self) -> Result<(), Error> {
        match self.frames.pop().expect("an object end in an object") {
            Frame::Rec(id) => self.end_record(id),
            Frame::Map(id) => {
                let B::Map(m) = &mut self.tree.nodes[id as usize].b else {
                    unreachable!()
                };
                m.offsets.push(m.entries);
                let start = m.perm.len() as u32;
                if m.scratch.len() > 1 {
                    // Stable, as the cast's sort (whose keys are unique
                    // anyway).
                    m.scratch.sort_by(|a, b| a.0.cmp(&b.0));
                }
                for (k, (_, i)) in m.scratch.iter().enumerate() {
                    m.permuted |= *i != start + k as u32;
                    m.perm.push(*i);
                }
            }
            Frame::Sink(_) => {}
            Frame::Arr { .. } | Frame::SinkArr => unreachable!("an object end in an array"),
        }
        Ok(())
    }

    fn on_array_begin(&mut self) -> Result<(), Error> {
        let frame = match std::mem::replace(&mut self.resolved, Target::Sink) {
            Target::Node(id) if !self.bad => {
                let plan = self.plans.get(self.tree.nodes[id as usize].plan);
                match plan {
                    Plan::Array { elem, .. } => {
                        let elem = self.tree.child(self.plans, id, *elem, |b| match b {
                            B::Array(a) => &mut a.elem,
                            _ => unreachable!(),
                        });
                        Frame::Arr { arr: id, elem }
                    }
                    _ => {
                        self.fail();
                        Frame::SinkArr
                    }
                }
            }
            _ => Frame::SinkArr,
        };
        self.frames.push(frame);
        Ok(())
    }

    fn on_array_end(&mut self) -> Result<(), Error> {
        match self.frames.pop().expect("an array end in an array") {
            Frame::Arr { arr, elem } => {
                let n = self.tree.len(elem);
                let B::Array(a) = &mut self.tree.nodes[arr as usize].b else {
                    unreachable!()
                };
                a.offsets.push(n);
            }
            Frame::SinkArr => {}
            _ => unreachable!("an array end in an object"),
        }
        Ok(())
    }
}

/// Makes the vector of the tree's root, or returns the rows of the values
/// whose casts failed.  The leaves are cast first, so that a failure is
/// found before anything is assembled.
pub(super) fn materialize(rctx: &Context, plans: &Plans, tree: &mut Tree) -> Result<Any, Vec<u32>> {
    // The casts run in a probe, so a string in a format whose cast isn't
    // ported fails only its value (whose row the slow path then reads,
    // reporting it as unsupported) rather than the query.
    let probe = rctx.probe();
    let mut failed = Vec::new();
    for node in tree.nodes.iter_mut() {
        if let B::Leaf(_) = node.b {
            let Plan::Leaf { typ, ident, .. } = plans.get(node.plan) else {
                unreachable!()
            };
            let B::Leaf(l) = std::mem::replace(&mut node.b, B::Named(NO)) else {
                unreachable!()
            };
            node.b = B::Done(leaf(&probe, *l, typ, ident, &mut failed));
        }
    }
    if !failed.is_empty() {
        failed.sort_unstable();
        failed.dedup();
        return Err(failed);
    }
    Ok(assemble(plans, tree, 0))
}

/// The vector of a leaf's values cast to `typ`.  The rows of values whose
/// casts fail are added to `failed`.
fn leaf(
    rctx: &Context,
    mut l: Leaf,
    typ: &Type,
    ident: &[bool; SCALARS],
    failed: &mut Vec<u32>,
) -> Any {
    if l.len == 0 {
        return Empty::new(typ.clone()).into();
    }
    let mut pieces = Vec::new();
    let mut piece_of = [0u32; SCALARS];
    let nfailed = failed.len();
    for k in 0..SCALARS {
        let src: Any = match k {
            K_NULL if l.nulls > 0 => Null::new(l.nulls).into(),
            K_BOOL if !l.bools.is_empty() => Bool::new(std::mem::take(&mut l.bools)).into(),
            K_INT if !l.ints.is_empty() => {
                Int::new(Type::INT64, std::mem::take(&mut l.ints)).into()
            }
            K_FLOAT if !l.floats.is_empty() => {
                Float::new(Type::FLOAT64, std::mem::take(&mut l.floats)).into()
            }
            K_STRING if !l.strs.is_empty() => {
                StringVec::new(std::mem::replace(&mut l.strs, BytesTable::new_empty(0))).into()
            }
            _ => continue,
        };
        let piece = if ident[k] {
            src
        } else {
            let out = cast(rctx, &src, typ);
            if matches!(out, Any::Dynamic(_)) || out.typ() != *typ {
                for i in 0..out.len() {
                    if type_at(&out, i) != *typ {
                        failed.push(l.rows[k][i as usize]);
                    }
                }
            }
            out
        };
        piece_of[k] = pieces.len() as u32;
        pieces.push(piece);
    }
    if failed.len() > nfailed {
        // The batch is built again without the rows that failed.
        return Empty::new(typ.clone()).into();
    }
    if pieces.len() == 1 {
        return pieces.pop().unwrap();
    }
    let tags = l
        .tags
        .expect("a leaf of several kinds has tags")
        .into_iter()
        .map(|k| piece_of[k as usize])
        .collect();
    merge_same_types(&Dynamic::new(tags, pieces).into())
}

/// The vector of node `id` (whose leaves are cast already).
fn assemble(plans: &Plans, tree: &mut Tree, id: u32) -> Any {
    superdb_vector::stack::grow(|| {
        let plan = plans.get(tree.nodes[id as usize].plan);
        let typ = plan.typ().clone();
        if tree.len(id) == 0 {
            return Empty::new(typ).into();
        }
        match std::mem::replace(&mut tree.nodes[id as usize].b, B::Named(NO)) {
            B::Done(v) => v,
            B::Leaf(_) => unreachable!("a leaf not cast"),
            B::Named(inner) => Named::new(typ, assemble(plans, tree, inner)).into(),
            B::Record(r) => {
                let Plan::Record { fields, .. } = plan else {
                    unreachable!()
                };
                let fields = r
                    .fields
                    .iter()
                    .zip(fields)
                    .map(|(&f, &p)| child(plans, tree, f, p))
                    .collect();
                Record::new(typ, fields, r.rows).into()
            }
            B::Array(a) => {
                let Plan::Array { elem, set, .. } = plan else {
                    unreachable!()
                };
                let vals = child(plans, tree, a.elem, *elem);
                if *set {
                    normalize_set(typ, a.offsets, vals).into()
                } else {
                    Array::new(typ, a.offsets, vals).into()
                }
            }
            B::Map(m) => {
                let Plan::Map { key, val, .. } = plan else {
                    unreachable!()
                };
                let mut keys = child(plans, tree, m.key, *key);
                let mut vals = child(plans, tree, m.val, *val);
                if m.permuted {
                    keys = pick(&keys, &m.perm);
                    vals = pick(&vals, &m.perm);
                }
                Map::new(typ, m.offsets, keys, vals).into()
            }
            B::Option(o) => {
                let Plan::Option { inner, .. } = plan else {
                    unreachable!()
                };
                let n = o.tags.len() as u32;
                if o.nones == n {
                    return OptionVec::new_none(typ, n).into();
                }
                let some = child(plans, tree, o.inner, *inner);
                if o.nones == 0 {
                    return OptionVec::new_some(typ, some).into();
                }
                OptionVec::new(typ, o.tags, some, NoneVec::new(o.nones)).into()
            }
            B::Union(u) => {
                let Plan::Union { members, .. } = plan else {
                    unreachable!()
                };
                let vals = u
                    .members
                    .iter()
                    .zip(members)
                    .map(|(&m, &p)| child(plans, tree, m, p))
                    .collect();
                Union::new(typ, u.tags, vals).into()
            }
        }
    })
}

/// The vector of child node `id` of plan `plan` (empty if there's none).
fn child(plans: &Plans, tree: &mut Tree, id: u32, plan: PlanId) -> Any {
    if id == NO {
        return Empty::new(plans.get(plan).typ().clone()).into();
    }
    assemble(plans, tree, id)
}

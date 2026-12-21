//! The builders of a batch, the parser's callbacks that match each value
//! against `T` and fill them, and the vectors they make.
//!
//! As in the fused reader (`superdb_sio::jsonio::VectorBuilder`), the
//! builders are nodes in a vector that refer to each other by index, and
//! each is made when the first value arrives at its position.  Unlike the
//! fused reader's, a node's type is fixed by its plan: a record node has a
//! column for each field of its type, a union node a builder for each of
//! its members, and a leaf node the scalars that arrive, cast to its type
//! when the batch is done.
//!
//! The callbacks run the matcher (see [`super::matcher`]) on each event.
//! While each open object and array has one candidate, the value's
//! position is known, and the callbacks write straight into its builders.
//! When an object or array begins with several candidates (an object in a
//! union of records), the callbacks record the events of its subtree on a
//! tape and keep matching; once one candidate is left, they go back to its
//! start, which then has the one candidate, and replay the tape into the
//! builders (matching again, which takes the cached transitions of
//! single-candidate states).  So an event of GitHub's events is recorded
//! from its start until a key of its payload says which kind it is.
//!
//! A value that doesn't fit `T` (no candidate is left, or a scalar's cast
//! fails) makes its row *bad*: the rest of the row is parsed only to check
//! it (as the fused reader would, for the same errors), and the row is
//! read by the slow path (see [`super::TypedBuilder`]), and, if it wrote
//! to the builders before it failed, the batch is built again without it.

use std::collections::HashSet;

use superdb::Type;
use superdb_sio::Error;
use superdb_sio::jsonio::{go_quote, to_string};
use superdb_sio::sonic::visitor::Visitor;
use superdb_vector::bitvec::Bits;
use superdb_vector::types::{OPTION_NONE_TAG, OPTION_SOME_TAG};
use superdb_vector::{
    Any, Array, Bool, BytesTable, Empty, Float, Int, Map, Named, NoneVec, Null, OptionVec, Record,
    StringVec, Union, normalize_set, pick, scode, type_at,
};

use super::matcher::{Cand, DEAD, MAP_ENTRY, Matcher, ROOT, StateId, Step};
use super::plan::{E_ARR, E_BOOL, E_FLOAT, E_INT, E_NULL, E_OBJ, E_STR, NONE, Plan, PlanId, Plans};
use crate::context::Context;
use crate::expr::cast::cast;

/// No node.
const NO: u32 = u32::MAX;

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

/// The scalars of a leaf, of the one kind that fits its type.
struct Leaf {
    len: u32,
    bools: Bits,
    ints: Vec<i64>,
    floats: Vec<f64>,
    strs: BytesTable,
    /// The row of each value, if they're cast (so a value whose cast fails
    /// makes its row bad).
    rows: Vec<u32>,
}

/// A record builder: a column (node) for each field of its type.
struct Rec {
    fields: Vec<u32>,
    /// The row each field was last seen in, to find absent fields, and how
    /// many the current row has.
    seen: Vec<u32>,
    nseen: u32,
    rows: u32,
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

/// A scalar value.
#[derive(Clone, Copy)]
enum Scalar<'a> {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(&'a [u8]),
}

impl Tree {
    /// Empties the tree, leaving the root, a node of plan 0.
    pub(super) fn reset(&mut self, plans: &Plans) {
        self.nodes.clear();
        self.add(plans, 0);
    }

    fn add(&mut self, plans: &Plans, plan: PlanId) -> u32 {
        let b = match plans.get(plan) {
            Plan::Leaf { .. } => B::Leaf(Box::new(Leaf {
                len: 0,
                bools: Bits::default(),
                ints: Vec::new(),
                floats: Vec::new(),
                strs: BytesTable::new_empty(0),
                rows: Vec::new(),
            })),
            Plan::Named { .. } => B::Named(NO),
            Plan::Record { fields, .. } => B::Record(Box::new(Rec {
                fields: vec![NO; fields.len()],
                seen: vec![0; fields.len()],
                nseen: 0,
                rows: 0,
            })),
            Plan::Array { .. } => B::Array(Box::new(Arr {
                offsets: vec![0],
                elem: NO,
            })),
            Plan::Map { .. } => B::Map(Box::new(MapB {
                offsets: vec![0],
                key: NO,
                val: NO,
                entries: 0,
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

    /// Follows `steps` from node `id`, adding the tags on the way, to the
    /// node the value goes in, or [`NO`] if it was an option's none.
    fn apply(&mut self, plans: &Plans, mut id: u32, steps: &[Step]) -> u32 {
        for step in steps {
            let plan = plans.get(self.nodes[id as usize].plan);
            id = match (*step, plan) {
                (Step::Named, Plan::Named { inner, .. }) => {
                    self.child(plans, id, *inner, |b| match b {
                        B::Named(c) => c,
                        _ => unreachable!(),
                    })
                }
                (Step::Some, Plan::Option { inner, .. }) => {
                    let B::Option(o) = &mut self.nodes[id as usize].b else {
                        unreachable!()
                    };
                    o.tags.push(OPTION_SOME_TAG);
                    self.child(plans, id, *inner, |b| match b {
                        B::Option(o) => &mut o.inner,
                        _ => unreachable!(),
                    })
                }
                (Step::None, Plan::Option { .. }) => {
                    self.push_none(id);
                    return NO;
                }
                (Step::Member(t), Plan::Union { members, .. }) => {
                    let B::Union(u) = &mut self.nodes[id as usize].b else {
                        unreachable!()
                    };
                    u.tags.push(t);
                    self.child(plans, id, members[t as usize], |b| match b {
                        B::Union(u) => &mut u.members[t as usize],
                        _ => unreachable!(),
                    })
                }
                _ => unreachable!("a path that isn't the plan's"),
            };
        }
        id
    }

    fn push_none(&mut self, id: u32) {
        let B::Option(o) = &mut self.nodes[id as usize].b else {
            unreachable!()
        };
        o.tags.push(OPTION_NONE_TAG);
        o.nones += 1;
    }

    /// A none for an absent field of node `id`, whose type is an option
    /// (or a named one).
    fn absent(&mut self, plans: &Plans, mut id: u32) {
        loop {
            match plans.get(self.nodes[id as usize].plan) {
                Plan::Named { inner, .. } => {
                    id = self.child(plans, id, *inner, |b| match b {
                        B::Named(c) => c,
                        _ => unreachable!(),
                    });
                }
                Plan::Option { .. } => return self.push_none(id),
                _ => unreachable!("a none for a type that isn't an option"),
            }
        }
    }

    /// Adds scalar `v` to leaf `id` (in row `row`).
    fn scalar(&mut self, plans: &Plans, id: u32, v: Scalar, row: u32, buf: &mut String) {
        let Plan::Leaf { ident, .. } = plans.get(self.nodes[id as usize].plan) else {
            unreachable!("a scalar in a container")
        };
        let ident = *ident;
        let B::Leaf(l) = &mut self.nodes[id as usize].b else {
            unreachable!()
        };
        match v {
            Scalar::Null => {}
            Scalar::Bool(b) => l.bools.append(b),
            Scalar::Int(i) => l.ints.push(i),
            Scalar::Float(f) => l.floats.push(f),
            Scalar::Str(s) => {
                // Strings (but not keys) are in Unicode NFC, as the fused
                // reader puts them.
                if s.is_ascii() {
                    l.strs.append(s);
                } else {
                    *buf = superdb::nfc(&to_string(s)).into_owned();
                    l.strs.append(buf.as_bytes());
                }
            }
        }
        l.len += 1;
        if !ident {
            l.rows.push(row);
        }
    }

    fn begin(&mut self, plans: &Plans, id: u32) -> u32 {
        match &mut self.nodes[id as usize].b {
            B::Record(r) => {
                r.rows += 1;
                r.nseen = 0;
                NO
            }
            B::Map(m) => {
                m.scratch.clear();
                NO
            }
            B::Array(_) => {
                let Plan::Array { elem, .. } = plans.get(self.nodes[id as usize].plan) else {
                    unreachable!()
                };
                self.child(plans, id, *elem, |b| match b {
                    B::Array(a) => &mut a.elem,
                    _ => unreachable!(),
                })
            }
            _ => unreachable!("an object or array of a scalar type"),
        }
    }

    /// The node of field `f` of record `id` in this row.
    fn field(&mut self, plans: &Plans, id: u32, f: u32) -> u32 {
        let Plan::Record { fields, .. } = plans.get(self.nodes[id as usize].plan) else {
            unreachable!()
        };
        let plan = fields[f as usize];
        let B::Record(r) = &mut self.nodes[id as usize].b else {
            unreachable!()
        };
        r.seen[f as usize] = r.rows;
        r.nseen += 1;
        self.child(plans, id, plan, |b| match b {
            B::Record(r) => &mut r.fields[f as usize],
            _ => unreachable!(),
        })
    }

    /// Adds the key `raw` to map `id` and returns the node of its value.
    fn entry(&mut self, plans: &Plans, id: u32, raw: &[u8], row: u32, enc: &mut Vec<u8>) -> u32 {
        let name = to_string(raw);
        let Plan::Map { key, val, .. } = plans.get(self.nodes[id as usize].plan) else {
            unreachable!()
        };
        let (key, val) = (*key, *val);
        let B::Map(m) = &mut self.nodes[id as usize].b else {
            unreachable!()
        };
        // The cast sorts a map's entries by their keys' tagged encodings.
        enc.clear();
        scode::append(enc, name.as_bytes());
        m.scratch.push((enc.clone(), m.entries));
        m.entries += 1;
        let k = self.child(plans, id, key, |b| match b {
            B::Map(m) => &mut m.key,
            _ => unreachable!(),
        });
        // Keys are names, which aren't put in NFC.
        let B::Leaf(l) = &mut self.nodes[k as usize].b else {
            unreachable!()
        };
        l.strs.append(name.as_bytes());
        l.len += 1;
        let Plan::Leaf { ident, .. } = plans.get(key) else {
            unreachable!()
        };
        if !ident {
            l.rows.push(row);
        }
        self.child(plans, id, val, |b| match b {
            B::Map(m) => &mut m.val,
            _ => unreachable!(),
        })
    }

    fn end(&mut self, plans: &Plans, id: u32) {
        match &mut self.nodes[id as usize].b {
            B::Record(r) => {
                if r.nseen as usize == r.fields.len() {
                    return;
                }
                let Plan::Record { fields, .. } = plans.get(self.nodes[id as usize].plan) else {
                    unreachable!()
                };
                for (i, &plan) in fields.iter().enumerate() {
                    let B::Record(r) = &self.nodes[id as usize].b else {
                        unreachable!()
                    };
                    if r.seen[i] == r.rows {
                        continue;
                    }
                    // The matcher left only records with their required
                    // fields, so the field is optional.
                    let f = self.child(plans, id, plan, |b| match b {
                        B::Record(r) => &mut r.fields[i],
                        _ => unreachable!(),
                    });
                    self.absent(plans, f);
                }
            }
            B::Map(m) => {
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
            B::Array(a) => {
                let elem = a.elem;
                let n = self.len(elem);
                let B::Array(a) = &mut self.nodes[id as usize].b else {
                    unreachable!()
                };
                a.offsets.push(n);
            }
            _ => unreachable!(),
        }
    }
}

/// An event of the parser, on a tape (strings and keys are ranges of the
/// tape's bytes).
#[derive(Clone, Copy)]
enum Tok {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(u32, u32),
    /// A key's symbol and bytes.
    Key(u32, u32, u32),
    /// The start of an object (or array).
    Begin(bool),
    End,
}

#[derive(Default)]
struct Tape {
    toks: Vec<Tok>,
    bytes: Vec<u8>,
}

impl Tape {
    fn clear(&mut self) {
        self.toks.clear();
        self.bytes.clear();
    }

    fn range(&mut self, b: &[u8]) -> (u32, u32) {
        let start = self.bytes.len() as u32;
        self.bytes.extend_from_slice(b);
        (start, self.bytes.len() as u32)
    }
}

/// An open object or array (or the root).
#[derive(Clone, Copy)]
struct Frame {
    /// Its candidates, and the transition of the key just read, if any.
    state: StateId,
    key: u32,
    /// Its builder node, and the node its next value goes in, when its
    /// position is known.
    node: u32,
    slot: u32,
}

/// The recording of an object or array begun with several candidates.
struct Recording {
    /// Its frame's index, and the enclosing frame as it was before.
    depth: usize,
    saved: Frame,
}

/// The keys of an open object, to find duplicates.
struct Keys {
    stamp: u32,
    /// The keys that aren't field names.
    others: Vec<String>,
    set: Option<HashSet<String>>,
}

/// The number of keys an object has before its duplicate check hashes
/// them (as the fused reader's).
const SEEN_MIN: usize = 16;

impl Keys {
    /// Adds `name`; false if it's there already.
    fn insert(&mut self, name: String) -> bool {
        if let Some(set) = &mut self.set {
            return set.insert(name);
        }
        if self.others.contains(&name) {
            return false;
        }
        self.others.push(name);
        if self.others.len() >= SEEN_MIN {
            self.set = Some(self.others.drain(..).collect());
        }
        true
    }
}

/// What [`Parse::row`] found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Row {
    /// The row is built.
    Typed,
    /// The row doesn't fit, and nothing of it was built.
    Bad,
    /// The row doesn't fit, and some of it was built.
    BadBuilt,
}

/// What the matching has done, for [`super::Stats`].
#[derive(Default)]
pub(super) struct Counts {
    pub replays: u64,
    pub ambiguous: u64,
}

/// The parser's callbacks, which build one row (one JSON value) at a time.
pub(super) struct Parse<'a> {
    plans: &'a Plans,
    m: &'a mut Matcher,
    tree: &'a mut Tree,
    counts: &'a mut Counts,
    /// The current row's index in the batch, and whether it's bad or has
    /// written to the builders.
    row: u32,
    bad: bool,
    wrote: bool,
    frames: Vec<Frame>,
    rec: Option<Recording>,
    tape: Tape,
    tapes: Vec<Tape>,
    /// The candidate of the object or array about to begin in a replay.
    forced: Option<Cand>,
    /// The open objects' keys, the stamp of each symbol's last object at
    /// each depth (so an object's keys don't hide its parent's), and the
    /// last stamp.
    keys: Vec<Keys>,
    stamps: Vec<Vec<u32>>,
    stamp: u32,
    buf: String,
    enc: Vec<u8>,
}

impl<'a> Parse<'a> {
    pub(super) fn new(
        plans: &'a Plans,
        m: &'a mut Matcher,
        tree: &'a mut Tree,
        counts: &'a mut Counts,
    ) -> Parse<'a> {
        Parse {
            stamps: Vec::new(),
            plans,
            m,
            tree,
            counts,
            row: 0,
            bad: false,
            wrote: false,
            frames: Vec::new(),
            rec: None,
            tape: Tape::default(),
            tapes: Vec::new(),
            forced: None,
            keys: Vec::new(),
            stamp: 0,
            buf: String::new(),
            enc: Vec::new(),
        }
    }

    /// Builds row `row`, the JSON value `json`, or returns the error in it.
    pub(super) fn row(&mut self, row: u32, json: &[u8]) -> Result<Row, Error> {
        self.m.trim();
        self.row = row;
        self.bad = false;
        self.wrote = false;
        self.frames.clear();
        self.frames.push(Frame {
            state: ROOT,
            key: NONE,
            node: NO,
            slot: 0,
        });
        self.rec = None;
        self.tape.clear();
        self.forced = None;
        self.keys.clear();
        superdb_sio::sonic::visitor::preorder(json, self)?;
        Ok(match (self.bad, self.wrote) {
            (false, _) => Row::Typed,
            (true, false) => Row::Bad,
            (true, true) => Row::BadBuilt,
        })
    }

    fn fail(&mut self) {
        self.bad = true;
        self.rec = None;
    }

    #[inline]
    fn top(&mut self) -> &mut Frame {
        self.frames.last_mut().expect("a frame")
    }

    fn record(&mut self, tok: Tok) {
        self.tape.toks.push(tok);
    }

    /// If the recording's object or array has one candidate left, replays
    /// the recording with that candidate.
    fn resolve_if_one(&mut self) {
        let Some(rec) = &self.rec else {
            return;
        };
        let top = self.frames.len() - 1;
        if self.m.get(self.frames[top].state).cands.len() != 1 {
            return;
        }
        // The candidate of the recording's frame that the one candidate
        // of the innermost frame descends from.
        let mut c = self.m.get(self.frames[top].state).cands[0];
        for d in (rec.depth + 1..=top).rev() {
            c = self.m.get(self.frames[d - 1].state).cands[c.parent as usize];
        }
        self.replay(c);
    }

    /// Replays the recording, whose object or array is of candidate
    /// `winner`.
    fn replay(&mut self, winner: Cand) {
        let rec = self.rec.take().expect("a recording");
        let tape = std::mem::replace(&mut self.tape, self.tapes.pop().unwrap_or_default());
        self.frames.truncate(rec.depth);
        *self.top() = rec.saved;
        self.forced = Some(winner);
        self.counts.replays += 1;
        for &tok in &tape.toks {
            if self.bad {
                break;
            }
            match tok {
                Tok::Null => self.scalar(E_NULL, Scalar::Null),
                Tok::Bool(b) => self.scalar(E_BOOL, Scalar::Bool(b)),
                Tok::Int(i) => self.scalar(E_INT, Scalar::Int(i)),
                Tok::Float(f) => self.scalar(E_FLOAT, Scalar::Float(f)),
                Tok::Str(a, b) => {
                    self.scalar(E_STR, Scalar::Str(&tape.bytes[a as usize..b as usize]))
                }
                Tok::Key(sym, a, b) => {
                    let s = self.top().state;
                    let k = self.m.key(self.plans, s, sym);
                    self.key(sym, k, &tape.bytes[a as usize..b as usize]);
                }
                Tok::Begin(obj) => self.begin(obj),
                Tok::End => self.end(),
            }
        }
        let mut tape = std::mem::replace(&mut self.tape, tape);
        tape.clear();
        self.tapes.push(tape);
        self.tape.clear();
    }

    /// A scalar, the value of the key just read or an array's element (or
    /// the root).
    fn scalar(&mut self, e: u8, v: Scalar) {
        let f = *self.top();
        let valt = if f.key != NONE {
            self.m.val_after_key(self.plans, f.key, e)
        } else {
            self.m.val_in(self.plans, f.state, e)
        };
        if valt == DEAD {
            return self.fail();
        }
        let vt = self.m.valt(valt);
        let next = vt.next;
        let (path, leaf) = vt.acts[0];
        let top = self.top();
        top.state = next;
        top.key = NONE;
        if self.rec.is_some() {
            let tok = match v {
                Scalar::Null => Tok::Null,
                Scalar::Bool(b) => Tok::Bool(b),
                Scalar::Int(i) => Tok::Int(i),
                Scalar::Float(x) => Tok::Float(x),
                Scalar::Str(s) => {
                    let (a, b) = self.tape.range(s);
                    Tok::Str(a, b)
                }
            };
            self.record(tok);
            return self.resolve_if_one();
        }
        self.wrote = true;
        let id = self
            .tree
            .apply(self.plans, f.slot, &self.m.paths[path as usize]);
        if leaf != NONE {
            self.tree.scalar(self.plans, id, v, self.row, &mut self.buf);
        }
    }

    /// The key `raw` of symbol `sym`, whose transition is `k`.
    fn key(&mut self, sym: u32, k: u32, raw: &[u8]) {
        if k == DEAD {
            return self.fail();
        }
        let kt = self.m.keyt(k);
        let (next, field) = (kt.next, kt.fields[0]);
        let top = self.top();
        top.state = next;
        top.key = k;
        if self.rec.is_some() {
            let (a, b) = self.tape.range(raw);
            self.record(Tok::Key(sym, a, b));
            return self.resolve_if_one();
        }
        self.wrote = true;
        let node = self.top().node;
        let slot = if field == MAP_ENTRY {
            self.tree
                .entry(self.plans, node, raw, self.row, &mut self.enc)
        } else {
            self.tree.field(self.plans, node, field)
        };
        self.top().slot = slot;
    }

    /// The start of an object (`obj`) or array.
    fn begin(&mut self, obj: bool) {
        let e = if obj { E_OBJ } else { E_ARR };
        let f = *self.top();
        let valt = if f.key != NONE {
            self.m.val_after_key(self.plans, f.key, e)
        } else {
            self.m.val_in(self.plans, f.state, e)
        };
        if valt == DEAD {
            return self.fail();
        }
        let vt = self.m.valt(valt);
        let next = vt.next;
        let child = match self.forced.take() {
            Some(c) => self.m.single(obj, c.pos, c.path),
            None => vt.child,
        };
        let top = self.top();
        top.state = next;
        top.key = NONE;
        let mut frame = Frame {
            state: child,
            key: NONE,
            node: NO,
            slot: NO,
        };
        if self.rec.is_none() && self.m.get(child).cands.len() > 1 {
            self.rec = Some(Recording {
                depth: self.frames.len(),
                saved: f,
            });
        }
        if self.rec.is_some() {
            self.record(Tok::Begin(obj));
            self.frames.push(frame);
            return self.resolve_if_one();
        }
        self.wrote = true;
        let c = self.m.get(child).cands[0];
        let node = self
            .tree
            .apply(self.plans, f.slot, &self.m.paths[c.path as usize]);
        frame.node = node;
        frame.slot = self.tree.begin(self.plans, node);
        self.frames.push(frame);
    }

    /// The end of the innermost object or array.
    fn end(&mut self) {
        let f = self.frames.pop().expect("an open object or array");
        let end = self.m.end(self.plans, f.state);
        if end == DEAD {
            return self.fail();
        }
        let parent = self.top().state;
        let next = self.m.mask(parent, end);
        self.top().state = next;
        if let Some(depth) = self.rec.as_ref().map(|r| r.depth) {
            self.record(Tok::End);
            if self.frames.len() == depth {
                // The recording's object or array ended: it has one
                // candidate left, or the type is ambiguous after all
                // (which the check of the type rules out).
                let cands = &self.m.get(end).cands;
                if cands.len() != 1 {
                    self.counts.ambiguous += 1;
                    return self.fail();
                }
                let c = cands[0];
                return self.replay(c);
            }
            return self.resolve_if_one();
        }
        self.tree.end(self.plans, f.node);
    }

    fn dup(raw: &[u8]) -> Error {
        Error::new(format!("duplicate field {}", go_quote(raw)))
    }
}

impl Visitor for Parse<'_> {
    type Error = Error;

    fn on_null(&mut self) -> Result<(), Error> {
        if !self.bad {
            self.scalar(E_NULL, Scalar::Null);
        }
        Ok(())
    }

    fn on_bool(&mut self, v: bool) -> Result<(), Error> {
        if !self.bad {
            self.scalar(E_BOOL, Scalar::Bool(v));
        }
        Ok(())
    }

    fn on_string(&mut self, v: &[u8]) -> Result<(), Error> {
        if !self.bad {
            self.scalar(E_STR, Scalar::Str(v));
        }
        Ok(())
    }

    fn on_int64(&mut self, v: i64) -> Result<(), Error> {
        if !self.bad {
            self.scalar(E_INT, Scalar::Int(v));
        }
        Ok(())
    }

    fn on_float64(&mut self, v: f64) -> Result<(), Error> {
        if !self.bad {
            self.scalar(E_FLOAT, Scalar::Float(v));
        }
        Ok(())
    }

    fn on_object_begin(&mut self) -> Result<(), Error> {
        if self.stamp == u32::MAX {
            self.stamps.iter_mut().flatten().for_each(|s| *s = 0);
            self.stamp = 0;
        }
        if self.stamps.len() <= self.keys.len() {
            self.stamps.push(vec![0; self.plans.names.len()]);
        }
        self.stamp += 1;
        self.keys.push(Keys {
            stamp: self.stamp,
            others: Vec::new(),
            set: None,
        });
        if !self.bad {
            self.begin(true);
        }
        Ok(())
    }

    fn on_object_key(&mut self, raw: &[u8]) -> Result<(), Error> {
        let sym = if self.bad {
            self.plans.sym(raw)
        } else {
            let s = self.top().state;
            let (sym, k) = self.m.key_raw(self.plans, s, raw);
            self.key(sym, k, raw);
            sym
        };
        let depth = self.keys.len() - 1;
        let keys = self.keys.last_mut().expect("a key in an object");
        if sym == NONE {
            if !keys.insert(to_string(raw)) {
                return Err(Self::dup(raw));
            }
        } else {
            let s = &mut self.stamps[depth][sym as usize];
            if *s == keys.stamp {
                return Err(Self::dup(raw));
            }
            *s = keys.stamp;
        }
        Ok(())
    }

    fn on_object_end(&mut self) -> Result<(), Error> {
        self.keys.pop();
        if !self.bad {
            self.end();
        }
        Ok(())
    }

    fn on_array_begin(&mut self) -> Result<(), Error> {
        if !self.bad {
            self.begin(false);
        }
        Ok(())
    }

    fn on_array_end(&mut self) -> Result<(), Error> {
        if !self.bad {
            self.end();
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
            let Plan::Leaf {
                typ, kind, ident, ..
            } = plans.get(node.plan)
            else {
                unreachable!()
            };
            let B::Leaf(l) = std::mem::replace(&mut node.b, B::Named(NO)) else {
                unreachable!()
            };
            node.b = B::Done(leaf(&probe, *l, typ, *kind, *ident, &mut failed));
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
    l: Leaf,
    typ: &Type,
    kind: Option<u8>,
    ident: bool,
    failed: &mut Vec<u32>,
) -> Any {
    if l.len == 0 {
        return Empty::new(typ.clone()).into();
    }
    let src: Any = match kind {
        Some(E_NULL) => Null::new(l.len).into(),
        Some(E_BOOL) => Bool::new(l.bools).into(),
        Some(E_INT) => Int::new(Type::INT64, l.ints).into(),
        Some(E_FLOAT) => Float::new(Type::FLOAT64, l.floats).into(),
        Some(E_STR) => StringVec::new(l.strs).into(),
        _ => unreachable!("a value in a leaf no kind fits"),
    };
    if ident {
        return src;
    }
    let out = cast(rctx, &src, typ);
    if matches!(out, Any::Dynamic(_)) || out.typ() != *typ {
        let n = failed.len();
        for i in 0..out.len() {
            if type_at(&out, i) != *typ {
                failed.push(l.rows[i as usize]);
            }
        }
        if failed.len() > n {
            // The batch is built again without the rows that failed.
            return Empty::new(typ.clone()).into();
        }
    }
    out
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

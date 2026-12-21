//! The cast of a plain fused vector to a type `T`, assuming it succeeds.
//!
//! A plain fused vector (see `VectorBuilder::set_plain`) has the fused
//! type of its values: a record has a column for every field any of its
//! values has, a field some values don't have is a union with `missing`,
//! and values of several kinds are a union.  Since fusing merges all the
//! records at a path into one, which values fit which positions of `T`
//! (by the rules of [`super::plan`]) is decided a column at a time, for a
//! whole batch: a row fits a record if the fields it has are fields of the
//! record, its required fields are present, and its values fit, all of
//! which is a matter of the columns' union tags; it fits a member of a
//! union if it fits that member, and since `T` is unambiguous it fits at
//! most one.  So the cast is two passes over the vector's tree:
//!
//! 1. *fit*: for each node of the tree and position in `T` it's checked
//!    against (memoized), which of the node's rows fit the position.  The
//!    scalars whose types differ from the position's are cast here, a
//!    column at a time, and a value whose cast fails doesn't fit.  The
//!    rows of the root that don't fit `T` are the caller's to read some
//!    other way (the slow path), so the cast verifies, rather than
//!    assumes, that a value fits;
//! 2. *build*: the vector of `T` of the rows that fit.  Each union of `T`
//!    splits the rows among its members by the fit, and each position
//!    takes its rows of a column with a pick (often a view) or, if they're
//!    all of the column, the column as it is: a column that only one member
//!    has is handed over, and a field that is a union with `missing` becomes
//!    an option by relabeling its tags.
//!
//! Nothing here depends on JSON: any plain fused vector whose scalars have
//! the types the plans' leaves take by kind can be cast.

// Types are hash keys here as elsewhere in the runtime.
#![allow(clippy::mutable_key_type)]

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use superdb::Type;
use superdb_vector::types::{OPTION_NONE_TAG, OPTION_SOME_TAG};
use superdb_vector::{
    Any, Array, Dynamic, Empty, Map, Named, NoneVec, Null, OptionVec, Record, Union, normalize_set,
    pick, scode, string_value, type_at,
};

use super::plan::{E_NULL, NONE, Plan, PlanId, Plans, leaf_kind};
use crate::context::Context;
use crate::expr::cast::cast;

/// The cast of plain fused vectors to a type, which keeps what it learns
/// of the fused types from batch to batch.
#[derive(Default)]
pub(super) struct FuseCast {
    /// How the fields of a fused record type map to the fields of a
    /// record position, by (fused type, position).
    records: HashMap<(Type, PlanId), Rc<RecMap>>,
    /// Rows that fit two members of a union (none, as `T` is unambiguous).
    pub ambiguous: u64,
}

/// The most maps of fused record types to record positions kept.
const MAX_RECORDS: usize = 1 << 14;

/// The fields of a fused record type and a record position, matched by
/// name.
struct RecMap {
    /// The fused field of each of the position's fields, or [`NONE`].
    from_plan: Vec<u32>,
    /// Whether the position requires a field the fused type doesn't have.
    impossible: bool,
}

impl FuseCast {
    /// The values of `vec`, a plain fused vector, cast to the type of
    /// `plans` (in the type context of `rctx`), and the rows of `vec` that
    /// don't fit it, which the vector leaves out (it's `None` if no row
    /// fits).
    pub(super) fn cast(
        &mut self,
        rctx: &Context,
        plans: &Plans,
        vec: &Any,
    ) -> (Option<Any>, Vec<u32>) {
        let mut b = Batch {
            plans,
            // The casts run in a probe, so a string in a format whose cast
            // isn't ported fails only its value (whose row the slow path
            // reads, reporting it as unsupported) rather than the query.
            probe: rctx.probe(),
            nodes: Vec::new(),
            fits: HashMap::new(),
            casts: HashMap::new(),
            members: HashMap::new(),
            infos: HashMap::new(),
            fc: self,
        };
        let root = b.node(vec);
        let n = vec.len();
        let (sel, bad): (Option<Vec<u32>>, Vec<u32>) = match &*b.fits(root, 0) {
            Fit::All => (None, Vec::new()),
            Fit::No => return (None, (0..n).collect()),
            Fit::Rows(ok) => {
                let (good, bad) = (0..n).partition(|&r| ok[r as usize]);
                (Some(good), bad)
            }
        };
        if sel.as_ref().is_some_and(|s| s.is_empty()) {
            return (None, bad);
        }
        let out = b.build(root, 0, sel.as_deref());
        (Some(out), bad)
    }
}

/// Which rows of a node fit a position.
enum Fit {
    All,
    No,
    Rows(Vec<bool>),
}

impl Fit {
    fn get(&self, r: u32) -> bool {
        match self {
            Fit::All => true,
            Fit::No => false,
            Fit::Rows(ok) => ok[r as usize],
        }
    }

    /// The rows that fit both `self` and `other`, of `n` rows.
    fn and(self, other: &Fit, n: u32) -> Fit {
        match (self, other) {
            (Fit::No, _) | (_, Fit::No) => Fit::No,
            (f, Fit::All) => f,
            (Fit::All, Fit::Rows(ok)) => Fit::Rows(ok.clone()),
            (Fit::Rows(mut a), Fit::Rows(b)) => {
                debug_assert_eq!(a.len(), n as usize);
                a.iter_mut().zip(b).for_each(|(a, b)| *a &= *b);
                Fit::Rows(a)
            }
        }
    }

    /// `ok` as a fit, with the cases of all and none as such.
    fn of(ok: Vec<bool>) -> Fit {
        if ok.iter().all(|&b| b) {
            Fit::All
        } else if !ok.iter().any(|&b| b) {
            Fit::No
        } else {
            Fit::Rows(ok)
        }
    }
}

/// A node of a fused vector's tree.
struct Node {
    vec: Any,
    len: u32,
    kind: Kind,
}

enum Kind {
    /// A scalar of a JSON kind (see [`super::plan`]), of type `typ`.
    Leaf {
        kind: u8,
        typ: Type,
    },
    /// The `missing` of a field some rows don't have.
    Missing,
    Record {
        fields: Vec<u32>,
    },
    Array {
        inner: u32,
    },
    Map {
        vals: u32,
    },
    /// A union (of kinds, or with `missing`): its tags and forward tag
    /// map, and the node of each of its vectors.
    Union {
        d: Arc<Dynamic>,
        members: Vec<u32>,
    },
    /// A field some rows don't have, whose values are of one kind: the
    /// node of its values and the rows that have it (in order), as the run
    /// lengths of its union with `missing` say, so it costs what the rows
    /// that have it do.
    Sparse {
        value: u32,
        present: Rc<[u32]>,
    },
    /// Anything else, which fits nothing.
    Other,
}

/// A leaf's column cast to a leaf position's type: the cast vector, the
/// slot in it of each row (if the cast failed for some, whose slots are
/// [`NONE`]), and which rows it succeeded for.
struct LeafCast {
    vec: Any,
    slots: Option<Vec<u32>>,
    ok: Rc<Fit>,
}

/// Which rows of a record node have which fields: each row's number of
/// fields, and the rows of each field (`None` if all have it).
struct RecInfo {
    present: Vec<u32>,
    rows: Vec<Option<Rc<[u32]>>>,
}

/// The cast of one batch.
struct Batch<'a> {
    plans: &'a Plans,
    probe: Context,
    nodes: Vec<Node>,
    fits: HashMap<(u32, PlanId), Rc<Fit>>,
    casts: HashMap<(u32, PlanId), Rc<LeafCast>>,
    /// The member of a union position each row of a node fits (or
    /// [`NONE`]).
    members: HashMap<(u32, PlanId), Rc<Vec<u32>>>,
    infos: HashMap<u32, Rc<RecInfo>>,
    fc: &'a mut FuseCast,
}

impl Batch<'_> {
    /// Adds the tree of `vec` and returns its root.
    fn node(&mut self, vec: &Any) -> u32 {
        superdb_vector::stack::grow(|| {
            let kind = match vec {
                Any::Missing(_) => Kind::Missing,
                Any::Empty(_) | Any::None(_) if vec.typ() == Type::MISSING => Kind::Missing,
                Any::Record(r) => {
                    let fields = r.fields.iter().map(|f| self.node(f)).collect();
                    Kind::Record { fields }
                }
                Any::Array(a) => Kind::Array {
                    inner: self.node(&a.values),
                },
                Any::Map(m) if m.keys.typ() == Type::STRING => Kind::Map {
                    vals: self.node(&m.values),
                },
                Any::Union(u)
                    if u.values().len() == 2
                        && matches!(u.values()[1], Any::Missing(_))
                        && !matches!(u.values()[0], Any::Missing(_)) =>
                {
                    // The union of a field some rows don't have (see
                    // `Union::none_rle`): runs of missings and values.
                    let mut present = Vec::with_capacity(u.values()[0].len() as usize);
                    let (mut off, rle) = (0u32, u.tags_rle());
                    for run in rle.chunks(2) {
                        off += run[0];
                        if let Some(&values) = run.get(1) {
                            present.extend(off..off + values);
                            off += values;
                        }
                    }
                    if rle.is_empty() {
                        // Every tag is 0.
                        present.extend(0..u.len());
                    }
                    Kind::Sparse {
                        value: self.node(&u.values()[0]),
                        present: present.into(),
                    }
                }
                Any::Union(u) => {
                    let members = u.values().iter().map(|v| self.node(v)).collect();
                    Kind::Union {
                        d: u.dynamic().clone(),
                        members,
                    }
                }
                Any::Null(_)
                | Any::Bool(_)
                | Any::Int(_)
                | Any::Uint(_)
                | Any::Float(_)
                | Any::String(_)
                | Any::Bytes(_)
                | Any::Ip(_)
                | Any::Net(_)
                | Any::Uuid(_) => {
                    let typ = vec.typ();
                    match leaf_kind(&typ) {
                        Some(kind) => Kind::Leaf { kind, typ },
                        None => Kind::Other,
                    }
                }
                _ => Kind::Other,
            };
            self.nodes.push(Node {
                vec: vec.clone(),
                len: vec.len(),
                kind,
            });
            (self.nodes.len() - 1) as u32
        })
    }

    /// Which rows of node `n` fit position `p`.
    fn fits(&mut self, n: u32, p: PlanId) -> Rc<Fit> {
        if let Some(f) = self.fits.get(&(n, p)) {
            return f.clone();
        }
        let f = Rc::new(superdb_vector::stack::grow(|| self.fits_here(n, p)));
        self.fits.insert((n, p), f.clone());
        f
    }

    fn fits_here(&mut self, n: u32, p: PlanId) -> Fit {
        let plans = self.plans;
        let node = &self.nodes[n as usize];
        let len = node.len;
        match &node.kind {
            Kind::Union { d, members } => {
                // Each row as its vector's row fits.
                let (d, members) = (d.clone(), members.clone());
                let fits: Vec<Rc<Fit>> = members.iter().map(|&m| self.fits(m, p)).collect();
                if fits.iter().all(|f| matches!(**f, Fit::All)) {
                    return Fit::All;
                }
                if fits.iter().all(|f| matches!(**f, Fit::No)) {
                    return Fit::No;
                }
                let fwd = d.forward_tag_map();
                Fit::of(
                    d.tags
                        .iter()
                        .zip(fwd)
                        .map(|(&t, &s)| fits[t as usize].get(s))
                        .collect(),
                )
            }
            Kind::Sparse { value, present } => {
                let (value, present) = (*value, present.clone());
                let fv = self.fits(value, p);
                // The rows without the field fit if the position takes an
                // absent field.
                let opt = optional(plans, p);
                match (&*fv, opt) {
                    (Fit::All, true) => Fit::All,
                    (Fit::No, false) => Fit::No,
                    (fv, _) => {
                        let mut out = vec![opt; len as usize];
                        for (k, &r) in present.iter().enumerate() {
                            out[r as usize] = fv.get(k as u32);
                        }
                        Fit::of(out)
                    }
                }
            }
            // An absent field: a none if the position is optional.
            Kind::Missing => {
                if optional(plans, p) {
                    Fit::All
                } else {
                    Fit::No
                }
            }
            _ => match plans.get(p) {
                Plan::Union {
                    members, closed, ..
                } => {
                    let mut out = Fit::No;
                    let mut ok: Option<Vec<bool>> = None;
                    for (m, &mp) in members.iter().enumerate() {
                        if closed[m] {
                            continue;
                        }
                        match &*self.fits(n, mp) {
                            Fit::No => {}
                            Fit::All => {
                                out = Fit::All;
                                ok = None;
                                break;
                            }
                            Fit::Rows(rows) => {
                                let acc = ok.get_or_insert_with(|| vec![false; len as usize]);
                                acc.iter_mut().zip(rows).for_each(|(a, b)| *a |= *b);
                            }
                        }
                    }
                    match ok {
                        Some(ok) => Fit::of(ok),
                        None => out,
                    }
                }
                Plan::Option {
                    inner,
                    null_is_none,
                    ..
                } => {
                    if *null_is_none && self.is_null(n) {
                        Fit::All
                    } else {
                        let inner = *inner;
                        self.share(n, inner)
                    }
                }
                Plan::Named { inner, .. } => {
                    if self.is_null(n) {
                        // The cast takes null to a named type to a null of
                        // N|null.
                        Fit::No
                    } else {
                        let inner = *inner;
                        self.share(n, inner)
                    }
                }
                Plan::Leaf { typ, kind, .. } => {
                    let Kind::Leaf { kind: k, typ: t } = &node.kind else {
                        return Fit::No;
                    };
                    if Some(*k) != *kind {
                        Fit::No
                    } else if t == typ || *k == E_NULL {
                        Fit::All
                    } else {
                        let ok = self.leaf_cast(n, p).ok.clone();
                        Rc::try_unwrap(ok).unwrap_or_else(|ok| match &*ok {
                            Fit::All => Fit::All,
                            Fit::No => Fit::No,
                            Fit::Rows(r) => Fit::Rows(r.clone()),
                        })
                    }
                }
                Plan::Record { .. } => {
                    let Kind::Record { fields } = &node.kind else {
                        return Fit::No;
                    };
                    let fields = fields.clone();
                    let rm = self.rec_map(n, p);
                    if rm.impossible {
                        return Fit::No;
                    }
                    let Plan::Record {
                        fields: pfields,
                        optional,
                        ..
                    } = plans.get(p)
                    else {
                        unreachable!()
                    };
                    // The rows whose fields are all the position's, and
                    // that have its required fields, by counting: a row's
                    // fields that the position has must be all its fields.
                    let info = self.rec_info(n);
                    let (mut all, mut nreq) = (0u32, 0u32);
                    let mut have = vec![0u32; len as usize];
                    let mut req = vec![0u32; len as usize];
                    for (j, &i) in rm.from_plan.iter().enumerate() {
                        if i == NONE {
                            continue;
                        }
                        let required = !optional[j];
                        nreq += u32::from(required);
                        match &info.rows[i as usize] {
                            None => {
                                all += 1;
                                if required {
                                    req.iter_mut().for_each(|c| *c += 1);
                                }
                            }
                            Some(rows) => {
                                for &r in rows.iter() {
                                    have[r as usize] += 1;
                                    if required {
                                        req[r as usize] += 1;
                                    }
                                }
                            }
                        }
                    }
                    let mut out = Fit::of(
                        (0..len as usize)
                            .map(|r| have[r] + all == info.present[r] && req[r] == nreq)
                            .collect(),
                    );
                    // The rows whose values fit.
                    for (j, &i) in rm.from_plan.iter().enumerate() {
                        if let Fit::No = out {
                            break;
                        }
                        if i == NONE {
                            continue;
                        }
                        let f = self.fits(fields[i as usize], pfields[j]);
                        out = out.and(&f, len);
                    }
                    out
                }
                Plan::Array { elem, .. } => {
                    let Kind::Array { inner } = node.kind else {
                        return Fit::No;
                    };
                    let Any::Array(a) = &node.vec else {
                        unreachable!()
                    };
                    let a = a.clone();
                    let f = self.fits(inner, *elem);
                    every(&a.offsets, &f)
                }
                Plan::Map {
                    key,
                    val,
                    string_keys,
                    ..
                } => {
                    let Kind::Map { vals } = node.kind else {
                        return Fit::No;
                    };
                    if !*string_keys || *plans.get(*key).typ() != Type::STRING {
                        return Fit::No;
                    }
                    let Any::Map(m) = &node.vec else {
                        unreachable!()
                    };
                    let m = m.clone();
                    let f = self.fits(vals, *val);
                    every(&m.offsets, &f)
                }
            },
        }
    }

    /// The fit of node `n` to position `p` as an owned fit.
    fn share(&mut self, n: u32, p: PlanId) -> Fit {
        match &*self.fits(n, p) {
            Fit::All => Fit::All,
            Fit::No => Fit::No,
            Fit::Rows(r) => Fit::Rows(r.clone()),
        }
    }

    /// True if node `n` is a null leaf.
    fn is_null(&self, n: u32) -> bool {
        matches!(self.nodes[n as usize].kind, Kind::Leaf { kind: E_NULL, .. })
    }

    /// Which rows of record node `n` have which fields.
    fn rec_info(&mut self, n: u32) -> Rc<RecInfo> {
        if let Some(info) = self.infos.get(&n) {
            return info.clone();
        }
        let Kind::Record { fields } = &self.nodes[n as usize].kind else {
            unreachable!()
        };
        let len = self.nodes[n as usize].len as usize;
        let mut present = vec![0u32; len];
        let mut all = 0;
        let rows = fields
            .iter()
            .map(|&c| {
                let (d, members) = match &self.nodes[c as usize].kind {
                    Kind::Sparse { present: rows, .. } => {
                        rows.iter().for_each(|&r| present[r as usize] += 1);
                        return Some(rows.clone());
                    }
                    Kind::Union { d, members } => (d, members),
                    _ => {
                        all += 1;
                        return None;
                    }
                };
                let missing: Vec<bool> = members
                    .iter()
                    .map(|&m| matches!(self.nodes[m as usize].kind, Kind::Missing))
                    .collect();
                if !missing.iter().any(|&m| m) {
                    all += 1;
                    return None;
                }
                let rows: Rc<[u32]> = d
                    .tags
                    .iter()
                    .enumerate()
                    .filter(|&(_, &t)| !missing[t as usize])
                    .map(|(r, _)| r as u32)
                    .collect();
                rows.iter().for_each(|&r| present[r as usize] += 1);
                Some(rows)
            })
            .collect();
        present.iter_mut().for_each(|p| *p += all);
        let info = Rc::new(RecInfo { present, rows });
        self.infos.insert(n, info.clone());
        info
    }

    /// How the fields of record node `n` map to those of position `p`.
    fn rec_map(&mut self, n: u32, p: PlanId) -> Rc<RecMap> {
        let typ = self.nodes[n as usize].vec.typ();
        if let Some(rm) = self.fc.records.get(&(typ.clone(), p)) {
            return rm.clone();
        }
        let Plan::Record {
            names, optional, ..
        } = self.plans.get(p)
        else {
            unreachable!()
        };
        let Type::Record(fields) = &typ else {
            unreachable!("a record node of type {typ}")
        };
        let mut from_plan = vec![NONE; names.len()];
        for (i, f) in fields.iter().enumerate() {
            if let Some(j) = names.iter().position(|n| **n == *f.name.as_bytes()) {
                from_plan[j] = i as u32;
            }
        }
        let impossible = from_plan
            .iter()
            .zip(optional)
            .any(|(&i, &opt)| i == NONE && !opt);
        let rm = Rc::new(RecMap {
            from_plan,
            impossible,
        });
        // A batch's fused types may differ from the last's, so the maps
        // of old ones are dropped now and then.
        if self.fc.records.len() >= MAX_RECORDS {
            self.fc.records.clear();
        }
        self.fc.records.insert((typ, p), rm.clone());
        rm
    }

    /// The column of leaf node `n` cast to the type of leaf position `p`.
    fn leaf_cast(&mut self, n: u32, p: PlanId) -> Rc<LeafCast> {
        if let Some(c) = self.casts.get(&(n, p)) {
            return c.clone();
        }
        let typ = self.plans.get(p).typ().clone();
        let src = &self.nodes[n as usize].vec;
        let out = cast(&self.probe, src, &typ);
        let lc = if !matches!(out, Any::Dynamic(_)) && out.typ() == typ {
            LeafCast {
                vec: out,
                slots: None,
                ok: Rc::new(Fit::All),
            }
        } else if let Any::Dynamic(d) = &out {
            // The values whose casts failed are errors.
            let k = d.values.iter().position(|v| v.typ() == typ);
            let ok: Vec<bool> = d.tags.iter().map(|&t| Some(t as usize) == k).collect();
            let fwd = d.forward_tag_map();
            let slots = ok
                .iter()
                .zip(fwd)
                .map(|(&ok, &s)| if ok { s } else { NONE })
                .collect();
            LeafCast {
                vec: k.map_or_else(|| Empty::new(typ.clone()).into(), |k| d.values[k].clone()),
                slots: Some(slots),
                ok: Rc::new(Fit::of(ok)),
            }
        } else {
            // A cast of all the values that doesn't make values of the
            // type (e.g., all errors).
            debug_assert!((0..out.len()).all(|i| type_at(&out, i) != typ));
            LeafCast {
                vec: Empty::new(typ).into(),
                slots: None,
                ok: Rc::new(Fit::No),
            }
        };
        let lc = Rc::new(lc);
        self.casts.insert((n, p), lc.clone());
        lc
    }

    /// The member of union position `p` each row of node `n` fits.
    fn members(&mut self, n: u32, p: PlanId) -> Rc<Vec<u32>> {
        if let Some(m) = self.members.get(&(n, p)) {
            return m.clone();
        }
        let Plan::Union {
            members, closed, ..
        } = self.plans.get(p)
        else {
            unreachable!()
        };
        let len = self.nodes[n as usize].len;
        let mut out = vec![NONE; len as usize];
        for (m, &mp) in members.iter().enumerate() {
            if closed[m] {
                continue;
            }
            let f = self.fits(n, mp);
            if let Fit::No = *f {
                continue;
            }
            for (r, o) in out.iter_mut().enumerate() {
                if f.get(r as u32) {
                    if *o == NONE {
                        *o = m as u32;
                    } else {
                        self.fc.ambiguous += 1;
                    }
                }
            }
        }
        let out = Rc::new(out);
        self.members.insert((n, p), out.clone());
        out
    }

    /// The vector of position `p` of the rows `sel` of node `n` (all its
    /// rows if `None`), which all fit `p`.
    fn build(&mut self, n: u32, p: PlanId, sel: Option<&[u32]>) -> Any {
        superdb_vector::stack::grow(|| self.build_here(n, p, sel))
    }

    fn build_here(&mut self, n: u32, p: PlanId, sel: Option<&[u32]>) -> Any {
        let plans = self.plans;
        let plan = plans.get(p);
        let typ = plan.typ().clone();
        let len = sel.map_or(self.nodes[n as usize].len, |s| s.len() as u32);
        if len == 0 {
            return Empty::new(typ).into();
        }
        match plan {
            Plan::Union { members, .. } => {
                let which = self.members(n, p);
                let mut sels: Vec<Vec<u32>> = vec![Vec::new(); members.len()];
                let tags: Vec<u32> = rows(sel, len)
                    .map(|r| {
                        let m = which[r as usize];
                        debug_assert_ne!(m, NONE, "a row that fits no member");
                        sels[m as usize].push(r);
                        m
                    })
                    .collect();
                let vecs = members
                    .iter()
                    .zip(&sels)
                    .map(|(&mp, s)| self.build(n, mp, Some(s)))
                    .collect();
                return Union::new(typ, tags, vecs).into();
            }
            Plan::Option {
                inner,
                null_is_none,
                ..
            } => {
                let (inner, null_is_none) = (*inner, *null_is_none);
                // The rows that are nones: those without the field, and
                // nulls if the inner type doesn't admit null.
                let none = |b: &Batch, m: u32| match b.nodes[m as usize].kind {
                    Kind::Missing => true,
                    Kind::Leaf { kind: E_NULL, .. } => null_is_none,
                    _ => false,
                };
                if let Kind::Sparse { value, present } = &self.nodes[n as usize].kind {
                    let (value, present) = (*value, present.clone());
                    if none(self, value) {
                        return OptionVec::new_none(typ, len).into();
                    }
                    let mut some = Vec::new();
                    let tags: Vec<u32> = rows(sel, len)
                        .map(|r| match present.binary_search(&r) {
                            Ok(k) => {
                                some.push(k as u32);
                                OPTION_SOME_TAG
                            }
                            Err(_) => OPTION_NONE_TAG,
                        })
                        .collect();
                    if some.is_empty() {
                        return OptionVec::new_none(typ, len).into();
                    }
                    let all = is_all(&some, present.len() as u32);
                    let nnone = len - some.len() as u32;
                    let some = self.build(value, inner, if all { None } else { Some(&some) });
                    if nnone == 0 {
                        return OptionVec::new_some(typ, some).into();
                    }
                    return OptionVec::new(typ, tags, some, NoneVec::new(nnone)).into();
                }
                let Kind::Union { d, members } = &self.nodes[n as usize].kind else {
                    return if none(self, n) {
                        OptionVec::new_none(typ, len).into()
                    } else {
                        OptionVec::new_some(typ, self.build(n, inner, sel)).into()
                    };
                };
                let nones: Vec<bool> = members.iter().map(|&m| none(self, m)).collect();
                if !nones.iter().any(|&b| b) {
                    return OptionVec::new_some(typ, self.build(n, inner, sel)).into();
                }
                let d = d.clone();
                let mut some = Vec::new();
                let tags: Vec<u32> = rows(sel, len)
                    .map(|r| {
                        if nones[d.tags[r as usize] as usize] {
                            OPTION_NONE_TAG
                        } else {
                            some.push(r);
                            OPTION_SOME_TAG
                        }
                    })
                    .collect();
                let nnone = len - some.len() as u32;
                if some.is_empty() {
                    return OptionVec::new_none(typ, len).into();
                }
                let some = self.build(n, inner, Some(&some));
                return OptionVec::new(typ, tags, some, NoneVec::new(nnone)).into();
            }
            Plan::Named { inner, .. } => {
                let inner = *inner;
                return Named::new(typ, self.build(n, inner, sel)).into();
            }
            _ => {}
        }
        if let Kind::Sparse { value, present } = &self.nodes[n as usize].kind {
            // The rows of a position that isn't optional all have the
            // field.
            let (value, present) = (*value, present.clone());
            let sub: Vec<u32> = rows(sel, len)
                .map(|r| present.binary_search(&r).expect("a row with the field") as u32)
                .collect();
            let all = is_all(&sub, present.len() as u32);
            return self.build(value, p, if all { None } else { Some(&sub) });
        }
        if let Kind::Union { d, members } = &self.nodes[n as usize].kind {
            // The rows of a position that isn't a union, option or named
            // type are all of one kind, so they're the rows of one of the
            // union's vectors.
            let (d, members) = (d.clone(), members.clone());
            let fwd = d.forward_tag_map();
            let mut tag = NONE;
            let sub: Vec<u32> = rows(sel, len)
                .map(|r| {
                    let t = d.tags[r as usize];
                    debug_assert!(tag == NONE || tag == t, "rows of two kinds");
                    tag = t;
                    fwd[r as usize]
                })
                .collect();
            let m = members[tag as usize];
            let all = is_all(&sub, self.nodes[m as usize].len);
            return self.build(m, p, if all { None } else { Some(&sub) });
        }
        match plan {
            Plan::Leaf { .. } => {
                let Kind::Leaf { kind, typ: t } = &self.nodes[n as usize].kind else {
                    unreachable!("a leaf position of a node that isn't a leaf")
                };
                if *kind == E_NULL {
                    return Null::new(len).into();
                }
                if *t == typ {
                    return take(&self.nodes[n as usize].vec, sel);
                }
                let lc = self.leaf_cast(n, p);
                match &lc.slots {
                    None => take(&lc.vec, sel),
                    Some(slots) => {
                        let sub: Vec<u32> = rows(sel, len).map(|r| slots[r as usize]).collect();
                        take(&lc.vec, Some(&sub))
                    }
                }
            }
            Plan::Record {
                fields: pfields, ..
            } => {
                let Kind::Record { fields } = &self.nodes[n as usize].kind else {
                    unreachable!()
                };
                let fields = fields.clone();
                let rm = self.rec_map(n, p);
                let vecs = pfields
                    .iter()
                    .zip(&rm.from_plan)
                    .map(|(&pf, &i)| {
                        if i == NONE {
                            absent(plans, pf, len)
                        } else {
                            self.build(fields[i as usize], pf, sel)
                        }
                    })
                    .collect();
                Record::new(typ, vecs, len).into()
            }
            Plan::Array { elem, set, .. } => {
                let (Kind::Array { inner }, Any::Array(a)) =
                    (&self.nodes[n as usize].kind, &self.nodes[n as usize].vec)
                else {
                    unreachable!()
                };
                let (inner, a) = (*inner, a.clone());
                let (offsets, esel) = ranges(&a.offsets, sel);
                let vals = self.build(inner, *elem, esel.as_deref());
                if *set {
                    normalize_set(typ, offsets, vals).into()
                } else {
                    Array::new(typ, offsets, vals).into()
                }
            }
            Plan::Map { val, .. } => {
                let (Kind::Map { vals }, Any::Map(m)) =
                    (&self.nodes[n as usize].kind, &self.nodes[n as usize].vec)
                else {
                    unreachable!()
                };
                let (vals, m) = (*vals, m.clone());
                let (offsets, esel) = ranges(&m.offsets, sel);
                let mut keys = take(&m.keys, esel.as_deref());
                let mut vals = self.build(vals, *val, esel.as_deref());
                // The cast sorts a map's entries by their keys' tagged
                // encodings.
                if let Some(perm) = sort_entries(&offsets, &keys) {
                    keys = pick(&keys, &perm);
                    vals = pick(&vals, &perm);
                }
                Map::new(typ, offsets, keys, vals).into()
            }
            Plan::Union { .. } | Plan::Option { .. } | Plan::Named { .. } => unreachable!(),
        }
    }
}

/// True if position `p` takes an absent field (as a none).
fn optional(plans: &Plans, mut p: PlanId) -> bool {
    loop {
        match plans.get(p) {
            Plan::Option { .. } => return true,
            Plan::Named { inner, .. } => p = *inner,
            _ => return false,
        }
    }
}

/// The vector of `len` absent fields of optional position `p`: nones.
fn absent(plans: &Plans, p: PlanId, len: u32) -> Any {
    match plans.get(p) {
        Plan::Option { typ, .. } => OptionVec::new_none(typ.clone(), len).into(),
        Plan::Named { typ, inner } => Named::new(typ.clone(), absent(plans, *inner, len)).into(),
        _ => unreachable!("an absent field that isn't optional"),
    }
}

/// The rows of `sel`, or all `len` rows.
fn rows(sel: Option<&[u32]>, len: u32) -> Box<dyn Iterator<Item = u32> + '_> {
    match sel {
        Some(s) => Box::new(s.iter().copied()),
        None => Box::new(0..len),
    }
}

/// True if `sel` is all `len` slots in order.
fn is_all(sel: &[u32], len: u32) -> bool {
    sel.len() == len as usize && sel.iter().enumerate().all(|(i, &s)| s == i as u32)
}

/// The values of `vec` at `sel`: `vec` itself if that's all of them.
fn take(vec: &Any, sel: Option<&[u32]>) -> Any {
    match sel {
        Some(s) if !is_all(s, vec.len()) => pick(vec, s),
        _ => vec.clone(),
    }
}

/// The rows whose elements (between `offsets`) all fit.
fn every(offsets: &[u32], f: &Fit) -> Fit {
    match f {
        Fit::All => Fit::All,
        f => Fit::of(
            offsets
                .windows(2)
                .map(|w| (w[0]..w[1]).all(|e| f.get(e)))
                .collect(),
        ),
    }
}

/// The offsets of the containers `sel` of those between `offsets`, and
/// their elements (`None` if they're all of them).
fn ranges(offsets: &[u32], sel: Option<&[u32]>) -> (Vec<u32>, Option<Vec<u32>>) {
    let Some(sel) = sel.filter(|s| !is_all(s, offsets.len() as u32 - 1)) else {
        return (offsets.to_vec(), None);
    };
    let mut out = Vec::with_capacity(sel.len() + 1);
    let mut elems = Vec::new();
    out.push(0);
    for &r in sel {
        elems.extend(offsets[r as usize]..offsets[r as usize + 1]);
        out.push(elems.len() as u32);
    }
    (out, Some(elems))
}

/// The permutation of the entries of the maps between `offsets` that
/// sorts each map's by the tagged encodings of its `keys`, or `None` if
/// they're sorted.
fn sort_entries(offsets: &[u32], keys: &Any) -> Option<Vec<u32>> {
    let enc = |i: u32| {
        let mut b = Vec::new();
        scode::append(&mut b, string_value(keys, i).as_bytes());
        b
    };
    let sorted = offsets
        .windows(2)
        .all(|w| (w[0] + 1..w[1]).all(|i| enc(i - 1) <= enc(i)));
    if sorted {
        return None;
    }
    let mut perm: Vec<u32> = (0..keys.len()).collect();
    for w in offsets.windows(2) {
        perm[w[0] as usize..w[1] as usize].sort_by_cached_key(|&i| enc(i));
    }
    Some(perm)
}

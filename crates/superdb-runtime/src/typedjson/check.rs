//! The checks of a type `T` before any reading, which reject `T` if:
//!
//! 1. it has a union with `missing` as a member: the reader reads JSON
//!    into algebraic data, so a field that may be absent is an optional
//!    field (`f?:T`);
//! 2. it's ambiguous: a JSON value fits two members of one of its unions
//!    (by the rules of [`super::plan`]), so it would fit `T` in two ways;
//! 3. the cast's best fit (see `ComplexCaster::to_union` and cast.md)
//!    could put a value that fits one member of a union in another (or make
//!    it an error), so the reader's value wouldn't be the cast's.
//!
//! So a value fits an accepted `T` in at most one way, and that way is
//! the cast's.  The ambiguity check is exact: two members are found to
//! collide only with a JSON value that fits both, which the error shows,
//! except for two members both of string types other than `string`,
//! `bytes` and enums (e.g., `timestamp|ip`), which are taken to collide
//! unless an example of one is found to be a value of the other, since the
//! strings that are times aren't known exactly (dateparse is open-ended).
//! The check of rule 3 is conservative: it rejects a union in which the
//! cast's structural match (`match_type`) could see a second member,
//! though the cast's score might still pick the right one.

// Types are hash keys here as elsewhere in the runtime.
#![allow(clippy::mutable_key_type)]

use std::collections::HashMap;
use std::rc::Rc;

use superdb::Type;
use superdb::sup::format_type;
use superdb_vector::bitvec::Bits;
use superdb_vector::types::{TypeView, view};
use superdb_vector::{Any, Bool, BytesTable, Float, Int, StringVec, type_at};

use super::plan::{
    E_BOOL, E_FLOAT, E_INT, E_NULL, E_STR, KIND_TYPES, Plan, PlanId, Plans, leaf_kind,
};
use crate::context::Context;
use crate::expr::cast::cast;

/// An example of a JSON value (its text), and whether it's exact: a value
/// that is known to fit (else a description).
#[derive(Clone)]
struct Example {
    text: String,
    exact: bool,
}

type Ex = Option<Rc<Example>>;

fn exact(text: impl Into<String>) -> Ex {
    Some(Rc::new(Example {
        text: text.into(),
        exact: true,
    }))
}

/// Why a type is rejected.
#[derive(Debug)]
pub(super) struct Rejection {
    pub msg: String,
    /// For an ambiguous type, the two members and the example of a value
    /// that fits both, if it's exact.
    #[cfg_attr(not(test), allow(dead_code))]
    pub ambiguous: Option<(Type, Type, Option<String>)>,
}

impl From<String> for Rejection {
    fn from(msg: String) -> Rejection {
        Rejection {
            msg,
            ambiguous: None,
        }
    }
}

/// Checks `plans`, the plans of `T`, or returns why `T` is rejected.
pub(super) fn check(rctx: &Context, plans: &Plans) -> Result<(), Rejection> {
    let t = plans.get(0).typ();
    for p in &plans.plans {
        if let Plan::Union { typ, .. } = p
            && let TypeView::Union(members) = view(typ.under())
            && members.iter().any(|m| *m.under() == Type::MISSING)
        {
            return Err(Rejection::from(format!(
                "type {} has the union {}, which has missing as a member: JSON is read into \
                 algebraic data, so write a field that may be absent as an optional field \
                 (name?:T) rather than as T|missing",
                format_type(t),
                format_type(typ)
            )));
        }
    }
    let mut a = Analysis {
        plans,
        rctx,
        bases: HashMap::new(),
        ov: HashMap::new(),
        fl: HashMap::new(),
        grew: false,
    };
    for p in &plans.plans {
        let Plan::Union {
            typ,
            members,
            closed,
            ..
        } = p
        else {
            continue;
        };
        let TypeView::Union(types) = view(typ.under()) else {
            unreachable!()
        };
        let types = types.to_vec();
        let open: Vec<usize> = (0..members.len()).filter(|&i| !closed[i]).collect();
        for (n, &i) in open.iter().enumerate() {
            for &j in &open[n + 1..] {
                let (mi, mj) = (members[i], members[j]);
                if let Some(ex) = a.solve(|a| a.ov_nonnull(mi, mj)) {
                    let what = if ex.exact {
                        format!("the JSON value {}", ex.text)
                    } else {
                        ex.text.clone()
                    };
                    return Err(Rejection {
                        msg: format!(
                            "type {} is ambiguous: {what} fits both {} and {} in the union {}",
                            format_type(t),
                            format_type(&types[i]),
                            format_type(&types[j]),
                            format_type(typ)
                        ),
                        ambiguous: Some((
                            types[i].clone(),
                            types[j].clone(),
                            ex.exact.then(|| ex.text.clone()),
                        )),
                    });
                }
            }
        }
        if singleton_nullish(&types) {
            // The cast casts a value to the one type that isn't null.
            continue;
        }
        a.check_scalars(t, typ, members, &types)?;
        a.check_containers(t, typ, members, &types)?;
    }
    Ok(())
}

/// True if a union of `types` is one type and null or missing, which the
/// cast casts a value to without a best fit.
fn singleton_nullish(types: &[Type]) -> bool {
    types.len() == 2
        && types
            .iter()
            .any(|t| *t == Type::NULL || *t == Type::MISSING)
}

struct Analysis<'a> {
    plans: &'a Plans,
    rctx: &'a Context,
    /// The positions that a non-null value fits through each position.
    bases: HashMap<PlanId, Rc<[(PlanId, bool)]>>,
    /// The examples of values that fit two positions (`ov`), or that fit
    /// a position and that the cast's structural match matches to another
    /// (`fl`), or `None` if there are none (so far).
    ov: HashMap<(PlanId, PlanId), Ex>,
    fl: HashMap<(PlanId, PlanId), Ex>,
    /// Whether a round of [`Analysis::solve`] found an example.
    grew: bool,
}

impl Analysis<'_> {
    /// The least fixpoint of the query `q`: a recursive type's examples
    /// are found bottom up, a round at a time, with the pairs being looked
    /// at taken to have none until a round finds no more.
    fn solve(&mut self, mut q: impl FnMut(&mut Self) -> Ex) -> Ex {
        loop {
            self.grew = false;
            let r = q(self);
            if r.is_some() || !self.grew {
                return r;
            }
            self.ov.retain(|_, v| v.is_some());
            self.fl.retain(|_, v| v.is_some());
        }
    }

    /// The record, map, array and leaf positions that a non-null value
    /// fits through position `p` (through named types, options and union
    /// members), and whether the way there goes through an option.
    fn bases(&mut self, p: PlanId) -> Rc<[(PlanId, bool)]> {
        if let Some(b) = self.bases.get(&p) {
            return b.clone();
        }
        let mut out = Vec::new();
        let mut chain = Vec::new();
        self.walk(p, false, &mut chain, &mut out);
        let b: Rc<[(PlanId, bool)]> = out.into();
        self.bases.insert(p, b.clone());
        b
    }

    fn walk(&self, p: PlanId, opt: bool, chain: &mut Vec<PlanId>, out: &mut Vec<(PlanId, bool)>) {
        if chain.contains(&p) {
            return;
        }
        chain.push(p);
        match self.plans.get(p) {
            Plan::Named { inner, .. } => self.walk(*inner, opt, chain, out),
            Plan::Option { inner, .. } => self.walk(*inner, true, chain, out),
            Plan::Union {
                members, closed, ..
            } => {
                for (i, &m) in members.iter().enumerate() {
                    if !closed[i] {
                        self.walk(m, opt, chain, out);
                    }
                }
            }
            Plan::Leaf { kind, .. } => {
                if kind.is_some_and(|k| k != E_NULL) {
                    out.push((p, opt));
                }
            }
            Plan::Map { string_keys, .. } => {
                if *string_keys {
                    out.push((p, opt));
                }
            }
            Plan::Record { .. } | Plan::Array { .. } => out.push((p, opt)),
        }
        chain.pop();
    }

    /// True if null fits position `p` (outside a union).
    fn fits_null(&self, mut p: PlanId) -> bool {
        for _ in 0..self.plans.plans.len() + 1 {
            match self.plans.get(p) {
                Plan::Option {
                    inner,
                    null_is_none,
                    ..
                } => {
                    if *null_is_none {
                        return true;
                    }
                    p = *inner;
                }
                Plan::Union { null_member, .. } => return null_member.is_some(),
                Plan::Leaf { kind, .. } => return *kind == Some(E_NULL),
                _ => return false,
            }
        }
        false
    }

    /// An example of a value that fits both `a` and `b` (field values,
    /// which may be null).
    fn ov(&mut self, a: PlanId, b: PlanId) -> Ex {
        if self.fits_null(a) && self.fits_null(b) {
            return exact("null");
        }
        self.ov_nonnull(a, b)
    }

    /// An example of a non-null value that fits both `a` and `b`.
    fn ov_nonnull(&mut self, a: PlanId, b: PlanId) -> Ex {
        let (xs, ys) = (self.bases(a), self.bases(b));
        for &(x, _) in xs.iter() {
            for &(y, _) in ys.iter() {
                if let Some(ex) = self.ov_base(x, y) {
                    return Some(ex);
                }
            }
        }
        None
    }

    fn ov_base(&mut self, x: PlanId, y: PlanId) -> Ex {
        let key = (x.min(y), x.max(y));
        if let Some(ex) = self.ov.get(&key) {
            return ex.clone();
        }
        // Until it's found, an example in progress is taken to be none.
        self.ov.insert(key, None);
        let ex = superdb_vector::stack::grow(|| self.ov_base_here(x, y));
        if ex.is_some() {
            self.grew = true;
        }
        self.ov.insert(key, ex.clone());
        ex
    }

    fn ov_base_here(&mut self, x: PlanId, y: PlanId) -> Ex {
        let plans = self.plans;
        match (plans.get(x), plans.get(y)) {
            (
                Plan::Leaf {
                    typ: tx, kind: kx, ..
                },
                Plan::Leaf {
                    typ: ty, kind: ky, ..
                },
            ) => {
                if kx != ky {
                    return None;
                }
                match kx.expect("a kind") {
                    E_STR => self.strings_both(tx, ty),
                    k => exact(scalar_example(k, tx)),
                }
            }
            (Plan::Record { .. }, Plan::Record { .. }) => {
                let (fx, fy) = (record(plans, x), record(plans, y));
                let mut keys: Vec<&[u8]> = fx.required().collect();
                keys.extend(fy.required().filter(|k| !fx.is_required(k)));
                let mut out = Vec::new();
                for k in keys {
                    let (Some(a), Some(b)) = (fx.get(k), fy.get(k)) else {
                        return None;
                    };
                    out.push((k, self.ov(a, b)?));
                }
                object(&out)
            }
            (Plan::Record { .. }, Plan::Map { val, .. })
            | (Plan::Map { val, .. }, Plan::Record { .. }) => {
                let (r, val) = if let Plan::Record { .. } = plans.get(x) {
                    (record(plans, x), *val)
                } else {
                    (record(plans, y), *val)
                };
                let mut out = Vec::new();
                for k in r.required().collect::<Vec<_>>() {
                    out.push((k, self.ov(r.get(k).unwrap(), val)?));
                }
                object(&out)
            }
            (Plan::Map { .. }, Plan::Map { .. }) => exact("{}"),
            (Plan::Array { .. }, Plan::Array { .. }) => exact("[]"),
            _ => None,
        }
    }

    /// An example of a string that fits both string types `tx` and `ty`.
    fn strings_both(&mut self, tx: &Type, ty: &Type) -> Ex {
        let (ux, uy) = (tx.under(), ty.under());
        let any = |u: &Type| *u == Type::STRING || *u == Type::BYTES;
        if any(ux) || ux == uy {
            return exact(string_example(ty));
        }
        if any(uy) {
            return exact(string_example(tx));
        }
        // An enum's strings are its symbols.
        for (e, other) in [(ux, ty), (uy, tx)] {
            if let TypeView::Enum(symbols) = view(e) {
                return symbols
                    .iter()
                    .find(|s| self.string_casts(s, other))
                    .and_then(|s| exact(json_string(s)));
            }
        }
        if let Some(s) = self.probe_strings(tx, ty) {
            return exact(json_string(&s));
        }
        if disjoint_strings(ux, uy) {
            return None;
        }
        Some(Rc::new(Example {
            text: format!(
                "a string that may be both a {} and a {}",
                format_type(tx),
                format_type(ty)
            ),
            exact: false,
        }))
    }

    /// A string of [`PROBES`], or the examples of `tx` and `ty`, that the
    /// cast takes both to a value of `tx` and to a value of `ty`.
    fn probe_strings(&self, tx: &Type, ty: &Type) -> Option<String> {
        let examples: Vec<String> = [tx, ty]
            .into_iter()
            .filter(|t| leaf_kind(t) == Some(E_STR))
            .map(string_example)
            .collect();
        examples
            .iter()
            .map(|e| e.trim_matches('"').to_string())
            .chain(PROBES.iter().map(|p| p.to_string()))
            .find(|s| self.string_casts(s, tx) && self.string_casts(s, ty))
    }

    /// True if the cast may take a string that is a value of `from` (a
    /// string type that isn't `string`) to a value of `to`.
    fn string_casts_to(&mut self, from: &Type, to: &Type, depth: usize) -> bool {
        let u = to.under();
        match view(u) {
            TypeView::Record(_)
            | TypeView::Array(_)
            | TypeView::Set(_)
            | TypeView::Map(..)
            | TypeView::Error(_) => false,
            TypeView::Union(ms) if depth < 100 => {
                ms.iter().any(|m| self.string_casts_to(from, m, depth + 1))
            }
            TypeView::Option(inner) if depth < 100 => self.string_casts_to(from, inner, depth + 1),
            TypeView::Primitive(_) if *u == Type::NULL => false,
            _ => {
                if let TypeView::Enum(symbols) = view(from.under()) {
                    return symbols.iter().any(|s| self.string_casts(s, to));
                }
                if leaf_kind(to).is_some() {
                    let to_string_type = leaf_kind(to) == Some(E_STR);
                    if to_string_type {
                        return self.strings_both(from, to).is_some();
                    }
                    // A number or bool: its strings are numbers and words,
                    // which no IP, network or UUID is.
                    if self.probe_strings(from, to).is_some() {
                        return true;
                    }
                    let f = from.under();
                    return !(*f == Type::IP || *f == Type::NET || *f == Type::UUID);
                }
                true
            }
        }
    }

    /// True if the cast takes the string `s` to a value of `typ`.
    fn string_casts(&self, s: &str, typ: &Type) -> bool {
        let mut t = BytesTable::new_empty(0);
        t.append(s.as_bytes());
        self.casts(&StringVec::new(t).into(), typ)
    }

    /// True if the cast takes any value of `vec` to a value of `typ` (as
    /// `to_union_fit` sees it).
    fn casts(&self, vec: &Any, typ: &Type) -> bool {
        let probe = self.rctx.probe();
        let out = cast(&probe, vec, typ);
        if probe.check_unsupported().is_err() {
            return false;
        }
        (0..out.len()).any(|i| *type_at(&out, i).under() == *typ.under())
    }

    /// An example of a value that fits `a` and that the cast's structural
    /// match (`match_type`) matches to `b`.
    fn fl(&mut self, a: PlanId, b: PlanId) -> Ex {
        if self.fits_null(a) {
            // The cast matches null to anything.
            return exact("null");
        }
        for &(x, _) in self.bases(a).iter() {
            if let Some(ex) = self.fl_base(x, b) {
                return Some(ex);
            }
        }
        None
    }

    fn fl_base(&mut self, x: PlanId, b: PlanId) -> Ex {
        if let Some(ex) = self.fl.get(&(x, b)) {
            return ex.clone();
        }
        self.fl.insert((x, b), None);
        let ex = superdb_vector::stack::grow(|| self.fl_base_here(x, b));
        if ex.is_some() {
            self.grew = true;
        }
        self.fl.insert((x, b), ex.clone());
        ex
    }

    fn fl_base_here(&mut self, x: PlanId, b: PlanId) -> Ex {
        let plans = self.plans;
        match plans.get(b) {
            Plan::Named { inner, .. } | Plan::Option { inner, .. } => self.fl_base(x, *inner),
            Plan::Union { members, .. } => {
                for &m in members {
                    if let Some(ex) = self.fl_base(x, m) {
                        return Some(ex);
                    }
                }
                None
            }
            // Any primitive matches any other.
            Plan::Leaf { .. } => match plans.get(x) {
                Plan::Leaf { typ, kind, .. } => exact(scalar_example(kind.expect("a kind"), typ)),
                _ => None,
            },
            Plan::Record { .. } => {
                let fb = record(plans, b);
                match plans.get(x) {
                    Plan::Record { .. } => {
                        let fx = record(plans, x);
                        let mut keys: Vec<&[u8]> = fx.required().collect();
                        keys.extend(fb.required_by_match().filter(|k| !fx.is_required(k)));
                        let mut out = Vec::new();
                        for k in keys {
                            let (Some(a), Some(bb)) = (fx.get(k), fb.get(k)) else {
                                return None;
                            };
                            out.push((k, self.fl(a, bb)?));
                        }
                        object(&out)
                    }
                    Plan::Map { val, .. } => {
                        let val = *val;
                        let mut out = Vec::new();
                        for k in fb.required_by_match().collect::<Vec<_>>() {
                            out.push((k, self.fl(val, fb.get(k).unwrap())?));
                        }
                        object(&out)
                    }
                    _ => None,
                }
            }
            Plan::Map {
                typ: tb, val: vb, ..
            } => {
                let TypeView::Map(kb, _) = view(tb.under()) else {
                    unreachable!()
                };
                if *kb.under() != Type::STRING {
                    return None;
                }
                let vb = *vb;
                match plans.get(x) {
                    Plan::Record { .. } => {
                        let fx = record(plans, x);
                        let mut out = Vec::new();
                        for k in fx.required().collect::<Vec<_>>() {
                            out.push((k, self.fl(fx.get(k).unwrap(), vb)?));
                        }
                        object(&out)
                    }
                    Plan::Map { .. } => exact("{}"),
                    _ => None,
                }
            }
            Plan::Array { .. } => match plans.get(x) {
                Plan::Array { .. } => exact("[]"),
                _ => None,
            },
        }
    }

    /// Checks that the cast takes each JSON scalar that fits one member of
    /// the union `typ` to that member.
    fn check_scalars(
        &mut self,
        t: &Type,
        typ: &Type,
        members: &[PlanId],
        types: &[Type],
    ) -> Result<(), String> {
        for k in [E_BOOL, E_INT, E_FLOAT, E_STR] {
            let fit: Vec<usize> = (0..members.len())
                .filter(|&i| {
                    self.bases(members[i])
                        .iter()
                        .any(|&(x, _)| matches!(self.plans.get(x), Plan::Leaf { kind: Some(kk), .. } if *kk == k))
                })
                .collect();
            // Several is the ambiguity found already.
            let [i] = fit[..] else {
                continue;
            };
            // A value whose type is a member (or a member of a member
            // that's a union) goes in it.
            if reaches(&types[i], &KIND_TYPES[k as usize], 0) {
                continue;
            }
            // Otherwise the cast casts the value to each member, and picks
            // the member if it's the only one the cast succeeds for.
            let from = self
                .bases(members[i])
                .iter()
                .map(|&(x, _)| self.plans.get(x).typ().clone())
                .find(|t| leaf_kind(t) == Some(k))
                .expect("a leaf of the kind");
            for (j, other) in types.iter().enumerate() {
                let casts = if k == E_STR {
                    self.string_casts_to(&from, other, 0)
                } else {
                    self.scalar_casts(k, other)
                };
                if j != i && casts {
                    return Err(format!(
                        "type {} isn't supported: a JSON {} fits only {} in the union {}, but \
                         the cast's best fit also casts it to {}",
                        format_type(t),
                        KIND_NAMES[k as usize],
                        format_type(&types[i]),
                        format_type(typ),
                        format_type(other)
                    ));
                }
            }
        }
        Ok(())
    }

    /// True if the cast may take a JSON scalar of kind `k` to a value of
    /// `typ`.
    fn scalar_casts(&self, k: u8, typ: &Type) -> bool {
        if let TypeView::Error(_) = view(typ.under()) {
            // The cast's best fit never picks an error type.
            return false;
        }
        let vec: Any = match k {
            E_BOOL => {
                let mut b = Bits::default();
                b.append(false);
                b.append(true);
                Bool::new(b).into()
            }
            E_INT => Int::new(Type::INT64, vec![0, 1, -1, 300, 1 << 40, i64::MIN]).into(),
            E_FLOAT => Float::new(Type::FLOAT64, vec![0.0, 0.5, 1.0, -1e300, 1e300]).into(),
            _ => unreachable!("strings are checked by string_casts_to"),
        };
        self.casts(&vec, typ)
    }

    /// Checks that the cast takes each JSON object or array that fits one
    /// member of the union `typ` to that member.
    fn check_containers(
        &mut self,
        t: &Type,
        typ: &Type,
        members: &[PlanId],
        types: &[Type],
    ) -> Result<(), String> {
        for (i, &mi) in members.iter().enumerate() {
            for &(x, opt) in self.bases(mi).iter() {
                let xp = self.plans.get(x);
                if let Plan::Leaf { .. } = xp {
                    continue;
                }
                let is_record = matches!(xp, Plan::Record { .. });
                if is_record && has_named_option(xp.typ(), 0) {
                    return Err(format!(
                        "type {} isn't supported: {} in the union {} has a field of a named \
                         option type, which the cast's best fit takes to be required",
                        format_type(t),
                        format_type(xp.typ()),
                        format_type(typ)
                    ));
                }
                // A value that fits a record of only `int64`, `float64`,
                // `string`, `bool` and `null` fields (all required, at any
                // depth) matches it with every leaf, the best score, which
                // no other member gets unless the value fits it too.
                if !opt && natural(xp.typ(), true) {
                    continue;
                }
                for (j, &mj) in members.iter().enumerate() {
                    // The cast tries a record in a map member only if no
                    // other member matches.
                    if j == i || (is_record && is_map_type(&types[j])) {
                        continue;
                    }
                    if let Some(ex) = self.solve(|a| a.fl_base(x, mj)) {
                        return Err(format!(
                            "type {} isn't supported: the JSON value {} fits only {} in the \
                             union {}, but the cast's best fit also matches it to {} and may \
                             pick that",
                            format_type(t),
                            ex.text,
                            format_type(&types[i]),
                            format_type(typ),
                            format_type(&types[j])
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

const KIND_NAMES: [&str; 5] = ["null", "boolean", "integer", "number", "string"];

/// True if `typ` is `target` or, through union members (as the cast's
/// `best_union_tag` and `nested_union_tag` look), has it as a member.
fn reaches(typ: &Type, target: &Type, depth: usize) -> bool {
    if typ == target || typ.under() == target {
        return true;
    }
    if depth > 100 {
        return false;
    }
    match view(typ.under()) {
        TypeView::Union(ms) => ms.iter().any(|m| reaches(m, target, depth + 1)),
        _ => false,
    }
}

/// True if every value that fits `typ` (a record) has `typ` itself as its
/// JSON type, up to the order of its fields: a record whose fields are all
/// required and of the types of JSON's scalars or such records.
fn natural(typ: &Type, top: bool) -> bool {
    let u = if top { typ.under() } else { typ };
    match view(u) {
        TypeView::Record(fields) => fields
            .iter()
            .all(|f| !f.ty.is_option_type() && natural(&f.ty, false)),
        TypeView::Primitive(_) => KIND_TYPES.contains(u),
        _ => false,
    }
}

/// True if a record in `typ` (at any depth) has a field of a named option
/// type.
fn has_named_option(typ: &Type, depth: usize) -> bool {
    if depth > 100 {
        return false;
    }
    match view(typ) {
        TypeView::Named(_, inner) => has_named_option(inner, depth + 1),
        TypeView::Record(fields) => fields.iter().any(|f| {
            (f.ty.is_option_type() && !matches!(f.ty, Type::Option(_)))
                || has_named_option(&f.ty, depth + 1)
        }),
        TypeView::Array(t) | TypeView::Set(t) | TypeView::Option(t) => {
            has_named_option(t, depth + 1)
        }
        TypeView::Map(k, v) => has_named_option(k, depth + 1) || has_named_option(v, depth + 1),
        TypeView::Union(ms) => ms.iter().any(|m| has_named_option(m, depth + 1)),
        _ => false,
    }
}

/// Go's `isMapType` in the cast's best fit.
fn is_map_type(typ: &Type) -> bool {
    let typ = match typ {
        Type::Option(inner) => inner,
        t => t,
    };
    matches!(view(typ.under()), TypeView::Map(..))
}

/// The fields of a record plan.
struct Fields<'a> {
    names: &'a [Box<[u8]>],
    fields: &'a [PlanId],
    optional: &'a [bool],
    /// Whether each field's type is an option type itself (not a named
    /// one), which is what the cast's structural match takes to be
    /// optional.
    plain_option: Vec<bool>,
}

fn record(plans: &Plans, p: PlanId) -> Fields<'_> {
    let Plan::Record {
        typ,
        names,
        fields,
        optional,
        ..
    } = plans.get(p)
    else {
        unreachable!()
    };
    let TypeView::Record(fs) = view(typ.under()) else {
        unreachable!()
    };
    Fields {
        names,
        fields,
        optional,
        plain_option: fs.iter().map(|f| matches!(f.ty, Type::Option(_))).collect(),
    }
}

impl<'a> Fields<'a> {
    fn get(&self, name: &[u8]) -> Option<PlanId> {
        self.names
            .iter()
            .position(|n| **n == *name)
            .map(|i| self.fields[i])
    }

    fn is_required(&self, name: &[u8]) -> bool {
        self.names
            .iter()
            .position(|n| **n == *name)
            .is_some_and(|i| !self.optional[i])
    }

    /// The names of the fields a value must have to fit.
    fn required(&self) -> impl Iterator<Item = &'a [u8]> + '_ {
        self.names
            .iter()
            .zip(self.optional)
            .filter(|(_, o)| !**o)
            .map(|(n, _)| &**n)
    }

    /// The names of the fields a value must have for the cast's
    /// structural match.
    fn required_by_match(&self) -> impl Iterator<Item = &'a [u8]> + '_ {
        self.names
            .iter()
            .zip(&self.plain_option)
            .filter(|(_, o)| !**o)
            .map(|(n, _)| &**n)
    }
}

/// An object of the keys and examples `fields`.
fn object(fields: &[(&[u8], Rc<Example>)]) -> Ex {
    let mut text = String::from("{");
    let mut exact = true;
    for (i, (k, ex)) in fields.iter().enumerate() {
        if i > 0 {
            text.push(',');
        }
        text.push_str(&json_string(&String::from_utf8_lossy(k)));
        text.push(':');
        text.push_str(&ex.text);
        exact &= ex.exact;
    }
    text.push('}');
    Some(Rc::new(Example { text, exact }))
}

/// An example of a JSON scalar of kind `k` that fits `typ`.
fn scalar_example(k: u8, typ: &Type) -> String {
    match k {
        E_NULL => "null".into(),
        E_BOOL => "false".into(),
        E_INT => "0".into(),
        E_FLOAT => "0.5".into(),
        _ => string_example(typ),
    }
}

/// An example of a JSON string that fits `typ`, a string type.
fn string_example(typ: &Type) -> String {
    let u = typ.under();
    if let TypeView::Enum(symbols) = view(u) {
        return json_string(&symbols[0]);
    }
    debug_assert_eq!(leaf_kind(typ), Some(E_STR));
    let s = if *u == Type::TIMESTAMP {
        "2024-01-02T03:04:05Z"
    } else if *u == Type::DURATION {
        "1s"
    } else if *u == Type::IP {
        "1.2.3.4"
    } else if *u == Type::NET {
        "10.0.0.0/8"
    } else if *u == Type::UUID {
        "00000000-0000-0000-0000-000000000000"
    } else {
        "s"
    };
    json_string(s)
}

/// `s` as a JSON string.
fn json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Strings that are values of several types, to find a string that is a
/// value of two string types.
const PROBES: &[&str] = &[
    "0",
    "1",
    "-1",
    "1.5",
    "1e3",
    "true",
    "false",
    "t",
    "f",
    "1s",
    "0s",
    "1h",
    "2024",
    "20240102",
    "2024-01-02",
    "2024-01-02T03:04:05Z",
    "1.2.3.4",
    "::1",
    "10.0.0.0/8",
    "00000000-0000-0000-0000-000000000000",
    "NaN",
    "inf",
    "s",
    "",
];

/// True if no string is a value of both string types `a` and `b` (neither
/// `string`, `bytes` nor an enum), by the forms of their strings: a
/// network has a `/`, which no IP has, and an IP, network or UUID has no
/// duration's unit, and a UUID is hex digits and four `-`, which no IP or
/// network is.  A time may be written in too many ways to say.
fn disjoint_strings(a: &Type, b: &Type) -> bool {
    let forms = [Type::IP, Type::NET, Type::UUID, Type::DURATION];
    a != b && forms.contains(a) && forms.contains(b)
}

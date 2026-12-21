//! Whether the cast's best fit agrees with the reader for a type: the
//! check that was once a third rule of [`super::check`], which now only
//! tells the tests whether the ordinary cast is an oracle for a type.
//!
//! The cast's best fit (see `ComplexCaster::to_union` and cast.md) could
//! put a value that fits one member of a union in another (or make it an
//! error), so the reader's value wouldn't be the cast's.  The check is
//! conservative: it fails a union in which the cast's structural match
//! (`match_type`) could see a second member, though the cast's score might
//! still pick the right one.

use superdb_vector::bitvec::Bits;
use superdb_vector::{Bool, Float, Int};

use super::*;
use crate::typedjson::plan::KIND_TYPES;

/// Ok if the cast takes each value that fits `T` (whose plans are
/// `plans`, an accepted type) to the value the reader makes of it, or else
/// why it may not.
pub(in crate::typedjson) fn cast_agrees(rctx: &Context, plans: &Plans) -> Result<(), Rejection> {
    let t = plans.get(0).typ();
    let mut a = Analysis {
        plans,
        rctx,
        bases: HashMap::new(),
        ov: HashMap::new(),
        fl: HashMap::new(),
        grew: false,
    };
    for p in &plans.plans {
        let Plan::Union { typ, members, .. } = p else {
            continue;
        };
        let TypeView::Union(types) = view(typ.under()) else {
            unreachable!()
        };
        let types = types.to_vec();
        if singleton_nullish(&types) {
            // The cast casts a value to the one type that isn't null.
            continue;
        }
        a.check_scalars(t, typ, members, &types)?;
        a.check_containers(t, typ, members, &types)?;
    }
    Ok(())
}

impl Analysis<'_> {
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

/// True if a union of `types` is one type and null or missing, which the
/// cast casts a value to without a best fit.
fn singleton_nullish(types: &[Type]) -> bool {
    types.len() == 2
        && types
            .iter()
            .any(|t| *t == Type::NULL || *t == Type::MISSING)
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

impl<'a> Fields<'a> {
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

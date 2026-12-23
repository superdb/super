//! Applying a function to vectors, ripping dynamic vectors into their
//! vectors of one type and stitching the results back together.
//!
//! Go source: `vector/apply.go`.

use std::sync::Arc;

use crate::types::Type;
use crate::{
    Any, Dynamic, Missing, OptionVec, Union, defuse_any, fused, is_super_all, pick,
    push_view_or_const, under,
};

/// Options for [`apply`] (Go's `ApplyOpt`), which may be or'd together.
pub type ApplyOpt = u32;

/// No options.
pub const APPLY_NONE: ApplyOpt = 0;
/// Rip union vectors into dynamics.  (Go's values come from `1 << iota`
/// on the second line of the const block, so they start at 2.)
pub const APPLY_RIP_UNIONS: ApplyOpt = 1 << 1;
/// Rip super vectors into their fused values (or defuse `super(all)`).
pub const APPLY_RIP_SUPERS: ApplyOpt = 1 << 2;
/// Rip options with both somes and nones into pure some and none options.
pub const APPLY_RIP_OPTIONS: ApplyOpt = 1 << 3;
/// Rip the missing values out of unions with missing.
pub const APPLY_DEFUSE_MISSINGS: ApplyOpt = 1 << 4;

/// A vector that [`apply`] passes to its function without ripping (Go's
/// `NoRip`, which embeds the vector).
#[derive(Clone)]
pub struct NoRip {
    /// The vector.
    pub any: Any,
}

/// Go's `Apply`: applies `eval` to `vecs`.  If any element of `vecs` is a
/// [`Dynamic`], `apply` rips `vecs` accordingly, applies `eval` to the
/// ripped vectors, and stitches the results together into a `Dynamic`.  A
/// [`NoRip`] element isn't ripped but is unwrapped before `eval` sees it.
/// `eval` may return `None` (Go's nil) to drop its slots, as may `apply`.
pub fn apply<F>(opt: ApplyOpt, eval: &mut F, vecs: Vec<Any>) -> Option<Any>
where
    F: FnMut(&[Any]) -> Option<Any>,
{
    apply_ripping(opt, &rip_fused, eval, vecs)
}

/// Go's ripping of a super vector by `Apply`: its fused values (or the
/// values of `super(all)`, defused).
pub fn rip_fused(vec: &Any) -> Any {
    if vec.kind() != crate::Kind::Super {
        return vec.clone();
    }
    // Push a view or constant so a super(all) under it is recognized.
    let pushed = push_view_or_const(vec);
    match &pushed {
        Any::Super(s) if is_super_all(&pushed) => defuse_any(s),
        _ => fused(&pushed),
    }
}

/// [`apply`] where [`APPLY_RIP_SUPERS`] rips with `rip_super` rather
/// than [`rip_fused`], at any depth of ripping: `rip_super` is given each
/// vector but a [`NoRip`] and returns it ripped (or as it is).
pub fn apply_ripping<F>(
    opt: ApplyOpt,
    rip_super: &dyn Fn(&Any) -> Any,
    eval: &mut F,
    mut vecs: Vec<Any>,
) -> Option<Any>
where
    F: FnMut(&[Any]) -> Option<Any>,
{
    // Fast path: vectors that no option changes (flat values of one
    // type, or a constant, view or dictionary of them) go to eval as they
    // are.  It saves a clone and a few passes per vector, which matter
    // when a subquery's body runs on one row's values at a time.
    if vecs.iter().all(plain) {
        return eval(&vecs);
    }
    if opt & APPLY_RIP_SUPERS != 0 {
        for vec in vecs.iter_mut() {
            if !matches!(vec, Any::NoRip(_)) {
                *vec = rip_super(vec);
            }
        }
    }
    if opt & APPLY_RIP_OPTIONS != 0 {
        // Rip options with both somes and nones into pure some and none
        // options so eval needn't handle a dynamic inside an option.  The
        // stitching is all done here.
        for vec in vecs.iter_mut() {
            if let Any::Option(o) = under(vec) {
                *vec = rip_option(o);
            }
        }
    }
    if opt & APPLY_RIP_UNIONS != 0 {
        for vec in vecs.iter_mut() {
            if let Any::Union(u) = under(vec) {
                *vec = Any::Dynamic(u.dynamic().clone());
            }
        }
    }
    if opt & APPLY_DEFUSE_MISSINGS != 0 {
        for vec in vecs.iter_mut() {
            if !matches!(vec, Any::NoRip(_))
                && let Any::Union(u) = fused(vec)
            {
                *vec = defuse_missing(vec, &u);
            }
        }
    }
    let mut need_apply = false;
    for vec in vecs.iter_mut() {
        if let Any::Dynamic(d) = vec
            && !d.tags.is_empty()
            && homogenous(&d.tags)
        {
            // All slots of d come from one vector, so replace d with it and
            // apply again in case it needs to be unwrapped.
            *vec = d.values[d.tags[0] as usize].clone();
            need_apply = true;
        }
    }
    if need_apply && opt != 0 {
        return apply_ripping(opt, rip_super, eval, vecs);
    }
    let Some(d) = vecs.iter().find_map(|v| v.as_dynamic()).cloned() else {
        for vec in vecs.iter_mut() {
            if let Any::NoRip(r) = vec {
                *vec = r.any.clone();
            }
        }
        return eval(&vecs);
    };
    let mut results: Vec<Option<Any>> = vec![None; d.values.len()];
    rip(&vecs, &d, |i, ripped| {
        results[i] = apply_ripping(opt, rip_super, eval, ripped);
    });
    // stitch removes the Nones and replaces Dynamics with their values.
    let out = stitch(&d.tags, results);
    if let Any::Dynamic(od) = &out
        && od.values.len() == d.values.len()
        && same_tags(&od.tags, &d.tags)
    {
        // The tag maps depend only on the tags, so share any that d has
        // already computed.
        od.share_tag_maps(&d);
    }
    Some(out)
}

/// Returns true if `apply` leaves `vec` as it is whatever its options:
/// flat values of one type that is neither a union, an option, a super
/// nor an error, a record none of whose fields is a super vector, or a
/// constant, view or dictionary of one of those.
fn plain(vec: &Any) -> bool {
    match vec {
        Any::Int(_)
        | Any::Uint(_)
        | Any::Float(_)
        | Any::Bool(_)
        | Any::Bytes(_)
        | Any::String(_)
        | Any::Null(_) => true,
        Any::Record(r) => r
            .fields
            .iter()
            .all(|f| !matches!(view_under(f), Any::Super(_))),
        Any::Const(c) => plain(&c.any),
        Any::View(v) => plain(&v.any),
        Any::Dict(d) => plain(&d.any),
        _ => false,
    }
}

/// The vector under any views (superdefuse's `under_view`).
fn view_under(mut vec: &Any) -> &Any {
    while let Any::View(v) = vec {
        vec = &v.any;
    }
    vec
}

/// Returns true if `a` and `b` hold the same tags.
fn same_tags(a: &[u32], b: &[u32]) -> bool {
    a.len() == b.len() && (a.is_empty() || std::ptr::eq(a.as_ptr(), b.as_ptr()) || a == b)
}

/// Returns true if `vec` can be ripped along `d`'s tags without `d`'s
/// reverse tag map, either because `vec` is a Dynamic whose slots line up
/// with `d`'s or because picking from `vec` depends only on the number of
/// slots picked.
fn zippable(vec: &Any, d: &Arc<Dynamic>) -> bool {
    // Recursive through wrappers, which may nest deeply.
    crate::stack::grow(|| zippable_here(vec, d))
}

fn zippable_here(vec: &Any, d: &Arc<Dynamic>) -> bool {
    match vec {
        Any::Dynamic(v) => {
            Arc::ptr_eq(v, d) || v.values.len() == d.values.len() && same_tags(&v.tags, &d.tags)
        }
        Any::Error(e) => zippable(&e.vals, d),
        Any::Named(n) => zippable(&n.any, d),
        Any::Option(o) => !matches!(o.any, Any::Dynamic(_)) && zippable(&o.any, d),
        Any::Const(_) | Any::Missing(_) | Any::Null(_) | Any::None(_) | Any::TypeOnly(_) => true,
        _ => false,
    }
}

/// Returns the part of `vec` that lines up with `d.values[i]`.  `vec` must
/// be zippable with `d`.
fn zip(vec: &Any, d: &Dynamic, i: usize) -> Any {
    // Recursive through wrappers, which may nest deeply.
    crate::stack::grow(|| zip_here(vec, d, i))
}

fn zip_here(vec: &Any, d: &Dynamic, i: usize) -> Any {
    let n = d.values[i].len();
    match vec {
        Any::Dynamic(v) => v.values[i].clone(),
        Any::Const(c) => crate::Const::new(c.any.clone(), n).into(),
        Any::Missing(_) => Missing::new(n).into(),
        Any::Null(_) => crate::Null::new(n).into(),
        Any::None(_) => crate::NoneVec::new(n).into(),
        Any::TypeOnly(t) => crate::TypeOnly::new(t.typ.clone(), n).into(),
        Any::Error(e) => crate::Error::new(e.typ.clone(), zip(&e.vals, d, i)).into(),
        Any::Named(nv) => crate::Named::new(nv.typ.clone(), zip(&nv.any, d, i)).into(),
        Any::Option(o) => OptionVec::new_some(o.typ.clone(), zip(&o.any, d, i)).into(),
        _ => panic!("zip: {}", crate::format(vec)),
    }
}

fn homogenous(s: &[u32]) -> bool {
    s[1..].iter().all(|&v| v == s[0])
}

/// Rips `vecs` along `d`'s tags, calling `f` with the index of each
/// nonempty vector of `d` and the parts of `vecs` that line up with it.
fn rip(vecs: &[Any], d: &Arc<Dynamic>, mut f: impl FnMut(usize, Vec<Any>)) {
    let zips: Vec<bool> = vecs.iter().map(|v| zippable(v, d)).collect();
    if zips.iter().all(|&z| z) {
        for (i, v) in d.values.iter().enumerate() {
            if v.is_empty() {
                continue;
            }
            f(i, vecs.iter().map(|vec| zip(vec, d, i)).collect());
        }
        return;
    }
    for (i, rev) in d.reverse_tag_map().iter().enumerate() {
        if rev.is_empty() {
            continue;
        }
        let ripped = vecs
            .iter()
            .zip(&zips)
            .map(|(vec, &z)| {
                if matches!(vec, Any::Dynamic(_)) && z {
                    zip(vec, d, i)
                } else {
                    pick(vec, rev)
                }
            })
            .collect();
        f(i, ripped);
    }
}

/// Go's `stitch`: a [`Dynamic`] of `tags` and `vecs` with `None` entries
/// removed and Dynamic entries replaced by their vectors (i.e., it flattens
/// one level of Dynamic).
pub(crate) fn stitch(tags: &[u32], vecs: Vec<Option<Any>>) -> Any {
    let need_stitch = vecs
        .iter()
        .any(|v| matches!(v, None | Some(Any::Dynamic(_))));
    if !need_stitch {
        return Dynamic::new(
            tags.to_vec(),
            vecs.into_iter().map(Option::unwrap).collect(),
        )
        .into();
    }
    let mut new_vecs = Vec::new();
    // The tags of nested Dynamics (empty for other vectors) and the
    // position in each.
    let mut nested: Vec<(&[u32], usize)> = vec![(&[], 0); vecs.len()];
    // tag + shifts[tag] translates tag to new_vecs.  The shifts wrap as
    // Go's uint32s do.
    let mut shifts = vec![0u32; vecs.len()];
    let mut last_shift = 0u32;
    for (i, vec) in vecs.iter().enumerate() {
        shifts[i] = last_shift;
        match vec {
            None => last_shift = last_shift.wrapping_sub(1),
            Some(Any::Dynamic(d)) => {
                new_vecs.extend(d.values.iter().cloned());
                nested[i] = (&d.tags, 0);
                last_shift = last_shift
                    .wrapping_add(d.values.len() as u32)
                    .wrapping_sub(1);
            }
            Some(v) => new_vecs.push(v.clone()),
        }
    }
    let new_tags = tags
        .iter()
        .map(|&t| {
            let mut new_tag = t.wrapping_add(shifts[t as usize]);
            let (nt, pos) = &mut nested[t as usize];
            if *pos < nt.len() {
                new_tag = new_tag.wrapping_add(nt[*pos]);
                *pos += 1;
            }
            new_tag
        })
        .collect();
    Dynamic::new(new_tags, new_vecs).into()
}

/// Go's `Stitch`: flattens one level of nested Dynamic in a Dynamic (or a
/// view of one).
pub fn stitch_vec(vec: &Any) -> Any {
    match vec {
        Any::Dynamic(d) => stitch(&d.tags, d.values.iter().cloned().map(Some).collect()),
        Any::View(v) => crate::View::new(stitch_vec(&v.any), v.index.clone()).into(),
        _ => vec.clone(),
    }
}

/// Go's `AddNoRip`: wraps `vec` (or each vector of a Dynamic) in a
/// [`NoRip`].
pub fn add_no_rip(vec: Option<&Any>) -> Option<Any> {
    let vec = vec?;
    if let Any::Dynamic(d) = vec {
        let vals = d
            .values
            .iter()
            .map(|v| add_no_rip(Some(v)).unwrap())
            .collect();
        return Some(Dynamic::new(d.tags.clone(), vals).into());
    }
    Some(NoRip { any: vec.clone() }.into())
}

/// Converts an option with both somes and nones into a Dynamic of a pure
/// some option and a pure none option, or returns a pure option.
fn rip_option(o: &Arc<OptionVec>) -> Any {
    if let Any::Dynamic(d) = &o.any {
        let some = OptionVec::new_some(
            o.typ.clone(),
            d.values[crate::types::OPTION_SOME_TAG as usize].clone(),
        );
        let none = OptionVec::new_none(
            o.typ.clone(),
            d.values[crate::types::OPTION_NONE_TAG as usize].len(),
        );
        return Dynamic::new(d.tags.clone(), vec![some.into(), none.into()]).into();
    }
    Any::Option(o.clone())
}

fn defuse_missing(vec: &Any, union: &Union) -> Any {
    let Some(missing_tag) = find_missing(union.values()) else {
        return vec.clone();
    };
    let utags = union.tags();
    let nmiss = union.values()[missing_tag].len();
    let mut index = Vec::with_capacity(utags.len() - nmiss as usize);
    let mut tags = vec![0u32; utags.len()];
    for (k, &tag) in utags.iter().enumerate() {
        if tag as usize != missing_tag {
            index.push(k as u32);
        } else {
            tags[k] = 1;
        }
    }
    let vals = pick(vec, &index);
    let missings = Missing::new(vec.len() - index.len() as u32);
    Dynamic::new(tags, vec![vals, missings.into()]).into()
}

fn find_missing(vecs: &[Any]) -> Option<usize> {
    for (k, vec) in vecs.iter().enumerate() {
        if vec.typ() == Type::MISSING {
            if !vec.is_empty() {
                return Some(k);
            }
            break;
        }
    }
    None
}

impl Drop for NoRip {
    /// Drops a deeply nested vector without overflowing the stack.
    fn drop(&mut self) {
        crate::stack::drop_parts(|| std::mem::replace(&mut self.any, crate::stack::placeholder()));
    }
}

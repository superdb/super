//! Aggregate functions (Go's `runtime/expr/agg`).
//!
//! | Module         | Go source                                         |
//! |----------------|---------------------------------------------------|
//! | this module    | `agg.go`, `group.go`, and `AggFunc` in `runtime/expr/aggregator.go` |
//! | [`any`]        | `any.go`                                          |
//! | [`avg`]        | `avg.go`                                          |
//! | [`collect`]    | `collect.go` (`collect`, `array_agg`)             |
//! | [`collectmap`] | `collectmap.go`, `runtime/sam/expr/agg/collectmap.go` |
//! | [`count`]      | `count.go`                                        |
//! | [`dcount`]     | `dcount.go`                                       |
//! | [`distinct`]   | `distinct.go`                                     |
//! | [`fuse`]       | `fuse.go` (`fuse`, `superfuse`)                   |
//! | [`hll`]        | `github.com/axiomhq/hyperloglog` and `github.com/dgryski/go-metro` |
//! | [`logical`]    | `logical.go` (`and`, `or`)                        |
//! | [`minmax`]     | `minmax.go`                                       |
//! | [`quantile`]   | `quantile.go` (`quantile`, `median`)              |
//! | [`slow`]       | `slow.go`, and the parts of `runtime/sam/expr/coerce` it uses |
//! | [`sum`]        | `sum.go`                                          |
//! | [`union`]      | `union.go`, `runtime/sam/expr/agg/union.go`       |
//!
//! Functions that keep each group's state as super-structured values (any,
//! union, collect_map) keep them as (type, body) pairs, as Go does.
//! collect and array_agg build each group's array from its values, giving
//! the values and types Go's vector code does (see [`build_arrays`]).

pub mod any;
pub mod avg;
pub mod collect;
pub mod collectmap;
pub mod count;
pub mod dcount;
pub mod distinct;
pub mod fuse;
pub mod hll;
pub mod logical;
pub mod minmax;
pub mod quantile;
pub mod slow;
pub mod sum;
pub mod union;

use std::borrow::Cow;
use std::sync::Arc;

use superdb::Value;
use superdb_vector::scode::{self, Builder};
use superdb_vector::types::{Primitive, Type, TypeView, view};
use superdb_vector::{
    Any, Array, DynamicValueBuilder, NoneVec, Null, combine, pick, push_view_or_const, under,
    value_at,
};

use crate::context::Context;
use crate::error::{Error, Result};
use crate::expr::coerce::{is_float, is_signed, is_unsigned};

/// An aggregation over a set of groups, holding the state of every group
/// (Go's `AggFunc`, with `ScalarAggFunc`'s `ConsumeAll`).  Groups are
/// identified by dense IDs starting at zero.
pub trait AggFunc: Send {
    /// Grows the number of groups to `n`.  New groups start in the
    /// initial state.
    fn resize(&mut self, n: u32);
    /// Folds each slot of `vec` into the group given by the corresponding
    /// element of `groups`.
    fn consume(&mut self, groups: &[u32], vec: &Any);
    /// Like [`AggFunc::consume`] but for partial results as produced by
    /// [`AggFunc::result_as_partial`].  (Go panics on a malformed
    /// partial; this returns an error.)
    fn consume_as_partial(&mut self, groups: &[u32], vec: &Any) -> Result<()>;
    /// Returns a vector with the result of each group, in group order.
    fn result(&mut self, rctx: &Context) -> Any;
    /// Like [`AggFunc::result`] but returns partial results.
    fn result_as_partial(&mut self, rctx: &Context) -> Any;
    /// Go's `ScalarAggFunc.ConsumeAll`: like `consume` with every slot of
    /// non-empty `vec` in group 0.  Returns false if the function doesn't
    /// implement it, so the caller consumes with groups of zeros.
    fn consume_all(&mut self, _vec: &Any) -> bool {
        false
    }
    /// Go's `NoRip`: whether the function wants union and super vectors
    /// intact rather than ripped.
    fn no_rip(&self) -> bool {
        false
    }
    /// Whether the function's result depends on the order of its values
    /// (collect, array_agg and collect_map), so the aggregate gives it
    /// its values in input order.  Go gives every function a batch's
    /// values grouped by the types of the keys and arguments, which is
    /// fine for the rest, whose results don't depend on order or whose
    /// order is undefined (port/DIVERGENCES.md, "aggregate: collect out
    /// of order within a batch").
    fn order_sensitive(&self) -> bool {
        false
    }
    /// Whether the aggregate drops the values a filter clause drops
    /// before giving the function its values, rather than giving it a
    /// none for each (any and fuse, which would otherwise take a none
    /// for a value: port/DIVERGENCES.md, "aggregate: any with a filter takes a
    /// dropped value's none" and "aggregate: fuse with a filter fuses in
    /// none").  The other
    /// functions skip nones, as Go's do.
    fn skips_filtered(&self) -> bool {
        false
    }
}

/// A boxed aggregate function.
pub type BoxAgg = Box<dyn AggFunc>;

/// Makes the aggregate functions of an aggregation (Go's `AggPattern`).
pub type Pattern = Arc<dyn Fn() -> BoxAgg + Send + Sync>;

/// Go's `NumParams`: the number of constant parameters that follow the
/// argument of aggregate function `op`, as q does in quantile(x, q).
pub fn num_params(op: &str) -> usize {
    if op == "quantile" { 1 } else { 0 }
}

/// Go's `CheckParams`.
pub fn check_params(op: &str, params: &[Value]) -> Result<()> {
    let n = num_params(op);
    if params.len() < n {
        return Err(Error::new(format!("{op}: requires {} arguments", n + 1)));
    }
    if params.len() > n {
        return Err(Error::new(format!("{op}: too many arguments")));
    }
    if op == "quantile" {
        quantile::quantile_param(&params[0])?;
    }
    Ok(())
}

/// Go's `NewPattern`: a pattern for aggregate function `op`.  `params`
/// holds the values of its constant parameters (see [`num_params`]).
pub fn new_pattern(
    rctx: &Arc<Context>,
    op: &str,
    distinct: bool,
    hasarg: bool,
    params: &[Value],
) -> Result<Pattern> {
    let mut needarg = true;
    let r = rctx.clone();
    let pattern: Pattern = match op {
        "count" => {
            needarg = false;
            Arc::new(|| Box::new(count::Count::default()))
        }
        "any" => Arc::new(|| Box::new(any::AnyAgg::default())),
        "avg" => Arc::new(|| Box::new(avg::Avg::default())),
        "median" => Arc::new(|| Box::new(quantile::Quantile::new(0.5))),
        "quantile" => {
            check_params(op, params)?;
            let q = quantile::quantile_param(&params[0])?;
            Arc::new(move || Box::new(quantile::Quantile::new(q)))
        }
        "array_agg" => Arc::new(move || Box::new(collect::Collect::new(&r, true))),
        "fuse" => Arc::new(move || Box::new(fuse::Fuse::new(&r, false))),
        "dcount" => Arc::new(|| Box::new(dcount::DCount::default())),
        "superfuse" => Arc::new(move || Box::new(fuse::Fuse::new(&r, true))),
        "sum" => Arc::new(|| Box::new(sum::Sum::default())),
        "min" => Arc::new(|| Box::new(minmax::MinMax::new(-1))),
        "max" => Arc::new(|| Box::new(minmax::MinMax::new(1))),
        "union" => Arc::new(|| Box::new(union::UnionAgg::default())),
        "collect" => Arc::new(move || Box::new(collect::Collect::new(&r, false))),
        "collect_map" => Arc::new(move || Box::new(collectmap::CollectMap::new(&r))),
        "and" => Arc::new(|| Box::new(logical::Logical::new(true))),
        "or" => Arc::new(|| Box::new(logical::Logical::new(false))),
        _ => {
            return Err(Error::new(format!("unknown aggregation function: {op}")));
        }
    };
    check_params(op, params)?;
    if needarg && !hasarg {
        return Err(Error::new(format!("{op}: argument required")));
    }
    if distinct && matches!(op, "array_agg" | "avg" | "collect" | "count" | "sum") {
        // Distinct affects only these functions.
        let r = rctx.clone();
        return Ok(Arc::new(move || {
            Box::new(distinct::Distinct::new(&r, pattern()))
        }));
    }
    Ok(pattern)
}

/// Go's `pick` in `agg.go`: the elements of `s` at `index`.
pub(crate) fn pick_slice<E: Clone>(s: &[E], index: &[u32]) -> Vec<E> {
    index.iter().map(|&k| s[k as usize].clone()).collect()
}

/// Go's `extend`: `s` extended with default values to length `n`.
pub(crate) fn extend<E: Default + Clone>(s: &mut Vec<E>, n: u32) {
    if (s.len() as u32) < n {
        s.resize(n as usize, E::default());
    }
}

/// Go's `combineNulls`: `out`, a vector of the groups not in `nulls`,
/// with nulls at the slots in `nulls`, for `size` groups in all.
pub(crate) fn combine_nulls(out: Any, nulls: &[u32], size: u32) -> Any {
    if out.len() == size {
        return out;
    }
    let null: Any = Null::new(nulls.len() as u32).into();
    if null.len() == size {
        return null;
    }
    combine(&out, nulls, null)
}

/// Go's `numericStateType`: the state type for numeric type `typ`:
/// int64, uint64, or float64 for plain numbers, and `typ` itself for
/// duration and time.
pub(crate) fn numeric_state_type(typ: &Type) -> Option<Type> {
    let id = typ.id();
    if id == Primitive::Duration.id() || id == Primitive::Timestamp.id() {
        Some(typ.clone())
    } else if is_float(id) {
        Some(Type::FLOAT64)
    } else if is_signed(id) {
        Some(Type::INT64)
    } else if is_unsigned(id) {
        Some(Type::UINT64)
    } else {
        None
    }
}

/// The values of a flat numeric vector.
#[derive(Clone, Copy)]
pub(crate) enum Nums<'a> {
    I(&'a [i64]),
    U(&'a [u64]),
    F(&'a [f64]),
}

impl Nums<'_> {
    fn of(vec: &Any) -> Option<Nums<'_>> {
        match under(vec) {
            Any::Int(v) => Some(Nums::I(&v.values)),
            Any::Uint(v) => Some(Nums::U(&v.values)),
            Any::Float(v) => Some(Nums::F(&v.values)),
            _ => None,
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Nums::I(v) => v.len(),
            Nums::U(v) => v.len(),
            Nums::F(v) => v.len(),
        }
    }

    pub(crate) fn f64(&self, i: usize) -> f64 {
        match self {
            Nums::I(v) => v[i] as f64,
            Nums::U(v) => v[i] as f64,
            Nums::F(v) => v[i],
        }
    }
}

/// Go's `flatten` for numeric vectors: the flat vector's values under
/// `vec` and an index mapping each slot of `vec` to one of them, or
/// `None` when the mapping is the identity.  Returns `None` if `vec`
/// isn't numeric (where Go panics).
pub(crate) fn flatten_nums(vec: &Any) -> Option<(Nums<'_>, Option<Cow<'_, [u32]>>)> {
    let vec = under(vec);
    let (nums, index) = match vec {
        Any::View(v) => (Nums::of(&v.any)?, Some(Cow::Borrowed(&v.index[..]))),
        Any::Dict(d) => (
            Nums::of(&d.any)?,
            Some(Cow::Owned(d.index.iter().map(|&i| u32::from(i)).collect())),
        ),
        Any::Const(c) => (
            Nums::of(&c.any)?,
            Some(Cow::Owned(vec![0; vec.len() as usize])),
        ),
        _ => (Nums::of(vec)?, None),
    };
    // Guard against an index past the values.
    let n = nums.len();
    if let Some(index) = &index {
        if index.iter().any(|&i| i as usize >= n) {
            return None;
        }
    } else if (vec.len() as usize) > n {
        return None;
    }
    Some((nums, index))
}

/// The value of each slot of numeric `vec` as a float64 (Go's
/// `cast.To(nil, vec, super.TypeFloat64)` followed by reading each slot).
pub(crate) fn float64s(vec: &Any) -> Option<Vec<f64>> {
    let (nums, index) = flatten_nums(vec)?;
    Some(match index {
        Some(index) => index.iter().map(|&i| nums.f64(i as usize)).collect(),
        None => (0..vec.len() as usize).map(|i| nums.f64(i)).collect(),
    })
}

/// Go's `expandContainer`: the element values of a container (array or
/// set) vector along with the group of each element, given the group of
/// each container.
pub(crate) fn expand_container(groups: &[u32], vec: &Any) -> Result<(Vec<u32>, Any)> {
    let pushed = push_view_or_const(under(vec));
    let (offsets, values) = match &pushed {
        Any::Array(a) => (&a.offsets, &a.values),
        Any::Set(s) => (&s.offsets, &s.values),
        _ => return Err(Error::new("aggregation partial: not a container")),
    };
    if offsets.len() != groups.len() + 1 {
        return Err(Error::new("aggregation partial: bad container"));
    }
    let n = offsets[offsets.len() - 1].saturating_sub(offsets[0]) as usize;
    let mut elem_groups = Vec::with_capacity(n);
    let mut index = Vec::with_capacity(n);
    for (i, &g) in groups.iter().enumerate() {
        for k in offsets[i]..offsets[i + 1] {
            elem_groups.push(g);
            index.push(k);
        }
    }
    if index.iter().any(|&k| k >= values.len()) {
        return Err(Error::new("aggregation partial: bad container"));
    }
    let values = if index.len() as u32 != values.len() || index.first().is_some_and(|&k| k != 0) {
        pick(values, &index)
    } else {
        values.clone()
    };
    Ok((elem_groups, values))
}

/// A super-structured value as a type and body (Go's `super.Value`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TypedBytes {
    pub typ: Type,
    pub body: Vec<u8>,
}

impl TypedBytes {
    /// The value at `slot` of `vec`.
    pub(crate) fn at(b: &mut Builder, vec: &Any, slot: u32) -> TypedBytes {
        let (typ, body) = value_at(b, vec, slot);
        TypedBytes {
            typ,
            body: body.to_vec(),
        }
    }

    /// Go's `Value.Under`: the value under named, ref, union and super
    /// types.  Returns `None` if a super value can't be decoded.
    pub(crate) fn under(&self) -> Option<TypedBytes> {
        let mut typ = self.typ.clone();
        let mut body = Cow::Borrowed(&self.body[..]);
        loop {
            match view(typ.under()) {
                TypeView::Union(types) => {
                    let (tag, inner) = scode::untag(&body);
                    let t = types.get(tag)?.clone();
                    let inner = inner.to_vec();
                    typ = t;
                    body = Cow::Owned(inner);
                }
                TypeView::Super(_) => {
                    // Decode it to find its actual value.
                    let v = superdb_vector::types::decode_value(&typ, &body).ok()?;
                    let Value::Super(_, val, actual) = &v else {
                        return None;
                    };
                    let body2 = superdb_vector::types::encode_value(val);
                    typ = actual.clone();
                    body = Cow::Owned(body2);
                }
                _ => {
                    return Some(TypedBytes {
                        typ: typ.under().clone(),
                        body: body.into_owned(),
                    });
                }
            }
        }
    }

    /// Go's `DeunionIntoNameds`.
    pub(crate) fn deunion_into_nameds(mut self) -> TypedBytes {
        loop {
            let t = match &self.typ {
                Type::Named(n) => n.inner().clone(),
                t => t.clone(),
            };
            let TypeView::Union(types) = view(&t) else {
                return self;
            };
            let (tag, inner) = scode::untag(&self.body);
            let Some(member) = types.get(tag) else {
                return self;
            };
            self = TypedBytes {
                typ: member.clone(),
                body: inner.to_vec(),
            };
        }
    }

    /// Go's `Deunion`: the member value of a value of an (unnamed) union
    /// type.
    pub(crate) fn deunion(&self) -> TypedBytes {
        if let TypeView::Union(types) = view(&self.typ) {
            let (tag, inner) = scode::untag(&self.body);
            if let Some(member) = types.get(tag) {
                return TypedBytes {
                    typ: member.clone(),
                    body: inner.to_vec(),
                };
            }
        }
        self.clone()
    }
}

/// Builds a vector of `vals` (Go's `DynamicValueBuilder` over a list of
/// values).
pub(crate) fn build_values(rctx: &Context, vals: &[TypedBytes]) -> Any {
    if vals.is_empty() {
        return Null::new(0).into();
    }
    let mut b = DynamicValueBuilder::new();
    for v in vals {
        b.write(&v.typ, &v.body);
    }
    b.build(&rctx.sctx)
}

/// Go's `buildArrays`: an array vector of length `n` whose slot g holds,
/// in order, the values of `vals` whose group is g.  The element type of
/// each group's array is the type of its values (a union when they are
/// mixed).  Groups with no values get an empty array or, if
/// `null_if_empty`, a null.
///
/// Go builds the arrays with vectors: it sorts the values by group into
/// one vector of all the values and splits each group's values by type.
/// If all the values have one type, that's every array's element type,
/// even when it's a union.  Otherwise, the vector is a Dynamic, whose
/// anonymous union values Go flattens into their members' values (as in
/// an array literal) before splitting, so each array's element type is
/// the union of its values' flattened types.  This does the same value
/// by value.
pub(crate) fn build_arrays(
    rctx: &Context,
    n: u32,
    groups: &[u32],
    vals: &[TypedBytes],
    null_if_empty: bool,
) -> Any {
    let sctx = &rctx.sctx;
    let mut by_group: Vec<Vec<&TypedBytes>> = vec![Vec::new(); n as usize];
    for (g, v) in groups.iter().zip(vals) {
        if let Some(list) = by_group.get_mut(*g as usize) {
            list.push(v);
        }
    }
    let one_type = vals
        .first()
        .is_some_and(|v0| vals.iter().all(|v| v.typ == v0.typ));
    let mut out = DynamicValueBuilder::new();
    let mut empties: Vec<u32> = Vec::new();
    let mut arrays: Vec<(Type, Vec<u8>)> = Vec::with_capacity(n as usize);
    for (g, list) in by_group.iter().enumerate() {
        if list.is_empty() {
            empties.push(g as u32);
            continue;
        }
        let elems: Vec<TypedBytes> = if one_type {
            list.iter().map(|v| (*v).clone()).collect()
        } else {
            list.iter().map(|v| flatten_union_value(v)).collect()
        };
        let mut types: Vec<Type> = Vec::new();
        for e in &elems {
            if !types.contains(&e.typ) {
                types.push(e.typ.clone());
            }
        }
        let mut body = Vec::new();
        let elem_type = if types.len() == 1 {
            for e in &elems {
                scode::append(&mut body, &e.body);
            }
            types.pop().unwrap()
        } else {
            let union = sctx.must_lookup_type_union(&types);
            for e in &elems {
                let tag = union.union_tag(&e.typ).unwrap_or(0);
                let mut b = Builder::new();
                scode::begin_union(&mut b, tag);
                b.append(&e.body);
                b.end_container();
                body.extend_from_slice(b.bytes());
            }
            union
        };
        arrays.push((sctx.lookup_type_array(&elem_type), body));
    }
    if empties.len() as u32 == n {
        return empty_arrays(rctx, n, null_if_empty);
    }
    for (typ, body) in &arrays {
        out.write(typ, body);
    }
    let out = out.build(sctx);
    if empties.is_empty() {
        return out;
    }
    combine(
        &out,
        &empties,
        empty_arrays(rctx, empties.len() as u32, null_if_empty),
    )
}

/// `n` empty arrays of none or, if `null`, nulls.
fn empty_arrays(rctx: &Context, n: u32, null: bool) -> Any {
    if null {
        return Null::new(n).into();
    }
    let atyp = rctx.sctx.lookup_type_array(&Type::NONE);
    Array::new(atyp, vec![0; n as usize + 1], NoneVec::new(0).into()).into()
}

/// Go's `FlattenUnions` for one value: the member value of a value of an
/// anonymous union type, recursively.
fn flatten_union_value(v: &TypedBytes) -> TypedBytes {
    let mut v = v.clone();
    while let TypeView::Union(_) = view(&v.typ) {
        let d = v.deunion();
        if d.typ == v.typ {
            break;
        }
        v = d;
    }
    v
}

/// Go's `compareNaNLast`: like `partial_cmp` but orders NaN after all
/// other values (as Postgres and DuckDB do), so max returns NaN and min
/// ignores it.  Returns -1, 0, or 1.
pub(crate) fn compare_nan_last_f64(a: f64, b: f64) -> i32 {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => 0,
        (true, false) => 1,
        (false, true) => -1,
        _ => {
            if a < b {
                -1
            } else if a > b {
                1
            } else {
                0
            }
        }
    }
}

/// A number type of an aggregate's state (Go's `numeric` constraint), with
/// Go's arithmetic: integers wrap on overflow.
pub(crate) trait Num: Copy + Default + PartialOrd + Send + 'static {
    fn from_i64(v: i64) -> Self;
    fn from_u64(v: u64) -> Self;
    fn from_f64(v: f64) -> Self;
    fn add(self, o: Self) -> Self;
    fn mul(self, o: Self) -> Self;
    fn is_nan(self) -> bool;
    /// The values of `nums` if they are of this type.
    fn values<'a>(nums: &Nums<'a>) -> Option<&'a [Self]>;
    fn to_vec(typ: Type, vals: Vec<Self>) -> Any;
}

impl Num for i64 {
    fn from_i64(v: i64) -> i64 {
        v
    }
    fn from_u64(v: u64) -> i64 {
        v as i64
    }
    fn from_f64(v: f64) -> i64 {
        v as i64
    }
    fn add(self, o: i64) -> i64 {
        self.wrapping_add(o)
    }
    fn mul(self, o: i64) -> i64 {
        self.wrapping_mul(o)
    }
    fn is_nan(self) -> bool {
        false
    }
    fn values<'a>(nums: &Nums<'a>) -> Option<&'a [i64]> {
        match nums {
            Nums::I(v) => Some(v),
            _ => None,
        }
    }
    fn to_vec(typ: Type, vals: Vec<i64>) -> Any {
        superdb_vector::Int::new(typ, vals).into()
    }
}

impl Num for u64 {
    fn from_i64(v: i64) -> u64 {
        v as u64
    }
    fn from_u64(v: u64) -> u64 {
        v
    }
    fn from_f64(v: f64) -> u64 {
        v as u64
    }
    fn add(self, o: u64) -> u64 {
        self.wrapping_add(o)
    }
    fn mul(self, o: u64) -> u64 {
        self.wrapping_mul(o)
    }
    fn is_nan(self) -> bool {
        false
    }
    fn values<'a>(nums: &Nums<'a>) -> Option<&'a [u64]> {
        match nums {
            Nums::U(v) => Some(v),
            _ => None,
        }
    }
    fn to_vec(typ: Type, vals: Vec<u64>) -> Any {
        superdb_vector::Uint::new(typ, vals).into()
    }
}

impl Num for f64 {
    fn from_i64(v: i64) -> f64 {
        v as f64
    }
    fn from_u64(v: u64) -> f64 {
        v as f64
    }
    fn from_f64(v: f64) -> f64 {
        v
    }
    fn add(self, o: f64) -> f64 {
        self + o
    }
    fn mul(self, o: f64) -> f64 {
        self * o
    }
    fn is_nan(self) -> bool {
        f64::is_nan(self)
    }
    fn values<'a>(nums: &Nums<'a>) -> Option<&'a [f64]> {
        match nums {
            Nums::F(v) => Some(v),
            _ => None,
        }
    }
    fn to_vec(typ: Type, vals: Vec<f64>) -> Any {
        superdb_vector::Float::new(typ, vals).into()
    }
}

impl Nums<'_> {
    /// The value at `i` converted to `S` (Go's `S(vals[i])`).
    pub(crate) fn get<S: Num>(&self, i: usize) -> S {
        match self {
            Nums::I(v) => S::from_i64(v[i]),
            Nums::U(v) => S::from_u64(v[i]),
            Nums::F(v) => S::from_f64(v[i]),
        }
    }
}

/// Go's `sumVec`: `sum` plus the sum of the values of numeric `vec`,
/// converted to `S`.  Returns `None` if `vec` isn't numeric.  As in Go,
/// a constant adds its value times its length and a dict each of its
/// values times its count, so a float result can differ in its last bits
/// from adding slot by slot.
pub(crate) fn sum_vec<S: Num>(sum: S, vec: &Any) -> Option<S> {
    let vec = under(vec);
    Some(match vec {
        Any::Const(c) => {
            let len = vec.len();
            let nums = Nums::of(&c.any)?;
            let v = if nums.len() == 0 {
                S::default()
            } else {
                sum_of(S::default(), &nums, None, None)
            };
            sum.add(v.mul(S::from_u64(u64::from(len))))
        }
        Any::Dict(d) => {
            let nums = Nums::of(&d.any)?;
            if d.counts.len() > nums.len() {
                return None;
            }
            sum_of(sum, &nums, None, Some(&d.counts))
        }
        Any::View(v) => {
            let nums = Nums::of(&v.any)?;
            if v.index.iter().any(|&i| i as usize >= nums.len()) {
                return None;
            }
            sum_of(sum, &nums, Some(&v.index), None)
        }
        vec => sum_of(sum, &Nums::of(vec)?, None, None),
    })
}

/// Go's `sumOf`.
fn sum_of<S: Num>(mut sum: S, vals: &Nums, index: Option<&[u32]>, counts: Option<&[u32]>) -> S {
    match (index, counts) {
        (Some(index), _) => {
            for &i in index {
                sum = sum.add(vals.get(i as usize));
            }
        }
        (None, Some(counts)) => {
            for (k, &count) in counts.iter().enumerate() {
                // Skip unused values so, e.g., a NaN doesn't add NaN*0.
                if count != 0 {
                    sum = sum.add(vals.get::<S>(k).mul(S::from_u64(u64::from(count))));
                }
            }
        }
        (None, None) => {
            for i in 0..vals.len() {
                sum = sum.add(vals.get(i));
            }
        }
    }
    sum
}

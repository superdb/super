//! The slice operator, `container[from:to]` (Go's `runtime/expr/slice.go`
//! and the helpers it uses from `runtime/sam/expr/slice.go`).
//!
//! It slices arrays, sets, strings (by characters) and bytes.  A negative
//! bound counts from the end, and bounds past either end are clamped.

use std::sync::Arc;

use superdb_vector::types::{Primitive, Type, TypeView, super_inner, view};
use superdb_vector::{
    APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, Array, Bytes, BytesTable, Error as ErrorVec, Kind,
    Set, StringVec, apply_ripping, int_value, pick, push_view_or_const, rip_fused, under,
    unwrap_view_or_const,
};

use super::coerce::is_signed;
use super::compare::bytes_of;
use super::index::array_or_set_contents;
use super::{BoxEval, CATCH_ALL, Evaluator, catch_first, superdefuse};
use crate::context::Context;

/// Go's `sliceExpr`.
pub struct Slice {
    rctx: Arc<Context>,
    container: BoxEval,
    from: Option<BoxEval>,
    to: Option<BoxEval>,
    /// True for SQL's 1-based indexes.
    base1: bool,
}

impl Slice {
    /// Go's `NewSliceExpr`.  A missing bound is the start or end.
    pub fn new(
        rctx: &Arc<Context>,
        container: BoxEval,
        from: Option<BoxEval>,
        to: Option<BoxEval>,
        base1: bool,
    ) -> Slice {
        Slice {
            rctx: rctx.clone(),
            container,
            from,
            to,
            base1,
        }
    }

    fn eval2(&self, vecs: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, vecs, "slice expression") {
            return vec;
        }
        // The result of slicing a value of a named type is a value of the
        // underlying type.
        let container = under(&vecs[0]);
        let mut rest = vecs[1..].iter();
        let mut bound = |present: bool| -> Result<Option<Any>, Any> {
            if !present {
                return Ok(None);
            }
            let vec = under(rest.next().expect("a bound")).clone();
            let typ = vec.typ();
            if !(matches!(typ, Type::Primitive(_)) && is_signed(typ.id())) {
                return Err(
                    ErrorVec::new_string(sctx, "slice index is not a number", vec.len()).into(),
                );
            }
            Ok(Some(vec))
        };
        let from = match bound(self.from.is_some()) {
            Ok(v) => v,
            Err(err) => return err,
        };
        let to = match bound(self.to.is_some()) {
            Ok(v) => v,
            Err(err) => return err,
        };
        match container.kind() {
            Kind::Array | Kind::Set => {
                self.eval_array_or_set(container, from.as_ref(), to.as_ref())
            }
            Kind::Bytes | Kind::String => {
                self.eval_string_or_bytes(container, from.as_ref(), to.as_ref())
            }
            _ => ErrorVec::new_wrapped(
                sctx,
                "sliced value is not array, set, bytes, or string",
                container,
            )
            .into(),
        }
    }

    /// The start and end of the slice at `slot` of a value of `size`
    /// elements.
    fn bounds(&self, from: Option<&Any>, to: Option<&Any>, slot: u32, size: i64) -> (i64, i64) {
        let start = from.map_or(0, |v| slice_index(int_value(v, slot), size, self.base1));
        let end = to.map_or(size, |v| slice_index(int_value(v, slot), size, self.base1));
        fix_slice_bounds(start, end, size)
    }

    /// Go's `evalArrayOrSlice`.
    fn eval_array_or_set(&self, vec: &Any, from: Option<&Any>, to: Option<&Any>) -> Any {
        let n = vec.len();
        let (inner_vec, index) = unwrap_view_or_const(vec);
        let (offsets, inner) = array_or_set_contents(inner_vec);
        let mut new_offsets = vec![0u32];
        let mut inner_index = Vec::new();
        for i in 0..n {
            let idx = index.as_ref().map_or(i, |index| index[i as usize]) as usize;
            let off = offsets[idx];
            let size = i64::from(offsets[idx + 1] - off);
            let (start, end) = self.bounds(from, to, i, size);
            let last = *new_offsets.last().expect("offsets");
            new_offsets.push(last + (end - start) as u32);
            inner_index.extend((start..end).map(|k| off + k as u32));
        }
        let inner = pick(inner, &inner_index);
        let typ = inner_vec.typ();
        if inner_vec.kind() == Kind::Array {
            return Array::new(typ, new_offsets, inner).into();
        }
        Set::new(typ, new_offsets, inner).into()
    }

    /// Go's `evalStringOrBytes`, which slices a string by characters and
    /// bytes by bytes.
    fn eval_string_or_bytes(&self, vec: &Any, from: Option<&Any>, to: Option<&Any>) -> Any {
        let is_string = vec.typ() == Type::Primitive(Primitive::String);
        let mut new_offsets = vec![0u32];
        let mut new_bytes = Vec::new();
        for i in 0..vec.len() {
            let slice = bytes_of(vec, i);
            let size = if is_string {
                rune_count(slice)
            } else {
                slice.len()
            } as i64;
            let (start, end) = self.bounds(from, to, i, size);
            let slice = if is_string {
                let slice = &slice[utf8_prefix_len(slice, start)..];
                &slice[..utf8_prefix_len(slice, end - start)]
            } else {
                &slice[start as usize..end as usize]
            };
            new_bytes.extend_from_slice(slice);
            new_offsets.push(new_bytes.len() as u32);
        }
        let table = BytesTable::new(new_offsets, new_bytes);
        if is_string {
            StringVec::new(table).into()
        } else {
            Bytes::new(table).into()
        }
    }
}

impl Evaluator for Slice {
    fn eval(&mut self, this: &Any) -> Any {
        let mut vecs = vec![self.container.eval(this)];
        if let Some(from) = &mut self.from {
            vecs.push(from.eval(this));
        }
        if let Some(to) = &mut self.to {
            vecs.push(to.eval(this));
        }
        apply_ripping(
            APPLY_RIP_UNIONS | APPLY_RIP_SUPERS,
            &rip_super,
            &mut |vecs: &[Any]| Some(self.eval2(vecs)),
            vecs,
        )
        .expect("a slice always returns a vector")
    }
}

/// Rips a super vector for slicing.  A super array or set (or a super
/// union holding one, see [`holds_list`]) rips into its fused values, as Go's `Apply` does,
/// so the elements of a slice keep their own super vectors and defuse to their own types: a slice's type
/// then depends only on the elements it holds (`[none]` if it's empty),
/// not on the other values fused with it.  ([`superdefuse::rip_super`]
/// would downcast each list to its own type, whose element type is the
/// union of all of its elements' types.)  Any other vector rips as
/// [`super::apply_all`] rips it, so a fused record that can't be sliced
/// shows in the error with its own fields.
fn rip_super(vec: &Any) -> Any {
    if vec.kind() == Kind::Super
        && let Any::Super(sup) = push_view_or_const(vec)
        && holds_list(super_inner(&sup.typ))
    {
        return rip_fused(vec);
    }
    superdefuse::rip_super(vec)
}

/// True if `t` is an array or set type, or a union or super type holding
/// one (the JSON reader fuses a list with other values as
/// `super(string|super([...]))`).
fn holds_list(t: &Type) -> bool {
    match view(t) {
        TypeView::Array(_) | TypeView::Set(_) => true,
        TypeView::Union(types) => types.iter().any(holds_list),
        TypeView::Super(inner) => holds_list(inner),
        _ => false,
    }
}

/// Go's `sliceIndex`: a bound as a 0-based index, with a negative one
/// counted from the end.
fn slice_index(idx: i64, size: i64, base1: bool) -> i64 {
    let idx = if base1 && idx > 0 { idx - 1 } else { idx };
    if idx < 0 {
        idx.saturating_add(size)
    } else {
        idx
    }
}

/// Go's `FixSliceBounds`, clamping the bounds to `0..=size`.  Go leaves a
/// start past the end, which panics (port/DIVERGENCES.md, "slice: a start
/// past the end panics"), so here the start is clamped to the end too.
fn fix_slice_bounds(start: i64, end: i64, size: i64) -> (i64, i64) {
    if start > end || end < 0 {
        return (0, 0);
    }
    let end = end.min(size);
    (start.max(0).min(end), end)
}

/// The length of the first rune in `b`, as Go's `utf8.DecodeRune` gives
/// it: 1 for an invalid encoding, and 0 for an empty `b`.
fn rune_len(b: &[u8]) -> usize {
    if b.is_empty() {
        return 0;
    }
    // ASCII: one byte (no UTF-8 decoding per character).
    if b[0] < 0x80 {
        return 1;
    }
    for k in 1..=b.len().min(4) {
        if std::str::from_utf8(&b[..k]).is_ok() {
            return k;
        }
    }
    1
}

/// Go's `utf8.RuneCount`, which counts each invalid byte as a rune.
fn rune_count(mut b: &[u8]) -> usize {
    if b.is_ascii() {
        return b.len();
    }
    let mut n = 0;
    while !b.is_empty() {
        b = &b[rune_len(b)..];
        n += 1;
    }
    n
}

/// Go's `UTF8PrefixLen`: the length in bytes of the first `runes` runes
/// of `b`, 0 if `runes` is negative and all of `b` if it has fewer.
fn utf8_prefix_len(b: &[u8], runes: i64) -> usize {
    if b.is_ascii() {
        return runes.clamp(0, b.len() as i64) as usize;
    }
    let mut i = 0;
    let mut n = 0;
    while n < runes && i < b.len() {
        i += rune_len(&b[i..]);
        n += 1;
    }
    i
}

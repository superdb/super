//! Views: the values of a vector at a list of slots.
//!
//! Go source: `vector/view.go`.

use std::borrow::Cow;
use std::sync::Arc;

use crate::{Any, Array, Empty, Map, Record, Set, Super, fill_empty, pick};

/// The values of `any` at the slots in `index` (Go's `View`, which embeds
/// `any`).
#[derive(Clone)]
pub struct View {
    /// The underlying vector.
    pub any: Any,
    /// The slots in `any`.
    pub index: Vec<u32>,
}

impl View {
    /// Go's `NewView`.
    pub fn new(vec: Any, index: Vec<u32>) -> View {
        View { any: vec, index }
    }
}

/// Go's `UnwrapView`: the vector under a view and its index, or `vec` and
/// `None`.
pub fn unwrap_view(vec: &Any) -> (&Any, Option<&[u32]>) {
    match vec {
        Any::View(v) => (&v.any, Some(&v.index)),
        _ => (vec, None),
    }
}

/// Go's `UnwrapViewOrConst`: like [`unwrap_view`] but also unwraps a
/// [`Const`](crate::Const) into its one-value vector and an index that
/// refers to that value for every slot.
pub fn unwrap_view_or_const(vec: &Any) -> (&Any, Option<Cow<'_, [u32]>>) {
    match vec {
        Any::Const(c) => (&c.any, Some(Cow::Owned(vec![0; c.len as usize]))),
        Any::View(v) => (&v.any, Some(Cow::Borrowed(&v.index))),
        _ => (vec, None),
    }
}

/// Go's `PushViewOrConst`: pushes a view (or a constant of a container or
/// super value) down into the vectors of a record, array, set, map, super,
/// option or type value vector, so the result isn't a view of one.
pub fn push_view_or_const(val: &Any) -> Any {
    let expanded;
    let mut val = val;
    if let Any::Const(c) = val {
        match c.any.kind() {
            crate::Kind::Array
            | crate::Kind::Set
            | crate::Kind::Map
            | crate::Kind::Record
            | crate::Kind::Super => {
                // Expand a container (or super) constant into a view of its
                // value repeated for every slot.
                expanded = pick(&c.any, &vec![0; c.len as usize]);
                val = &expanded;
            }
            _ => return val.clone(),
        }
    }
    let Any::View(view) = val else {
        return fill_empty(val);
    };
    if view.index.is_empty() {
        return fill_empty(&Empty::new(view.any.typ()).into());
    }
    let n = view.index.len() as u32;
    match &view.any {
        Any::Record(r) => {
            let fields = r.fields.iter().map(|f| pick(f, &view.index)).collect();
            Record::new(r.typ.clone(), fields, n).into()
        }
        Any::Array(a) => {
            let (inner, offsets) = pick_list(&a.values, &view.index, &a.offsets);
            Array::new(a.typ.clone(), offsets, inner).into()
        }
        Any::Set(s) => {
            let (inner, offsets) = pick_list(&s.values, &view.index, &s.offsets);
            Set::new(s.typ.clone(), offsets, inner).into()
        }
        Any::Map(m) => {
            let (keys, offsets) = pick_list(&m.keys, &view.index, &m.offsets);
            let (values, _) = pick_list(&m.values, &view.index, &m.offsets);
            Map::new(m.typ.clone(), offsets, keys, values).into()
        }
        Any::Super(s) => {
            // The picked subtypes are mapped into the query context only if
            // they're used.
            Super {
                typ: s.typ.clone(),
                values: pick(&s.values, &view.index),
                subtypes: Arc::new(s.subtypes.pick(&view.index)),
            }
            .into()
        }
        Any::Option(_) => pick(&view.any, &view.index),
        Any::TypeValue(t) => t.pick(&view.index).into(),
        _ => val.clone(),
    }
}

fn pick_list(inner: &Any, index: &[u32], offsets: &[u32]) -> (Any, Vec<u32>) {
    let mut new_offsets = Vec::with_capacity(index.len() + 1);
    new_offsets.push(0);
    let mut inner_index = Vec::new();
    for &idx in index {
        inner_index.extend(offsets[idx as usize]..offsets[idx as usize + 1]);
        new_offsets.push(inner_index.len() as u32);
    }
    (pick(inner, &inner_index), new_offsets)
}

impl Drop for View {
    /// Drops a deeply nested vector without overflowing the stack.
    fn drop(&mut self) {
        crate::stack::drop_parts(|| std::mem::replace(&mut self.any, crate::stack::placeholder()));
    }
}

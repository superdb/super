//! Views: the values of a vector at a list of slots.
//!
//! Go source: `vector/view.go`.

use std::borrow::Cow;
use std::sync::Arc;

use crate::{Any, Array, Empty, Float, Int, Map, Record, Set, Super, Uint, fill_empty, pick};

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

/// The viewed values of a view of an [`Int`], [`Uint`] or [`Float`], copied
/// into a flat vector of the same type, or `None` for a view of anything
/// else.  A function that computes the whole vector under a view uses this
/// to compute only the viewed slots: a view can look into a vector many
/// times its length (what's left after a filter, an unnested array).
pub fn flatten_view(view: &View) -> Option<Any> {
    fn copy<T: Copy>(values: &[T], index: &[u32]) -> Vec<T> {
        index.iter().map(|&i| values[i as usize]).collect()
    }
    Some(match &view.any {
        Any::Int(v) => Int::new(v.typ.clone(), copy(&v.values, &view.index)).into(),
        Any::Uint(v) => Uint::new(v.typ.clone(), copy(&v.values, &view.index)).into(),
        Any::Float(v) => Float::new(v.typ.clone(), copy(&v.values, &view.index)).into(),
        _ => return None,
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Type;
    use crate::{Bool, Const, Dict, Named, StringVec};

    fn flatten(any: impl Into<Any>, index: &[u32]) -> Option<Any> {
        flatten_view(&View::new(any.into(), index.to_vec()))
    }

    #[test]
    fn flatten_view_copies_flat_numbers() {
        // Out of order, with a repeated slot and an unviewed one.
        let index = [3, 0, 3];
        for typ in [Type::INT8, Type::INT64, Type::DURATION, Type::TIMESTAMP] {
            let ints = Int::new(typ.clone(), vec![1, 2, 3, -4]);
            let Some(Any::Int(v)) = flatten(ints, &index) else {
                panic!("not a flat {typ}");
            };
            assert_eq!((&v.typ, &v.values[..]), (&typ, &[-4, 1, -4][..]));
        }
        for typ in [Type::UINT8, Type::UINT64] {
            let uints = Uint::new(typ.clone(), vec![1, 2, 3, u64::MAX]);
            let Some(Any::Uint(v)) = flatten(uints, &index) else {
                panic!("not a flat {typ}");
            };
            assert_eq!(
                (&v.typ, &v.values[..]),
                (&typ, &[u64::MAX, 1, u64::MAX][..])
            );
        }
        for typ in [Type::FLOAT16, Type::FLOAT32, Type::FLOAT64] {
            let floats = Float::new(typ.clone(), vec![-0.0, 2.0, 3.0, f64::INFINITY]);
            let Some(Any::Float(v)) = flatten(floats, &index) else {
                panic!("not a flat {typ}");
            };
            assert_eq!(v.typ, typ);
            assert_eq!(v.values, [f64::INFINITY, 0.0, f64::INFINITY]);
            assert!(v.values[1].is_sign_negative());
        }
    }

    #[test]
    fn flatten_view_empty() {
        let v = flatten(Int::new(Type::INT16, vec![1, 2]), &[]).unwrap();
        assert!(matches!(v, Any::Int(_)));
        assert_eq!((v.len(), v.typ()), (0, Type::INT16));
        let v = flatten(Float::new(Type::FLOAT64, vec![]), &[]).unwrap();
        assert!(matches!(v, Any::Float(_)));
        assert_eq!((v.len(), v.typ()), (0, Type::FLOAT64));
    }

    #[test]
    fn flatten_view_of_anything_else() {
        let ints: Any = Int::new(Type::INT64, vec![1, 2]).into();
        let named = superdb::Context::new()
            .lookup_type_named("foo", &Type::INT64)
            .unwrap();
        let mut strings = StringVec::new_empty(1);
        strings.append("a");
        let others: [Any; 6] = [
            View::new(ints.clone(), vec![1, 0]).into(),
            Dict::new(ints.clone(), vec![0, 1], vec![1, 1]).into(),
            Const::new_int(Type::INT64, 1, 2).into(),
            Named::new(named, ints).into(),
            Bool::new_true(1).into(),
            strings.into(),
        ];
        for vec in others {
            assert!(flatten(vec.clone(), &[0]).is_none(), "{}", vec.go_type());
        }
    }
}

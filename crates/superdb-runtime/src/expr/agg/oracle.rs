//! The aggregate functions' code that built collect's arrays value by
//! value, before they were ported to Go's vector design: the oracle of
//! the differential tests in [`super::tests`].

use std::sync::Arc;

use superdb_vector::scode::{self, Builder};
use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::{Any, DynamicValueBuilder, Kind, combine};

use super::{AggFunc, TypedBytes, empty_arrays, expand_container};
use crate::context::Context;
use crate::error::Result;
use crate::expr::{Evaluator, SuperDefuse};

/// Gathers the values of each group into an array (Go's `collect`).
/// Values are appended in arrival order along with their groups and are
/// sorted into per-group arrays by `result`.
pub(crate) struct OldCollect {
    rctx: Arc<Context>,
    defuse: SuperDefuse,
    n: u32,
    groups: Vec<u32>,
    vals: Vec<TypedBytes>,
    /// Set for array_agg, which returns null rather than an empty array
    /// for a group with no values.
    null_if_empty: bool,
    b: Builder,
}

impl OldCollect {
    /// Go's `newCollect` or, if `null_if_empty`, `newArrayAgg`.
    pub(crate) fn new(rctx: &Arc<Context>, null_if_empty: bool) -> OldCollect {
        OldCollect {
            rctx: rctx.clone(),
            defuse: SuperDefuse::new(rctx),
            n: 0,
            groups: Vec::new(),
            vals: Vec::new(),
            null_if_empty,
            b: Builder::new(),
        }
    }

    /// The value Go's collect keeps for `v`: a union value stays intact
    /// (so the collected array's element type is the union) unless the
    /// union has a missing member, in which case it's ripped into its
    /// member's value, and a missing value is an error.  Returns `None`
    /// for a none, which is dropped (e.g., from a filter clause).
    fn keep(&self, v: TypedBytes) -> Option<TypedBytes> {
        let has_missing = |t: &Type| match view(t.under()) {
            TypeView::Union(types) => Some(types.contains(&Type::MISSING)),
            _ => None,
        };
        if has_missing(&v.typ) == Some(false) {
            return Some(v);
        }
        // Rip unions (named or not) into their members' values.
        let mut v = v;
        while let TypeView::Union(types) = view(v.typ.under()) {
            let (tag, body) = superdb_vector::scode::untag(&v.body);
            let member = types.get(tag)?.clone();
            v = TypedBytes {
                typ: member,
                body: body.to_vec(),
            };
        }
        if v.typ == Type::MISSING {
            let msg = "collect: unexpected missing value";
            return Some(TypedBytes {
                typ: self.rctx.sctx.lookup_type_error(&Type::STRING),
                body: msg.as_bytes().to_vec(),
            });
        }
        if v.typ == Type::NONE {
            return None;
        }
        Some(v)
    }
}

impl AggFunc for OldCollect {
    fn no_rip(&self) -> bool {
        true
    }

    fn order_sensitive(&self) -> bool {
        true
    }

    fn resize(&mut self, n: u32) {
        self.n = n;
    }

    fn consume(&mut self, groups: &[u32], vec: &Any) {
        let vec = self.defuse.eval(vec);
        if vec.kind() == Kind::None {
            return;
        }
        for (slot, &g) in groups.iter().enumerate() {
            let v = TypedBytes::at(&mut self.b, &vec, slot as u32);
            if let Some(v) = self.keep(v) {
                self.groups.push(g);
                self.vals.push(v);
            }
        }
    }

    fn consume_as_partial(&mut self, groups: &[u32], partial: &Any) -> Result<()> {
        if partial.kind() == Kind::Null {
            return Ok(());
        }
        let (groups, vals) = expand_container(groups, partial)?;
        self.consume(&groups, &vals);
        Ok(())
    }

    fn result(&mut self, rctx: &Context) -> Any {
        build_arrays_by_value(rctx, self.n, &self.groups, &self.vals, self.null_if_empty)
    }

    fn result_as_partial(&mut self, rctx: &Context) -> Any {
        build_arrays_by_value(rctx, self.n, &self.groups, &self.vals, false)
    }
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
pub(crate) fn build_arrays_by_value(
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

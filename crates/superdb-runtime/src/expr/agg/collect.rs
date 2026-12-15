//! The collect and array_agg aggregate functions (Go's
//! `runtime/expr/agg/collect.go`).

use std::sync::Arc;

use superdb_vector::scode::Builder;
use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::{Any, Kind};

use super::{AggFunc, TypedBytes, build_arrays, expand_container};
use crate::context::Context;
use crate::error::Result;
use crate::expr::{Evaluator, SuperDefuse};

/// Gathers the values of each group into an array (Go's `collect`).
/// Values are appended in arrival order along with their groups and are
/// sorted into per-group arrays by `result`.
pub struct Collect {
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

impl Collect {
    /// Go's `newCollect` or, if `null_if_empty`, `newArrayAgg`.
    pub fn new(rctx: &Arc<Context>, null_if_empty: bool) -> Collect {
        Collect {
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

impl AggFunc for Collect {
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
        build_arrays(rctx, self.n, &self.groups, &self.vals, self.null_if_empty)
    }

    fn result_as_partial(&mut self, rctx: &Context) -> Any {
        build_arrays(rctx, self.n, &self.groups, &self.vals, false)
    }
}

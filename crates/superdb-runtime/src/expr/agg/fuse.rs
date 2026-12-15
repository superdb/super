//! The fuse and superfuse aggregate functions (Go's
//! `runtime/expr/agg/fuse.go`).

use std::collections::HashSet;
use std::sync::Arc;

use superdb::Fuser;
use superdb_vector::types::Type;
use superdb_vector::{Any, Kind, TypeValue, push_view_or_const, type_value_value};

use super::{AggFunc, combine_nulls, extend};
use crate::context::Context;
use crate::error::{Error, Result};
use crate::expr::superdefuse::SuperChecker;

/// The fused type of the values of each group (Go's `fuse`), or with
/// `complete`, their super type (superfuse).
pub struct Fuse {
    rctx: Arc<Context>,
    has_super: SuperChecker,
    complete: bool,
    /// The (group, type) pairs in `types` or partials.
    seen: HashSet<(u32, Type)>,
    /// The types of each group in order of arrival.
    types: Vec<Vec<Type>>,
}

impl Fuse {
    /// Go's `newFuse`.
    pub fn new(rctx: &Arc<Context>, complete: bool) -> Fuse {
        Fuse {
            rctx: rctx.clone(),
            has_super: SuperChecker::default(),
            complete,
            seen: HashSet::new(),
            types: Vec::new(),
        }
    }

    fn consume_type(&mut self, g: u32, typ: Type) {
        if self.seen.insert((g, typ.clone())) {
            self.types[g as usize].push(typ);
        }
    }
}

impl AggFunc for Fuse {
    fn no_rip(&self) -> bool {
        true
    }

    fn skips_filtered(&self) -> bool {
        true
    }

    fn resize(&mut self, n: u32) {
        extend(&mut self.types, n);
    }

    fn consume(&mut self, groups: &[u32], vec: &Any) {
        // Only the types of the superdefused values are needed (Go's
        // SuperDefuse.Types).
        for (slot, &g) in groups.iter().enumerate() {
            let typ = match vec {
                Any::Dynamic(d) => d.type_of(slot as u32),
                vec => vec.typ(),
            };
            if self.has_super.check(&typ) {
                self.rctx.unsupported("defusing super values");
                return;
            }
            self.consume_type(g, typ);
        }
    }

    fn consume_as_partial(&mut self, groups: &[u32], partial: &Any) -> Result<()> {
        let kind = partial.kind();
        if kind == Kind::Null || kind == Kind::Missing {
            return Ok(());
        }
        let pushed = push_view_or_const(partial);
        if !matches!(pushed, Any::TypeValue(_)) || pushed.len() as usize != groups.len() {
            return Err(Error::new("fuse: partial not a type value"));
        }
        for (slot, &g) in groups.iter().enumerate() {
            self.consume_type(g, type_value_value(&pushed, slot as u32));
        }
        Ok(())
    }

    fn result(&mut self, rctx: &Context) -> Any {
        let sctx = &rctx.sctx;
        let mut types = Vec::with_capacity(self.types.len());
        let mut nulls = Vec::new();
        for (g, gtypes) in self.types.iter().enumerate() {
            if gtypes.is_empty() {
                nulls.push(g as u32);
                continue;
            }
            let mut fuser = Fuser::new(sctx);
            for typ in gtypes {
                if let Err(err) = fuser.fuse(typ) {
                    rctx.unsupported(&format!("fusing types: {err}"));
                }
            }
            let t = if self.complete {
                fuser.fused_type()
            } else {
                fuser.super_type()
            };
            types.push(t.unwrap_or(Type::NULL));
        }
        combine_nulls(
            TypeValue::new(sctx, &types).into(),
            &nulls,
            self.types.len() as u32,
        )
    }

    fn result_as_partial(&mut self, rctx: &Context) -> Any {
        self.result(rctx)
    }
}

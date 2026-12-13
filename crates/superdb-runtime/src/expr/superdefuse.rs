//! Defusing super values (Go's `runtime/expr/superdefuse.go`) and checking
//! types for super types (Go's `SuperChecker`).
//!
//! Only the identity case is ported: a vector whose type has no super type
//! defuses to itself.  Defusing a super type needs Go's `Downcast`
//! (`downcast.go`), which isn't ported yet, so it's reported as
//! unsupported.

use std::collections::HashMap;
use std::sync::Arc;

use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::{APPLY_NONE, Any, Empty};

use super::{Evaluator, apply_all, unsupported};
use crate::context::Context;

/// Reports whether types contain a super type, caching the answers (Go's
/// `samfunc.SuperChecker`).  A named type is a barrier: a super type under
/// one doesn't count.
#[derive(Default)]
pub struct SuperChecker {
    cache: HashMap<Type, bool>,
}

impl SuperChecker {
    /// Returns true if `typ` contains a super type.
    pub fn check(&mut self, typ: &Type) -> bool {
        if let Some(&has) = self.cache.get(typ) {
            return has;
        }
        let has = stacker::maybe_grow(128 * 1024, 2 * 1024 * 1024, || match view(typ) {
            TypeView::Record(fields) => fields.iter().any(|f| self.check(&f.ty)),
            TypeView::Array(t) | TypeView::Set(t) | TypeView::Error(t) | TypeView::Option(t) => {
                self.check(t)
            }
            TypeView::Union(types) => types.iter().any(|t| self.check(t)),
            TypeView::Map(k, v) => self.check(k) || self.check(v),
            TypeView::Super(_) => true,
            _ => false,
        });
        self.cache.insert(typ.clone(), has);
        has
    }
}

/// Defuses the super values of a vector (Go's `SuperDefuse`).
pub struct SuperDefuse {
    rctx: Arc<Context>,
    has_super: SuperChecker,
}

impl SuperDefuse {
    /// Go's `NewSuperDefuse`.
    pub fn new(rctx: &Arc<Context>) -> SuperDefuse {
        SuperDefuse {
            rctx: rctx.clone(),
            has_super: SuperChecker::default(),
        }
    }

    fn eval1(&mut self, vec: &Any) -> Any {
        if !self.has_super.check(&vec.typ()) {
            return vec.clone();
        }
        if vec.is_empty() {
            // With no values, there are no types to defuse to.
            return Empty::new(Type::NONE).into();
        }
        unsupported(&self.rctx, "defusing super values", vec.len())
    }
}

impl Evaluator for SuperDefuse {
    fn eval(&mut self, this: &Any) -> Any {
        apply_all(APPLY_NONE, |vecs| self.eval1(&vecs[0]), vec![this.clone()])
    }
}

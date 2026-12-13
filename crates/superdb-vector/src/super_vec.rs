//! Vectors of super values.
//!
//! Go source: `vector/super.go`.

use std::sync::Arc;

use crate::scode::Builder;
use crate::types::{Context, Type, super_inner};
use crate::{Any, TypeValue, TypesLoader, pick};

/// A vector of values of the super type `typ`: their values in the fused
/// type (`values`) and their actual types (`subtypes`).
#[derive(Clone)]
pub struct Super {
    /// The super type.
    pub typ: Type,
    /// The values as values of the fused type.
    pub values: Any,
    /// The actual types of the values.  These are created as typedefs,
    /// whether loaded from BSUP, built by fuse, built from JSON, etc., and
    /// are mapped into the query context only when an operation needs the
    /// detailed types.  From BSUP, they're loaded lazily and often never
    /// read.
    pub subtypes: Arc<TypeValue>,
}

impl Super {
    /// Go's `NewSuper`.
    pub fn new(sctx: &Context, typ: Type, vals: Any, subtypes: &[Type]) -> Super {
        Super {
            typ,
            values: vals,
            subtypes: Arc::new(TypeValue::new(sctx, subtypes)),
        }
    }

    /// Go's `NewSuperWithLoader`.
    pub fn with_loader(
        sctx: &Context,
        typ: Type,
        loader: Arc<dyn TypesLoader>,
        vals: Any,
    ) -> Super {
        Super {
            typ,
            values: vals,
            subtypes: Arc::new(TypeValue::with_loader(sctx, loader)),
        }
    }

    pub(crate) fn serialize(&self, b: &mut Builder, slot: u32) {
        b.begin_container();
        self.values.serialize(b, slot);
        self.subtypes.serialize(b, slot);
        b.end_container();
    }
}

/// Go's `Fused`: the values of a super vector as values of its fused type,
/// or any other vector unchanged.
pub fn fused(vec: &Any) -> Any {
    if vec.kind() == crate::Kind::Super {
        match vec {
            Any::View(v) => return pick(&fused(&v.any), &v.index),
            Any::Empty(_) => return vec.clone(),
            Any::Super(s) => return s.values.clone(),
            _ => {}
        }
    }
    vec.clone()
}

/// Go's `IsSuperAll`: true if `vec` is a super vector of type `super(all)`.
pub fn is_super_all(vec: &Any) -> bool {
    matches!(vec, Any::Super(s) if *super_inner(&s.typ) == Type::ALL)
}

impl Drop for Super {
    /// Drops a deeply nested vector without overflowing the stack.
    fn drop(&mut self) {
        crate::stack::drop_parts(|| {
            std::mem::replace(&mut self.values, crate::stack::placeholder())
        });
    }
}

//! The any aggregate function (Go's `runtime/expr/agg/any.go`).

use superdb_vector::scode::{self, Builder};
use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::{Any, Kind, fused};

use super::{AggFunc, TypedBytes, build_values, extend};
use crate::context::Context;
use crate::error::Result;

/// The first value of each group other than a null, a missing or an
/// option's none (Go's `Any`).  A plain none is a value, as in Go, but a
/// vector of nones only is skipped; the nones a filter clause makes of the
/// values it drops never get here (see [`AggFunc::skips_filtered`]).
#[derive(Default)]
pub struct AnyAgg {
    /// None until a group finds a value.
    vals: Vec<Option<TypedBytes>>,
}

impl AggFunc for AnyAgg {
    fn no_rip(&self) -> bool {
        true
    }

    fn skips_filtered(&self) -> bool {
        true
    }

    fn resize(&mut self, n: u32) {
        extend(&mut self.vals, n);
    }

    fn consume(&mut self, groups: &[u32], vec: &Any) {
        if !matches!(vec, Any::Dynamic(_))
            && matches!(fused(vec).kind(), Kind::Null | Kind::Missing | Kind::None)
        {
            return;
        }
        let mut b = Builder::new();
        for (slot, &g) in groups.iter().enumerate() {
            if self.vals[g as usize].is_some() {
                continue;
            }
            let val = TypedBytes::at(&mut b, vec, slot as u32);
            let Some(under) = val.under() else {
                continue;
            };
            // Go's IsNone is true only of an option's none.
            let option_none = matches!(view(&under.typ), TypeView::Option(_))
                && scode::decode_option(&under.body).is_none();
            if under.typ != Type::NULL && under.typ != Type::MISSING && !option_none {
                self.vals[g as usize] = Some(val);
            }
        }
    }

    fn consume_as_partial(&mut self, groups: &[u32], vec: &Any) -> Result<()> {
        self.consume(groups, vec);
        Ok(())
    }

    fn result(&mut self, rctx: &Context) -> Any {
        let null = TypedBytes {
            typ: Type::NULL,
            body: Vec::new(),
        };
        let vals: Vec<TypedBytes> = self
            .vals
            .iter()
            .map(|v| v.clone().unwrap_or_else(|| null.clone()))
            .collect();
        build_values(rctx, &vals)
    }

    fn result_as_partial(&mut self, rctx: &Context) -> Any {
        self.result(rctx)
    }
}

//! Hash keys (Go's `NewHashKey` in `runtime/expr/compare.go`).

use std::sync::Arc;

use superdb_vector::Any;

use crate::context::Context;
use crate::expr::{BoxEval, Evaluator, SuperDefuse};
use crate::op::aggregate::unwrap_options;

/// Evaluates an expression for values used as keys compared by their
/// encodings (e.g., in a hash join).  The values are defused, so a super
/// value matches a key of its subtype, and their options are unwrapped,
/// so an option matches a value equal to its payload as it does with ==
/// (Go's `hashKey`).
pub struct HashKey {
    defuse: SuperDefuse,
    expr: BoxEval,
}

impl HashKey {
    /// Go's `NewHashKey`.
    pub fn new(rctx: &Arc<Context>, expr: BoxEval) -> HashKey {
        HashKey {
            defuse: SuperDefuse::new(rctx),
            expr,
        }
    }
}

impl Evaluator for HashKey {
    fn eval(&mut self, this: &Any) -> Any {
        let vec = self.expr.eval(this);
        unwrap_options(&self.defuse.eval(&vec))
    }
}

//! Literal values (Go's `runtime/expr/literal.go`).

use superdb::Value;
use superdb_vector::{Any, Const, Null};

use super::Evaluator;

/// A constant value (Go's `Literal`).
pub struct Literal {
    sctx: superdb::Context,
    val: Value,
}

impl Literal {
    /// Go's `NewLiteral`.
    pub fn new(sctx: &superdb::Context, val: Value) -> Literal {
        Literal {
            sctx: sctx.clone(),
            val,
        }
    }

    /// The literal's value.
    pub fn value(&self) -> &Value {
        &self.val
    }
}

impl Evaluator for Literal {
    fn eval(&mut self, this: &Any) -> Any {
        if matches!(self.val, Value::Null) {
            return Null::new(this.len()).into();
        }
        Const::from_super_value(&self.sctx, &self.val, this.len()).into()
    }

    fn literal(&self) -> Option<&Value> {
        Some(&self.val)
    }
}

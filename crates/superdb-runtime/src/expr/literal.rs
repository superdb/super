//! Literal values (Go's `runtime/expr/literal.go`).

use superdb::Value;
use superdb_vector::{Any, Const, Null};

use super::Evaluator;

/// A constant value (Go's `Literal`).
pub struct Literal {
    sctx: superdb::Context,
    val: Value,
    /// The value as a one-slot vector, built at the first evaluation: a
    /// literal array or record (e.g. a `const` table of 1024 values sliced in
    /// a function) was encoded and built again at every evaluation.
    vec: Option<Any>,
}

impl Literal {
    /// Go's `NewLiteral`.
    pub fn new(sctx: &superdb::Context, val: Value) -> Literal {
        Literal {
            sctx: sctx.clone(),
            val,
            vec: None,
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
        let vec = self.vec.get_or_insert_with(|| {
            Const::from_super_value(&self.sctx, &self.val, 1)
                .any
                .clone()
        });
        Const::new(vec.clone(), this.len()).into()
    }

    fn literal(&self) -> Option<&Value> {
        Some(&self.val)
    }
}

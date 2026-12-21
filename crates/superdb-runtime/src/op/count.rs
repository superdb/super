//! The count operator (Go's `runtime/op/count.go`).

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use superdb_vector::types::Type;
use superdb_vector::{Any, Int};

use crate::context::Context;
use crate::error::Result;
use crate::expr::{BoxEval, EvalFn, Evaluator, RecordElem, RecordExpr};
use crate::vio::{BoxPuller, Puller};

/// Numbers the values of each stream from 1, as field `alias` of a record
/// holding them, or of `expr`'s value spread (Go's `Count`).
pub struct Count {
    parent: BoxPuller,
    expr: RecordExpr,
    /// The count so far, shared with the evaluator in `expr` that numbers
    /// the values (Go's `evalCount` method value).
    count: Arc<AtomicI64>,
}

impl Count {
    /// Go's `NewCount`.
    pub fn new(
        rctx: &Arc<Context>,
        parent: BoxPuller,
        alias: &str,
        expr: Option<BoxEval>,
    ) -> Count {
        let count = Arc::new(AtomicI64::new(0));
        let mut elems = Vec::new();
        if let Some(e) = expr {
            elems.push(RecordElem::Spread(e));
        }
        let c = count.clone();
        let eval_count = EvalFn(move |this: &Any| -> Any {
            let counts = (0..this.len())
                .map(|_| c.fetch_add(1, Ordering::Relaxed) + 1)
                .collect();
            Int::new(Type::INT64, counts).into()
        });
        elems.push(RecordElem::Field(alias.to_string(), Box::new(eval_count)));
        Count {
            parent,
            expr: RecordExpr::new(rctx, elems),
            count,
        }
    }
}

impl Puller for Count {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        match self.parent.pull(done)? {
            Some(vec) => Ok(Some(self.expr.eval(&vec))),
            None => {
                self.count.store(0, Ordering::Relaxed);
                Ok(None)
            }
        }
    }
}

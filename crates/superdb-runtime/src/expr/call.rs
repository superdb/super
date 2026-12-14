//! Function calls (Go's `Call` in `runtime/expr/eval.go`).

use std::sync::Arc;

use superdb_vector::{Any, ApplyOpt};

use super::function::Function;
use super::{BoxEval, Evaluator, SuperDefuse, apply_all};
use crate::context::Context;

/// Calls a function on the values of its argument expressions (Go's
/// `Call`).  Each argument is defused unless the function says not to,
/// and the function is applied to each combination of argument types as
/// its [`Function::apply_opt`] says.
pub struct Call {
    func: Box<dyn Function>,
    defuse: Option<SuperDefuse>,
    exprs: Vec<BoxEval>,
    apply_opt: ApplyOpt,
}

impl Call {
    /// Go's `NewCall`.
    pub fn new(rctx: &Arc<Context>, func: Box<dyn Function>, exprs: Vec<BoxEval>) -> Call {
        let apply_opt = func.apply_opt();
        let defuse = (!func.no_defuse()).then(|| SuperDefuse::new(rctx));
        Call {
            func,
            defuse,
            exprs,
            apply_opt,
        }
    }
}

impl Evaluator for Call {
    fn eval(&mut self, this: &Any) -> Any {
        let mut args = Vec::with_capacity(self.exprs.len());
        for e in &mut self.exprs {
            let mut vec = e.eval(this);
            if let Some(defuse) = &mut self.defuse {
                vec = defuse.eval(&vec);
            }
            args.push(vec);
        }
        let func = &mut self.func;
        apply_all(self.apply_opt, |vecs| func.call(vecs), args)
    }
}

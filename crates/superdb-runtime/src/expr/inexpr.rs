//! The in operator and `is null` (Go's `In` in `runtime/expr/logic.go` and
//! `isNull` in `runtime/expr/compare.go`).

use std::collections::HashMap;
use std::sync::Arc;

use superdb_vector::types::Type;
use superdb_vector::{
    APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, Const, Error as ErrorVec, Kind, under_option,
};

use super::coerce::{containable, in_mismatch};
use super::predicatewalk::PredicateWalk;
use super::{
    BoxEval, CATCH_ALL, Compare, Evaluator, SuperChecker, SuperDefuse, apply_all, catch_first,
};
use crate::context::Context;

/// The predicate of the in operator: a lenient `==` (see
/// [`Compare::new_lenient`]).
type EqPred = Box<dyn FnMut(&[Any]) -> Any + Send>;

/// The in operator, `lhs in rhs`, which is true when `lhs` equals `rhs` or
/// any value nested in it (Go's `In`).
pub struct In {
    rctx: Arc<Context>,
    lhs: BoxEval,
    rhs: BoxEval,
    defuse: SuperDefuse,
    pw: PredicateWalk<EqPred>,
    has_super: SuperChecker,
    /// Caches [`containable`] for pairs of operand types.
    containable: HashMap<(Type, Type), bool>,
}

impl In {
    /// Go's `NewIn`.
    pub fn new(rctx: &Arc<Context>, lhs: BoxEval, rhs: BoxEval) -> In {
        let mut eq = Compare::new_lenient(rctx, "==");
        let pred: EqPred = Box::new(move |vecs: &[Any]| eq.compare(&vecs[0], &vecs[1]));
        In {
            rctx: rctx.clone(),
            lhs,
            rhs,
            defuse: SuperDefuse::new(rctx),
            pw: PredicateWalk::new(&rctx.sctx, pred),
            has_super: SuperChecker::default(),
            containable: HashMap::new(),
        }
    }

    fn eval2(&mut self, vecs: &[Any]) -> Any {
        if vecs[0].kind() == Kind::Option {
            // An option is compared by its payload as == compares it, so
            // a some is in a value holding its payload and an option none
            // is in one holding a none.
            let lhs = under_option(&vecs[0]).any.clone();
            return apply_all(
                APPLY_RIP_UNIONS,
                |vecs| self.eval_payload(vecs),
                vec![lhs, vecs[1].clone()],
            );
        }
        if let Some(vec) = catch_first(&self.rctx.sctx, CATCH_ALL, vecs, "'in' operator") {
            return vec;
        }
        self.eval_caught(&vecs[0], &vecs[1])
    }

    /// Go's `evalPayload`: [`In::eval2`] for the payload of an option,
    /// which is a none (but not an unhandled one) for an option none.
    fn eval_payload(&mut self, vecs: &[Any]) -> Any {
        if vecs[0].kind() != Kind::None {
            return self.eval2(vecs);
        }
        if let Some(vec) = catch_first(&self.rctx.sctx, CATCH_ALL, &vecs[1..], "'in' operator") {
            return vec;
        }
        self.eval_caught(&vecs[0], &vecs[1])
    }

    fn eval_caught(&mut self, lhs: &Any, rhs: &Any) -> Any {
        let rtyp = rhs.typ();
        if !self.is_containable(lhs.typ(), rtyp.clone()) {
            return ErrorVec::new_string(&self.rctx.sctx, &in_mismatch(&rtyp), lhs.len()).into();
        }
        self.pw.eval(lhs, rhs)
    }

    fn is_containable(&mut self, a: Type, b: Type) -> bool {
        let key = (a, b);
        if let Some(&ok) = self.containable.get(&key) {
            return ok;
        }
        let has_super = &mut self.has_super;
        let ok = containable(&self.rctx.sctx, &mut |t| has_super.check(t), &key.0, &key.1);
        self.containable.insert(key, ok);
        ok
    }
}

impl Evaluator for In {
    fn eval(&mut self, this: &Any) -> Any {
        let lhs = self.lhs.eval(this);
        let lhs = self.defuse.eval(&lhs);
        let rhs = self.rhs.eval(this);
        let rhs = self.defuse.eval(&rhs);
        apply_all(APPLY_RIP_UNIONS, |vecs| self.eval2(vecs), vec![lhs, rhs])
    }
}

/// `e is null` (Go's `isNull`): true for null, an error for an error, and
/// false for anything else.  Unions and super values are looked through.
pub struct IsNull {
    expr: BoxEval,
}

impl IsNull {
    /// Go's `NewIsNull`.
    pub fn new(expr: BoxEval) -> IsNull {
        IsNull { expr }
    }
}

impl Evaluator for IsNull {
    fn eval(&mut self, this: &Any) -> Any {
        let vec = self.expr.eval(this);
        apply_all(
            APPLY_RIP_UNIONS | APPLY_RIP_SUPERS,
            |vecs| {
                let k = vecs[0].kind();
                if k == Kind::Error {
                    return vecs[0].clone();
                }
                Const::new_bool(k == Kind::Null, vecs[0].len()).into()
            },
            vec![vec],
        )
    }
}

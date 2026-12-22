//! Match expressions (Go's `runtime/expr/match.go`).

use std::sync::Arc;

use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::{Any, NoneVec, type_value_value};

use super::superdefuse::SuperDefuse;
use super::typeassert::{has_type, type_switch_aligned};
use super::{BoxEval, Evaluator};
use crate::context::Context;

/// A case of a [`Match`]: its type, a type expression, and its result,
/// `expr` evaluated on `input` applied to `this` (e.g., the matched value
/// asserted to the case's type).
pub struct MatchCase {
    #[allow(missing_docs)]
    pub typ: BoxEval,
    #[allow(missing_docs)]
    pub input: BoxEval,
    #[allow(missing_docs)]
    pub expr: BoxEval,
}

/// A match expression (Go's `Match`), whose value is the value of the
/// first case whose type the matched value has (as for a type assertion;
/// see [`type_switch_aligned`]) or else the value of its else expression,
/// or none if it has none.  An error or missing value that no case
/// matches is passed through.
pub struct Match {
    expr: BoxEval,
    cases: Vec<MatchCase>,
    /// The else expression and its input.
    r#else: Option<(BoxEval, BoxEval)>,
    defuse: SuperDefuse,
}

impl Match {
    /// Go's `NewMatch`.
    pub fn new(
        rctx: &Arc<Context>,
        expr: BoxEval,
        cases: Vec<MatchCase>,
        r#else: Option<(BoxEval, BoxEval)>,
    ) -> Match {
        Match {
            expr,
            cases,
            r#else,
            defuse: SuperDefuse::new(rctx),
        }
    }
}

impl Evaluator for Match {
    fn eval(&mut self, this: &Any) -> Any {
        // The case types are type expressions, so they're constant.
        let targets: Vec<Type> = self
            .cases
            .iter_mut()
            .map(|c| type_value_value(&c.typ.eval(this), 0))
            .collect();
        let vec = self.expr.eval(this);
        let vec = self.defuse.eval(&vec);
        let (cases, r#else) = (&mut self.cases, &mut self.r#else);
        // The values of vec are matched by the same rules as a type
        // assertion, so a value matches a case if any of its levels has
        // the case's type.
        type_switch_aligned(&vec, this, &mut |levels, this| {
            for (k, target) in targets.iter().enumerate() {
                if levels.iter().any(|level| has_type(&level.typ(), target)) {
                    let c = &mut cases[k];
                    let input = c.input.eval(this);
                    return c.expr.eval(&input);
                }
            }
            let leaf = &levels[levels.len() - 1];
            let typ = leaf.typ();
            if matches!(view(typ.under()), TypeView::Error(_)) || *typ.under() == Type::MISSING {
                return leaf.clone();
            }
            if let Some((expr, input)) = r#else {
                let input = input.eval(this);
                return expr.eval(&input);
            }
            NoneVec::new(leaf.len()).into()
        })
    }
}

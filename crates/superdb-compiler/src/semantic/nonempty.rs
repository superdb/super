//! Deciding whether a subquery always produces a value.
//!
//! Go: `compiler/semantic/nonempty.go`.

use super::Translator;
use super::sem::{Expr, Op, Seq, SubqueryExpr};

impl Translator {
    /// mayBeEmpty returns false if the body of subquery e always produces a
    /// value and true if it might not.
    pub fn may_be_empty(&self, e: &SubqueryExpr) -> bool {
        // An unmaterialized subquery runs on the value of its outer expression.
        !self.produces_values(&e.body, !e.materialized)
    }

    fn produces_values(&self, seq: &Seq, mut non_empty: bool) -> bool {
        for op in super::sem::flat(seq) {
            non_empty = self.produces_value(op, non_empty);
        }
        non_empty
    }

    fn produces_value(&self, op: &Op, non_empty: bool) -> bool {
        match op {
            Op::MaterializedScan(o) => {
                self.produces_values(&self.materialized_defs[o.tag].body, false)
            }
            Op::NullScan(_) => true,
            Op::Shared(s) => self.produces_values(&s.seq, non_empty),
            // An aggregate without keys produces one value even with no
            // input, and with keys, a value per group.
            Op::Aggregate(o) => o.keys.is_empty() || non_empty,
            // A value that can't be a plain none isn't dropped.
            Op::Values(o) => non_empty && o.exprs.iter().any(not_none),
            Op::Head(o) => non_empty && o.count > 0,
            Op::Tail(o) => non_empty && o.count > 0,
            Op::Count(_)
            | Op::Cut(_)
            | Op::Debug(_)
            | Op::Distinct(_)
            | Op::Drop(_)
            | Op::Fuse(_)
            | Op::Pass(_)
            | Op::Put(_)
            | Op::Rename(_)
            | Op::Sort(_)
            | Op::Uniq(_) => non_empty,
            _ => false,
        }
    }
}

/// notNone returns true if e is known not to be a plain none.
fn not_none(e: &Expr) -> bool {
    match e {
        Expr::Primitive(p) => p.value != "none",
        Expr::Array(_) | Expr::Map(_) | Expr::Record(_) | Expr::Set(_) => true,
        Expr::Dot(d) => !d.noneish && not_none(&d.lhs),
        // An index out of range is an error.
        Expr::Index(i) => not_none(&i.expr),
        Expr::This(t) => !t.chain.iter().any(|c| c.noneish),
        _ => false,
    }
}

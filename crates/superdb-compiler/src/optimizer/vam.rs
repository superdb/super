//! What the vector runtime asks of the optimizer.
//!
//! Go: `compiler/optimizer/vam.go`.

use superdb_dag::{Assignment, Expr, Op};

use super::op::field_of;

/// Returns whether `o` represents "count() by <top-level field>" along
/// with the field name.
pub fn is_count_by_string(o: &Op) -> Option<String> {
    let Op::AggregateOp(s) = o else {
        return None;
    };
    if s.aggs.len() == 1 && s.keys.len() == 1 && is_count(&s.aggs[0]) {
        return is_single_field(&s.keys[0]);
    }
    None
}

fn is_count(a: &Assignment) -> bool {
    let Some(Expr::ThisExpr(this)) = &a.lhs else {
        return false;
    };
    if this.chain.len() != 1 || this.chain[0].id != "count" {
        return false;
    }
    matches!(&a.rhs, Some(Expr::AggExpr(agg)) if agg.name == "count" && agg.expr.is_none() && agg.filter.is_none())
}

fn is_single_field(a: &Assignment) -> Option<String> {
    let lhs = field_of(a.lhs.as_ref())?;
    let rhs = field_of(a.rhs.as_ref())?;
    if lhs.len() != 1 || rhs.len() != 1 || lhs != rhs {
        return None;
    }
    lhs.into_iter().next()
}

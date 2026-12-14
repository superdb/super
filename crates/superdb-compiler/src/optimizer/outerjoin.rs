//! Turning outer joins into inner joins.
//!
//! Go: `compiler/optimizer/outerjoin.go`.

use superdb_dag::{Expr, Op, Seq};

use super::split_predicate_ref;
use crate::semantic::grow;

/// Turns an outer join into an inner join when the filter that follows it
/// can never be true for a value the join leaves unmatched.  Such a filter
/// removes every unmatched value anyway, so the result is the same, and the
/// filter can then be pushed into the join's inputs or lifted into its
/// condition like any filter after an inner join.
pub(super) fn convert_outer_joins(seq: &mut Seq) {
    grow(|| {
        for i in 0..seq.len() {
            let Op::ForkOp(fork) = &mut seq[i] else {
                continue;
            };
            for path in fork.paths.iter_mut() {
                convert_outer_joins(path);
            }
            let npaths = fork.paths.len();
            if i + 2 >= seq.len() || npaths != 2 {
                continue;
            }
            let (head, tail) = seq.split_at_mut(i + 2);
            let (Op::JoinOp(join), Op::FilterOp(filter)) = (&mut head[i + 1], &tail[0]) else {
                continue;
            };
            let Some(pred) = &filter.expr else {
                continue;
            };
            match join.style.as_str() {
                // An unmatched value of a left join has no right side.
                "left" if rejects_missing(pred, &join.right_alias) => {
                    join.style = "inner".into();
                }
                "right" if rejects_missing(pred, &join.left_alias) => {
                    join.style = "inner".into();
                }
                _ => {}
            }
        }
    })
}

/// Reports whether predicate `e` is never true when field `alias` is
/// missing, i.e., `e` has a conjunct comparing a path under `alias`.  When
/// an operand of a comparison is null (as for a missing column in SQL) or
/// an error (as for a missing field), the comparison is null or an error,
/// which a filter treats as false.  A path read with ?. is none instead,
/// and none is unequal to every other value, so only equality with a
/// literal other than none rejects it.
fn rejects_missing(e: &Expr, alias: &str) -> bool {
    split_predicate_ref(e).into_iter().any(|conjunct| {
        let Expr::BinaryExpr(b) = conjunct else {
            return false;
        };
        let (Some(lhs), Some(rhs)) = (&b.lhs, &b.rhs) else {
            return false;
        };
        matches!(b.op.as_str(), "==" | "!=" | "<" | "<=" | ">" | ">=")
            && (compares_missing(&b.op, lhs, rhs, alias)
                || compares_missing(&b.op, rhs, lhs, alias))
    })
}

/// Reports whether comparison "path op other" is never true when field
/// `alias` is missing, where `path` is a path under `alias`.
fn compares_missing(op: &str, path: &Expr, other: &Expr, alias: &str) -> bool {
    let Expr::ThisExpr(this) = path else {
        return false;
    };
    if this.chain.first().is_none_or(|e| e.id != alias) {
        return false;
    }
    if this.chain.iter().any(|e| e.noneish) {
        return op == "==" && matches!(other, Expr::PrimitiveExpr(lit) if lit.value != "none");
    }
    true
}

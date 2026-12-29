//! Lifting equality filters into joins and turning joins into hash joins.
//!
//! Go: `compiler/optimizer/join.go`.

use superdb_dag::{Expr, Field, HashJoinOp, Op, RecordExpr, Seq};

use super::walk::{ExprFn, OpFn, SeqFn, walk_expr, walk_ops, walk_seq};
use super::{
    Optimizer, build_conjunction, new_binary, new_filter, pushable_sides, split_predicate,
};
use crate::semantic::grow;

pub(super) fn lift_filters_into_joins(mut seq: Seq) -> Seq {
    // Go's loop leaves its index at the last position it tried when no
    // position matches, where the lifting below changes nothing, so this
    // just finds the first match.
    let n = seq.len().saturating_sub(3);
    let Some(i) = (0..n).find(|&i| {
        matches!(seq[i], Op::ForkOp(_))
            && matches!(seq[i + 1], Op::JoinOp(_))
            && matches!(seq[i + 2], Op::FilterOp(_))
    }) else {
        return seq;
    };
    let Op::FilterOp(filter) = &seq[i + 2] else {
        unreachable!()
    };
    let Some(expr) = filter.expr.clone() else {
        return seq;
    };
    let input = split_predicate(expr);
    let n_in = input.len();
    let mut exprs = Vec::new();
    for e in input {
        if let Expr::BinaryExpr(b) = &e
            && b.op == "=="
            && let (Some(lhs), Some(rhs)) = (&b.lhs, &b.rhs)
            && lift_filter_into_join(&mut seq[i..], lhs.clone(), rhs.clone())
        {
            continue;
        }
        exprs.push(e);
    }
    if exprs.is_empty() {
        seq.remove(i + 2);
    } else if exprs.len() != n_in {
        seq[i + 2] = new_filter(build_conjunction(exprs));
    }
    seq
}

fn lift_filter_into_join(seq: &mut [Op], lhs: Expr, rhs: Expr) -> bool {
    grow(|| {
        if seq.len() < 2 {
            // Go indexes past the end of the path and panics.
            return false;
        }
        let (front, rest) = seq.split_at_mut(1);
        let (Op::ForkOp(fork), Op::JoinOp(join)) = (&mut front[0], &mut rest[0]) else {
            return false;
        };
        if fork.paths.len() != 2 {
            // Go panics.
            return false;
        }
        let (Some(lhs_first), Some(rhs_first)) = (
            first_this_path_component(&lhs),
            first_this_path_component(&rhs),
        ) else {
            return false;
        };
        let (push_left, push_right) = pushable_sides(&join.style);
        if lhs_first == rhs_first {
            let mut lhs = lhs;
            let mut rhs = rhs;
            strip_first_this_path_component(&mut lhs);
            strip_first_this_path_component(&mut rhs);
            if lhs_first == join.left_alias && push_left {
                return lift_filter_into_join(&mut fork.paths[0], lhs, rhs);
            }
            if lhs_first == join.right_alias && push_right {
                return lift_filter_into_join(&mut fork.paths[1], lhs, rhs);
            }
            return false;
        }
        if !push_left || !push_right {
            // Moving the predicate into the condition of an outer or anti
            // join would turn the values it removes into unmatched values.
            return false;
        }
        let (lhs_first, rhs_first, lhs, rhs) = if lhs_first != join.left_alias {
            (rhs_first, lhs_first, rhs, lhs)
        } else {
            (lhs_first, rhs_first, lhs, rhs)
        };
        if lhs_first != join.left_alias || rhs_first != join.right_alias {
            return false;
        }
        let mut cond = new_binary("==", lhs, rhs);
        if let Some(c) = join.cond.take() {
            cond = new_binary("and", c, cond);
        }
        join.cond = Some(cond);
        true
    })
}

impl Optimizer<'_> {
    /// Moves the conjuncts that aren't equalities between the two sides out
    /// of the condition of each join that also has such an equality, so that
    /// [`replace_join_with_hash_join`] can hash the equalities rather than
    /// leave a nested loop join to compare every pair of rows.
    ///
    /// For an inner join, they move to a filter after the join.  For an outer
    /// or anti join, that would drop the rows it keeps as unmatched, but a
    /// conjunct on only the other side's input can filter that input, since a
    /// row it rejects matches nothing.  Other conjuncts stay, and so does the
    /// nested loop join.
    pub(super) fn split_join_conditions(&self, seq: &mut Seq) {
        walk_seq(
            seq,
            &mut SeqFn(|seq: &mut Seq| {
                // Go backward, as this may insert a filter after a join.
                for i in (0..seq.len().saturating_sub(1)).rev() {
                    if let Some(filter) = self.split_join_condition(&mut seq[i..]) {
                        seq.insert(i + 2, filter);
                    }
                }
            }),
        );
    }

    /// Splits the condition of the join at `seq[1]` after the fork at
    /// `seq[0]`, if they are such, and returns the filter to put after it.
    fn split_join_condition(&self, seq: &mut [Op]) -> Option<Op> {
        let [Op::ForkOp(fork), Op::JoinOp(join), ..] = seq else {
            return None;
        };
        if fork.paths.len() != 2 {
            return None;
        }
        let cond = join.cond.as_ref()?;
        // Moving a volatile call would change how many times it's called.
        if self.volatile.call(cond) {
            return None;
        }
        let (keys, rest): (Vec<Expr>, Vec<Expr>) = split_predicate(cond.clone())
            .into_iter()
            .partition(|e| equi_join_key_exprs(e, &join.left_alias, &join.right_alias).is_some());
        if keys.is_empty() || rest.is_empty() {
            return None;
        }
        let (path, alias) = match join.style.as_str() {
            "inner" => {
                join.cond = Some(build_conjunction(keys));
                return Some(new_filter(build_conjunction(rest)));
            }
            "left" | "anti" => (1, &join.right_alias),
            "right" => (0, &join.left_alias),
            _ => return None,
        };
        let mut conds = keys;
        for e in rest {
            match self.implied_filter(alias, &e) {
                Some((filter, true)) => fork.paths[path].push(new_filter(filter)),
                _ => conds.push(e),
            }
        }
        join.cond = Some(build_conjunction(conds));
        None
    }
}

pub(super) fn replace_join_with_hash_join(seq: &mut Seq) {
    walk_ops(
        seq,
        &mut OpFn(|op: &mut Op| {
            let Op::JoinOp(j) = op else {
                return;
            };
            let Some(cond) = &j.cond else {
                // Go's equiJoinKeyExprs rejects the nil condition.
                return;
            };
            let mut lefts = Vec::new();
            let mut rights = Vec::new();
            for e in split_predicate(cond.clone()) {
                let Some((left, right)) = equi_join_key_exprs(&e, &j.left_alias, &j.right_alias)
                else {
                    return;
                };
                lefts.push(left);
                rights.push(right);
            }
            let (left, right, tuple) = if lefts.len() == 1 {
                (lefts.pop().unwrap(), rights.pop().unwrap(), false)
            } else {
                // XXX Perhaps we should merge record expressions?
                (build_tuple(lefts), build_tuple(rights), true)
            };
            let style = if j.style == "cross" {
                "inner".to_string()
            } else {
                j.style.clone()
            };
            *op = HashJoinOp {
                style,
                left_alias: j.left_alias.clone(),
                right_alias: j.right_alias.clone(),
                left_key: Some(left),
                right_key: Some(right),
                tuple,
            }
            .into();
        }),
    );
}

fn build_tuple(exprs: Vec<Expr>) -> Expr {
    let elems = exprs
        .into_iter()
        .enumerate()
        .map(|(i, e)| {
            Field {
                name: format!("c{i}"),
                value: Some(e),
            }
            .into()
        })
        .collect();
    RecordExpr { elems }.into()
}

fn equi_join_key_exprs(e: &Expr, left_alias: &str, right_alias: &str) -> Option<(Expr, Expr)> {
    let Expr::BinaryExpr(b) = e else {
        return None;
    };
    if b.op != "==" {
        return None;
    }
    let (lhs, rhs) = (b.lhs.as_ref()?, b.rhs.as_ref()?);
    let lhs_first = first_this_path_component(lhs)?;
    let rhs_first = first_this_path_component(rhs)?;
    let (lhs_first, rhs_first, lhs, rhs) = if lhs_first != left_alias {
        (rhs_first, lhs_first, rhs, lhs)
    } else {
        (lhs_first, rhs_first, lhs, rhs)
    };
    if lhs_first != left_alias || rhs_first != right_alias {
        return None;
    }
    // This next step mutates the expressions, so it works on copies.
    let mut lhs = lhs.clone();
    let mut rhs = rhs.clone();
    strip_first_this_path_component(&mut lhs);
    strip_first_this_path_component(&mut rhs);
    Some((lhs, rhs))
}

/// Returns the first component common to every path of this in `e`, if
/// such a common first component exists.  (Go's first path decides the
/// prefix unless its component is "", in which case the next one does.)
fn first_this_path_component(e: &Expr) -> Option<String> {
    let mut prefix = String::new();
    let mut ok = false;
    let mut empty = false;
    let mut e = e.clone();
    walk_expr(
        &mut e,
        &mut ExprFn(|e: &mut Expr| {
            let Expr::ThisExpr(t) = e else {
                return;
            };
            let Some(first) = t.chain.first() else {
                // Go indexes the empty path and panics.
                empty = true;
                return;
            };
            if prefix.is_empty() {
                prefix = first.id.clone();
                ok = true;
            } else if prefix != first.id {
                ok = false;
            }
        }),
    );
    (ok && !empty).then_some(prefix)
}

/// Removes the first component of every path of this in `e`.
pub(super) fn strip_first_this_path_component(e: &mut Expr) {
    walk_expr(
        e,
        &mut ExprFn(|e: &mut Expr| {
            if let Expr::ThisExpr(t) = e
                && !t.chain.is_empty()
            {
                t.chain.remove(0);
            }
        }),
    );
}

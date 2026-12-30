//! Rewriting expressions in terms of an aggregation's groupings.
//!
//! Go: `compiler/semantic/projection.go`.

use super::Translator;
use super::compare::eq_expr;
use super::scope::quote;
use super::sem::{self, Expr};
use super::sql::{ExprLoc, agg_tmp, group_tmp};

pub fn replace_groupings(t: &mut Translator, input: Expr, groupings: &[ExprLoc]) -> (Expr, bool) {
    let mut ok = true;
    let mut errs = Vec::new();
    let out = expr_walk(input, &mut |e: Expr| {
        if let Some(i) = expr_match(&e, groupings) {
            return (
                sem::new_this(e.node(), sem::new_chain(&["g".to_string(), group_tmp(i)])),
                true,
            );
        }
        match &e {
            Expr::This(this) => {
                if let Some(first) = this.chain.first() {
                    // Go panics on a first element other than in, out, or g,
                    // which can't happen in a select scope.
                    if first.id == "in" {
                        ok = false;
                        let last = &this.chain[this.chain.len() - 1].id;
                        errs.push((
                            this.node,
                            format!("column {} must appear in GROUP BY clause", quote(last)),
                        ));
                        return (e, true);
                    }
                }
                (e, false)
            }
            Expr::AggRef(r) => (
                sem::new_this(r.node, sem::new_chain(&["g".to_string(), agg_tmp(r.index)])),
                false,
            ),
            // Go panics on an AggFunc since all of them should have been
            // turned into AggRefs before this is called.
            _ => (e, false),
        }
    });
    for (loc, err) in errs {
        t.error(loc, err);
    }
    (out, ok)
}

pub fn expr_match(target: &Expr, exprs: &[ExprLoc]) -> Option<usize> {
    exprs.iter().position(|e| eq_expr(target, &e.expr))
}

pub type ExprVisitor<'a> = dyn FnMut(Expr) -> (Expr, bool) + 'a;

/// Walks `e` in place.  (sem::Expr implements `Drop`, so its parts can't
/// be moved out of it.)
fn walk_mut(e: &mut Expr, visit: &mut ExprVisitor) {
    let old = std::mem::replace(e, Expr::bad());
    *e = expr_walk(old, visit);
}

fn walk_opt(e: &mut Option<sem::BExpr>, visit: &mut ExprVisitor) {
    if let Some(e) = e {
        walk_mut(e, visit);
    }
}

fn walk_all(es: &mut [Expr], visit: &mut ExprVisitor) {
    for e in es {
        walk_mut(e, visit);
    }
}

pub fn expr_walk(e: Expr, visit: &mut ExprVisitor) -> Expr {
    super::grow(|| expr_walk_inner(e, visit))
}

fn expr_walk_inner(e: Expr, visit: &mut ExprVisitor) -> Expr {
    let (mut e, stop) = visit(e);
    if stop {
        return e;
    }
    match &mut e {
        Expr::AggFunc(e) => {
            walk_opt(&mut e.expr, visit);
            walk_all(&mut e.params, visit);
            walk_opt(&mut e.filter, visit);
        }
        Expr::Array(e) => walk_array_elems(&mut e.elems, visit),
        Expr::Binary(e) => {
            walk_mut(&mut e.lhs, visit);
            walk_mut(&mut e.rhs, visit);
        }
        Expr::Call(e) => walk_all(&mut e.args, visit),
        Expr::Cond(e) => {
            walk_mut(&mut e.cond, visit);
            walk_mut(&mut e.then, visit);
            walk_opt(&mut e.else_, visit);
        }
        Expr::Dot(e) => walk_mut(&mut e.lhs, visit),
        Expr::Index(e) => {
            walk_mut(&mut e.expr, visit);
            walk_mut(&mut e.index, visit);
        }
        Expr::IsNull(e) => walk_mut(&mut e.expr, visit),
        Expr::TypeAssert(e) => {
            walk_mut(&mut e.expr, visit);
            walk_mut(&mut e.typ, visit);
        }
        Expr::Match(e) => {
            walk_mut(&mut e.expr, visit);
            for c in &mut e.cases {
                walk_mut(&mut c.typ, visit);
                walk_mut(&mut c.input, visit);
                walk_mut(&mut c.expr, visit);
            }
            walk_opt(&mut e.else_input, visit);
            walk_opt(&mut e.else_, visit);
        }
        Expr::MapCall(e) => walk_mut(&mut e.expr, visit),
        Expr::Map(e) => {
            for ent in &mut e.entries {
                walk_mut(&mut ent.key, visit);
                walk_mut(&mut ent.value, visit);
            }
        }
        Expr::Record(e) => {
            for elem in &mut e.elems {
                match elem {
                    sem::RecordElem::Field(f) => walk_mut(&mut f.value, visit),
                    sem::RecordElem::Spread(s) => walk_mut(&mut s.expr, visit),
                }
            }
        }
        Expr::RegexpMatch(e) => walk_mut(&mut e.expr, visit),
        Expr::RegexpSearch(e) => walk_mut(&mut e.expr, visit),
        Expr::SearchTerm(e) => walk_mut(&mut e.expr, visit),
        Expr::SemiJoin(e) => {
            walk_mut(&mut e.ref_, visit);
            walk_mut(&mut e.join, visit);
            walk_mut(&mut e.pred, visit);
        }
        Expr::Set(e) => walk_array_elems(&mut e.elems, visit),
        Expr::Slice(e) => {
            walk_mut(&mut e.expr, visit);
            walk_opt(&mut e.from, visit);
            walk_opt(&mut e.to, visit);
        }
        Expr::Unary(e) => walk_mut(&mut e.operand, visit),
        // Go doesn't traverse a subquery ("XXX This might need to be
        // traversed?").
        Expr::AggRef(_)
        | Expr::Bad(_)
        | Expr::FuncRef(_)
        | Expr::Primitive(_)
        | Expr::Subquery(_)
        | Expr::This(_)
        | Expr::Type(_) => {}
    }
    e
}

fn walk_array_elems(elems: &mut [sem::ArrayElem], visit: &mut ExprVisitor) {
    for elem in elems {
        match elem {
            sem::ArrayElem::Spread(s) => walk_mut(&mut s.expr, visit),
            sem::ArrayElem::Expr(x) => walk_mut(&mut x.expr, visit),
        }
    }
}

/// Calls `visit` on each `this` expression in `e`.
pub fn walk_this(e: &Expr, visit: &mut dyn FnMut(&sem::ThisExpr)) {
    expr_walk(e.clone(), &mut |e| {
        if let Expr::This(this) = &e {
            visit(this);
        }
        (e, false)
    });
}

//! rungen for the aggregate operator (the vector half of Go's
//! `compileVamAggregate` and `compileVamAgg` in `compiler/rungen/vop.go`).

use superdb_dag as dag;

use super::Builder;
use crate::error::{Error, Result};
use crate::expr::BoxEval;
use crate::expr::agg::new_pattern;
use crate::expr::aggregator::{Aggregator, NoRipEval};
use crate::op::aggregate::{Aggregate, ScalarAggregate, Segmented};
use crate::vio::BoxPuller;

/// The path of an assignment's lval, which must be a field (Go asserts
/// this and panics otherwise).
fn lval_path(lhs: &Option<dag::Expr>, what: &str) -> Result<Vec<String>> {
    match lhs {
        Some(dag::Expr::ThisExpr(t)) => Ok(t.chain.iter().map(|e| e.id.clone()).collect()),
        _ => Err(Error::new(format!("invalid lval in {what}"))),
    }
}

impl Builder {
    /// Go's `compileVamAggregate`.
    pub(super) fn compile_aggregate(
        &mut self,
        s: &dag::AggregateOp,
        parent: BoxPuller,
    ) -> Result<BoxPuller> {
        let mut agg_names = Vec::new();
        let mut agg_exprs = Vec::new();
        let mut aggs = Vec::new();
        for a in &s.aggs {
            let (name, ag) = self.compile_aggregation(a)?;
            agg_names.push(name);
            let mut lhs = self.compile_expr_opt(&a.lhs)?;
            if ag.no_rip {
                lhs = Box::new(NoRipEval(lhs));
            }
            aggs.push(ag);
            agg_exprs.push(lhs);
        }
        let mut key_names = Vec::new();
        let mut key_exprs = Vec::new();
        for a in &s.keys {
            key_names.push(lval_path(&a.lhs, "grouping key")?);
            key_exprs.push(self.compile_expr_opt(&a.rhs)?);
        }
        let rctx = self.rctx.clone();
        if key_exprs.is_empty() {
            return Ok(Box::new(ScalarAggregate::new(
                &rctx,
                parent,
                aggs,
                agg_names,
                agg_exprs,
                s.partials_in,
                s.partials_out,
            )?));
        }
        Ok(Box::new(Aggregate::new(
            &rctx,
            parent,
            agg_names,
            agg_exprs,
            aggs,
            key_names,
            key_exprs,
            s.partials_in,
            s.partials_out,
        )?))
    }

    /// The path of the result of the aggregation `a` and its function.
    fn compile_aggregation(&mut self, a: &dag::Assignment) -> Result<(Vec<String>, Aggregator)> {
        let name = lval_path(&a.lhs, "aggregation")?;
        let Some(dag::Expr::AggExpr(rhs)) = &a.rhs else {
            return Err(Error::new(
                "internal error: aggregation is not an aggregate function call",
            ));
        };
        Ok((name, self.compile_agg(rhs)?))
    }

    /// The aggregates `aggs`, without keys, of the body of a subquery that's
    /// evaluated a vector at a time (see [`Segmented`]).
    pub(super) fn compile_segmented(
        &mut self,
        aggs: &[dag::Assignment],
        exact: bool,
    ) -> Result<Segmented> {
        let mut names = Vec::with_capacity(aggs.len());
        let mut funcs = Vec::with_capacity(aggs.len());
        for a in aggs {
            let (name, ag) = self.compile_aggregation(a)?;
            names.push(name);
            funcs.push(ag);
        }
        Segmented::new(&self.rctx, funcs, &names, exact)
    }

    /// Go's `compileVamAgg`.
    fn compile_agg(&mut self, ag: &dag::AggExpr) -> Result<Aggregator> {
        let name = &ag.name;
        let arg: Option<BoxEval> = match &ag.expr {
            Some(e) => Some(self.compile_expr(e)?),
            None => None,
        };
        let filter = match &ag.filter {
            Some(e) => Some(self.compile_expr(e)?),
            None => None,
        };
        let mut params = Vec::new();
        for p in &ag.params {
            let dag::Expr::PrimitiveExpr(lit) = p else {
                return Err(Error::new(format!("{name}: parameter must be a constant")));
            };
            params.push(superdb::sup::parse_value(&self.rctx.sctx, &lit.value)?);
        }
        let pattern = new_pattern(&self.rctx, name, ag.distinct, ag.expr.is_some(), &params)?;
        Ok(Aggregator::new(
            &self.rctx,
            name,
            ag.distinct,
            arg,
            filter,
            pattern,
        ))
    }
}

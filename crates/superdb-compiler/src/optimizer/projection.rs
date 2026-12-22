//! Pushing the demand on scans down into them as projections.
//!
//! Go: `compiler/optimizer/projection.go`.

use superdb_dag::{Op, Pushdown, ScanFilter, Seq};

use super::demand::{self as dm, Demand};
use super::demand_analysis::{DemandTable, demand_for_expr};
use super::projection_tree::flatten_asserts;
use super::walk::{OpFn, walk_ops};

/// Pushes the demand in `table` down into the scans of `seq` so they read
/// only the fields that are needed.  (Go ranges over the table; this walks
/// `seq` and looks up each scan there.)
pub(super) fn set_projections(seq: &mut Seq, table: &DemandTable) {
    walk_ops(
        seq,
        &mut OpFn(|op: &mut Op| {
            let Some(downstream) = table.get(op) else {
                return;
            };
            let downstream = downstream.clone();
            match op {
                Op::FileScan(o) => set_pushdown_projections(&mut o.pushdown, &downstream),
                Op::SeqScan(o) => set_pushdown_projections(&mut o.pushdown, &downstream),
                _ => {}
            }
        }),
    );
}

/// Sets the projections of `p` and its filters given the demand
/// downstream of the scan.
fn set_pushdown_projections(p: &mut Pushdown, downstream: &Demand) {
    if let Some(mf) = &mut p.meta_filter {
        mf.has_projection = true;
        mf.projection = dm::fields(&dm::without_types(demand_for_expr(mf.expr.as_ref())));
    }
    if let Some(df) = &mut p.data_filter {
        // The filters don't use projections with assertions.
        let expr_demand = dm::without_asserts(demand_for_expr(df.expr.as_ref()));
        if dm::is_all(&expr_demand) {
            // If the predicate wants to look at the entire this, then it is
            // a candidate for search.  We don't check for sure if it is and
            // let the compiler do that later, but this dataflow analysis
            // here lets us put the candidate in place.
            p.search_filter = Some(ScanFilter {
                has_projection: false,
                projection: Vec::new(),
                type_projection: Vec::new(),
                shallow_type_projection: Vec::new(),
                expr: df.expr.clone(),
            });
        } else {
            df.has_projection = true;
            df.projection = dm::fields(&expr_demand);
            df.type_projection = dm::type_fields(&expr_demand);
            df.shallow_type_projection = dm::shallow_type_fields(&expr_demand);
        }
    }
    p.has_projection = !dm::is_all(downstream);
    p.projection = dm::fields(downstream);
    p.type_projection = dm::type_fields(downstream);
    p.shallow_type_projection = dm::shallow_type_fields(downstream);
    p.assert_projection = flatten_asserts(dm::assert_projection(downstream).as_deref());
    p.guard_projection = dm::guard_paths(downstream)
        .into_iter()
        .map(|(path, g)| superdb_dag::GuardPath {
            path,
            non_record: g.non_record,
            has: g.has.into_iter().collect(),
        })
        .collect();
}

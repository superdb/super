//! Removing the fields of record expressions that nothing downstream
//! needs.
//!
//! Go: `compiler/optimizer/deadfields.go`.

use std::collections::HashSet;

use superdb_dag::{Expr, FuncDef, Op, RecordElem, Seq};

use super::demand::{self as dm, Demand};
use super::demand_analysis::DemandTable;
use super::walk::{OpFn, walk_ops};
use crate::semantic::functions::is_volatile;
use crate::semantic::grow;

/// Removes the fields of record expressions in values operators that are
/// not needed downstream according to `table` so that their inputs are not
/// demanded upstream.  Returns true if anything was removed, in which case
/// `table` is stale and should be recomputed since removing fields can
/// reduce the demand on operators further upstream.
///
/// Go ranges over the table; this walks `seq`, which the table was
/// computed for, and looks up each values operator there.
pub(super) fn remove_dead_fields(seq: &mut Seq, table: &DemandTable, vol: &Volatile) -> bool {
    let mut changed = false;
    walk_ops(
        seq,
        &mut OpFn(|op: &mut Op| {
            let Some(downstream) = table.get(op) else {
                return;
            };
            let Op::ValuesOp(values) = op else {
                return;
            };
            for e in values.exprs.iter_mut() {
                if remove_dead_fields_from_expr(e, downstream, vol) {
                    changed = true;
                }
            }
        }),
    );
    changed
}

/// Removes the fields of the record expressions of `e` that are not needed
/// by `downstream` and returns true if anything was removed.
fn remove_dead_fields_from_expr(e: &mut Expr, downstream: &Demand, vol: &Volatile) -> bool {
    grow(|| {
        let Expr::RecordExpr(rec) = e else {
            return false;
        };
        if dm::is_all(downstream) {
            return false;
        }
        let mut changed = false;
        let elems = std::mem::take(&mut rec.elems);
        for mut elem in elems {
            if let RecordElem::Field(f) = &mut elem {
                let d = dm::get_key(downstream, &f.name);
                if dm::is_none(&d) && !f.value.as_ref().is_some_and(|e| vol.call(e)) {
                    changed = true;
                    continue;
                }
                if let Some(value) = &mut f.value
                    && remove_dead_fields_from_expr(value, &d, vol)
                {
                    changed = true;
                }
            }
            rec.elems.push(elem);
        }
        changed
    })
}

/// The user-defined functions of a DAG whose calls are volatile: those
/// whose bodies call a volatile built-in (see `functions::is_volatile`) or,
/// transitively, another such function.  Go treats every user-defined
/// function as not volatile, so the optimizer drops or repeats the calls
/// in its body (port/DIVERGENCES.md, "optimizer: volatile calls in a
/// user-defined function are dropped or repeated").
#[derive(Default)]
pub(super) struct Volatile {
    funcs: HashSet<String>,
}

impl Volatile {
    pub(super) fn new(funcs: &[FuncDef]) -> Volatile {
        let mut v = Volatile::default();
        // Each pass adds the functions that call one found so far, so this
        // ends, recursive functions included, when a pass adds none.
        loop {
            let before = v.funcs.len();
            for f in funcs {
                if !v.funcs.contains(&f.tag) && f.expr.as_ref().is_some_and(|e| v.call(e)) {
                    v.funcs.insert(f.tag.clone());
                }
            }
            if v.funcs.len() == before {
                return v;
            }
        }
    }

    fn is_volatile(&self, tag: &str) -> bool {
        is_volatile(tag) || self.funcs.contains(tag)
    }

    /// Go's `hasVolatileCall`: returns true if `e` calls a volatile
    /// function, which must be called once wherever `e` is evaluated,
    /// whether or not its value is needed (e.g., for put's side effect),
    /// and not called again where its value is used (e.g., so that a uuid
    /// has one value).
    pub(super) fn call(&self, e: &Expr) -> bool {
        let mut e = e.clone();
        let mut found = false;
        super::walk::walk_expr(&mut e, &mut VolatileFinder(self, &mut found));
        found
    }
}

struct VolatileFinder<'a>(&'a Volatile, &'a mut bool);

impl super::walk::Visitor for VolatileFinder<'_> {
    fn expr(&mut self, e: &mut Expr) {
        if let Expr::CallExpr(call) = e
            && self.0.is_volatile(&call.tag)
        {
            *self.1 = true;
        }
    }
    fn lambda(&mut self, call: &mut superdb_dag::CallExpr) {
        if self.0.is_volatile(&call.tag) {
            *self.1 = true;
        }
    }
}

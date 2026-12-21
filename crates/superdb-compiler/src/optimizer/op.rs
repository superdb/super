//! How operators change the sort order of their input.
//!
//! Go: `compiler/optimizer/op.go`.  Go's `field.Path` is a slice whose nil
//! value (no path, as `fieldOf` returns for an expression that isn't a
//! path) differs from its empty value (the path of `this`) except to
//! `Path.Equal`, so here a path that may be nil is an `Option`, and
//! [`path_eq`] compares as `Equal` does.

use std::collections::HashMap;

use superdb_dag::{AggregateOp, Assignment, Expr, Op, RecordElem, RecordExpr, SortExpr, Which};

use super::sortkey::{SortKey, SortKeys};
use super::{Optimizer, chain_path, new_this_path};
use crate::semantic::grow;

type Path = Vec<String>;

/// Go's `Path.Equal` of `a`, which may be nil, and `b`.
pub(super) fn path_eq(a: Option<&[String]>, b: &[String]) -> bool {
    a.unwrap_or_default() == b
}

/// Go's `Path.HasPrefix`.
fn has_prefix(path: &[String], prefix: &[String]) -> bool {
    path.starts_with(prefix)
}

impl Optimizer<'_> {
    /// Returns how an input order maps to an output order based on the
    /// semantics of the operator.  Note that an order can go from unknown
    /// to known (e.g., sort) or from known to unknown (e.g., conflicting
    /// parallel paths).
    pub(super) fn analyze_sort_keys(&self, op: &Op, input: &SortKeys) -> Result<SortKeys, String> {
        match op {
            // Ignore the input and just return the sort order of the table.
            Op::TableScan(o) => return self.sort_key(&o.id),
            Op::SortOp(o) => return Ok(sort_keys_of_sort_exprs(&o.exprs)),
            Op::TopOp(o) => return Ok(sort_keys_of_sort_exprs(&o.exprs)),
            _ => {}
        }
        if input.is_empty() {
            return Ok(Vec::new());
        }
        Ok(match op {
            // This shouldn't happen.
            Op::ListerScan(_) => {
                return Err("internal error: dag.Lister encountered in anaylzeSortKeys".into());
            }
            Op::FilterOp(_)
            | Op::HeadOp(_)
            | Op::InferOp(_)
            | Op::PassOp(_)
            | Op::UniqOp(_)
            | Op::TailOp(_)
            | Op::FuseOp(_)
            | Op::OutputOp(_) => input.clone(),
            Op::ValuesOp(o) => {
                let [Expr::RecordExpr(rec)] = o.exprs.as_slice() else {
                    return Ok(Vec::new());
                };
                let Some(assignments) = record_assignments(rec, &[], Vec::new()) else {
                    return Ok(Vec::new());
                };
                // Each key's order survives independently but the order of
                // a secondary key is meaningful only if the keys before it
                // survive.  Values keeps only the fields it assigns, so a
                // key survives only as one of them.
                let mut out = Vec::new();
                for key in input {
                    let keys = analyze_assignments(&assignments, std::slice::from_ref(key));
                    if keys.is_empty()
                        || !assignments
                            .iter()
                            .any(|a| path_eq(field_of(a.lhs.as_ref()).as_deref(), &keys[0].path))
                    {
                        break;
                    }
                    out.extend(keys);
                }
                out
            }
            Op::DropOp(o) => {
                let paths: Vec<Option<Path>> = o.args.iter().map(|f| field_of(Some(f))).collect();
                truncate_sort_keys(input, &paths)
            }
            Op::RenameOp(o) => {
                let mut out = input.clone();
                for a in &o.args {
                    let (Some(lhs), Some(rhs)) =
                        (field_of(a.lhs.as_ref()), field_of(a.rhs.as_ref()))
                    else {
                        return Ok(Vec::new());
                    };
                    // Keys under the destination are clobbered unless
                    // they're also under the source.
                    if let Some(k) = out
                        .iter()
                        .position(|key| overlaps(&key.path, &lhs) && !has_prefix(&key.path, &rhs))
                    {
                        out.truncate(k);
                    }
                    // Keys under the source move to the destination.
                    for key in out.iter_mut() {
                        if has_prefix(&key.path, &rhs) {
                            let mut path = lhs.clone();
                            path.extend_from_slice(&key.path[rhs.len()..]);
                            *key = SortKey::new(key.order, path);
                        }
                    }
                }
                out
            }
            // The output is in the order of the primary grouping key only.
            Op::AggregateOp(o) => {
                if is_key_of_aggregate(o, input) {
                    input[..1].to_vec()
                } else {
                    Vec::new()
                }
            }
            Op::PutOp(o) => {
                let paths: Vec<Option<Path>> =
                    o.args.iter().map(|a| field_of(a.lhs.as_ref())).collect();
                truncate_sort_keys(input, &paths)
            }
            _ => Vec::new(),
        })
    }
}

/// Returns the keys of `input` that precede the first key that is changed
/// by an assignment to or removal of any of `paths` since the order of a
/// key is meaningful only if the keys before it are unchanged.  A nil path
/// is presumed to change any key.
fn truncate_sort_keys(input: &SortKeys, paths: &[Option<Path>]) -> SortKeys {
    for (k, key) in input.iter().enumerate() {
        for path in paths {
            if path.as_ref().is_none_or(|p| overlaps(&key.path, p)) {
                return input[..k].to_vec();
            }
        }
    }
    input.clone()
}

/// Returns true if a change to either path changes the other.
fn overlaps(a: &[String], b: &[String]) -> bool {
    has_prefix(a, b) || has_prefix(b, a)
}

/// Returns the sort keys for the longest prefix of `exprs` that are field
/// references.
pub(super) fn sort_keys_of_sort_exprs(exprs: &[SortExpr]) -> SortKeys {
    let mut keys = Vec::new();
    for e in exprs {
        let Some(key) = sort_key_of_expr(e.key.as_ref(), e.order) else {
            break;
        };
        keys.push(key);
    }
    keys
}

fn sort_key_of_expr(e: Option<&Expr>, order: Which) -> Option<SortKey> {
    Some(SortKey::new(order, field_of(e)?))
}

/// Returns true iff any of `a`'s grouping keys is the same as the given
/// primary-key sort order or an order-preserving function thereof.
pub(super) fn is_key_of_aggregate(a: &AggregateOp, input: &SortKeys) -> bool {
    let Some(first) = input.first() else {
        return false;
    };
    let key = &first.path;
    for k in &a.keys {
        let grouping_key = field_of(k.lhs.as_ref());
        if path_eq(grouping_key.as_deref(), key) {
            let rhs = field_of(k.rhs.as_ref());
            if path_eq(rhs.as_deref(), key)
                || order_preserving_call(k.rhs.as_ref(), grouping_key.as_deref())
            {
                return true;
            }
        }
    }
    false
}

fn order_preserving_call(e: Option<&Expr>, key: Option<&[String]>) -> bool {
    let Some(Expr::CallExpr(call)) = e else {
        return false;
    };
    // There are probably other functions we could cover.  It would be good
    // if the function declaration included the info we need here.  See
    // issue #2660.
    matches!(call.tag.as_str(), "bucket" | "ceil" | "floor" | "round")
        && !call.args.is_empty()
        && path_eq(
            field_of(call.args.first()).as_deref(),
            key.unwrap_or_default(),
        )
}

/// A very simple data flow analysis of `assignments` that tracks the known
/// order of the primary key of `sort_keys` through a scoreboard.  If on
/// exit there is more than one field of known order, this returns unknown
/// (no keys) as a conservative stance to prevent any problematic
/// optimizations.  If there is precisely one, then that is the sort key
/// returned.  See issue #2756.
fn analyze_assignments(assignments: &[Assignment], sort_keys: &[SortKey]) -> SortKeys {
    let Some(first) = sort_keys.first() else {
        return Vec::new();
    };
    let key = &first.path;
    let mut scoreboard: HashMap<String, Path> = HashMap::new();
    scoreboard.insert(field_key(key), key.clone());
    for a in assignments {
        let Some(lhs) = field_of(a.lhs.as_ref()) else {
            // If we cannot statically determine the data flow, we give up
            // and return unknown.  This is overly conservative in general
            // and will miss optimization opportunities, e.g., we could do
            // dependency analysis of a complex RHS expression.
            return Vec::new();
        };
        let lhs_key = field_key(&lhs);
        let Some(rhs) = field_of(a.rhs.as_ref()) else {
            // If the RHS depends on a well-defined set of fields (none of
            // which are unambiguous like this.foo[this.bar]), and if all of
            // such dependencies do not have an order to preserve, then we
            // can continue along by clearing the LHS from the scoreboard
            // knowing that is being set to something that does not have a
            // defined order.
            let Some(dependencies) = fields_of(a.rhs.as_ref()) else {
                return Vec::new();
            };
            if dependencies
                .iter()
                .any(|d| scoreboard.contains_key(&field_key(d)))
            {
                // There's a dependency on an ordered field but we're not
                // sophisticated enough here to know if this preserves its
                // order...
                return Vec::new();
            }
            // There are no RHS dependencies on an ordered input.  Clobber
            // the LHS if present from the scoreboard and continue.
            scoreboard.remove(&lhs_key);
            continue;
        };
        if scoreboard.contains_key(&field_key(&rhs)) {
            scoreboard.insert(lhs_key, lhs);
            continue;
        }
        // LHS is in the scoreboard and the RHS isn't, so we know for sure
        // there is no ordering guarantee on the LHS field.  So clobber it
        // and continue.
        scoreboard.remove(&lhs_key);
    }
    if scoreboard.len() != 1 {
        return Vec::new();
    }
    let f = scoreboard.into_values().next().unwrap();
    vec![SortKey::new(first.order, f)]
}

/// Converts a record into an equivalent list of assignments.  Returns
/// `None` if `rec` contains a spread.
fn record_assignments(
    rec: &RecordExpr,
    path: &[String],
    mut out: Vec<Assignment>,
) -> Option<Vec<Assignment>> {
    grow(|| {
        for elem in &rec.elems {
            let RecordElem::Field(f) = elem else {
                return None;
            };
            let mut p = path.to_vec();
            p.push(f.name.clone());
            if let Some(Expr::RecordExpr(child)) = &f.value {
                out = record_assignments(child, &p, out)?;
                continue;
            }
            out.push(Assignment {
                lhs: Some(new_this_path(&p)),
                rhs: f.value.clone(),
            });
        }
        Some(out)
    })
}

fn field_key(f: &[String]) -> String {
    f.join("\x00")
}

/// Go's `fieldOf`: the path of `e` if it's a path of this, or nil.
pub(super) fn field_of(e: Option<&Expr>) -> Option<Path> {
    match e {
        Some(Expr::ThisExpr(this)) => Some(chain_path(&this.chain)),
        _ => None,
    }
}

/// Go's `FieldsOf`: the paths that `e` depends on, if it's made of paths,
/// literals, and the operators that combine them.
pub fn fields_of(e: Option<&Expr>) -> Option<Vec<Path>> {
    let mut out = Vec::new();
    fields_of_into(e?, &mut out)?;
    Some(out)
}

fn fields_of_into(e: &Expr, out: &mut Vec<Path>) -> Option<()> {
    grow(|| match e {
        Expr::SearchExpr(_) | Expr::PrimitiveExpr(_) => Some(()),
        Expr::ThisExpr(this) => {
            out.push(chain_path(&this.chain));
            Some(())
        }
        Expr::UnaryExpr(e) => fields_of_into(e.operand.as_ref()?, out),
        Expr::BinaryExpr(e) => {
            fields_of_into(e.lhs.as_ref()?, out)?;
            fields_of_into(e.rhs.as_ref()?, out)
        }
        Expr::RegexpMatchExpr(e) => fields_of_into(e.expr.as_ref()?, out),
        Expr::StringMatchExpr(e) => fields_of_into(e.expr.as_ref()?, out),
        // CondExpr, CallExpr, and the container expressions: finish with
        // issue #2756.
        _ => None,
    })
}

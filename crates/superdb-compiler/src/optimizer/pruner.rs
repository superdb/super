//! Pruners: predicates over an object's or frame's minimum and maximum
//! that rule it out of a scan.
//!
//! Go: `compiler/optimizer/pruner.go`.

use superdb_dag::{BinaryExpr, Expr, PrimitiveExpr, RecordElem, ScanFilter, ThisExpr, VectorElem};

use super::sortkey::{SortKeys, primary};
use super::stringmatch::regexp_prefix;
use super::{chain_path, new_binary, new_call, new_this_path, primitive};
use crate::semantic::grow;

pub(super) fn maybe_new_range_pruner(pred: Option<&Expr>, sort_keys: &SortKeys) -> Option<Expr> {
    match (primary(sort_keys), pred) {
        (Some(key), Some(pred)) => new_range_pruner(pred, &key.path),
        _ => None,
    }
}

/// Returns a new predicate based on the input predicate `pred` that when
/// applied to an input value (i.e., "this") with fields from/to, returns
/// true if comparisons in `pred` against literal values can for certain
/// rule out that `pred` would be true for any value in the from/to range.
/// From/to are presumed to be ordered according to the sort key.  This is
/// used to prune metadata objects from a scan when we know the sort key
/// range of the object could not satisfy the filter predicate of any of
/// the values in the object.
fn new_range_pruner(pred: &Expr, fld: &[String]) -> Option<Expr> {
    let min = new_call("superdefuse", vec![new_this_path(&["min".to_string()])]);
    let max = new_call("superdefuse", vec![new_this_path(&["max".to_string()])]);
    build_range_pruner(pred, fld, &min, &max)
}

/// Creates a DAG comparison expression that can evaluate whether a value
/// adhering to the from/to pattern can be excluded from a scan because the
/// expression `pred` would evaluate to false for all values of `fld` in
/// the from/to value range.  If a pruning decision cannot be reliably
/// determined then the return value is `None`.
fn build_range_pruner(pred: &Expr, fld: &[String], min: &Expr, max: &Expr) -> Option<Expr> {
    grow(|| {
        // If this isn't a binary predicate composed of comparison
        // operators, we simply punt here.  This doesn't mean we can't
        // optimize, because if the unknown part (from here) appears in the
        // context of an "and", then we can still prune the known side of
        // the "and" as implemented in the logic below.
        let Expr::BinaryExpr(e) = pred else {
            return None;
        };
        match e.op.as_str() {
            "and" => {
                // For an "and", if we know either side is prunable, then we
                // can prune because both conditions are required.  So we
                // "or" together the result when both sub-expressions are
                // valid.
                let lhs = e
                    .lhs
                    .as_ref()
                    .and_then(|l| build_range_pruner(l, fld, min, max));
                let rhs = e
                    .rhs
                    .as_ref()
                    .and_then(|r| build_range_pruner(r, fld, min, max));
                match (lhs, rhs) {
                    (None, rhs) => rhs,
                    (lhs, None) => lhs,
                    (Some(lhs), Some(rhs)) => Some(new_binary("or", lhs, rhs)),
                }
            }
            "or" => {
                // For an "or", if we know both sides are prunable, then we
                // can prune because either condition is required.  So we
                // "and" together the result when both sub-expressions are
                // valid.
                let lhs = build_range_pruner(e.lhs.as_ref()?, fld, min, max)?;
                let rhs = build_range_pruner(e.rhs.as_ref()?, fld, min, max)?;
                Some(new_binary("and", lhs, rhs))
            }
            "==" | "<" | "<=" | ">" | ">=" => {
                let (this, literal, op) = literal_comparison(e)?;
                if chain_path(&this.chain) != fld {
                    return None;
                }
                // At this point, we know we can definitely run a pruning
                // decision based on the literal value we found, the
                // comparison op, and the lower/upper bounds.
                Some(range_pruner_pred(op, literal, min, max))
            }
            _ => None,
        }
    })
}

fn range_pruner_pred(op: &str, literal: &PrimitiveExpr, min: &Expr, max: &Expr) -> Expr {
    let lit = || Expr::from(literal.clone());
    match op {
        // key < CONST
        "<" => compare("<=", lit(), min.clone()),
        // key <= CONST
        "<=" => compare("<", lit(), min.clone()),
        // key > CONST
        ">" => compare(">=", lit(), max.clone()),
        // key >= CONST
        ">=" => compare(">", lit(), max.clone()),
        // key == CONST
        _ => new_binary(
            "or",
            compare(">", min.clone(), lit()),
            compare("<", max.clone(), lit()),
        ),
    }
}

/// Returns a DAG expression for a standard comparison operator but uses a
/// call to the SuperSQL function "compare()" as standard comparisons do
/// not handle nullsmax or cross-type comparisons (which can arise when the
/// sort key value type changes).
fn compare(op: &str, lhs: Expr, rhs: Expr) -> Expr {
    let call = new_call("compare", vec![lhs, rhs, primitive("true")]);
    new_binary(op, call, primitive("0"))
}

/// Returns the field reference, literal, and operator of a comparison of a
/// field with a literal other than none, which a minimum and maximum can't
/// rule out since they omit nones (e.g., those of an optional field or
/// from ?. where a field is missing).
fn literal_comparison(e: &BinaryExpr) -> Option<(&ThisExpr, &PrimitiveExpr, &'static str)> {
    match (e.lhs.as_ref()?, e.rhs.as_ref()?) {
        (Expr::ThisExpr(lhs), Expr::PrimitiveExpr(rhs)) if rhs.value != "none" => {
            Some((lhs, rhs, comparator(&e.op)))
        }
        (Expr::PrimitiveExpr(lhs), Expr::ThisExpr(rhs)) if lhs.value != "none" => {
            Some((rhs, lhs, reverse_comparator(&e.op)))
        }
        _ => None,
    }
}

fn comparator(op: &str) -> &'static str {
    match op {
        "==" => "==",
        "<" => "<",
        "<=" => "<=",
        ">" => ">",
        _ => ">=",
    }
}

/// Go's `reverseComparator` for the comparisons that reach it.
fn reverse_comparator(op: &str) -> &'static str {
    match op {
        "==" => "==",
        "<" => ">",
        "<=" => ">=",
        ">" => "<",
        _ => "<=",
    }
}

/// Creates a metafilter without the projection.  The projection will be
/// added later when the demand is computed.
pub(super) fn new_meta_filter(pred: &Expr) -> Option<ScanFilter> {
    let e = new_metadata_pruner(pred)?;
    Some(ScanFilter {
        has_projection: false,
        projection: Vec::new(),
        type_projection: Vec::new(),
        expr: Some(e),
    })
}

fn new_metadata_pruner(pred: &Expr) -> Option<Expr> {
    grow(|| match pred {
        Expr::BinaryExpr(e) => meta_pruner_binary_expr(e),
        // Only a match can use the zone map.  A RegexpSearchExpr also
        // matches strings nested in a value, which its min and max don't
        // bound.
        Expr::RegexpMatchExpr(e) => meta_pruner_prefix(e.expr.as_ref(), &regexp_prefix(&e.pattern)),
        Expr::StringMatchExpr(e) => match e.op.as_str() {
            "equal" => match &e.expr {
                Some(Expr::ThisExpr(this)) => {
                    let lit = PrimitiveExpr {
                        value: superdb::sup::quoted_string(&e.literal),
                    };
                    Some(metadata_pruner_pred("==", this, &lit))
                }
                _ => None,
            },
            "prefix" => meta_pruner_prefix(e.expr.as_ref(), &e.literal),
            _ => None,
        },
        _ => None,
    })
}

/// Returns a pruner for strings at `e` starting with `prefix`, or `None`
/// if `e` isn't a field or `prefix` doesn't bound the strings.
fn meta_pruner_prefix(e: Option<&Expr>, prefix: &str) -> Option<Expr> {
    let Some(Expr::ThisExpr(this)) = e else {
        return None;
    };
    let max_prefix = regexp_max_prefix(prefix);
    if prefix.is_empty() || max_prefix.is_empty() {
        return None;
    }
    let min = primitive(&superdb::sup::quoted_string(prefix));
    let max = primitive(&superdb::sup::quoted_string(&max_prefix));
    Some(new_binary(
        "and",
        compare("<=", min, zone_map_this("max", this)),
        compare(">", max, zone_map_this("min", this)),
    ))
}

/// Go's `regexpMaxPrefix`: the least string greater than every string
/// starting with `s`, or "" if there's none.
fn regexp_max_prefix(s: &str) -> String {
    let mut s = s.to_string();
    while let Some(c) = s.pop() {
        if c == char::MAX {
            // Remove the last character and do this again.
            continue;
        }
        // Go's utf8.AppendRune writes U+FFFD for a surrogate.
        s.push(char::from_u32(c as u32 + 1).unwrap_or(char::REPLACEMENT_CHARACTER));
        return s;
    }
    String::new()
}

fn meta_pruner_binary_expr(e: &BinaryExpr) -> Option<Expr> {
    match e.op.as_str() {
        "and" => {
            let lhs = e.lhs.as_ref().and_then(new_metadata_pruner);
            let rhs = e.rhs.as_ref().and_then(new_metadata_pruner);
            match (lhs, rhs) {
                (None, rhs) => rhs,
                (lhs, None) => lhs,
                (Some(lhs), Some(rhs)) => Some(new_binary("and", lhs, rhs)),
            }
        }
        "or" => {
            let lhs = new_metadata_pruner(e.lhs.as_ref()?)?;
            let rhs = new_metadata_pruner(e.rhs.as_ref()?)?;
            Some(new_binary("or", lhs, rhs))
        }
        "==" | "<" | "<=" | ">" | ">=" => {
            let (this, literal, op) = literal_comparison(e)?;
            Some(metadata_pruner_pred(op, this, literal))
        }
        "in" => {
            let Some(Expr::ThisExpr(this)) = &e.lhs else {
                return None;
            };
            let literals: Vec<&PrimitiveExpr> = match e.rhs.as_ref()? {
                Expr::ArrayExpr(a) => literals_in_array_or_set(&a.elems),
                Expr::SetExpr(s) => literals_in_array_or_set(&s.elems),
                Expr::RecordExpr(r) => {
                    let mut literals = Vec::new();
                    for elem in &r.elems {
                        let RecordElem::Field(f) = elem else {
                            return None;
                        };
                        let Some(Expr::PrimitiveExpr(l)) = &f.value else {
                            return None;
                        };
                        literals.push(&**l);
                    }
                    literals
                }
                _ => return None,
            };
            let mut ret: Option<Expr> = None;
            for l in literals {
                let b = metadata_pruner_pred("==", this, l);
                ret = Some(match ret {
                    None => b,
                    Some(ret) => new_binary("or", ret, b),
                });
            }
            // There may be no literals, e.g., since an element isn't one.
            ret
        }
        _ => None,
    }
}

fn literals_in_array_or_set(elems: &[VectorElem]) -> Vec<&PrimitiveExpr> {
    let mut literals = Vec::new();
    for elem in elems {
        let VectorElem::VectorValue(val) = elem else {
            return Vec::new();
        };
        let Some(Expr::PrimitiveExpr(l)) = &val.expr else {
            return Vec::new();
        };
        literals.push(&**l);
    }
    literals
}

fn metadata_pruner_pred(op: &str, this: &ThisExpr, literal: &PrimitiveExpr) -> Expr {
    let min = || zone_map_this("min", this);
    let max = || zone_map_this("max", this);
    let lit = || Expr::from(literal.clone());
    match op {
        "<" => compare("<", min(), lit()),
        "<=" => compare("<=", min(), lit()),
        ">" => compare(">", max(), lit()),
        ">=" => compare(">=", max(), lit()),
        _ => new_binary(
            "and",
            compare(">=", lit(), min()),
            compare("<=", lit(), max()),
        ),
    }
}

/// Returns the reference to the stat (i.e., "min" or "max") of the column
/// at `this` in a frame's zone map record, which holds the minimums and
/// maximums at the paths of their columns below min and max (e.g.,
/// min.x.y).  The reference is a plain path without the noneish or nullish
/// accesses of `this` so that a stat missing from a frame's zone map record
/// is missing, which never causes the frame to be skipped, rather than
/// null.
fn zone_map_this(stat: &str, this: &ThisExpr) -> Expr {
    let mut path = vec![stat.to_string()];
    path.extend(chain_path(&this.chain));
    new_this_path(&path)
}

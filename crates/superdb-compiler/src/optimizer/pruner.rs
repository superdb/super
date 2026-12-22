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
        shallow_type_projection: Vec::new(),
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
                    metadata_pruner_pred("==", this, &lit)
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
            metadata_pruner_pred(op, this, literal)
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
                // A literal no zone map bounds could match a value in any
                // frame, so the "in" can't rule a frame out.
                let b = metadata_pruner_pred("==", this, l)?;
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

/// Returns a pruner for a comparison of the column at `this` with
/// `literal`, or `None` if zone maps don't bound the values that might
/// match it (see [`bounded_literal`]).
fn metadata_pruner_pred(op: &str, this: &ThisExpr, literal: &PrimitiveExpr) -> Option<Expr> {
    if !bounded_literal(literal) {
        return None;
    }
    let min = || zone_map_this("min", this);
    let max = || zone_map_this("max", this);
    let lit = || Expr::from(literal.clone());
    Some(match op {
        "<" => compare("<", min(), lit()),
        "<=" => compare("<=", min(), lit()),
        ">" => compare(">", max(), lit()),
        ">=" => compare(">=", max(), lit()),
        _ => new_binary(
            "and",
            compare(">=", lit(), min()),
            compare("<=", lit(), max()),
        ),
    })
}

/// Whether the zone maps of BSUP column frames bound every value that a
/// comparison with `literal` might be true of.  A comparison of values of
/// different types is an error, except among numbers, so only the values
/// of the literal's type, or of any number type for a number, might match.
/// The writer bounds the values of the number types, strings, bytes,
/// UUIDs, IPs and nets, but not bools or type values (except in a frame
/// where a column holds only one), so a frame whose bound values all miss
/// the literal may hold a bool or type value that matches.  (Go's pruner
/// prunes on any literal: see DIVERGENCES.md.)  A null never compares
/// true, but it has no bounds either, so it isn't pruned on.
fn bounded_literal(literal: &PrimitiveExpr) -> bool {
    use superdb::{Primitive as P, Type};
    let Ok(v) = superdb::sup::parse_value(&superdb::Context::new(), &literal.value) else {
        return false;
    };
    let Type::Primitive(p) = v.typ(&superdb::Context::new()).under().clone() else {
        return false;
    };
    matches!(
        p,
        P::Uint8
            | P::Uint16
            | P::Uint32
            | P::Uint64
            | P::Int8
            | P::Int16
            | P::Int32
            | P::Int64
            | P::Duration
            | P::Timestamp0
            | P::Timestamp3
            | P::Timestamp6
            | P::Timestamp
            | P::TimestampNtz0
            | P::TimestampNtz3
            | P::TimestampNtz6
            | P::TimestampNtz
            | P::Float16
            | P::Float32
            | P::Float64
            | P::Bytes
            | P::String
            | P::Uuid
            | P::Ip
            | P::Net
    )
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

#[cfg(test)]
mod tests {
    use super::*;
    use superdb_dag::{ArrayExpr, VectorValue};

    fn this_x() -> Expr {
        new_this_path(&["x".to_string()])
    }

    fn meta(op: &str, rhs: Expr) -> Option<Expr> {
        new_meta_filter(&new_binary(op, this_x(), rhs)).and_then(|f| f.expr)
    }

    fn array(lits: &[&str]) -> Expr {
        ArrayExpr {
            elems: lits
                .iter()
                .map(|l| {
                    VectorElem::from(VectorValue {
                        expr: Some(primitive(l)),
                    })
                })
                .collect(),
        }
        .into()
    }

    #[test]
    fn unbounded_literals_dont_prune() {
        // Zone maps don't bound bools, type values or nulls, so a frame
        // whose bounds miss such a literal may still hold a match.
        for lit in ["true", "false", "<int64>", "null"] {
            for op in ["==", "<", "<=", ">", ">="] {
                assert!(meta(op, primitive(lit)).is_none(), "x {op} {lit}");
            }
            assert!(meta("in", array(&["1", lit])).is_none(), "x in [1,{lit}]");
        }
        // Literals of the types zone maps bound still prune.
        for lit in [
            "1",
            "1.5",
            "\"a\"",
            "0x01",
            "1h",
            "2020-01-01T00:00:00Z",
            "1.2.3.4",
            "1.2.3.0/24",
        ] {
            assert!(meta("==", primitive(lit)).is_some(), "x == {lit}");
        }
        assert!(meta("in", array(&["1", "2"])).is_some());
    }
}

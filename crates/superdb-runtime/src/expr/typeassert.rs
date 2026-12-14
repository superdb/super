//! Type tests (Go's `runtime/expr/typeassert.go`).
//!
//! Only `IsType` and the type switch it uses are ported.  Go's
//! `TypeAssert` evaluator, in the same file, isn't ported yet, so the type
//! switch here takes no aligned vector.

use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::{APPLY_NONE, APPLY_RIP_OPTIONS, Any, Const, NoRip, under};

use super::apply_all;
use super::logic::flatten_bool;

/// Go's `IsType`: a Boolean vector that's true where a type assertion of
/// `vec` to `target` succeeds and false elsewhere.  `vec` must be defused.
pub fn is_type(vec: &Any, target: &Type) -> Any {
    let out = type_switch(vec, &mut |levels: &[Any]| {
        for level in levels {
            if has_type(&level.typ(), target) {
                return Const::new_bool(true, level.len()).into();
            }
        }
        Const::new_bool(false, levels[0].len()).into()
    });
    if let Any::Const(_) = out {
        return out;
    }
    flatten_bool(&out).into()
}

/// Go's `typeSwitch` (without an aligned vector): splits `vec` into the
/// subsets of its values that have the same types and returns the results
/// of `f` for each subset stitched together.  The types of a value are the
/// types of its levels: the value itself and, for a union value, the levels
/// of its member or, for an option value, the levels of its some value (an
/// option's none has only the option level).  `f` is called with the
/// levels of a subset, outermost first.
pub fn type_switch(vec: &Any, f: &mut dyn FnMut(&[Any]) -> Any) -> Any {
    type_switch_levels(&[], vec, f)
}

fn type_switch_levels(outer: &[Any], vec: &Any, f: &mut dyn FnMut(&[Any]) -> Any) -> Any {
    // Union and option values nest no deeper than their types, but grow
    // the stack anyway since the recursion is through closures.
    superdb_vector::stack::grow(|| {
        apply_others(APPLY_NONE, vec, outer, &mut |vec, outer| {
            let mut levels = outer.to_vec();
            levels.push(vec.clone());
            match under(vec) {
                Any::Union(u) => type_switch_levels(&levels, &Any::Dynamic(u.dynamic().clone()), f),
                Any::Option(_) => {
                    let opt = vec.clone();
                    apply_others(APPLY_RIP_OPTIONS, &opt, &levels, &mut |vec, levels| {
                        // This is a pure some or pure none since options
                        // are ripped.  levels ends with the option value.
                        let Any::Option(o) = under(vec) else {
                            unreachable!("ripped option isn't an option")
                        };
                        if let Any::None(_) = o.any {
                            return f(levels);
                        }
                        let inner = o.any.clone();
                        type_switch_levels(levels, &inner, f)
                    })
                }
                _ => f(&levels),
            }
        })
    })
}

/// Go's `applyAligned` (without an aligned vector): applies `f` to each
/// subset of `vec` that apply rips, with `others` picked to the subset's
/// slots.
fn apply_others(
    opt: superdb_vector::ApplyOpt,
    vec: &Any,
    others: &[Any],
    f: &mut dyn FnMut(&Any, &[Any]) -> Any,
) -> Any {
    let mut args = vec![vec.clone()];
    args.extend(others.iter().map(|o| Any::from(NoRip { any: o.clone() })));
    apply_all(opt, |vecs| f(&vecs[0], &vecs[1..]), args)
}

/// Go's `hasType`: whether a value of type `typ` has the asserted type
/// `target`, i.e., `typ` is `target` or a member of the union type
/// `target`.
pub fn has_type(typ: &Type, target: &Type) -> bool {
    if typ == target {
        return true;
    }
    if let TypeView::Union(types) = view(target.under()) {
        return types.contains(typ);
    }
    false
}

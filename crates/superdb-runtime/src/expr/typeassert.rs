//! Type assertions and type tests (Go's `runtime/expr/typeassert.go`).
//!
//! [`TypeAssert`] is the type assertion `e.(T)` and [`is_type`] the test
//! the `is` function makes.  [`type_switch`] is Go's type switch, and
//! [`type_switch_aligned`] the type switch with the "aligned" vector that
//! match expressions use.

use std::sync::Arc;

use superdb_vector::types::{Primitive, Type, TypeView, view};
use superdb_vector::{
    APPLY_NONE, APPLY_RIP_OPTIONS, Any, Const, Error as ErrorVec, NoRip, NoneVec, type_value_value,
    under,
};

use super::logic::flatten_bool;
use super::{BoxEval, Evaluator, SuperDefuse, apply_all};
use crate::context::Context;

/// Go's `TypeAssert`: the type assertion `e.(T)`, whose value is the value
/// of `e` where it has type `T` and none elsewhere.
///
/// A value whose type is `T` (or a member of `T` if `T` is a union type),
/// including a union, option or named value, is the value.  Otherwise a
/// union value is asserted on its member, an option value on its some
/// value (and an option's none is none), and a super value on its subtype
/// (see [`type_switch`]).  A type assertion doesn't convert values, so,
/// e.g., `"1".(int64)` is none.  An error, missing or none value is passed
/// through unless it has type `T`.
pub struct TypeAssert {
    sctx: superdb::Context,
    expr: BoxEval,
    typ: BoxEval,
    defuse: SuperDefuse,
}

impl TypeAssert {
    /// A type assertion of the values of `expr` to the type value `typ`
    /// gives, which is a type expression and so constant.
    pub fn new(rctx: &Arc<Context>, expr: BoxEval, typ: BoxEval) -> TypeAssert {
        TypeAssert {
            sctx: rctx.sctx.clone(),
            expr,
            typ,
            defuse: SuperDefuse::new(rctx),
        }
    }

    /// Go's `TypeAssert.assert`: the value at the outermost level of each
    /// value whose type has the asserted type `target`.
    fn assert(vec: &Any, target: &Type) -> Any {
        type_switch(vec, &mut |levels: &[Any]| {
            for level in levels {
                if has_type(&level.typ(), target) {
                    return level.clone();
                }
            }
            let leaf = &levels[levels.len() - 1];
            if pass_through(&leaf.typ()) {
                return leaf.clone();
            }
            NoneVec::new(leaf.len()).into()
        })
    }
}

impl Evaluator for TypeAssert {
    fn eval(&mut self, this: &Any) -> Any {
        let vec = self.expr.eval(this);
        let vec = self.defuse.eval(&vec);
        let typ = self.typ.eval(this);
        match &typ {
            Any::Const(_) if typ.typ() == Type::TYPE => {
                Self::assert(&vec, &type_value_value(&typ, 0))
            }
            _ => ErrorVec::new_string(&self.sctx, "type assertion: type value required", vec.len())
                .into(),
        }
    }
}

/// Go's `passThrough`: whether a value of type `typ` is passed through by
/// a type assertion whose type isn't `typ`: errors, missing and none.
fn pass_through(typ: &Type) -> bool {
    match view(typ.under()) {
        TypeView::Error(_) => true,
        TypeView::Primitive(p) => p == Primitive::Missing || p == Primitive::None,
        _ => false,
    }
}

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
    type_switch_levels(&[], vec, None, &mut |levels, _| f(levels))
}

/// Go's `typeSwitch` with an aligned vector: [`type_switch`], but `f` is
/// also called with `aligned`, which has a value for each value of `vec`,
/// picked to the subset's slots.
pub fn type_switch_aligned(
    vec: &Any,
    aligned: &Any,
    f: &mut dyn FnMut(&[Any], &Any) -> Any,
) -> Any {
    type_switch_levels(&[], vec, Some(aligned), &mut |levels, aligned| {
        f(levels, aligned.expect("aligned vector"))
    })
}

/// What [`type_switch_levels`] calls with the levels of each subset and
/// the aligned vector, if any, picked to it.
type LevelsFn<'a> = dyn FnMut(&[Any], Option<&Any>) -> Any + 'a;

/// What [`apply_aligned`] calls with each subset, the aligned vector, if
/// any, and the other vectors, picked to it.
type AlignedFn<'a> = dyn FnMut(&Any, Option<&Any>, &[Any]) -> Any + 'a;

fn type_switch_levels(outer: &[Any], vec: &Any, aligned: Option<&Any>, f: &mut LevelsFn) -> Any {
    // Union and option values nest no deeper than their types, but grow
    // the stack anyway since the recursion is through closures.
    superdb_vector::stack::grow(|| {
        apply_aligned(
            APPLY_NONE,
            vec,
            aligned,
            outer,
            &mut |vec, aligned, outer| {
                let mut levels = outer.to_vec();
                levels.push(vec.clone());
                match under(vec) {
                    Any::Union(u) => {
                        type_switch_levels(&levels, &Any::Dynamic(u.dynamic().clone()), aligned, f)
                    }
                    Any::Option(_) => {
                        let opt = vec.clone();
                        apply_aligned(
                            APPLY_RIP_OPTIONS,
                            &opt,
                            aligned,
                            &levels,
                            &mut |vec, aligned, levels| {
                                // This is a pure some or pure none since options
                                // are ripped.  levels ends with the option value.
                                let Any::Option(o) = under(vec) else {
                                    unreachable!("ripped option isn't an option")
                                };
                                if let Any::None(_) = o.any {
                                    return f(levels, aligned);
                                }
                                let inner = o.any.clone();
                                type_switch_levels(levels, &inner, aligned, f)
                            },
                        )
                    }
                    _ => f(&levels, aligned),
                }
            },
        )
    })
}

/// Go's `applyAligned`: applies `f` to each subset of `vec` that apply
/// rips, with `aligned` (if any) and `others` picked to the subset's
/// slots.
fn apply_aligned(
    opt: superdb_vector::ApplyOpt,
    vec: &Any,
    aligned: Option<&Any>,
    others: &[Any],
    f: &mut AlignedFn,
) -> Any {
    let mut args = vec![vec.clone()];
    if let Some(aligned) = aligned {
        args.push(
            NoRip {
                any: aligned.clone(),
            }
            .into(),
        );
    }
    args.extend(others.iter().map(|o| Any::from(NoRip { any: o.clone() })));
    let has_aligned = aligned.is_some();
    apply_all(
        opt,
        |vecs| {
            let (vec, rest) = (&vecs[0], &vecs[1..]);
            if has_aligned {
                f(vec, Some(&rest[0]), &rest[1..])
            } else {
                f(vec, None, rest)
            }
        },
        args,
    )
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

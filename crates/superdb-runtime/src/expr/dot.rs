//! Field access (Go's `runtime/expr/dot.go`).
//!
//! Not ported yet, and reported as unsupported: access to a key of a map
//! (Go's `lookupMap` and `indexMap` in `index.go`) and to a field of a
//! type value (`derefTypeValue`).

use std::sync::Arc;

use superdb_dag::Chain;
use superdb_vector::types::{Type, TypeView, record_fields, view};
use superdb_vector::{
    APPLY_DEFUSE_MISSINGS, APPLY_RIP_OPTIONS, APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, Const,
    Dynamic, Error as ErrorVec, NoneVec, Null, OptionVec, add_no_rip, pick, under,
};

use super::{BoxEval, Evaluator, This, apply_all, unsupported};
use crate::context::Context;

/// Access to field `key` of the values of `entity` (Go's `DotExpr`).
pub struct DotExpr {
    rctx: Arc<Context>,
    entity: BoxEval,
    key: String,
    noneish: bool,
    nullish: bool,
    /// True when the result is consumed only by another `DotExpr`, which
    /// rips super values and unions from its input before accessing a
    /// field, so a field's union with missing needn't keep its wrapper.
    deref: bool,
}

/// What a [`DotExpr`] is built on: another `DotExpr`, whose `deref` the
/// new one sets as Go's `NewDotExpr` does, or any other evaluator.
pub enum DotEntity {
    /// An inner field access.
    Dot(Box<DotExpr>),
    /// Any other expression.
    Other(BoxEval),
}

impl DotExpr {
    /// Go's `NewDotExpr`.
    pub fn new(
        rctx: &Arc<Context>,
        record: DotEntity,
        field: &str,
        noneish: bool,
        nullish: bool,
    ) -> DotExpr {
        let entity: BoxEval = match record {
            DotEntity::Dot(mut inner) => {
                inner.deref = true;
                inner
            }
            DotEntity::Other(e) => e,
        };
        DotExpr {
            rctx: rctx.clone(),
            entity,
            key: field.to_string(),
            noneish,
            nullish,
            deref: false,
        }
    }

    fn sctx(&self) -> &superdb::Context {
        &self.rctx.sctx
    }

    fn eval1(&self, vec: &Any) -> Any {
        let u = under(vec);
        match u {
            Any::Null(_) => u.clone(),
            Any::Const(c) => {
                let out = self.eval1(&c.any);
                match out {
                    // A constant's value must be a flat, single-value
                    // vector.
                    Any::View(_) | Any::Dynamic(_) | Any::Union(_) | Any::Const(_) => {
                        pick(&out, &vec![0; u.len() as usize])
                    }
                    _ => Const::new(out, u.len()).into(),
                }
            }
            Any::Missing(_) => {
                if self.noneish {
                    return u.clone();
                }
                self.no_field_err(vec)
            }
            Any::Option(o) => {
                // A pure some or a pure none since apply ripped options.
                if matches!(o.any, Any::None(_)) {
                    if self.noneish {
                        return self.none_of_field(o);
                    }
                    return self.none_err(vec);
                }
                self.eval1(&o.any)
            }
            Any::None(_) => {
                // A bare none (e.g., from ok()) is handled like an option
                // none.
                if self.noneish {
                    return u.clone();
                }
                self.none_err(vec)
            }
            Any::Record(rec) => {
                let Some(i) = record_fields(&rec.typ)
                    .iter()
                    .position(|f| f.name == self.key)
                else {
                    return self.missing(vec);
                };
                let out = &rec.fields[i];
                if matches!(out, Any::Missing(_)) {
                    // A missing field (e.g., from a projection of a
                    // record type without the field) is the same as no
                    // field.
                    return self.missing(vec);
                }
                if !has_union_missing(out) {
                    return out.clone();
                }
                if self.deref
                    && let Some(out) = self.replace_missing_in_union(out)
                {
                    return out;
                }
                let unripped = add_no_rip(Some(out)).expect("a vector");
                apply_all(
                    APPLY_DEFUSE_MISSINGS,
                    |vecs| {
                        let (unripped, ripped) = (&vecs[0], &vecs[1]);
                        if matches!(ripped, Any::Missing(_)) {
                            return self.missing(ripped);
                        }
                        unripped.clone()
                    },
                    vec![unripped, out.clone()],
                )
            }
            Any::TypeValue(_) => unsupported(&self.rctx, "field access on type values", vec.len()),
            Any::Map(_) => unsupported(&self.rctx, "field access on maps", vec.len()),
            Any::View(v) => pick(&self.eval1(&v.any), &v.index),
            Any::Error(_) => u.clone(),
            _ => ErrorVec::new_string(
                self.sctx(),
                &format!(
                    "cannot access field '{}' of {}",
                    self.key,
                    kind_name(&vec.typ())
                ),
                vec.len(),
            )
            .into(),
        }
    }

    /// The result of accessing the field where it is missing from the
    /// values of `vec`: null for nullish access, a plain none for `e?.f`,
    /// which `?.` has handled, and otherwise an error.
    fn missing(&self, vec: &Any) -> Any {
        if self.nullish {
            return Null::new(vec.len()).into();
        }
        if self.noneish {
            return NoneVec::new(vec.len()).into();
        }
        self.no_field_err(vec)
    }

    /// Go's `replaceMissingInUnion`: for a field value that is a union, or
    /// a super value of a union, with a missing member, a Dynamic over the
    /// union's tags and values with the missing values replaced.
    fn replace_missing_in_union(&self, vec: &Any) -> Option<Any> {
        let union = match vec {
            Any::Union(u) => u.clone(),
            Any::Super(s) => match &s.values {
                Any::Union(u) => u.clone(),
                _ => return None,
            },
            _ => return None,
        };
        let dynamic = union.dynamic();
        let k = dynamic
            .values
            .iter()
            .position(|v| v.typ() == Type::MISSING)?;
        let mut values = dynamic.values.clone();
        values[k] = self.missing(&values[k]);
        Some(Dynamic::new(dynamic.tags.clone(), values).into())
    }

    /// Go's `noneOfField`: a plain none for `e?.f` where `vec` is an
    /// option none, unless the option's type has no field `key`.
    fn none_of_field(&self, vec: &OptionVec) -> Any {
        let inner = match view(&vec.typ) {
            TypeView::Option(t) => t.under(),
            _ => vec.typ.under(),
        };
        let any: Any = Arc::new(vec.clone()).into();
        match view(inner) {
            TypeView::Record(fields) => {
                if !fields.iter().any(|f| f.name == self.key) {
                    return self.no_field_err(&any);
                }
            }
            TypeView::Map(..) | TypeView::Union(_) | TypeView::Super(_) => {}
            _ => {
                return ErrorVec::new_string(
                    self.sctx(),
                    &format!("cannot access field '{}' of {}", self.key, kind_name(inner)),
                    any.len(),
                )
                .into();
            }
        }
        NoneVec::new(any.len()).into()
    }

    fn none_err(&self, vec: &Any) -> Any {
        ErrorVec::new_string(
            self.sctx(),
            &format!(
                "cannot access field '{}' of none (use ?. or ok())",
                self.key
            ),
            vec.len(),
        )
        .into()
    }

    fn no_field_err(&self, on: &Any) -> Any {
        ErrorVec::new_string(
            self.sctx(),
            &format!("no such field {}", superdb::sup::quoted_name(&self.key)),
            on.len(),
        )
        .into()
    }
}

impl Evaluator for DotExpr {
    fn eval(&mut self, this: &Any) -> Any {
        // A chain of field accesses (a.b.c...) evaluates recursively.
        superdb_vector::stack::grow(|| {
            let vec = self.entity.eval(this);
            apply_all(
                APPLY_RIP_SUPERS | APPLY_RIP_UNIONS | APPLY_RIP_OPTIONS,
                |vecs| self.eval1(&vecs[0]),
                vec![vec],
            )
        })
    }
}

impl Drop for DotExpr {
    /// Drops a chain of field accesses without overflowing the stack.  Go
    /// compiles paths far longer than the parser here takes.
    fn drop(&mut self) {
        let entity = std::mem::replace(&mut self.entity, Box::new(This));
        superdb_vector::stack::grow(|| drop(entity))
    }
}

/// Go's `NewDottedExpr`: `this` followed by the field accesses of `chain`.
pub fn new_dotted_expr(rctx: &Arc<Context>, chain: &Chain) -> BoxEval {
    let mut ret: Option<DotExpr> = None;
    for elem in chain {
        let entity = match ret.take() {
            Some(dot) => DotEntity::Dot(Box::new(dot)),
            None => DotEntity::Other(Box::new(This)),
        };
        ret = Some(DotExpr::new(
            rctx,
            entity,
            &elem.id,
            elem.noneish,
            elem.nullish,
        ));
    }
    match ret {
        Some(dot) => Box::new(dot),
        None => Box::new(This),
    }
}

/// Go's `kindName`: the name of the kind of `typ` in error messages.
pub fn kind_name(typ: &Type) -> String {
    let t = typ.under();
    match view(t) {
        TypeView::Record(_) => "record".into(),
        TypeView::Array(_) => "array".into(),
        TypeView::Set(_) => "set".into(),
        TypeView::Map(..) => "map".into(),
        TypeView::Enum(_) => "enum".into(),
        TypeView::Union(_) => "union".into(),
        TypeView::Option(_) => "option".into(),
        // int64, time, ip, null, ...
        _ => superdb::sup::format_type(t),
    }
}

/// Go's `hasUnionMissing`.
fn has_union_missing(vec: &Any) -> bool {
    match vec {
        Any::Union(u) => has_missing(&Any::Dynamic(u.dynamic().clone())),
        Any::Super(s) => has_union_missing(&s.values),
        Any::Dynamic(d) => d.values.iter().any(has_union_missing),
        Any::View(v) => has_union_missing(&v.any),
        _ => false,
    }
}

/// Go's `hasMissing`.
fn has_missing(vec: &Any) -> bool {
    match vec {
        m @ Any::Missing(_) => !m.is_empty(),
        Any::Union(u) => has_missing(&Any::Dynamic(u.dynamic().clone())),
        Any::Super(s) => has_missing(&s.values),
        Any::Dynamic(d) => d.values.iter().any(has_missing),
        _ => false,
    }
}

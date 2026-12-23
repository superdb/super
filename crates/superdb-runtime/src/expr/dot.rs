//! Field access (Go's `runtime/expr/dot.go`).

use std::sync::Arc;

use superdb_dag::Chain;
use superdb_vector::types::{Type, TypeView, record_fields, view};
use superdb_vector::{
    APPLY_DEFUSE_MISSINGS, APPLY_RIP_OPTIONS, APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, Const,
    Dynamic, Error as ErrorVec, NoneVec, Null, OptionVec, TypeValue, add_no_rip, combine,
    new_combined_error, pick, under,
};

use super::index::{index_map, lookup_map};
use super::{BoxEval, Compare, Evaluator, This, apply_all, apply_fused};
use crate::context::Context;

/// Access to field `key` of the values of `entity` (Go's `DotExpr`).
pub struct DotExpr {
    rctx: Arc<Context>,
    entity: BoxEval,
    key: String,
    noneish: bool,
    nullish: bool,
    /// Compares the key with the keys of a map.
    map_key_eq: Compare,
    /// True when the result is consumed only by another `DotExpr`, which
    /// rips super values and unions from its input before accessing a
    /// field, so a field's union with missing needn't keep its wrapper.
    deref: bool,
    /// The position of the field in the last record type seen (or none
    /// if it has no such field), so that a run of vectors of one record
    /// type compares the field names once.
    last: Option<(Type, Option<usize>)>,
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
            map_key_eq: Compare::new_lenient(rctx, "=="),
            deref: false,
            last: None,
        }
    }

    fn sctx(&self) -> &superdb::Context {
        &self.rctx.sctx
    }

    fn eval1(&mut self, vec: &Any) -> Any {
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
                let pos = match &self.last {
                    Some((t, pos)) if *t == rec.typ => *pos,
                    _ => {
                        let pos = record_fields(&rec.typ)
                            .iter()
                            .position(|f| f.name == self.key);
                        self.last = Some((rec.typ.clone(), pos));
                        pos
                    }
                };
                let Some(i) = pos else {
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
            Any::TypeValue(tv) => self.deref_type_value(u, tv),
            Any::Map(m) => {
                let key_vec: Any = Const::new_string(&self.key, u.len()).into();
                let string_keys =
                    matches!(view(&m.typ), TypeView::Map(k, _) if *k.under() == Type::STRING);
                if !string_keys {
                    return index_map(&mut self.map_key_eq, u, &key_vec);
                }
                // A key that isn't in a map with string keys is handled
                // like a field that isn't in a record.
                let (vals, absent) = lookup_map(&mut self.map_key_eq, u, &key_vec);
                if !absent.is_empty() {
                    let missing = self.missing(&pick(u, &absent));
                    return combine(&vals, &absent, missing);
                }
                vals
            }
            Any::View(v) => pick(&self.eval1(&v.any), &v.index),
            // Go's DotExpr has no case for a dict, so it errors on a
            // dict-encoded column read from BSUP (DIVERGENCES.md).
            Any::Dict(d) => {
                let index: Vec<u32> = d.index.iter().map(|&i| u32::from(i)).collect();
                pick(&self.eval1(&d.any), &index)
            }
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

    /// Go's `derefTypeValue`: the type of field `key` for each type value
    /// in `vec` (see [`deref_type`]).
    fn deref_type_value(&self, on: &Any, vec: &TypeValue) -> Any {
        let sctx = self.sctx();
        let mut errs = Vec::new();
        let mut typvals = TypeValue::new_empty(sctx);
        for i in 0..vec.len() {
            match deref_type(sctx, &vec.value(i), &self.key) {
                Some(typ) => typvals.append(&typ),
                None => errs.push(i),
            }
        }
        if errs.is_empty() {
            return typvals.into();
        }
        let msg = format!("no such field '{}'", superdb::sup::quoted_name(&self.key));
        if errs.len() == vec.len() as usize {
            return ErrorVec::new_wrapped(sctx, &msg, on).into();
        }
        new_combined_error(sctx, &msg, &typvals.into(), on, &errs)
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
            // Fields are taken from a super vector's fused values by
            // name, and keep their own super vectors.
            apply_fused(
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

/// Go's `derefType`: the type of field `key` in `typ`, or `None` if there
/// is no such field.  The dot navigates through named, option, super and
/// error types and into the element types of arrays and sets, so, e.g.,
/// `<[{a:{b:string}}]>.a.b` is `<string>`.  A map type has no fields since
/// its keys aren't known.  For a union, the result is the union of the
/// field's types in the union's types that have the field.
pub(crate) fn deref_type(sctx: &superdb::Context, typ: &Type, key: &str) -> Option<Type> {
    superdb_vector::stack::grow(|| match view(typ) {
        TypeView::Named(_, t)
        | TypeView::Ref(_, t)
        | TypeView::Array(t)
        | TypeView::Set(t)
        | TypeView::Super(t)
        | TypeView::Option(t)
        | TypeView::Error(t) => deref_type(sctx, t, key),
        TypeView::Record(fields) => fields.iter().find(|f| f.name == key).map(|f| f.ty.clone()),
        TypeView::Union(_) => union_of_types(sctx, typ, |t| deref_type(sctx, t, key)),
        _ => None,
    })
}

/// Go's `unionOfTypes`: the union of the types that `f` returns for the
/// types of `union`, ignoring `None` results, or `None` if all of them are
/// `None`.
pub(crate) fn union_of_types(
    sctx: &superdb::Context,
    union: &Type,
    f: impl Fn(&Type) -> Option<Type>,
) -> Option<Type> {
    let TypeView::Union(members) = view(union) else {
        return f(union);
    };
    let mut types = Vec::new();
    for t in members {
        let Some(out) = f(t) else { continue };
        match view(&out) {
            TypeView::Union(inner) => types.extend(inner.iter().cloned()),
            _ => types.push(out),
        }
    }
    let mut types = superdb::unique_types(types);
    match types.len() {
        0 => None,
        1 => types.pop(),
        _ => Some(sctx.must_lookup_type_union(&types)),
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

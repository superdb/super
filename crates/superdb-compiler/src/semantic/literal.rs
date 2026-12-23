//! Expressions for values.
//!
//! Go: `valueToExpr` and its helpers in `compiler/semantic/sem/expr.go`.
//! Go decodes a value's bytes by its type; a `superdb::Value` is a tree
//! that carries the types Go would read from the type (named, union,
//! option and container element types), so this walks the value.

use superdb::{Context, Type, Value};

use super::sem::{
    ArrayElem, ArrayExpr, Entry, Expr, ExprElem, FieldElem, MapExpr, Node, PrimitiveExpr,
    RecordElem, RecordExpr, SetExpr, TypeExpr, new_call,
};

/// Returns the type ID of `t` in `defs`, translating `t` into `defs`
/// (Go's `defs.LookupByValue` of a type value).  A primitive type has its
/// own ID in every context.
pub fn type_id_in(defs: Option<&Context>, t: &Type) -> u32 {
    if let Type::Primitive(p) = t {
        return p.id();
    }
    let defs = defs.expect("type literal without a type context");
    defs.translate_type(t)
        .unwrap_or_else(|e| panic!("translating type into defs: {e}"))
        .type_id()
}

pub fn value_to_expr(n: Node, _typ: &Type, val: &Value, defs: Option<&Context>) -> Expr {
    to_expr(n, val, defs)
}

fn cast(n: Node, e: Expr, typ: &Type, defs: Option<&Context>) -> Expr {
    let tv = Expr::Type(TypeExpr {
        node: n,
        id: type_id_in(defs, typ),
    });
    new_call(n, "cast", vec![e, tv])
}

fn to_expr(n: Node, val: &Value, defs: Option<&Context>) -> Expr {
    superdb_grow(|| match val {
        Value::Named(nt, inner) => {
            let t = Type::Named(nt.clone());
            if let Some(defs) = defs {
                let _ = defs.lookup_type_named(nt.name(), nt.inner());
            }
            cast(n, to_expr(n, inner, defs), &t, defs)
        }
        Value::Ref(r, inner) => cast(n, to_expr(n, inner, defs), &Type::Ref(r.clone()), defs),
        Value::Record(fields) => Expr::Record(RecordExpr {
            node: n,
            elems: fields
                .iter()
                .map(|(name, v)| {
                    RecordElem::Field(FieldElem {
                        node: n,
                        name: name.clone(),
                        value: to_expr(n, v, defs),
                    })
                })
                .collect(),
        }),
        Value::Array(_, vals) => Expr::Array(ArrayExpr {
            node: n,
            elems: vals
                .iter()
                .map(|v| {
                    ArrayElem::Expr(ExprElem {
                        node: n,
                        expr: to_expr(n, v, defs),
                    })
                })
                .collect(),
        }),
        Value::Set(_, vals) => Expr::Set(SetExpr {
            node: n,
            elems: vals
                .iter()
                .map(|v| {
                    ArrayElem::Expr(ExprElem {
                        node: n,
                        expr: to_expr(n, v, defs),
                    })
                })
                .collect(),
        }),
        Value::Union(u, inner) => cast(n, to_expr(n, inner, defs), u, defs),
        Value::Map(_, _, entries) => Expr::Map(MapExpr {
            node: n,
            entries: entries
                .iter()
                .map(|(k, v)| Entry {
                    // Go decodes the entries by the map's key and value
                    // types under their names (a union stays a union).
                    key: to_expr(n, under_named(k), defs),
                    value: to_expr(n, under_named(v), defs),
                })
                .collect(),
        }),
        Value::Option(inner, None) => {
            // The value holds the option's inner type.
            let defs_ = defs.expect("option literal without a type context");
            let inner = defs_
                .translate_type(inner)
                .unwrap_or_else(|e| panic!("translating type into defs: {e}"));
            let t = defs_.lookup_type_option(&inner);
            cast(
                n,
                Expr::Primitive(PrimitiveExpr {
                    node: n,
                    value: "none".into(),
                }),
                &t,
                defs,
            )
        }
        Value::Option(_, Some(v)) => new_call(n, "some", vec![to_expr(n, v, defs)]),
        Value::Error(v) => new_call(n, "error", vec![to_expr(n, v, defs)]),
        Value::Type(t) => Expr::Type(TypeExpr {
            node: n,
            id: type_id_in(defs, t),
        }),
        _ => Expr::Primitive(PrimitiveExpr {
            node: n,
            value: superdb::sup::format_value_fused(val),
        }),
    })
}

/// `v` without its named and ref wrappers (Go's `TypeUnder` of its type).
fn under_named(mut v: &Value) -> &Value {
    while let Value::Named(_, x) | Value::Ref(_, x) = v {
        v = x;
    }
    v
}

/// Runs `f` on a stack with room to recurse.
pub fn superdb_grow<R>(f: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(64 * 1024, 2 * 1024 * 1024, f)
}

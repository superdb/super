//! The `resolve` function (Go's `runtime/op/resolve.go`): a value with
//! each ref in it replaced by the row of the table it refers to.  The rows
//! come from the attached database, as for `deref` (see
//! [`crate::expr::deref::Resolve`]).

use std::sync::Arc;

use superdb::{Context as Sctx, Type, TypeRef, Value};
use superdb_dag::Uuid;
use superdb_vector::{Any, DynamicValueBuilder, Error as ErrorVec, to_values};

use crate::context::Context;
use crate::expr::deref::{Resolve, wrap_error};
use crate::expr::{BoxEval, Evaluator};

/// Go's `op.Resolve`: evaluates to its argument with each ref in it
/// replaced by the row of the table it refers to, or by an error if the
/// table has no row with the ref's key.  Refs in the rows aren't resolved,
/// so resolve replaces one level of refs.  Refs to each table are looked
/// up together.  A value whose type has no refs is returned as is, as is
/// an error, and a value of a named type that has refs loses its name,
/// since the types of its resolved refs differ from those of the refs.
///
/// Go resolves a vector at a time and gives a container whose elements
/// resolve to rows of several types the union of the types in the whole
/// vector.  Its output mostly has each value's own types, which is what
/// resolving a value at a time gives here, but a container of a union of
/// refs keeps the union's members that no element has, unresolved refs
/// included; here each value has the types of its own elements
/// (port/DIVERGENCES.md, "resolve: a union of refs keeps unresolved
/// members in its type").
pub struct ResolveRefs {
    rctx: Arc<Context>,
    resolve: Arc<dyn Resolve>,
    arg: BoxEval,
}

impl ResolveRefs {
    /// Go's `NewResolve`.
    pub fn new(rctx: &Arc<Context>, resolve: Arc<dyn Resolve>, arg: BoxEval) -> ResolveRefs {
        ResolveRefs {
            rctx: rctx.clone(),
            resolve,
            arg,
        }
    }
}

/// The refs to one table: their keys, in the order they're met.
struct Table {
    id: Uuid,
    keys: Vec<Value>,
}

/// The rows of one table's refs, taken in the order of its keys.
struct Rows {
    id: Uuid,
    rows: std::result::Result<std::vec::IntoIter<Option<Value>>, String>,
}

impl Evaluator for ResolveRefs {
    fn eval(&mut self, this: &Any) -> Any {
        let sctx = &self.rctx.sctx;
        let vec = self.arg.eval(this);
        let n = vec.len();
        let vals = match to_values(&vec).and_then(|vals| {
            // Go's SuperDefuse on the argument.
            vals.iter()
                .map(|v| v.defuse(sctx))
                .collect::<superdb::Result<Vec<Value>>>()
        }) {
            Ok(vals) => vals,
            Err(e) => return ErrorVec::new_string(sctx, &format!("resolve: {e}"), n).into(),
        };
        let mut tables = Vec::new();
        for v in &vals {
            collect(v, &mut tables);
        }
        let mut rows: Vec<Rows> = tables
            .into_iter()
            .map(|t| Rows {
                id: t.id,
                rows: self
                    .resolve
                    .get(t.id, &t.keys)
                    .map(|rows| rows.into_iter())
                    .map_err(|e| e.to_string()),
            })
            .collect();
        let mut b = DynamicValueBuilder::new();
        for v in &vals {
            b.write_value(sctx, &replace(sctx, v, &mut rows));
        }
        b.build(sctx)
    }
}

/// Go's `hasRef`: whether values of type `typ` may have refs that resolve
/// replaces, i.e., outside of errors.
fn has_ref(typ: &Type) -> bool {
    match typ {
        Type::Ref(_) => true,
        Type::Named(n) => has_ref(n.inner()),
        Type::Record(r) => r.iter().any(|f| has_ref(&f.ty)),
        Type::Array(t) | Type::Set(t) | Type::Option(t) => has_ref(t),
        Type::Map(m) => has_ref(&m.0) || has_ref(&m.1),
        Type::Union(u) => u.iter().any(has_ref),
        _ => false,
    }
}

/// Whether value `v` may have refs that resolve replaces.  A value's
/// type is what Go checks; the type of a record isn't held in its value,
/// so a record is looked into.
fn value_has_ref(v: &Value) -> bool {
    match v {
        Value::Ref(..) => true,
        Value::Named(n, _) => has_ref(n.inner()),
        Value::Record(fields) => fields.iter().any(|(_, v)| value_has_ref(v)),
        Value::Array(t, _) | Value::Set(t, _) => has_ref(t),
        Value::Map(k, v, _) => has_ref(k) || has_ref(v),
        Value::Union(t, _) => has_ref(t),
        Value::Option(t, Some(_)) => has_ref(t),
        _ => false,
    }
}

/// The key of a ref that resolve looks up, or `None` for a null ref,
/// which resolves to null.
fn ref_key(key: &Value) -> Option<&Value> {
    (!matches!(key, Value::Null)).then_some(key)
}

/// Appends the keys of the refs in `v` to `tables`, in the order
/// [`replace`] meets them.
fn collect(v: &Value, tables: &mut Vec<Table>) {
    if !value_has_ref(v) {
        return;
    }
    superdb_vector::stack::grow(|| match v {
        Value::Ref(r, key) => {
            if let Some(key) = ref_key(key) {
                let id = Uuid(r.0);
                let k = match tables.iter().position(|t| t.id == id) {
                    Some(k) => k,
                    None => {
                        tables.push(Table {
                            id,
                            keys: Vec::new(),
                        });
                        tables.len() - 1
                    }
                };
                tables[k].keys.push(key.clone());
            }
        }
        Value::Named(_, x) | Value::Union(_, x) | Value::Option(_, Some(x)) => collect(x, tables),
        Value::Record(fields) => fields.iter().for_each(|(_, v)| collect(v, tables)),
        Value::Array(_, elems) | Value::Set(_, elems) => {
            elems.iter().for_each(|v| collect(v, tables))
        }
        Value::Map(_, _, entries) => entries.iter().for_each(|(k, v)| {
            collect(k, tables);
            collect(v, tables);
        }),
        _ => {}
    })
}

/// `v` with its refs replaced by their rows, taken from `rows`.
fn replace(sctx: &Sctx, v: &Value, rows: &mut [Rows]) -> Value {
    if !value_has_ref(v) {
        return v.clone();
    }
    superdb_vector::stack::grow(|| match v {
        Value::Ref(r, key) => match ref_key(key) {
            None => Value::Null,
            Some(_) => lookup(r, key, rows),
        },
        // The resolved value isn't a value of the named type, and a
        // union's value has its own type.
        Value::Named(_, x) | Value::Union(_, x) => replace(sctx, x, rows),
        Value::Record(fields) => Value::Record(
            fields
                .iter()
                .map(|(k, v)| (k.clone(), replace(sctx, v, rows)))
                .collect(),
        ),
        Value::Array(t, elems) => {
            let (t, elems) = elems_of(sctx, t, replace_all(sctx, elems, rows));
            Value::Array(t, elems)
        }
        Value::Set(t, elems) => {
            let (t, elems) = elems_of(sctx, t, replace_all(sctx, elems, rows));
            Value::Set(t, elems)
        }
        Value::Map(kt, vt, entries) => {
            let (keys, vals): (Vec<Value>, Vec<Value>) = entries
                .iter()
                .map(|(k, v)| (replace(sctx, k, rows), replace(sctx, v, rows)))
                .unzip();
            let (kt, keys) = elems_of(sctx, kt, keys);
            let (vt, vals) = elems_of(sctx, vt, vals);
            Value::Map(kt, vt, keys.into_iter().zip(vals).collect())
        }
        Value::Option(_, Some(x)) => {
            let x = replace(sctx, x, rows);
            Value::Option(x.typ(sctx), Some(Box::new(x)))
        }
        _ => v.clone(),
    })
}

fn replace_all(sctx: &Sctx, elems: &[Value], rows: &mut [Rows]) -> Vec<Value> {
    elems.iter().map(|v| replace(sctx, v, rows)).collect()
}

/// Go's `single`: the resolved elements of a container whose element
/// type was `typ`, with their type: the elements' type, or the union of
/// their types, of which the elements become values.  With no elements,
/// `typ` is kept, as in Go.
fn elems_of(sctx: &Sctx, typ: &Type, elems: Vec<Value>) -> (Type, Vec<Value>) {
    if !has_ref(typ) || elems.is_empty() {
        return (typ.clone(), elems);
    }
    let types: Vec<Type> = elems.iter().map(|v| v.typ(sctx)).collect();
    let Ok(t) = sctx.unique_union(types) else {
        return (typ.clone(), elems);
    };
    if !matches!(t, Type::Union(_)) {
        return (t, elems);
    }
    let elems = elems
        .into_iter()
        .map(|v| Value::Union(t.clone(), Box::new(v)))
        .collect();
    (t, elems)
}

/// The row that ref `key` of type `r` refers to, taken from `rows`.
fn lookup(r: &Arc<TypeRef>, key: &Value, rows: &mut [Rows]) -> Value {
    let id = Uuid(r.0);
    let t = rows
        .iter_mut()
        .find(|t| t.id == id)
        .expect("collect saw the table");
    match &mut t.rows {
        Err(e) => Value::Error(Box::new(Value::String(format!("resolve: {e}")))),
        Ok(rows) => match rows.next().expect("a row for each key") {
            Some(row) => row,
            None => wrap_error(
                "resolve: no such key",
                &Value::Ref(r.clone(), Box::new(key.clone())),
            ),
        },
    }
}

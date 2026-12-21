//! The `deref` function (Go's `runtime/op/deref.go`): the row of a table
//! that a ref refers to.  The rows come from the attached database (see
//! [`crate::rungen::Database`]); without one, a ref derefs to an error.

use std::sync::Arc;

use superdb::Value;
use superdb_dag::Uuid;
use superdb_vector::{Any, DynamicValueBuilder, Error as ErrorVec, to_values};

use crate::context::Context;
use crate::error::{Error, Result};
use crate::expr::{BoxEval, Evaluator};

/// Finds the rows of a table by primary key for `deref` (Go's
/// `derefLookup`, then `Lookup.Get`): the row of each key, or `None` if
/// the table has no row with that key.
pub trait Resolve: Send + Sync {
    /// The rows of `table` with primary keys `keys`.
    fn get(&self, table: Uuid, keys: &[Value]) -> Result<Vec<Option<Value>>>;
}

/// The [`Resolve`] of a query without a database.
pub struct NoDatabase;

impl Resolve for NoDatabase {
    fn get(&self, _: Uuid, _: &[Value]) -> Result<Vec<Option<Value>>> {
        Err(Error::new("no database attached"))
    }
}

/// Go's `Deref`: the row of a table that a ref refers to, i.e., the row
/// whose primary key is the ref's key, or none if the table has no such
/// row.  A null is passed through, as is an error, an option derefs its
/// value (and a none or an option none is none), a value of a named type derefs its
/// underlying value, and a value that's not a ref is an error.
pub struct Deref {
    rctx: Arc<Context>,
    resolve: Arc<dyn Resolve>,
    arg: BoxEval,
}

impl Deref {
    /// Go's `NewDeref`.
    pub fn new(rctx: &Arc<Context>, resolve: Arc<dyn Resolve>, arg: BoxEval) -> Deref {
        Deref {
            rctx: rctx.clone(),
            resolve,
            arg,
        }
    }
}

impl Evaluator for Deref {
    fn eval(&mut self, this: &Any) -> Any {
        let sctx = &self.rctx.sctx;
        let vec = self.arg.eval(this);
        let n = vec.len();
        let vals = match to_values(&vec) {
            Ok(vals) => vals,
            Err(e) => return ErrorVec::new_string(sctx, &format!("deref: {e}"), n).into(),
        };
        let mut out: Vec<Option<Value>> = vec![None; vals.len()];
        // The keys of the refs to each table and their slots, in the
        // order the tables are first seen.
        let mut tables: Vec<(Uuid, Vec<Value>, Vec<usize>)> = Vec::new();
        for (slot, v) in vals.iter().enumerate() {
            let Some(v) = ref_value(v) else {
                out[slot] = Some(Value::None);
                continue;
            };
            match v {
                Value::Error(_) | Value::Null => out[slot] = Some(v.clone()),
                Value::Ref(_, key) if matches!(**key, Value::Null) => out[slot] = Some(v.clone()),
                Value::Ref(r, key) => {
                    let table = Uuid(r.0);
                    let k = match tables.iter().position(|(t, ..)| *t == table) {
                        Some(k) => k,
                        None => {
                            tables.push((table, Vec::new(), Vec::new()));
                            tables.len() - 1
                        }
                    };
                    tables[k].1.push((**key).clone());
                    tables[k].2.push(slot);
                }
                v => out[slot] = Some(wrap_error("deref: not a ref", v)),
            }
        }
        for (table, keys, slots) in tables {
            let rows = self.resolve.get(table, &keys);
            for (k, slot) in slots.into_iter().enumerate() {
                out[slot] = Some(match &rows {
                    Err(e) => Value::Error(Box::new(Value::String(format!("deref: {e}")))),
                    Ok(rows) => rows[k].clone().unwrap_or(Value::None),
                });
            }
        }
        let mut b = DynamicValueBuilder::new();
        for v in out {
            b.write_value(sctx, &v.expect("a value"));
        }
        b.build(sctx)
    }
}

/// Go's `refValue`: `v` with any named types, unions and options around a
/// ref removed, or `None` for a none (e.g., from `?.` on an absent field)
/// or an option's none.
fn ref_value(v: &Value) -> Option<&Value> {
    let mut v = v;
    loop {
        v = match v {
            Value::Named(_, x) | Value::Union(_, x) => x,
            Value::Option(_, Some(x)) => x,
            Value::Option(_, None) | Value::None => return None,
            _ => return Some(v),
        };
    }
}

/// Go's `WrapError`: an error with `msg` on `val`.
pub fn wrap_error(msg: &str, val: &Value) -> Value {
    Value::Error(Box::new(Value::record([
        ("message", Value::String(msg.to_string())),
        ("on", val.clone()),
    ])))
}

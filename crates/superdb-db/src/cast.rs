//! Casting loaded values to a table's type (Go's `db/cast.go`).

use std::sync::Arc;

use superdb::{Type, Value};
use superdb_runtime::context::Context;
use superdb_runtime::expr::Evaluator;
use superdb_runtime::expr::SuperDefuse;
use superdb_runtime::expr::cast::{Options, cast_with_options, has_error};
use superdb_runtime::expr::defuse::defuse;
use superdb_runtime::vio::Puller;
use superdb_vector::{
    APPLY_NONE, APPLY_RIP_UNIONS, Any, Kind, Labeled, apply, from_values, pick, to_value,
    to_values, unlabel,
};

use crate::commits::sup_error;
use crate::error::{Error, Result};

/// Go's `ErrCastFailed`.
pub const CAST_FAILED: &str = "cannot be cast to table type";

/// Casts the vectors of its parent to a table's type and fails on a value
/// that can't be cast (Go's `castPuller`).  Values are cast strictly (a
/// record with a field not in the table's type fails) and, for a SQL
/// table, a missing column of a nullable type is null.
pub struct CastPuller<'a> {
    rctx: Arc<Context>,
    parent: &'a mut dyn Puller,
    typ: Type,
    opts: Options,
    defuse: SuperDefuse,
}

impl<'a> CastPuller<'a> {
    /// Go's `newCastPuller`.
    pub fn new(
        rctx: &Arc<Context>,
        parent: &'a mut dyn Puller,
        typ: Type,
        sql: bool,
    ) -> CastPuller<'a> {
        CastPuller {
            rctx: rctx.clone(),
            parent,
            typ,
            opts: Options {
                missing_to_null: sql,
                strict: true,
            },
            defuse: SuperDefuse::new(rctx),
        }
    }

    fn cast(&mut self, vec: &Any) -> Result<Any> {
        let defused = self.defuse.eval(vec);
        let (rctx, typ, opts) = (&self.rctx, &self.typ, self.opts);
        let mut f = |vecs: &[Any]| {
            if vecs[0].kind() == Kind::Error {
                // An error isn't cast, so it's reported as is below.
                return Some(vecs[0].clone());
            }
            Some(cast_with_options(rctx, &vecs[0], typ, opts))
        };
        let out = apply(APPLY_RIP_UNIONS, &mut f, vec![defused]).expect("a vector");
        rctx.check_unsupported()?;
        // A value whose cast succeeded has the table's type.  A value whose
        // cast failed (in whole or in part) has an error in it or, if it
        // has a null where the table's type doesn't admit one (e.g., a NOT
        // NULL column), a different type, as a cast passes null through.
        let mut err = None;
        let mut check = |vecs: &[Any]| {
            let vec = &vecs[0];
            if err.is_none() && !vec.is_empty() && vec.typ() != *typ {
                err = Some(self.failure(vec));
            }
            Some(vec.clone())
        };
        apply(APPLY_NONE, &mut check, vec![out.clone()]);
        if let Some(e) = err {
            return Err(e?);
        }
        if !self.opts.missing_to_null {
            return Ok(out);
        }
        // The values of a SQL table's nullable columns are stored as their
        // values (a value or null) rather than as unions with null.
        let vals = to_values(&out).map_err(sup_error)?;
        let sctx = &self.rctx.sctx;
        let vals = vals
            .into_iter()
            .map(|v| denull_columns(sctx, v))
            .collect::<Result<Vec<_>>>()?;
        Ok(from_values(sctx, &vals).expect("values"))
    }

    /// The error for the first value of `vec`, which failed to cast.
    fn failure(&self, vec: &Any) -> Result<Error> {
        let sctx = &self.rctx.sctx;
        let (val, reason) = if has_error(&vec.typ()) {
            cast_input(to_value(vec, 0).map_err(sup_error)?)
        } else {
            // Show the value without the unions the cast introduced.
            let first = defuse(sctx, &pick(vec, &[0]));
            let reason = if has_disallowed_null(&vec.typ(), &self.typ) {
                "null not allowed".to_string()
            } else {
                String::new()
            };
            (to_value(&first, 0).map_err(sup_error)?, reason)
        };
        let mut msg = format!(
            "value {} {CAST_FAILED} {}",
            superdb::sup::format_value(&val),
            superdb::sup::format_type(&self.typ)
        );
        if !reason.is_empty() {
            msg = format!("{msg}: {reason}");
        }
        Ok(Error::other(msg))
    }
}

impl Puller for CastPuller<'_> {
    fn pull(&mut self, done: bool) -> superdb_runtime::error::Result<Option<Any>> {
        let Some(vec) = self.parent.pull(done)? else {
            return Ok(None);
        };
        if matches!(vec, Any::Control(_)) {
            return Ok(Some(vec));
        }
        let (inner, label) = unlabel(&vec);
        let Some(inner) = inner else {
            // An end-of-stream marker.
            return Ok(Some(vec));
        };
        let out = self.cast(inner)?;
        if !label.is_empty() {
            return Ok(Some(Labeled::new(Some(out), label).into()));
        }
        Ok(Some(out))
    }
}

/// Go's `denullColumns`, on a value: the record `v` with null taken out
/// of the union types of its fields, so a field of type `T|null` is a
/// value of `T` or null and one of type `T1|T2|null` is a value of
/// `T1|T2` or null.
fn denull_columns(sctx: &superdb::Context, v: Value) -> Result<Value> {
    let Value::Record(fields) = &v else {
        return Ok(v);
    };
    fields
        .iter()
        .cloned()
        .map(|(name, v)| Ok((name, denull(sctx, v)?)))
        .collect::<Result<_>>()
        .map(Value::Record)
}

/// Go's `denull`: the value `v` of a union type with null taken out of the
/// union.
fn denull(sctx: &superdb::Context, v: Value) -> Result<Value> {
    let Value::Union(typ, inner) = &v else {
        return Ok(v);
    };
    let Type::Union(types) = typ.under() else {
        return Ok(v);
    };
    if !types.contains(&Type::NULL) {
        return Ok(v);
    }
    let rest: Vec<Type> = types
        .iter()
        .filter(|t| **t != Type::NULL)
        .cloned()
        .collect();
    if rest.len() == 1 || matches!(**inner, Value::Null) {
        return Ok((**inner).clone());
    }
    let rest = sctx
        .lookup_type_union(&rest)
        .ok_or_else(|| Error::other("system error: bad union type"))?;
    Ok(Value::Union(rest, inner.clone()))
}

/// Go's `hasDisallowedNull`: whether a cast to `want` that gave type
/// `got` passed through a null where `want` doesn't admit one.
fn has_disallowed_null(got: &Type, want: &Type) -> bool {
    if got == want {
        return false;
    }
    let (got, want) = (got.under(), want.under());
    let has_null = |t: &Type| matches!(t, Type::Union(u) if u.contains(&Type::NULL));
    if has_null(got) && !has_null(want) {
        return true;
    }
    if *got == Type::NULL {
        return true;
    }
    match (got, want) {
        (Type::Record(g), Type::Record(w)) => g.iter().any(|f| {
            w.iter()
                .find(|wf| wf.name == f.name)
                .is_some_and(|wf| has_disallowed_null(&f.ty, &wf.ty))
        }),
        (Type::Array(g), Type::Array(w)) | (Type::Set(g), Type::Set(w)) => {
            has_disallowed_null(g, w)
        }
        _ => false,
    }
}

/// Go's `castInput`: the value that failed to cast and the reason, if
/// any, when `val` is a cast error, `error({message:"cannot cast to T[:
/// reason]",on:value})`, and otherwise `val`.
fn cast_input(val: Value) -> (Value, String) {
    let mut under = &val;
    while let Value::Named(_, v) = under {
        under = v;
    }
    let Value::Error(inner) = under else {
        return (val, String::new());
    };
    let (Some(Value::String(msg)), Some(on)) = (inner.field("message"), inner.field("on")) else {
        return (val, String::new());
    };
    let Some(text) = msg.strip_prefix("cannot cast to ") else {
        return (val, String::new());
    };
    let reason = text
        .split_once(": ")
        .map(|(_, r)| r.to_string())
        .unwrap_or_default();
    (on.clone(), reason)
}

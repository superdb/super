//! Vectors of error values.
//!
//! Go source: `vector/error.go`.

use crate::types::{Context, Field, Type};
use crate::{Any, Const, Record, combine, pick};

/// A vector of errors of type `typ` whose values are `vals`.
#[derive(Clone)]
pub struct Error {
    /// The error type.
    pub typ: Type,
    /// The values inside the errors.
    pub vals: Any,
}

impl Error {
    /// Go's `NewError`.
    pub fn new(typ: Type, vals: Any) -> Error {
        Error { typ, vals }
    }

    /// Go's `NewStringError`: `len` errors with message `msg`.
    pub fn new_string(sctx: &Context, msg: &str, len: u32) -> Error {
        Error {
            typ: sctx.lookup_type_error(&Type::STRING),
            vals: Const::new_string(msg, len).into(),
        }
    }

    /// Go's `NewWrappedError`: errors `{message:msg,on:val}` for the values
    /// of `val`.
    pub fn new_wrapped(sctx: &Context, msg: &str, val: &Any) -> Error {
        let msg_vec: Any = Const::new_string(msg, val.len()).into();
        Error::new_vec_wrapped(sctx, msg_vec, val.clone())
    }

    /// Go's `NewVecWrappedError`: errors `{message:msg,on:val}` with a
    /// message per value.
    pub fn new_vec_wrapped(sctx: &Context, msg: Any, val: Any) -> Error {
        let rec_type = sctx.must_lookup_type_record(vec![
            Field::new("message", msg.typ()),
            Field::new("on", val.typ()),
        ]);
        let n = val.len();
        let rval = Record::new(rec_type.clone(), vec![msg, val], n);
        Error {
            typ: sctx.lookup_type_error(&rec_type),
            vals: rval.into(),
        }
    }
}

/// Go's `NewCombinedError`: `vec` with the slots in `index` replaced by
/// wrapped errors of the values of `on` at those slots.
pub fn new_combined_error(sctx: &Context, msg: &str, vec: &Any, on: &Any, index: &[u32]) -> Any {
    let err = Error::new_wrapped(sctx, msg, &pick(on, index));
    combine(vec, index, err.into())
}

impl Drop for Error {
    /// Drops a deeply nested vector without overflowing the stack.
    fn drop(&mut self) {
        crate::stack::drop_parts(|| std::mem::replace(&mut self.vals, crate::stack::placeholder()));
    }
}

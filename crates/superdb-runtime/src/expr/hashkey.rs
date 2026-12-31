//! Hash keys (Go's `NewHashKey` in `runtime/expr/compare.go`).

use std::sync::Arc;

use superdb::Field;
use superdb_vector::types::Type;
use superdb_vector::{
    APPLY_RIP_UNIONS, Any, Error as ErrorVec, Float, Kind, Null, Record, float_value, under,
};

use crate::context::Context;
use crate::expr::{BoxEval, Evaluator, SuperDefuse, apply_all};
use crate::op::aggregate::unwrap_options;

/// Evaluates an expression for values used as keys compared by their
/// encodings (e.g., in a hash join).  The values are defused, so a super
/// value matches a key of its subtype, and their options are unwrapped,
/// so an option matches a value equal to its payload as it does with ==
/// (Go's `hashKey`).
pub struct HashKey {
    defuse: SuperDefuse,
    expr: BoxEval,
}

impl HashKey {
    /// Go's `NewHashKey`.
    pub fn new(rctx: &Arc<Context>, expr: BoxEval) -> HashKey {
        HashKey {
            defuse: SuperDefuse::new(rctx),
            expr,
        }
    }
}

impl Evaluator for HashKey {
    fn eval(&mut self, this: &Any) -> Any {
        let vec = self.expr.eval(this);
        unwrap_options(&self.defuse.eval(&vec))
    }
}

/// Returns `keys`, join keys of one type, such that hashing them agrees with
/// ==: a null, an error or a missing value, for which == is never true, is
/// null, and -0 is 0.
pub fn equality_key(keys: &Any) -> Any {
    let vec = under(keys);
    if keys.typ() == Type::MISSING || vec.kind() == Kind::Error {
        return Null::new(keys.len()).into();
    }
    if vec.kind() == Kind::Float {
        let vals = (0..vec.len()).map(|i| float_value(vec, i));
        if vals.clone().any(|v| v == 0. && v.is_sign_negative()) {
            // Adding 0 changes only -0.
            return Float::new(vec.typ(), vals.map(|v| v + 0.).collect()).into();
        }
    }
    keys.clone()
}

/// Evaluates the key of a join on more than one equality: a record of the
/// value of each side of them, or null if any of these is null, since an
/// equality with null is never true.  The values of unions are taken out of
/// them, as a join does for a key that isn't a tuple, so that, e.g., a key
/// from a nullable column matches one from a column that isn't.
pub struct JoinTupleKey {
    rctx: Arc<Context>,
    names: Vec<String>,
    keys: Vec<HashKey>,
}

impl JoinTupleKey {
    pub fn new(rctx: &Arc<Context>, elems: Vec<(String, BoxEval)>) -> JoinTupleKey {
        let (names, keys) = elems
            .into_iter()
            .map(|(name, e)| (name, HashKey::new(rctx, e)))
            .unzip();
        JoinTupleKey {
            rctx: rctx.clone(),
            names,
            keys,
        }
    }
}

impl Evaluator for JoinTupleKey {
    fn eval(&mut self, this: &Any) -> Any {
        let vecs = self.keys.iter_mut().map(|k| k.eval(this)).collect();
        apply_all(
            APPLY_RIP_UNIONS,
            |vecs| {
                let vecs: Vec<Any> = vecs.iter().map(equality_key).collect();
                let len = vecs[0].len();
                if vecs.iter().any(|vec| vec.typ() == Type::NULL) {
                    return Null::new(len).into();
                }
                // A none is left out, as in a record expression.
                let (fields, vecs) = self
                    .names
                    .iter()
                    .zip(&vecs)
                    .filter(|(_, vec)| vec.typ() != Type::NONE)
                    .map(|(name, vec)| (Field::new(name, vec.typ()), vec.clone()))
                    .unzip();
                match self.rctx.sctx.lookup_type_record(fields) {
                    Ok(typ) => Record::new(typ, vecs, len).into(),
                    Err(err) => ErrorVec::new_string(&self.rctx.sctx, &err.to_string(), len).into(),
                }
            },
            vecs,
        )
    }
}

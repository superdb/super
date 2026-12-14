//! The cast function (Go's `runtime/expr/function` `cast.go`).

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;

use superdb::Type;
use superdb_vector::{
    Any, Dynamic, Error as ErrorVec, pick, stitch_vec, string_value, type_value_value, under,
};

use super::{Function, Spec};
use crate::context::Context;
use crate::expr::cast::{cast, has_ref};
use crate::expr::literalcast::cast_to_named;
use crate::expr::{BoxEval, CATCH_ALL, CATCH_NULL, catch_first, unsupported};

/// The function `name` if it's one of this module's.
pub(super) fn lookup(rctx: &Arc<Context>, name: &str) -> Option<Spec> {
    Some(match name {
        "cast" => Spec::new(Caster { rctx: rctx.clone() }, 2, 2),
        _ => return None,
    })
}

/// Go's `expr.NewLiteralCast` (see [`crate::expr::literalcast`]).
pub fn new_literal_cast(
    rctx: &Arc<Context>,
    expr: BoxEval,
    typ: &superdb::Value,
) -> std::result::Result<BoxEval, BoxEval> {
    crate::expr::literalcast::new_literal_cast(rctx, expr, typ)
}

/// Go's `caster`.
pub struct Caster {
    rctx: Arc<Context>,
}

impl Function for Caster {
    /// Casts `args[0]` to the targets in `args[1]`, which are type values
    /// or type names (usually a single, constant type).  As with any
    /// function, the arguments have been defused and `call` is applied to
    /// each combination of argument types.
    fn call(&mut self, args: &[Any]) -> Any {
        let rctx = &self.rctx;
        let sctx = &rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL & !CATCH_NULL, args, "cast") {
            return vec;
        }
        let (from, to) = (&args[0], &args[1]);
        let id = to.typ().id();
        if id == Type::TYPE.id() {
            return by_target(from, to, type_value_value, |from, typ| {
                let typ = match if sctx.is_local(&typ) {
                    Ok(typ)
                } else {
                    sctx.translate_type(&typ)
                } {
                    Ok(typ) => typ,
                    Err(err) => {
                        return ErrorVec::new_string(sctx, &err.to_string(), from.len()).into();
                    }
                };
                if has_ref(&typ) {
                    return unsupported(rctx, "ref types", from.len());
                }
                // Casting to any yields super(all) values.
                cast(rctx, &from, &sctx.any_to_super(&typ))
            });
        }
        if id == Type::STRING.id() {
            return by_target(
                from,
                to,
                |vec, slot| string_value(vec, slot).into_owned(),
                |from, name| cast_to_named(rctx, &from, &name),
            );
        }
        ErrorVec::new_wrapped(sctx, "cast target must be a type or type name", to).into()
    }
}

/// Go's `byTarget`: groups the slots of `from` by the target in `to` at
/// each slot and calls `f` to cast each group to its target.
fn by_target<T: Eq + Hash + Clone>(
    from: &Any,
    to: &Any,
    at: impl Fn(&Any, u32) -> T,
    mut f: impl FnMut(Any, T) -> Any,
) -> Any {
    let to = under(to);
    if let Any::Const(_) = to {
        return f(from.clone(), at(to, 0));
    }
    let mut tag_of: HashMap<T, u32> = HashMap::new();
    let mut targets: Vec<T> = Vec::new();
    let mut index: Vec<Vec<u32>> = Vec::new();
    let mut tags = vec![0u32; to.len() as usize];
    for (i, tag) in tags.iter_mut().enumerate() {
        let target = at(to, i as u32);
        let t = *tag_of.entry(target.clone()).or_insert_with(|| {
            targets.push(target);
            index.push(Vec::new());
            targets.len() as u32 - 1
        });
        *tag = t;
        index[t as usize].push(i as u32);
    }
    if targets.len() == 1 {
        return f(from.clone(), targets.pop().unwrap());
    }
    let outs = targets
        .into_iter()
        .zip(&index)
        .map(|(target, index)| f(pick(from, index), target))
        .collect();
    stitch_vec(&Dynamic::new(tags, outs).into())
}

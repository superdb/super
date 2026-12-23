//! User-defined functions (Go's `runtime/expr/udf.go`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use superdb::Field;
use superdb_vector::{Any, Error as ErrorVec, Null, Record};

use super::BoxEval;
use super::function::Function;
use crate::context::Context;
use crate::error::Result;

/// The deepest a user-defined function may recurse (Go's
/// `MaxStackDepth`).  A call nested deeper returns an error value.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub const MAX_STACK_DEPTH: usize = 10_000;
/// In a browser, about half the depth at which a recursion overflows the
/// JavaScript engine's stack (see `superdb::MAX_DEPTH`).
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub const MAX_STACK_DEPTH: usize = 500;

/// Compiles a copy of a function's body, for a [`Udf`] that compiles
/// its body when it's called (see [`Udf::pooled`]).
pub type CompileBody = Box<dyn FnMut() -> Result<BoxEval> + Send>;

/// The compiled bodies of a query's recursive calls that aren't running,
/// by key (see [`Udf::pooled`]).  The query owns it; the functions hold
/// it weakly, since the bodies in it hold functions.
#[derive(Default)]
pub struct BodyPool {
    /// The index of each key in `idle`.
    keys: Mutex<HashMap<String, usize>>,
    /// The idle bodies of each key.
    idle: Mutex<Vec<Vec<BoxEval>>>,
}

impl BodyPool {
    /// The index of `key`, which names copies of a body that are the
    /// same, for [`Udf::pooled`].
    pub fn key(&self, key: String) -> usize {
        let mut keys = lock(&self.keys);
        let n = keys.len();
        *keys.entry(key).or_insert(n)
    }

    /// Takes an idle body for the key `k`, if there is one.
    fn checkout(&self, k: usize) -> Option<BoxEval> {
        lock(&self.idle).get_mut(k).and_then(Vec::pop)
    }

    /// Returns `body`, a body for the key `k`, to the pool.
    fn checkin(&self, k: usize, body: BoxEval) {
        let mut idle = lock(&self.idle);
        if idle.len() <= k {
            idle.resize_with(k + 1, Vec::new);
        }
        idle[k].push(body);
    }
}

/// Locks `m`.  A panic while the lock is held is a bug that has already
/// ended the query, so a poisoned lock is taken as is.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A user-defined function, as the [`Function`] of a
/// [`Call`](super::call::Call) (Go's `UDF`).  A call evaluates the body on
/// a record of the arguments, whose fields are named for the parameters.
///
/// Go compiles a function's body once per call site and lets a recursive
/// call re-enter the body it's in, counting how deeply it's nested.  An
/// evaluator here takes `&mut self` and so can't be re-entered: instead a
/// recursive call runs a copy of the body for its depth, taken from the
/// query's [`BodyPool`] and returned when the call is done.  Each copy
/// knows its depth, which is the number of calls of the function Go would
/// have open when it runs, so the depth limit holds as Go's does.  The
/// calls at one depth run one after another, so they share a copy: the
/// copies grow with the depth of the recursion, not with its number of
/// calls.
pub struct Udf {
    rctx: Arc<Context>,
    name: String,
    params: Vec<String>,
    depth: usize,
    body: Body,
    /// The record type of the last call's arguments, by their types: a
    /// call with arguments of the same types reuses it rather than looking
    /// it up in the type context (a hash of the field names and types).
    arg_type: Option<(
        Vec<superdb_vector::types::Type>,
        superdb_vector::types::Type,
    )>,
}

/// A function's body: compiled, or a copy from a pool.
enum Body {
    Compiled(BoxEval),
    Pooled {
        pool: Weak<BodyPool>,
        key: usize,
        compile: CompileBody,
    },
}

impl Udf {
    /// A function with a compiled body (Go's `NewUDF` and setting its
    /// `Body`).  `depth` is 1 plus the number of calls of the function
    /// that are open whenever this one runs.
    pub fn new(
        rctx: &Arc<Context>,
        name: &str,
        params: &[String],
        depth: usize,
        body: BoxEval,
    ) -> Udf {
        Udf::with_body(rctx, name, params, depth, Body::Compiled(body))
    }

    /// A recursive call, whose body is a copy from `pool` under `key` (see
    /// [`BodyPool::key`]), or a new copy from `compile` if no copy is idle.
    /// A call deeper than [`MAX_STACK_DEPTH`] never compiles one.
    pub fn pooled(
        rctx: &Arc<Context>,
        name: &str,
        params: &[String],
        depth: usize,
        pool: Weak<BodyPool>,
        key: usize,
        compile: CompileBody,
    ) -> Udf {
        let body = Body::Pooled { pool, key, compile };
        Udf::with_body(rctx, name, params, depth, body)
    }

    fn with_body(
        rctx: &Arc<Context>,
        name: &str,
        params: &[String],
        depth: usize,
        body: Body,
    ) -> Udf {
        Udf {
            rctx: rctx.clone(),
            name: name.to_string(),
            params: params.to_vec(),
            depth,
            body,
            arg_type: None,
        }
    }

    /// Evaluates the body on `this`.
    fn eval_body(&mut self, this: &Any) -> Any {
        match &mut self.body {
            Body::Compiled(e) => e.eval(this),
            Body::Pooled { pool, key, compile } => {
                let pool = pool.upgrade();
                let mut body = match pool.as_ref().and_then(|p| p.checkout(*key)) {
                    Some(body) => body,
                    None => match compile() {
                        Ok(body) => {
                            self.rctx.count_udf_body();
                            body
                        }
                        // It compiled once already, so it can't fail, but
                        // if it did, the call returns its error.
                        Err(err) => {
                            return ErrorVec::new_string(
                                &self.rctx.sctx,
                                err.message(),
                                this.len(),
                            )
                            .into();
                        }
                    },
                };
                let out = body.eval(this);
                if let Some(pool) = pool {
                    pool.checkin(*key, body);
                }
                out
            }
        }
    }
}

impl Function for Udf {
    fn call(&mut self, args: &[Any]) -> Any {
        let n = args[0].len();
        let sctx = &self.rctx.sctx;
        if self.depth > MAX_STACK_DEPTH {
            let msg = format!("stack overflow in function {:?}", self.name);
            return ErrorVec::new_string(sctx, &msg, n).into();
        }
        // With no parameters, the call's only argument is `this`, which
        // gives the length.
        let this: Any = if self.params.is_empty() {
            Null::new(n).into()
        } else {
            let types: Vec<_> = args
                .iter()
                .take(self.params.len())
                .map(|a| a.typ())
                .collect();
            let typ = match &self.arg_type {
                Some((t, typ)) if *t == types => typ.clone(),
                _ => {
                    let fields = self
                        .params
                        .iter()
                        .zip(&types)
                        .map(|(p, t)| Field::new(p.clone(), t.clone()))
                        .collect();
                    let typ = sctx.must_lookup_type_record(fields);
                    self.arg_type = Some((types, typ.clone()));
                    typ
                }
            };
            Record::new(typ, args.to_vec(), n).into()
        };
        self.eval_body(&this)
    }
}

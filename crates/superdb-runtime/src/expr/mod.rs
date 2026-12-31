//! Expression evaluation on vectors (Go's `runtime/expr`).
//!
//! | Module         | Go source                                        |
//! |----------------|--------------------------------------------------|
//! | this module    | `eval.go` (`Evaluator`, `Catch*`), `This` in `dot.go` |
//! | [`agg`]        | `agg/` (aggregate functions)                     |
//! | [`aggregator`] | `aggregator.go`                                  |
//! | [`arith`]      | `arith.go`, `arithfuncs.go` (generated), `coerceVals` in `coerce.go` |
//! | [`call`]       | `Call` in `eval.go`                              |
//! | [`cast`]       | the `cast` package                               |
//! | [`function`]   | the `function` package                           |
//! | [`conditional`]| `conditional.go`                                 |
//! | [`compare`]    | `compare.go`, `gencomparefuncs.go` (generated), and the parts of `runtime/sam/expr/coerce` it uses |
//! | [`defuse`]     | `defuse.go`                                      |
//! | [`dot`]        | `dot.go`                                         |
//! | [`downcast`]   | `downcast.go`                                    |
//! | [`dropper`]    | `dropper.go`                                     |
//! | [`hashkey`]    | `NewHashKey` in `compare.go`                     |
//! | [`index`]      | `index.go`                                       |
//! | [`inexpr`]     | `In` in `logic.go`, `isNull` in `compare.go`     |
//! | [`listexpr`]   | `arrayexpr.go`, `setexpr.go`, `mapexpr.go`       |
//! | [`literal`]    | `literal.go`                                     |
//! | [`literalcast`]| `cast.go`                                        |
//! | [`logic`]      | `logic.go` (`And`, `Or`, `Not`)                  |
//! | [`lval`]       | `runtime/sam/expr/lval.go`, `CheckRenameField`   |
//! | [`mapcall`]    | `mapcall.go`                                     |
//! | [`mapspread`]  | `mapspread.go`                                   |
//! | [`matchexpr`]  | `match.go`                                       |
//! | [`merge`]      | `vector/vbuild/merge.go`                         |
//! | [`noneish`]    | `noneish.go`                                     |
//! | [`order`]      | `orderValues` and its helpers in `compare.go`    |
//! | [`predicatewalk`] | `PredicateWalk` in `logic.go`                 |
//! | [`putter`]     | `putter.go`                                      |
//! | [`recordexpr`] | `recordexpr.go`                                  |
//! | [`renamer`]    | `renamer.go`, `runtime/sam/expr/renamer.go`      |
//! | [`sortcmp`]    | `sortcmp.go`                                     |
//! | [`search`]     | `search.go`, `matcher.go`                        |
//! | [`slice`]      | `slice.go`                                       |
//! | [`superdefuse`]| `superdefuse.go`, `SuperChecker` in `runtime/sam/expr/function/defuse.go` |
//! | [`udf`]        | `udf.go`                                         |
//! | [`typeassert`] | `typeassert.go` (`TypeAssert`, `IsType`)         |
//! | [`unaryminus`] | `unaryminus.go`                                  |

pub mod agg;
pub mod aggregator;
pub mod arith;
pub mod call;
pub mod cast;
pub mod chunked;
pub mod coerce;
pub mod compare;
pub mod conditional;
pub mod defuse;
pub mod deref;
pub mod dot;
pub mod downcast;
pub mod dropper;
pub mod function;
pub mod hashkey;
pub mod index;
pub mod inexpr;
pub mod listexpr;
pub mod literal;
pub mod literalcast;
pub mod logic;
pub mod lval;
pub mod mapcall;
pub mod mapspread;
pub mod matchexpr;
pub mod merge;
pub mod noneish;
pub mod order;
pub mod predicatewalk;
pub mod putter;
pub mod recordexpr;
pub mod renamer;
pub mod resolve;
pub mod search;
pub mod semijoin;
pub mod slice;
pub mod sortcmp;
pub mod superdefuse;
pub mod typeassert;
pub mod udf;
pub mod unaryminus;

use superdb_vector::{Any, ApplyOpt, Error as ErrorVec, Kind, apply, apply_ripping};

use crate::context::Context;

pub use arith::Arith;
pub use compare::Compare;
pub use conditional::Conditional;
pub use dot::{DotExpr, new_dotted_expr};
pub use literal::Literal;
pub use logic::{And, Not, Or};
pub use noneish::Noneish;
pub use recordexpr::{RecordElem, RecordExpr};
pub use superdefuse::{SuperChecker, SuperDefuse, writer_defuse};
pub use unaryminus::UnaryMinus;

/// An expression evaluated on a vector, the value of `this`, giving a
/// vector of results of the same length (Go's `Evaluator`).
///
/// Evaluation takes `&mut self` since, as in Go, an evaluator may keep
/// state between calls (e.g., caches), so it isn't shared between
/// threads; it's `Send` so that the operator holding it is.
pub trait Evaluator: Send {
    /// Evaluates the expression on `this`.
    fn eval(&mut self, this: &Any) -> Any;

    /// The value of a [`Literal`], for rungen to see (Go's type assertion
    /// to `*Literal`).
    fn literal(&self) -> Option<&superdb::Value> {
        None
    }
}

/// A boxed evaluator.
pub type BoxEval = Box<dyn Evaluator>;

/// An evaluator whose evaluation and drop, which recurse through the
/// evaluators of its operands, grow the stack as needed, so expressions
/// nested as deeply as the parser allows (10,000 levels) neither
/// overflow a thread's stack when they run nor when they're dropped.
/// rungen wraps the evaluators of expressions with operands in one.
pub struct Grow(Option<BoxEval>);

impl Grow {
    /// Wraps `e`.
    pub fn boxed(e: BoxEval) -> BoxEval {
        Box::new(Grow(Some(e)))
    }
}

impl Evaluator for Grow {
    fn eval(&mut self, this: &Any) -> Any {
        let e = self.0.as_mut().expect("not dropped");
        superdb_vector::stack::grow(|| e.eval(this))
    }
}

impl Drop for Grow {
    fn drop(&mut self) {
        if let Some(e) = self.0.take() {
            superdb_vector::stack::grow(|| drop(e))
        }
    }
}

/// The value of `this` (Go's `This`).
pub struct This;

impl Evaluator for This {
    fn eval(&mut self, this: &Any) -> Any {
        this.clone()
    }
}

/// An evaluator that calls a function (Go's `evalfunc` in
/// `runtime/op/count.go`).
pub struct EvalFn<F>(pub F);

impl<F: FnMut(&Any) -> Any + Send> Evaluator for EvalFn<F> {
    fn eval(&mut self, this: &Any) -> Any {
        (self.0)(this)
    }
}

/// Go's `Catch*` options.
pub const CATCH_OPTION: u32 = 1;
#[allow(missing_docs)]
pub const CATCH_NONE: u32 = 2;
#[allow(missing_docs)]
pub const CATCH_ERROR: u32 = 4;
#[allow(missing_docs)]
pub const CATCH_NULL: u32 = 8;
#[allow(missing_docs)]
pub const CATCH_WRAP_ERROR: u32 = 16;
#[allow(missing_docs)]
pub const CATCH_ALL: u32 = CATCH_OPTION | CATCH_NONE | CATCH_ERROR | CATCH_NULL | CATCH_WRAP_ERROR;
#[allow(missing_docs)]
pub const CATCH_BASIC: u32 = CATCH_ERROR | CATCH_NULL | CATCH_WRAP_ERROR;

/// Go's `CatchFirst`: the first vector of `vecs` that [`catch`] catches,
/// trying errors first, then nulls, then the rest of `opts`.
pub fn catch_first(sctx: &superdb::Context, mut opts: u32, vecs: &[Any], msg: &str) -> Option<Any> {
    let null_or_err = opts & (CATCH_ERROR | CATCH_NULL | CATCH_WRAP_ERROR);
    if null_or_err != 0 {
        let catch_err = null_or_err & (CATCH_ERROR | CATCH_WRAP_ERROR);
        if catch_err != 0 {
            for vec in vecs {
                if let Some(vec) = catch(sctx, catch_err, vec, msg) {
                    return Some(vec);
                }
            }
        }
        let catch_null = null_or_err & CATCH_NULL;
        if catch_null != 0 {
            for vec in vecs {
                if let Some(vec) = catch(sctx, catch_null, vec, msg) {
                    return Some(vec);
                }
            }
        }
    }
    opts &= !(CATCH_ERROR | CATCH_NULL | CATCH_WRAP_ERROR);
    if opts != 0 {
        for vec in vecs {
            if let Some(vec) = catch(sctx, opts, vec, msg) {
                return Some(vec);
            }
        }
    }
    None
}

/// Go's `Catch`: the vector that stands for the whole result when `vec`
/// is an error, missing, none, null or option vector that `opts` catches.
/// A missing is always caught.
pub fn catch(sctx: &superdb::Context, opts: u32, vec: &Any, msg: &str) -> Option<Any> {
    match vec.kind() {
        Kind::Error if opts & CATCH_ERROR != 0 => {
            if opts & CATCH_WRAP_ERROR != 0 {
                return Some(wrap_err(sctx, msg, "error value encountered", vec));
            }
            Some(vec.clone())
        }
        Kind::Missing => Some(catch_err(sctx, msg, "unexpected missing value", vec)),
        Kind::None if opts & CATCH_NONE != 0 => Some(catch_err(
            sctx,
            msg,
            "none value not handled (consider ??)",
            vec,
        )),
        Kind::Null if opts & CATCH_NULL != 0 => Some(vec.clone()),
        Kind::Option if opts & CATCH_OPTION != 0 => Some(catch_err(
            sctx,
            msg,
            "option value not handled (consider ??)",
            vec,
        )),
        _ => None,
    }
}

fn catch_err(sctx: &superdb::Context, prefix: &str, msg: &str, vec: &Any) -> Any {
    let prefix = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}: ")
    };
    ErrorVec::new_string(sctx, &format!("{prefix}{msg}"), vec.len()).into()
}

fn wrap_err(sctx: &superdb::Context, prefix: &str, msg: &str, vec: &Any) -> Any {
    let prefix = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}: ")
    };
    ErrorVec::new_wrapped(sctx, &format!("{prefix}{msg}"), vec).into()
}

/// [`superdb_vector::apply`] for a function that always returns a
/// vector, so the result is always a vector too.
pub(crate) fn apply_all<F>(opt: ApplyOpt, mut f: F, vecs: Vec<Any>) -> Any
where
    F: FnMut(&[Any]) -> Any,
{
    apply_ripping(
        opt,
        &superdefuse::rip_super,
        &mut |vecs: &[Any]| Some(f(vecs)),
        vecs,
    )
    .expect("apply of a function that always returns a vector")
}

/// [`superdb_vector::apply`] where `APPLY_RIP_SUPERS` rips super vectors
/// into the values of their own types (see [`superdefuse::rip_super`])
/// rather than into their fused values.  [`apply_all`] rips this way;
/// [`apply_fused`] doesn't.
pub(crate) fn apply_own<F>(opt: ApplyOpt, eval: &mut F, vecs: Vec<Any>) -> Option<Any>
where
    F: FnMut(&[Any]) -> Option<Any>,
{
    apply_ripping(opt, &superdefuse::rip_super, eval, vecs)
}

/// [`apply_all`] where `APPLY_RIP_SUPERS` rips super vectors into their
/// fused values, for an evaluator that only takes fields from them by
/// name (whose values keep their own super vectors).
pub(crate) fn apply_fused<F>(opt: ApplyOpt, mut f: F, vecs: Vec<Any>) -> Any
where
    F: FnMut(&[Any]) -> Any,
{
    apply(opt, &mut |vecs: &[Any]| Some(f(vecs)), vecs)
        .expect("apply of a function that always returns a vector")
}

/// The error vector an evaluator returns in place of a result it can't
/// compute because the code path isn't ported yet, after recording the
/// missing feature in `rctx` (see [`Context::unsupported`]).
pub(crate) fn unsupported(rctx: &Context, what: &str, len: u32) -> Any {
    rctx.unsupported(what);
    ErrorVec::new_string(
        &rctx.sctx,
        &format!("not yet supported by the Rust runtime: {what}"),
        len,
    )
    .into()
}

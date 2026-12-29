//! Built-in functions (Go's `runtime/expr/function`).
//!
//! [`new`] looks a function up by name, as Go's `New` does, and checks the
//! number of arguments.  The functions are split into modules by family,
//! each with a `lookup` that knows its functions' names and argument
//! counts.  A function Go has that isn't ported yet is refused with the
//! runtime's "not yet supported" error, so a query never runs with a
//! function that's missing.
//!
//! | Module        | Go source                                                    |
//! |---------------|--------------------------------------------------------------|
//! | this module   | `function.go`                                                |
//! | [`cast`]      | `cast.go`                                                    |
//! | [`types`]     | `types.go`, `some.go`, `ok.go`, `under.go`, `unwrap.go`, `optionize.go` |
//! | [`typecons`]  | `typecons.go`, `sumtype.go`                                  |
//! | [`values`]    | `nullif.go`, `coalesce.go`, `has.go`, `len.go`, `hash.go`, `uuid.go` |
//! | [`fuse`]      | `upcast.go`, `downcast.go`, `superdefuse.go`                 |
//! | [`string`]    | `string.go`, `bytes.go`, `json.go`, `parse.go`             |
//! | [`regexp`]    | `regexp.go`, `grep.go`                                       |
//! | [`grok`]      | `grok.go`, `pkg/grok`                                        |
//! | [`math`]      | `math.go`, `time.go`, `datepart.go`, `datepartfuncs.go`, `networkof.go`, `cidrmatch.go` |
//! | [`flatten`]   | `flatten.go`, `paths.go`, `nestdotted.go`                    |

pub mod cast;
pub mod flatten;
pub mod fuse;
pub mod grok;
pub mod math;
pub mod regexp;
pub mod string;
pub mod typecons;
pub mod types;
pub mod values;

use std::sync::Arc;

use superdb_vector::{APPLY_RIP_UNIONS, Any, ApplyOpt, under};

use crate::context::{Context, unsupported_error};
use crate::error::{Error, Result};

/// A function called on vectors of its arguments' values (Go's
/// `expr.Function`).  [`Call`](super::call::Call) applies it to each
/// combination of argument types (see [`Function::apply_opt`]), so `call`
/// sees vectors of one type each, all of the same length.
pub trait Function: Send {
    /// Calls the function on `args`, which has an element per argument
    /// (or, for a function that [needs input](Function::needs_input) or
    /// takes no arguments, `this` and then the arguments).
    fn call(&mut self, args: &[Any]) -> Any;

    /// How [`Call`](super::call::Call) applies the function to its
    /// arguments (Go's optional `ApplyOpt` method).
    fn apply_opt(&self) -> ApplyOpt {
        APPLY_RIP_UNIONS
    }

    /// Whether the arguments are passed without being defused (Go's
    /// optional `NoDefuse` method).
    fn no_defuse(&self) -> bool {
        false
    }

    /// Whether the function takes `this` as a first argument ahead of its
    /// arguments (Go's `NeedsInput` interface).  A function with no
    /// arguments always does.
    fn needs_input(&self) -> bool {
        false
    }
}

/// A function and the numbers of arguments it takes, as a family's
/// `lookup` returns it.  -1 means no limit.
pub struct Spec {
    func: Box<dyn Function>,
    argmin: i32,
    argmax: i32,
}

impl Spec {
    /// A function of `argmin` to `argmax` arguments.
    pub fn new(func: impl Function + 'static, argmin: i32, argmax: i32) -> Spec {
        Spec {
            func: Box::new(func),
            argmin,
            argmax,
        }
    }

    /// A function of one argument (Go's default).
    pub fn unary(func: impl Function + 'static) -> Spec {
        Spec::new(func, 1, 1)
    }
}

/// Go's `ErrNoSuchFunction`.
pub const ERR_NO_SUCH_FUNCTION: &str = "no such function";
/// Go's `ErrTooFewArgs`.
pub const ERR_TOO_FEW_ARGS: &str = "too few arguments";
/// Go's `ErrTooManyArgs`.
pub const ERR_TOO_MANY_ARGS: &str = "too many arguments";

/// Go's `New`: the function `name` called with `narg` arguments.
pub fn new(rctx: &Arc<Context>, name: &str, narg: usize) -> Result<Box<dyn Function>> {
    let spec = cast::lookup(rctx, name)
        .or_else(|| types::lookup(rctx, name))
        .or_else(|| typecons::lookup(rctx, name))
        .or_else(|| values::lookup(rctx, name))
        .or_else(|| fuse::lookup(rctx, name))
        .or_else(|| string::lookup(rctx, name))
        .or_else(|| math::lookup(rctx, name))
        .or_else(|| flatten::lookup(rctx, name));
    let Some(spec) = spec else {
        if GO_FUNCTIONS.contains(&name) {
            return Err(unsupported_error(&format!("function {name}")));
        }
        return Err(Error::new(ERR_NO_SUCH_FUNCTION));
    };
    check_arg_count(narg, spec.argmin, spec.argmax)?;
    Ok(spec.func)
}

/// Go's `CheckArgCount`.
pub fn check_arg_count(narg: usize, argmin: i32, argmax: i32) -> Result<()> {
    let narg = i64::try_from(narg).unwrap_or(i64::MAX);
    if argmin != -1 && narg < i64::from(argmin) {
        return Err(Error::new(ERR_TOO_FEW_ARGS));
    }
    if argmax != -1 && narg > i64::from(argmax) {
        return Err(Error::new(ERR_TOO_MANY_ARGS));
    }
    Ok(())
}

/// Go's `HasBoolResult`: whether the function `name` returns a Boolean.
pub fn has_bool_result(name: &str) -> bool {
    matches!(
        name,
        "grep" | "has" | "has_error" | "is" | "is_error" | "is_ok" | "missing" | "cidr_match"
    )
}

/// Go's `function.IsVolatile`: whether a call to the function `name` might
/// return different results for the same arguments (e.g., now) or change
/// state (e.g., put), so the compiler must not move, drop, duplicate, or
/// evaluate the call at compile time, and the runtime must keep the number
/// and order of calls.  It covers every call tag, including get, put, deref,
/// and resolve, which rungen compiles itself, but not user-defined
/// functions.  A new built-in that's volatile must be added here.
pub fn is_volatile(name: &str) -> bool {
    matches!(name, "deref" | "get" | "now" | "put" | "resolve" | "uuid")
}

/// Go's `underAll`: `args` with their named types removed.
pub fn under_all(args: &[Any]) -> Vec<Any> {
    args.iter().map(|a| under(a).clone()).collect()
}

/// The names Go's `New` knows, so that one not ported yet is refused as
/// unsupported rather than as no such function.
const GO_FUNCTIONS: &[&str] = &[
    "abs",
    "acos",
    "array_type",
    "asin",
    "atan",
    "atan2",
    "base64",
    "bucket",
    "cast",
    "ceil",
    "cidr_match",
    "coalesce",
    "compare",
    "concat",
    "cos",
    "date_part",
    "defuse",
    "downcast",
    "enum_type",
    "error",
    "error_type",
    "exp",
    "flatten",
    "floor",
    "greatest",
    "grep",
    "grok",
    "has",
    "has_error",
    "hash",
    "hex",
    "is",
    "is_error",
    "join",
    "json_stringify",
    "keys",
    "kind",
    "least",
    "len",
    "length",
    "levenshtein",
    "log",
    "lower",
    "map_type",
    "named_type",
    "nameof",
    "nest_dotted",
    "network_of",
    "now",
    "nullif",
    "ok",
    "option_type",
    "optionize",
    "parse_sup",
    "parse_uri",
    "paths",
    "pi",
    "position",
    "pow",
    "record_type",
    "regexp",
    "regexp_replace",
    "replace",
    "round",
    "set_type",
    "sin",
    "some",
    "split",
    "sqrt",
    "strftime",
    "sum_type",
    "super_type",
    "superdefuse",
    "supertypeof",
    "tan",
    "trim",
    "typename",
    "typeof",
    "under",
    "unflatten",
    "union_type",
    "unwrap",
    "upcast",
    "upper",
    "uuid",
    "values",
];

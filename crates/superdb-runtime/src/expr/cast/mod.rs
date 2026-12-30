//! Casting vectors to types (Go's `runtime/expr/cast` package).
//!
//! | Module        | Go source                                          |
//! |---------------|----------------------------------------------------|
//! | this module   | `cast.go`                                          |
//! | [`bool`]      | `bool.go`                                          |
//! | [`bytes`]     | `bytes.go`                                         |
//! | [`complex`]   | `complex.go`, and `super.BestUnionMatch` (`unionmatch.go`) and `vbuild.MergeSameTypesInDynamic` it uses |
//! | [`ip`]        | `ip.go`                                            |
//! | [`number`]    | `number.go`                                        |
//! | [`string`]    | `string.go`                                        |
//! | [`type`]      | `type.go`                                          |
//! | [`uuid`]      | `uuid.go`                                          |
//! | [`strconv`]   | the parts of Go's `strconv` and `pkg/byteconv` the casts use |
//! | [`dateparse`] | the parts of `github.com/araddon/dateparse` that casting a string to a timestamp uses |
//!
//! The functions take the runtime [`Context`] (Go's take the type
//! context) so that a cast this runtime can't do yet (e.g., to a ref type,
//! whose vector isn't ported, or from a string in a date format not ported)
//! is refused as unsupported rather than giving a wrong result.

pub mod bool;
pub mod bytes;
pub mod complex;
pub mod dateparse;
pub mod ip;
pub mod number;
pub mod strconv;
pub mod string;
pub mod r#type;
pub mod uuid;

#[cfg(test)]
mod tests;

use superdb::Type;
use superdb_vector::types::{TypeView, is_unimplemented, view};
use superdb_vector::{
    APPLY_NONE, Any, Const, Dict, Empty, Error as ErrorVec, Kind, Named, NoneVec, Null, OptionVec,
    Union, combine, fill_empty, pick, under,
};

use crate::context::Context;
use crate::expr::{apply_all, unsupported};

pub use complex::{Options, admits_null, cast, cast_with_options, has_error};
pub(crate) use number::adjust_float_precision;

/// Go's `To`: casts `vec`, whose values are of a single type, to `typ`,
/// which is a primitive type, a named type, or (unlike Go, which casts
/// any type here only through [`cast`]) any other type, which gives the
/// error Go gives for one.
pub fn to(rctx: &Context, vec: &Any, typ: &Type) -> Any {
    let sctx = &rctx.sctx;
    match typ {
        Type::Named(_) => return cast_named(rctx, vec, typ),
        Type::Ref(_) => return cast_ref(rctx, vec, typ),
        _ => {}
    }
    let n = vec.len();
    match vec.kind() {
        Kind::Null => {
            if *typ == Type::NULL {
                return vec.clone();
            }
            return Union::new_of_one(sctx.nullable(typ), Null::new(n).into()).into();
        }
        Kind::Missing => {
            if *typ == Type::MISSING {
                return vec.clone();
            }
            return ErrorVec::new_string(sctx, "cannot cast missing (consider ??)", n).into();
        }
        Kind::None => {
            // Casting none to an option type yields that option's none
            // and casting none to a non-option type T is shorthand for
            // casting it to option(T).  Since option(missing) isn't a type,
            // casting none to missing is an error.
            if *typ == Type::NONE {
                return NoneVec::new(n).into();
            }
            if *typ == Type::MISSING {
                return err_cast_failed(sctx, vec, typ, "");
            }
            if let Type::Option(_) = typ {
                return OptionVec::new_none(typ.clone(), n).into();
            }
            return OptionVec::new_none(sctx.lookup_type_option(typ), n).into();
        }
        Kind::Error => return vec.clone(),
        _ => {}
    }
    if is_unimplemented(typ) {
        return err_cast_failed(sctx, vec, typ, "type not yet implemented");
    }
    let id = typ.id();
    if crate::expr::coerce::is_number(id) {
        assemble(rctx, vec, typ, &mut |vec, index| {
            number::cast_to_number(rctx, vec, typ, index)
        })
    } else {
        let f: fn(&Context, &Any, Option<&[u32]>) -> Res = match typ {
            Type::Primitive(p) => match p {
                superdb::Primitive::Bool => bool::cast_to_bool,
                superdb::Primitive::String => string::cast_to_string,
                superdb::Primitive::Bytes => bytes::cast_to_bytes,
                superdb::Primitive::Uuid => uuid::cast_to_uuid,
                superdb::Primitive::Ip => ip::cast_to_ip,
                superdb::Primitive::Net => ip::cast_to_net,
                superdb::Primitive::Type => r#type::cast_to_type,
                _ => return err_cast_failed(sctx, vec, typ, ""),
            },
            _ => return err_cast_failed(sctx, vec, typ, ""),
        };
        assemble(rctx, vec, typ, &mut |vec, index| f(rctx, vec, index))
    }
}

/// The result of a caster (Go's `caster` returns the four values): the
/// cast values (`None` if the vector can't be cast to the type at all),
/// the slots of the values that failed, and a suffix for their error
/// messages.
pub struct Res {
    /// The values that were cast (Go's `ok` is false if this is `None`).
    pub out: Option<Any>,
    /// The slots (in the values cast) that failed.
    pub errs: Vec<u32>,
    /// The suffix of the error message of the values that failed.
    pub msg: &'static str,
    /// What isn't supported if the cast is refused, which overrides the
    /// rest.  (Go has no such case.)
    pub unsupported: Option<&'static str>,
}

impl Res {
    /// A cast of all the values.
    pub fn ok(out: Any) -> Res {
        Res::with_errs(out, Vec::new())
    }

    /// A cast with the values at `errs` failed.
    pub fn with_errs(out: Any, errs: Vec<u32>) -> Res {
        Res {
            out: Some(out),
            errs,
            msg: "",
            unsupported: None,
        }
    }

    /// A vector that can't be cast.
    pub fn fail() -> Res {
        Res {
            out: None,
            errs: Vec::new(),
            msg: "",
            unsupported: None,
        }
    }

    /// A cast this runtime doesn't support yet.
    pub fn unsupported(what: &'static str) -> Res {
        Res {
            out: None,
            errs: Vec::new(),
            msg: "",
            unsupported: Some(what),
        }
    }
}

/// Go's `assemble`: applies `f` to `vec` and returns the results with
/// errors for values that failed.  `f` gets the vector under any view,
/// constant or dictionary and, for a view, its index.
fn assemble(
    rctx: &Context,
    vec: &Any,
    typ: &Type,
    f: &mut dyn FnMut(&Any, Option<&[u32]>) -> Res,
) -> Any {
    let sctx = &rctx.sctx;
    let orig = vec;
    let empty;
    let mut uvec = under(vec);
    if let Any::Const(_) = uvec
        && uvec.is_empty()
    {
        // The value of a constant of no values mustn't be cast, as it may
        // fail.
        empty = fill_empty(&Empty::new(uvec.typ()).into());
        uvec = &empty;
    }
    let res = match uvec {
        Any::Const(c) => {
            let res = f(&c.any, None);
            if let Some(what) = res.unsupported {
                return unsupported(rctx, what, vec.len());
            }
            return match res.out {
                Some(out) if res.errs.is_empty() => Const::new(out, uvec.len()).into(),
                _ => err_cast_failed(sctx, orig, typ, res.msg),
            };
        }
        Any::View(v) => f(&v.any, Some(&v.index)),
        Any::Dict(d) => {
            let mut res = f(&d.any, None);
            if let Some(out) = res.out.take() {
                let out = if !res.errs.is_empty() {
                    let (index, counts, nerrs) = d.rebuild_drop_tags(&res.errs);
                    res.errs = nerrs;
                    Dict::new(out, index, counts)
                } else {
                    Dict::new(out, d.index.clone(), d.counts.clone())
                };
                res.out = Some(out.into());
            }
            res
        }
        _ => f(uvec, None),
    };
    if let Some(what) = res.unsupported {
        return unsupported(rctx, what, vec.len());
    }
    let Some(out) = res.out else {
        return err_cast_failed(sctx, orig, typ, res.msg);
    };
    if !res.errs.is_empty() {
        let errs = err_cast_failed(sctx, &pick(orig, &res.errs), typ, res.msg);
        return combine(&out, &res.errs, errs);
    }
    out
}

/// Go's `castNamed`.
fn cast_named(rctx: &Context, vec: &Any, named: &Type) -> Any {
    let sctx = &rctx.sctx;
    let TypeView::Named(_, inner) = view(named) else {
        unreachable!("cast_named of a type that isn't named")
    };
    let under = named.under();
    if vec.kind() == Kind::None && *under != Type::NONE && *under != Type::MISSING {
        // As for a type that isn't named, casting none to named type T
        // is shorthand for casting it to option(T).
        return OptionVec::new_none(sctx.lookup_type_option(named), vec.len()).into();
    }
    apply_all(
        APPLY_NONE,
        |vecs| {
            let vec = &vecs[0];
            if vec.kind() == Kind::Null && !admits_null_here(inner) {
                // As for a type that isn't named, a null cast to named
                // type T is a null of T|null.  (Wrapping the cast of null
                // to T's underlying type, which is a union with null,
                // would mistype it as T.)
                return Union::new_of_one(sctx.nullable(named), vec.clone()).into();
            }
            apply_all(
                APPLY_NONE,
                |vecs| {
                    let vec = &vecs[0];
                    if vec.kind() == Kind::Error {
                        return vec.clone();
                    }
                    Named::new(named.clone(), vec.clone()).into()
                },
                vec![to(rctx, vec, inner)],
            )
        },
        vec![vec.clone()],
    )
}

/// Go's `admitsNull`: true if a null is a value of `typ`, i.e., `typ`'s
/// underlying type is null or a union with null.
fn admits_null_here(typ: &Type) -> bool {
    match view(typ.under()) {
        TypeView::Primitive(superdb::Primitive::Null) => true,
        TypeView::Union(types) => types.contains(&Type::NULL),
        _ => false,
    }
}

/// Go's `castRef`: casts `vec` to the key type of `r` and makes the
/// results refs (a vector of a ref type is a named vector of it; see
/// `superdb_vector::Named`).
fn cast_ref(rctx: &Context, vec: &Any, r: &Type) -> Any {
    let sctx = &rctx.sctx;
    let TypeView::Ref(_, key) = view(r) else {
        unreachable!("cast_ref of a type that isn't a ref")
    };
    match vec.kind() {
        // As for other types, casting none to ref type T is shorthand for
        // casting it to option(T).
        Kind::None => return OptionVec::new_none(sctx.lookup_type_option(r), vec.len()).into(),
        // As for other types, a null cast to ref type T is a null of
        // T|null.
        Kind::Null => return Union::new_of_one(sctx.nullable(r), vec.clone()).into(),
        _ => {}
    }
    apply_all(
        APPLY_NONE,
        |vecs| {
            let vec = &vecs[0];
            if vec.kind() == Kind::Error {
                return vec.clone();
            }
            Named::new(r.clone(), vec.clone()).into()
        },
        vec![to(rctx, vec, key)],
    )
}

/// Go's `errCastFailed`.
pub(crate) fn err_cast_failed(
    sctx: &superdb::Context,
    vec: &Any,
    typ: &Type,
    msg_suffix: &str,
) -> Any {
    let mut msg = format!("cannot cast to {}", superdb::sup::format_type(typ));
    if !msg_suffix.is_empty() {
        msg.push_str(": ");
        msg.push_str(msg_suffix);
    }
    ErrorVec::new_wrapped(sctx, &msg, vec).into()
}

/// Go's `lengthOf`.
pub(crate) fn length_of(vec: &Any, index: Option<&[u32]>) -> u32 {
    match index {
        Some(index) => index.len() as u32,
        None => vec.len(),
    }
}

/// The slot in the vector of slot `i` of its view (Go's `idx := i; if
/// index != nil { idx = index[i] }`).
#[inline]
pub(crate) fn slot(index: Option<&[u32]>, i: u32) -> u32 {
    match index {
        Some(index) => index[i as usize],
        None => i,
    }
}

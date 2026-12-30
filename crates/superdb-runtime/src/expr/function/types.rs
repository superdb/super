//! Functions on types and on errors, options and other special values
//! (Go's `runtime/expr/function` `types.go`, `some.go`, `ok.go`,
//! `under.go`, `unwrap.go` and `optionize.go`).  Go's `TypeOf`,
//! `SuperTypeOf` and `Defuse`, in `types.go`, are in [`super::fuse`].
//!
//! The type constructors are in [`super::typecons`] and the functions on
//! values (`nullif`, `coalesce`, `has`, `len`, `hash` and `uuid`) in
//! [`super::values`].

use std::collections::HashMap;
use std::sync::Arc;

use superdb::Kind as TypeKind;
use superdb_vector::bitvec::Bits;
use superdb_vector::scode::Builder;
use superdb_vector::types::{Field, Type, TypeView, view};
use superdb_vector::{
    APPLY_NONE, APPLY_RIP_OPTIONS, APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, ApplyOpt, Bool, Const,
    DynamicValueBuilder, Error as ErrorVec, Kind, NoneVec, OptionVec, StringVec, TypeValue,
    new_combined_error, pick, push_view_or_const, string_value, type_value_value, under,
};

use super::{Function, Spec};
use crate::context::Context;
use crate::expr::logic::{eval_or, flatten_bool};
use crate::expr::typeassert::is_type;
use crate::expr::{CATCH_ALL, CATCH_NONE, Evaluator, SuperDefuse, apply_all, catch};

/// The function `name` if it's one of this module's.
pub(super) fn lookup(rctx: &Arc<Context>, name: &str) -> Option<Spec> {
    let sctx = &rctx.sctx;
    Some(match name {
        "error" => Spec::unary(ErrorFn { sctx: sctx.clone() }),
        "has_error" => Spec::unary(HasError { sctx: sctx.clone() }),
        "is" => Spec::new(Is { sctx: sctx.clone() }, 2, 2),
        "is_error" => Spec::unary(IsErr),
        "kind" => Spec::unary(KindFn::new(rctx)),
        "nameof" => Spec::unary(NameOf { sctx: sctx.clone() }),
        "ok" => Spec::unary(Ok::new(rctx)),
        "optionize" => Spec::unary(Optionize { sctx: sctx.clone() }),
        "some" => Spec::unary(Some_::new(rctx)),
        "typename" => Spec::unary(TypeName { sctx: sctx.clone() }),
        "under" => Spec::unary(Under { sctx: sctx.clone() }),
        "unwrap" => Spec::unary(Unwrap::new(rctx)),
        _ => return None,
    })
}

/// The type value (the body of a value of type `type`) of `typ`, a type of
/// the query context.
pub(crate) fn type_value_bytes(sctx: &superdb::Context, typ: &Type) -> Vec<u8> {
    sctx.lookup_type_value(typ)
        .unwrap_or_else(|err| panic!("type value of a type of the query context: {err}"))
}

/// Go's `Context.WrapError`: the type and body of the error
/// `{message:msg,on:val}` for the value of type `typ` with body `body`.
pub(crate) fn wrap_error(
    sctx: &superdb::Context,
    msg: &str,
    typ: &Type,
    body: &[u8],
) -> (Type, Vec<u8>) {
    let rec = sctx.must_lookup_type_record(vec![
        Field::new("message", Type::STRING),
        Field::new("on", typ.clone()),
    ]);
    let mut b = Builder::new();
    b.append(msg.as_bytes());
    b.append(body);
    (sctx.lookup_type_error(&rec), b.bytes().to_vec())
}

/// Go's `Kind.String`.
pub(super) fn kind_string(kind: TypeKind) -> &'static str {
    match kind {
        TypeKind::Primitive => "primitive",
        TypeKind::Record => "record",
        TypeKind::Array => "array",
        TypeKind::Set => "set",
        TypeKind::Map => "map",
        TypeKind::Union => "union",
        TypeKind::Enum => "enum",
        TypeKind::Decimal => "decimal",
        TypeKind::Super => "super",
        TypeKind::Option => "option",
        TypeKind::Error => "error",
    }
}

/// Go's `TypeValueValue`, which also takes a vector whose type is `type`
/// under named types.  (Go's panics on a named vector.)
pub(super) fn type_at(vec: &Any, slot: u32) -> Type {
    let (mut vec, mut slot) = (vec, slot);
    loop {
        (vec, slot) = match vec {
            Any::Named(n) => (&n.any, slot),
            Any::Const(c) => (&c.any, 0),
            Any::View(v) => (&v.any, v.index[slot as usize]),
            Any::Dict(d) => (&d.any, u32::from(d.index[slot as usize])),
            Any::Dynamic(d) => (
                &d.values[d.tags[slot as usize] as usize],
                d.forward_tag_map()[slot as usize],
            ),
            _ => return type_value_value(vec, slot),
        };
    }
}

/// Go's `StringValue`, which also takes a vector whose type is `string`
/// under named types.  (Go's panics on a named vector.)
pub(super) fn str_at(vec: &Any, slot: u32) -> std::borrow::Cow<'_, str> {
    let (mut vec, mut slot) = (vec, slot);
    loop {
        (vec, slot) = match vec {
            Any::Named(n) => (&n.any, slot),
            Any::Const(c) => (&c.any, 0),
            Any::View(v) => (&v.any, v.index[slot as usize]),
            Any::Dict(d) => (&d.any, u32::from(d.index[slot as usize])),
            Any::Dynamic(d) => (
                &d.values[d.tags[slot as usize] as usize],
                d.forward_tag_map()[slot as usize],
            ),
            _ => return string_value(vec, slot),
        };
    }
}

/// Go's `HasError`.
pub struct HasError {
    sctx: superdb::Context,
}

impl HasError {
    fn has_error(&self, input: &Any) -> Any {
        // Values nest as deeply as their types, so grow the stack.
        superdb_vector::stack::grow(|| self.has_error_here(input))
    }

    fn has_error_here(&self, input: &Any) -> Any {
        let n = input.len();
        let (vec, index) = match under(input) {
            Any::View(v) => (&v.any, Some(v.index.as_slice())),
            vec => (vec, None),
        };
        let list = |values: &Any, offsets: &[u32]| {
            list_has_error(&self.has_error(values), index, offsets, n)
        };
        match vec {
            Any::Record(rec) => {
                let mut result: Option<Any> = None;
                for f in &rec.fields {
                    let f = match index {
                        Some(index) => pick(f, index),
                        None => f.clone(),
                    };
                    let has = self.has_error(&f);
                    result = Some(match result {
                        None => has,
                        Some(result) => eval_or(&self.sctx, result, has),
                    });
                }
                result.unwrap_or_else(|| Bool::new_false(n).into())
            }
            Any::Array(a) => list(&a.values, &a.offsets),
            Any::Set(s) => list(&s.values, &s.offsets),
            Any::Map(m) => {
                let keys = list(&m.keys, &m.offsets);
                let vals = list(&m.values, &m.offsets);
                eval_or(&self.sctx, keys, vals)
            }
            _ => apply_all(
                APPLY_RIP_UNIONS | APPLY_RIP_SUPERS,
                |vecs| IsErr.call(vecs),
                vec![input.clone()],
            ),
        }
    }
}

impl Function for HasError {
    fn call(&mut self, args: &[Any]) -> Any {
        self.has_error(&args[0])
    }
}

/// Go's `listHasError`.
fn list_has_error(inner: &Any, index: Option<&[u32]>, offsets: &[u32], length: u32) -> Any {
    let mut out = Bits::new_false(length);
    let mut index2 = Vec::new();
    for i in 0..length {
        let idx = index.map_or(i, |index| index[i as usize]) as usize;
        let (start, end) = (offsets[idx], offsets[idx + 1]);
        if end == start {
            continue;
        }
        index2.clear();
        index2.extend(start..end);
        let view = pick(inner, &index2);
        if flatten_bool(&view).bits.true_count() > 0 {
            out.set(i);
        }
    }
    Bool::new(out).into()
}

/// Go's `Is`.
pub struct Is {
    sctx: superdb::Context,
}

impl Function for Is {
    fn call(&mut self, args: &[Any]) -> Any {
        let (vec, type_vec) = (&args[0], &args[1]);
        if type_vec.typ().id() != Type::TYPE.id() {
            return ErrorVec::new_wrapped(&self.sctx, "is: type value argument expected", type_vec)
                .into();
        }
        if let Any::Const(_) = under(type_vec) {
            return is_type(vec, &type_at(type_vec, 0));
        }
        // A type's hash and equality don't depend on its cached flags,
        // its only interior mutability.
        #[allow(clippy::mutable_key_type)]
        let mut slots_by_type: HashMap<Type, Vec<u32>> = HashMap::new();
        for k in 0..vec.len() {
            slots_by_type
                .entry(type_at(type_vec, k))
                .or_default()
                .push(k);
        }
        let mut out = Bits::new_false(vec.len());
        for (typ, slots) in slots_by_type {
            let is = flatten_bool(&is_type(&pick(vec, &slots), &typ));
            for (k, &slot) in slots.iter().enumerate() {
                if is.is_set(k as u32) {
                    out.set(slot);
                }
            }
        }
        Bool::new(out).into()
    }

    fn apply_opt(&self) -> ApplyOpt {
        APPLY_NONE
    }
}

/// Go's `IsErr`.
pub struct IsErr;

impl Function for IsErr {
    fn call(&mut self, args: &[Any]) -> Any {
        let v = args[0].kind() == Kind::Error;
        Const::new_bool(v, args[0].len()).into()
    }
}

/// Go's `NameOf`.
pub struct NameOf {
    sctx: superdb::Context,
}

impl Function for NameOf {
    fn call(&mut self, args: &[Any]) -> Any {
        let vec = &args[0];
        let typ = vec.typ();
        if let Type::Named(named) = &typ {
            return Const::new_string(named.name(), vec.len()).into();
        }
        if typ.id() != Type::TYPE.id() {
            return ErrorVec::new_wrapped(&self.sctx, "nameof: not a value of a named type", vec)
                .into();
        }
        let mut out = StringVec::new_empty(vec.len());
        let mut errs = Vec::new();
        for i in 0..vec.len() {
            match type_at(vec, i) {
                Type::Named(named) => out.append(named.name()),
                _ => errs.push(i),
            }
        }
        if !errs.is_empty() {
            return new_combined_error(
                &self.sctx,
                "nameof: not a named type",
                &out.into(),
                vec,
                &errs,
            );
        }
        out.into()
    }
}

/// Go's `TypeName`.
pub struct TypeName {
    sctx: superdb::Context,
}

impl Function for TypeName {
    fn call(&mut self, args: &[Any]) -> Any {
        let vec = under(&args[0]);
        if vec.typ() != Type::STRING {
            return ErrorVec::new_wrapped(
                &self.sctx,
                "typename: argument must be a string",
                &args[0],
            )
            .into();
        }
        let mut errs = Vec::new();
        let mut out = TypeValue::new_empty(&self.sctx);
        for i in 0..vec.len() {
            let s = str_at(vec, i);
            match self.sctx.lookup_by_name(&s) {
                Some(typ) => out.append(&typ),
                None => errs.push(i),
            }
        }
        if !errs.is_empty() {
            return new_combined_error(
                &self.sctx,
                "typename: unknown type name",
                &out.into(),
                vec,
                &errs,
            );
        }
        out.into()
    }
}

/// Go's `Error`: the error of a value.
pub struct ErrorFn {
    sctx: superdb::Context,
}

impl Function for ErrorFn {
    fn call(&mut self, args: &[Any]) -> Any {
        let vec = &args[0];
        ErrorVec::new(self.sctx.lookup_type_error(&vec.typ()), vec.clone()).into()
    }

    fn apply_opt(&self) -> ApplyOpt {
        APPLY_NONE
    }
}

/// Go's `Kind`.
pub struct KindFn {
    defuse: SuperDefuse,
}

impl KindFn {
    fn new(rctx: &Arc<Context>) -> KindFn {
        KindFn {
            defuse: SuperDefuse::new(rctx),
        }
    }

    fn call1(&mut self, vec: &Any) -> Any {
        if self.defuse.has_super(&vec.typ()) {
            // Superdefuse changes the kind only of a super value (or a
            // union containing one).
            match vec.kind() {
                Kind::Super => {
                    if let Any::Super(sup) = push_view_or_const(vec) {
                        return self.super_kind(&sup);
                    }
                }
                Kind::Union => {
                    if let Any::Union(u) = push_view_or_const(under(vec)) {
                        let d = Any::Dynamic(u.dynamic().clone());
                        return apply_all(APPLY_NONE, |vecs| self.call1(&vecs[0]), vec![d]);
                    }
                }
                _ => {}
            }
        }
        kind(vec)
    }

    /// Go's `superKind`: the kinds of the superdefused values of `sup`,
    /// which are the kinds of their subtypes except for type values, whose
    /// kind is the kind of the type value.  Only the type values are
    /// superdefused.
    fn super_kind(&mut self, sup: &Arc<superdb_vector::Super>) -> Any {
        let types = sup.subtypes.types();
        let index: Vec<u32> = types
            .iter()
            .enumerate()
            .filter(|(_, t)| *t.under() == Type::TYPE)
            .map(|(i, _)| i as u32)
            .collect();
        if index.is_empty() {
            return kind(&Any::TypeValue(sup.subtypes.clone()));
        }
        let defused = self.defuse.eval(&pick(&Any::Super(sup.clone()), &index));
        let n = types.len() as u32;
        let type_kinds = apply_all(APPLY_NONE, |vecs| kind(&vecs[0]), vec![defused]);
        let mut out = StringVec::new_empty(n);
        let mut j = 0;
        for (i, typ) in types.iter().enumerate() {
            if index.get(j) == Some(&(i as u32)) {
                out.append(&string_value(&type_kinds, j as u32));
                j += 1;
            } else {
                out.append(kind_string(typ.kind()));
            }
        }
        out.into()
    }
}

impl Function for KindFn {
    fn call(&mut self, args: &[Any]) -> Any {
        self.call1(&args[0])
    }

    fn apply_opt(&self) -> ApplyOpt {
        APPLY_NONE
    }

    // The kind of a super value is computed from its subtypes without its
    // data, as for typeof.
    fn no_defuse(&self) -> bool {
        true
    }
}

/// Go's `Kind.kind`.
fn kind(vec: &Any) -> Any {
    let vec = under(vec);
    match vec.kind() {
        Kind::Type => {
            let mut out = StringVec::new_empty(vec.len());
            for i in 0..vec.len() {
                out.append(kind_string(type_at(vec, i).kind()));
            }
            out.into()
        }
        Kind::Super => match push_view_or_const(vec) {
            Any::Super(sup) => kind(&Any::TypeValue(sup.subtypes.clone())),
            // With no values, it's an Empty.
            _ => StringVec::new_empty(0).into(),
        },
        _ => Const::new_string(kind_string(vec.typ().kind()), vec.len()).into(),
    }
}

/// Go's `Ok`: an error becomes none.
pub struct Ok {
    defuse: SuperDefuse,
}

impl Ok {
    fn new(rctx: &Arc<Context>) -> Ok {
        Ok {
            defuse: SuperDefuse::new(rctx),
        }
    }
}

impl Function for Ok {
    fn call(&mut self, args: &[Any]) -> Any {
        let vec = self.defuse.eval(&args[0]);
        apply_all(
            APPLY_NONE,
            |vecs| {
                let vec = &vecs[0];
                if vec.kind() == Kind::Error {
                    return NoneVec::new(vec.len()).into();
                }
                vec.clone()
            },
            vec![vec],
        )
    }

    fn apply_opt(&self) -> ApplyOpt {
        APPLY_NONE
    }
}

/// Go's `Some`: a value becomes an option's some.
pub struct Some_ {
    rctx: Arc<Context>,
    defuse: SuperDefuse,
}

impl Some_ {
    fn new(rctx: &Arc<Context>) -> Some_ {
        Some_ {
            rctx: rctx.clone(),
            defuse: SuperDefuse::new(rctx),
        }
    }
}

impl Function for Some_ {
    fn call(&mut self, args: &[Any]) -> Any {
        let vec = self.defuse.eval(&args[0]);
        let sctx = &self.rctx.sctx;
        apply_all(
            APPLY_NONE,
            |vecs| {
                let vec = &vecs[0];
                match vec.kind() {
                    Kind::Error | Kind::Option | Kind::Missing => vec.clone(),
                    Kind::None => {
                        ErrorVec::new_string(sctx, "none cannot be some", vec.len()).into()
                    }
                    _ => {
                        OptionVec::new_some(sctx.lookup_type_option(&vec.typ()), vec.clone()).into()
                    }
                }
            },
            vec![vec],
        )
    }

    fn apply_opt(&self) -> ApplyOpt {
        APPLY_NONE
    }
}

/// Go's `Under`.
pub struct Under {
    sctx: superdb::Context,
}

impl Under {
    fn call1(&self, arg: &Any) -> Any {
        if catch(&self.sctx, CATCH_NONE, arg, "under").is_some() {
            return arg.clone();
        }
        let dict_index;
        let (vec, index) = match arg {
            Any::Const(c) => return Const::new(self.call1(&c.any), arg.len()).into(),
            Any::View(v) => (&v.any, Some(&v.index)),
            // Go's Under has no case for a dict, so it passes a
            // dict-encoded column of type values through (DIVERGENCES.md).
            Any::Dict(d) => {
                dict_index = d.index.iter().map(|&i| u32::from(i)).collect::<Vec<u32>>();
                (&d.any, Some(&dict_index))
            }
            vec => (vec, None),
        };
        let out = match vec {
            Any::Named(n) => n.any.clone(),
            Any::Error(e) => e.vals.clone(),
            Any::Option(_) => apply_all(
                APPLY_RIP_OPTIONS,
                |vecs| match under(&vecs[0]) {
                    Any::Option(o) => o.any.clone(),
                    vec => vec.clone(),
                },
                vec![vec.clone()],
            ),
            Any::Union(u) => Any::Dynamic(u.dynamic().clone()),
            // A type-only vector (see typeDemand in the optimizer) never
            // has a named, error, option, or union type since the loader
            // builds those vectors with their tags around type-only values,
            // so under leaves it as is just as it would its data.
            Any::TypeOnly(_) => return arg.clone(),
            Any::TypeValue(tv) if tv.is_empty() => vec.clone(),
            Any::TypeValue(tv) => {
                let mut b = DynamicValueBuilder::new();
                for i in 0..tv.len() {
                    let (typ, body) = self.under_type(&tv.value(i));
                    b.write(&typ, &body);
                }
                b.build(&self.sctx)
            }
            _ => return arg.clone(),
        };
        match index {
            Some(index) => pick(&out, index),
            None => out,
        }
    }

    /// Go's `underType`: the type underlying `typ` as a value: for a named
    /// type, the named type's underlying type; for an array or set type,
    /// the element type; for an option, error, or super type, the type it
    /// wraps; for a union type, an array of the union's types; for a map
    /// type, a record `{key:<K>,value:<V>}` of the key and value types;
    /// and otherwise, `typ`.
    fn under_type(&self, typ: &Type) -> (Type, Vec<u8>) {
        let sctx = &self.sctx;
        let tv = |t: &Type| (Type::TYPE, type_value_bytes(sctx, t));
        match view(typ) {
            TypeView::Named(..) | TypeView::Ref(..) => tv(typ.under()),
            TypeView::Array(t)
            | TypeView::Set(t)
            | TypeView::Option(t)
            | TypeView::Error(t)
            | TypeView::Super(t) => tv(t),
            TypeView::Union(types) => {
                let mut b = Builder::new();
                for t in types {
                    b.append(&type_value_bytes(sctx, t));
                }
                (sctx.lookup_type_array(&Type::TYPE), b.bytes().to_vec())
            }
            TypeView::Map(k, v) => {
                let rec = sctx.must_lookup_type_record(vec![
                    Field::new("key", Type::TYPE),
                    Field::new("value", Type::TYPE),
                ]);
                let mut b = Builder::new();
                b.append(&type_value_bytes(sctx, k));
                b.append(&type_value_bytes(sctx, v));
                (rec, b.bytes().to_vec())
            }
            _ => tv(typ),
        }
    }
}

impl Function for Under {
    fn call(&mut self, args: &[Any]) -> Any {
        self.call1(&args[0])
    }

    // Keeps unions from being ripped before call, which handles them, so
    // under strips one level from a named union (e.g., a named sum type)
    // rather than from each of the union's values.
    fn apply_opt(&self) -> ApplyOpt {
        APPLY_NONE
    }
}

/// Go's `Unwrap`.
pub struct Unwrap {
    sctx: superdb::Context,
    defuse: SuperDefuse,
}

impl Unwrap {
    fn new(rctx: &Arc<Context>) -> Unwrap {
        Unwrap {
            sctx: rctx.sctx.clone(),
            defuse: SuperDefuse::new(rctx),
        }
    }
}

impl Function for Unwrap {
    fn call(&mut self, args: &[Any]) -> Any {
        let vec = self.defuse.eval(&args[0]);
        let sctx = &self.sctx;
        apply_all(
            APPLY_RIP_OPTIONS,
            |vecs| {
                let vec = &vecs[0];
                if let Any::Option(o) = under(vec) {
                    if let Any::None(_) = o.any {
                        return ErrorVec::new_wrapped(sctx, "unwrap on none", vec).into();
                    }
                    return o.any.clone();
                }
                vec.clone()
            },
            vec![vec],
        )
    }

    fn apply_opt(&self) -> ApplyOpt {
        APPLY_NONE
    }
}

/// Go's `Optionize`: its type argument with every union type that has a
/// missing member, and every union type of a record field that has a null
/// member, replaced by an option type (see
/// [`superdb::Context::optionize_missing`]).
pub struct Optionize {
    sctx: superdb::Context,
}

impl Function for Optionize {
    fn call(&mut self, args: &[Any]) -> Any {
        let vec = &args[0];
        if let Some(vec) = catch(&self.sctx, CATCH_ALL, vec, "optionize") {
            return vec;
        }
        if vec.typ() != Type::TYPE {
            return ErrorVec::new_wrapped(&self.sctx, "optionize: argument is not a type", vec)
                .into();
        }
        if let Any::Const(_) = vec {
            let typ = self.sctx.optionize_missing(&type_at(vec, 0));
            return Const::new(TypeValue::new(&self.sctx, &[typ]).into(), vec.len()).into();
        }
        let types: Vec<Type> = (0..vec.len())
            .map(|i| self.sctx.optionize_missing(&type_at(vec, i)))
            .collect();
        TypeValue::new(&self.sctx, &types).into()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::expr::function::new;
    use superdb_vector::{from_values, to_values};

    /// A runtime context.
    pub fn rctx() -> Arc<Context> {
        Context::new(superdb::Context::new())
    }

    /// The vector of the SUP values `vals`.
    pub fn vec_of(rctx: &Arc<Context>, vals: &[&str]) -> Any {
        let vals: Vec<superdb::Value> = vals
            .iter()
            .map(|s| superdb::sup::parse_value(&rctx.sctx, s).unwrap())
            .collect();
        from_values(&rctx.sctx, &vals).unwrap()
    }

    /// The values of `vec` as SUP.
    pub fn sup(vec: &Any) -> Vec<String> {
        to_values(vec)
            .unwrap()
            .iter()
            .map(superdb::sup::format_value)
            .collect()
    }

    /// Calls the function `name` as Call does on `args`, without
    /// defusing them.
    pub fn call(rctx: &Arc<Context>, name: &str, args: Vec<Any>) -> Vec<String> {
        let mut f = new(rctx, name, args.len()).unwrap();
        let opt = f.apply_opt();
        sup(&apply_all(opt, |vecs| f.call(vecs), args))
    }

    /// Calls the function `name` on vectors of the SUP values `args`.
    pub fn run(name: &str, args: &[&[&str]]) -> Vec<String> {
        let rctx = rctx();
        let args = args.iter().map(|a| vec_of(&rctx, a)).collect();
        call(&rctx, name, args)
    }

    #[test]
    fn is() {
        assert_eq!(
            run(
                "is",
                &[&["1", "\"a\"", "null"], &["<int64>", "<int64>", "<string>"]]
            ),
            ["true", "false", "false"]
        );
        // A constant type.
        let rctx = rctx();
        let vec = vec_of(&rctx, &["1", "2::(int64|string)", "\"a\"::(int64|string)"]);
        let typ: Any = Const::new_type(&rctx.sctx, &Type::INT64, 3).into();
        assert_eq!(call(&rctx, "is", vec![vec, typ]), ["true", "true", "false"]);
        assert_eq!(
            run("is", &[&["1"], &["\"foo\""]]),
            [r#"error({message:"is: type value argument expected",on:"foo"})"#]
        );
    }

    #[test]
    fn is_named_type_value() {
        // Go panics on a type value of a named type.
        let rctx = rctx();
        let named = rctx.sctx.lookup_type_named("t", &Type::TYPE).unwrap();
        let tv: Any = TypeValue::new(&rctx.sctx, &[Type::INT64, Type::STRING]).into();
        let tv: Any = superdb_vector::Named::new(named.clone(), tv).into();
        let vec = vec_of(&rctx, &["1", "2"]);
        assert_eq!(call(&rctx, "is", vec![vec.clone(), tv]), ["true", "false"]);
        let tv: Any = TypeValue::new(&rctx.sctx, &[Type::INT64]).into();
        let tv: Any = Const::new(superdb_vector::Named::new(named, tv).into(), 2).into();
        assert_eq!(call(&rctx, "is", vec![vec, tv]), ["true", "true"]);
    }

    #[test]
    fn is_option() {
        assert_eq!(
            run(
                "is",
                &[
                    &["1::option(int64)", "none::option(int64)", "\"a\""],
                    &["<option(int64)>", "<int64>", "<int64>"]
                ]
            ),
            ["true", "false", "false"]
        );
        assert_eq!(
            run(
                "is",
                &[
                    &["1::option(int64)", "2::option(int64)"],
                    &["<int64>", "<int64>"]
                ]
            ),
            ["true", "true"]
        );
    }

    #[test]
    fn has_error() {
        assert_eq!(
            run(
                "has_error",
                &[&[
                    "{a:1}",
                    "{a:error(1)}",
                    "[1,2]",
                    "[1,error(2)]",
                    "map{\"a\":error(1)}",
                    "set[1,2]",
                    "error(1)",
                    "1",
                    "{}",
                    "[]::[int64]",
                ]]
            ),
            [
                "false", "true", "false", "true", "true", "false", "true", "false", "false",
                "false"
            ]
        );
    }

    #[test]
    fn has_error_view() {
        let rctx = rctx();
        let vec = vec_of(
            &rctx,
            &[
                "{a:[1::(int64|error(int64))]}",
                "{a:[1,error(1)]}",
                "{a:[2::(int64|error(int64))]}",
            ],
        );
        let view: Any = superdb_vector::View::new(vec, vec![2, 1, 1]).into();
        assert_eq!(
            call(&rctx, "has_error", vec![view]),
            ["false", "true", "true"]
        );
    }

    #[test]
    fn nameof() {
        let rctx = rctx();
        let port = rctx.sctx.lookup_type_named("port", &Type::INT16).unwrap();
        let vals: Any = vec_of(&rctx, &["80::int16"]);
        let named: Any = superdb_vector::Named::new(port.clone(), vals).into();
        assert_eq!(call(&rctx, "nameof", vec![named]), [r#""port""#]);
        let tv: Any = TypeValue::new(&rctx.sctx, &[port, Type::INT64]).into();
        assert_eq!(
            call(&rctx, "nameof", vec![tv]),
            [
                r#""port""#,
                r#"error({message:"nameof: not a named type",on:<int64>})"#
            ]
        );
        assert_eq!(
            run("nameof", &[&["1"]]),
            [r#"error({message:"nameof: not a value of a named type",on:1})"#]
        );
    }

    #[test]
    fn typename() {
        let rctx = rctx();
        rctx.sctx.lookup_type_named("port", &Type::INT16).unwrap();
        let v = vec_of(&rctx, &["\"port\"", "\"nope\""]);
        assert_eq!(
            call(&rctx, "typename", vec![v]),
            [
                "<port>",
                r#"error({message:"typename: unknown type name",on:"nope"})"#
            ]
        );
        assert_eq!(
            run("typename", &[&["1"]]),
            [r#"error({message:"typename: argument must be a string",on:1})"#]
        );
    }

    #[test]
    fn kind() {
        assert_eq!(
            run(
                "kind",
                &[&[
                    "1",
                    "{a:1}",
                    "[1]",
                    "set[1]",
                    "map{1:2}",
                    "1::(int64|string)",
                    "error(1)",
                    "1::option(int64)",
                    "<{a:int64}>",
                    "<int64>",
                    "null",
                ]]
            ),
            [
                r#""primitive""#,
                r#""record""#,
                r#""array""#,
                r#""set""#,
                r#""map""#,
                r#""union""#,
                r#""error""#,
                r#""option""#,
                r#""record""#,
                r#""primitive""#,
                r#""primitive""#,
            ]
        );
    }

    #[test]
    fn error() {
        assert_eq!(
            run("error", &[&["1", "\"a\""]]),
            ["error(1)", r#"error("a")"#]
        );
    }

    #[test]
    fn under() {
        assert_eq!(
            run(
                "under",
                &[&[
                    "1",
                    "error(1)",
                    "1::option(int64)",
                    "none::option(int64)",
                    "<[int64]>",
                    "<set[string]>",
                    "<option(int64)>",
                    "<error(string)>",
                    "<int64|string>",
                    "<map{string:int64}>",
                    "<int64>",
                ]]
            ),
            [
                "1",
                "1",
                "1",
                "none",
                "<int64>",
                "<string>",
                "<int64>",
                "<string>",
                "[<int64>,<string>]",
                "{key:<string>,value:<int64>}",
                "<int64>",
            ]
        );
        let rctx = rctx();
        let u = vec_of(&rctx, &["1::(int64|string)", "\"a\"::(int64|string)"]);
        assert_eq!(call(&rctx, "under", vec![u]), ["1", r#""a""#]);
        let c: Any = Const::new(vec_of(&rctx, &["error(1)"]), 2).into();
        assert_eq!(call(&rctx, "under", vec![c]), ["1", "1"]);
    }

    #[test]
    fn unwrap() {
        assert_eq!(
            run(
                "unwrap",
                &[&["1::option(int64)", "none::option(int64)", "2"]]
            ),
            [
                "1",
                r#"error({message:"unwrap on none",on?:none::int64})"#,
                "2"
            ]
        );
    }

    #[test]
    fn optionize() {
        assert_eq!(
            run("optionize", &[&["<int64|missing>", "<{a:null|int64}>"]]),
            ["<option(int64)>", "<{a?:int64}>"]
        );
        assert_eq!(
            run("optionize", &[&["1"]]),
            [r#"error({message:"optionize: argument is not a type",on:1})"#]
        );
        assert_eq!(
            run("optionize", &[&["error(1)"]]),
            [r#"error({message:"optionize: error value encountered",on:error(1)})"#]
        );
    }

    #[test]
    fn has_error_deep() {
        // Values nested as deeply as the SUP reader takes, on a thread
        // with a default-sized stack.
        let n = 9_998;
        let text = "[".repeat(n) + "error(1)" + &"]".repeat(n);
        let out = std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || {
                let rctx = rctx();
                let vec = vec_of(&rctx, &[&text]);
                let out = call(&rctx, "has_error", vec![vec.clone()]);
                let kinds = call(&rctx, "kind", vec![vec]);
                (out, kinds)
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(
            out,
            (vec!["true".to_string()], vec![r#""array""#.to_string()])
        );
    }

    #[test]
    fn dict_and_view() {
        let rctx = rctx();
        let strs = vec_of(&rctx, &["\"a\"", "\"bcd\""]);
        let dict: Any = superdb_vector::Dict::new(strs, vec![1, 0, 1], vec![1, 2]).into();
        assert_eq!(
            call(&rctx, "kind", vec![dict.clone()]),
            [r#""primitive""#; 3]
        );
        assert_eq!(call(&rctx, "len", vec![dict.clone()]), ["3", "1", "3"]);
        assert_eq!(
            call(&rctx, "typename", vec![dict]),
            [
                r#"error({message:"typename: unknown type name",on:"bcd"})"#,
                r#"error({message:"typename: unknown type name",on:"a"})"#,
                r#"error({message:"typename: unknown type name",on:"bcd"})"#,
            ]
        );
        let types = vec_of(&rctx, &["<int64>", "<[string]>"]);
        let view: Any = superdb_vector::View::new(types, vec![1, 1, 0]).into();
        assert_eq!(
            call(&rctx, "under", vec![view.clone()]),
            ["<string>", "<string>", "<int64>"]
        );
        assert_eq!(call(&rctx, "len", vec![view]), ["1", "1", "1"]);
    }
}

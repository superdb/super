//! Type constructors (Go's `runtime/expr/function` `typecons.go` and
//! `sumtype.go`).

use std::collections::HashMap;
use std::sync::Arc;

use superdb_vector::scode::{Builder, Iter};
use superdb_vector::types::{Field, Type, TypeView, view};
use superdb_vector::{Any, Const, DynamicValueBuilder, Error as ErrorVec, TypeValue};

use super::types::{str_at, type_value_bytes, wrap_error};
use super::{Function, Spec};
use crate::context::Context;
use crate::expr::{CATCH_ALL, catch, catch_first};

/// The function `name` if it's one of this module's.
pub(super) fn lookup(rctx: &Arc<Context>, name: &str) -> Option<Spec> {
    let sctx = &rctx.sctx;
    Some(match name {
        "named_type" => Spec::new(NamedTypeFn { sctx: sctx.clone() }, 2, 2),
        "sum_type" => Spec::unary(SumType { sctx: sctx.clone() }),
        _ => Spec::unary(TypeCons::new(sctx, name)?),
    })
}

/// Which type constructor a [`TypeCons`] is.
#[derive(Clone, Copy, PartialEq)]
enum Cons {
    Array,
    Set,
    Error,
    Super,
    Option,
    Record,
    Map,
    Union,
    Enum,
}

/// A type constructor function, which returns a new type value formed from
/// the type values in its argument, e.g., `record_type({x:<int64>})` is
/// `<{x:int64}>` (Go's `typeCons`).
pub struct TypeCons {
    sctx: superdb::Context,
    name: &'static str,
    cons: Cons,
    /// Describes the argument for error messages.
    arg: &'static str,
}

impl TypeCons {
    /// Go's `newTypeCons`: the type constructor function `name`, which
    /// takes a single argument, or `None` if there's no such function.
    fn new(sctx: &superdb::Context, name: &str) -> Option<TypeCons> {
        let (name, cons, arg) = match name {
            "array_type" => ("array_type", Cons::Array, "a type value"),
            "set_type" => ("set_type", Cons::Set, "a type value"),
            "error_type" => ("error_type", Cons::Error, "a type value"),
            "super_type" => ("super_type", Cons::Super, "a type value"),
            "option_type" => ("option_type", Cons::Option, "a type value"),
            "record_type" => ("record_type", Cons::Record, "a record of type values"),
            "map_type" => (
                "map_type",
                Cons::Map,
                "a record of the form {key:<type>,value:<type>}",
            ),
            "union_type" => ("union_type", Cons::Union, "an array of type values"),
            "enum_type" => ("enum_type", Cons::Enum, "an array of strings"),
            _ => return None,
        };
        Some(TypeCons {
            sctx: sctx.clone(),
            name,
            cons,
            arg,
        })
    }

    /// Whether a value of type `typ` is a valid argument.
    fn ok(&self, typ: &Type) -> bool {
        match self.cons {
            Cons::Array | Cons::Set | Cons::Error | Cons::Super | Cons::Option => is_type_type(typ),
            Cons::Record => match view(typ.under()) {
                TypeView::Record(fields) => fields.iter().all(|f| is_type_type(&f.ty)),
                _ => false,
            },
            Cons::Map => match view(typ.under()) {
                TypeView::Record(fields) => {
                    fields.len() == 2
                        && fields[0].name == "key"
                        && is_type_type(&fields[0].ty)
                        && fields[1].name == "value"
                        && is_type_type(&fields[1].ty)
                }
                _ => false,
            },
            Cons::Union => is_list_of(typ, &Type::TYPE),
            Cons::Enum => is_list_of(typ, &Type::STRING),
        }
    }

    /// The type for the value of type `typ` with body `body`.
    fn make(&self, typ: &Type, body: &[u8]) -> Result<Type, String> {
        let sctx = &self.sctx;
        match self.cons {
            Cons::Array | Cons::Set | Cons::Error | Cons::Super | Cons::Option => {
                let inner = lookup_type(sctx, body)?;
                Ok(match self.cons {
                    Cons::Array => sctx.lookup_type_array(&inner),
                    Cons::Set => sctx.lookup_type_set(&inner),
                    Cons::Error => sctx.lookup_type_error(&inner),
                    Cons::Super => sctx.lookup_type_super(&inner).map_err(|e| e.to_string())?,
                    _ => {
                        // An option can't hold an option, missing or
                        // none, named or not.
                        let under = inner.under();
                        if matches!(under, Type::Option(_))
                            || *under == Type::MISSING
                            || *under == Type::NONE
                        {
                            return Err("invalid option type".into());
                        }
                        sctx.lookup_type_option(&inner)
                    }
                })
            }
            Cons::Record => {
                let TypeView::Record(rec) = view(typ.under()) else {
                    unreachable!("ok checked for a record")
                };
                let mut fields = Vec::with_capacity(rec.len());
                let mut it = Iter::new(body);
                for f in rec {
                    let typ = lookup_type(sctx, it.next_body())?;
                    fields.push(Field::new(f.name.clone(), typ));
                }
                sctx.lookup_type_record(fields).map_err(|e| e.to_string())
            }
            Cons::Map => {
                let mut it = Iter::new(body);
                let key = lookup_type(sctx, it.next_body())?;
                let value = lookup_type(sctx, it.next_body())?;
                Ok(sctx.lookup_type_map(&key, &value))
            }
            Cons::Union => {
                let mut types = Vec::new();
                let mut it = Iter::new(body);
                while !it.done() {
                    types.push(lookup_type(sctx, it.next_body())?);
                }
                // The members of a union in the array are members of the
                // result since a union can't contain a union.
                let mut flat = Vec::new();
                for typ in types {
                    match &typ {
                        Type::Union(u) => flat.extend(u.iter().cloned()),
                        _ => flat.push(typ),
                    }
                }
                let mut flat = superdb::unique_types(flat);
                match flat.len() {
                    0 => return Err("empty array".into()),
                    // A union of one type is just that type.
                    1 => return Ok(flat.pop().unwrap()),
                    _ => {}
                }
                sctx.lookup_type_union(&flat)
                    .ok_or_else(|| "invalid union type".into())
            }
            Cons::Enum => {
                let mut symbols: Vec<String> = Vec::new();
                let mut it = Iter::new(body);
                while !it.done() {
                    let s = String::from_utf8_lossy(it.next_body()).into_owned();
                    if symbols.contains(&s) {
                        return Err(format!("duplicate symbol {s}"));
                    }
                    symbols.push(s);
                }
                if symbols.is_empty() {
                    return Err("empty array".into());
                }
                Ok(sctx.lookup_type_enum(symbols))
            }
        }
    }

    /// Go's `typeCons.call`: the type value for the value of type `typ`
    /// with body `body` or an error.
    fn call1(&self, typ: &Type, body: &[u8]) -> (Type, Vec<u8>) {
        match self.make(typ, body) {
            Ok(t) => (Type::TYPE, type_value_bytes(&self.sctx, &t)),
            Err(err) => wrap_error(&self.sctx, &format!("{}: {err}", self.name), typ, body),
        }
    }
}

impl Function for TypeCons {
    fn call(&mut self, args: &[Any]) -> Any {
        let vec = &args[0];
        if let Some(vec) = catch(&self.sctx, CATCH_ALL, vec, self.name) {
            return vec;
        }
        if !self.ok(&vec.typ()) {
            let msg = format!("{}: argument must be {}", self.name, self.arg);
            return ErrorVec::new_wrapped(&self.sctx, &msg, vec).into();
        }
        if vec.is_empty() {
            return TypeValue::new_empty(&self.sctx).into();
        }
        let mut sb = Builder::new();
        if let Any::Const(_) = vec {
            let (typ, body) = superdb_vector::value_at(&mut sb, vec, 0);
            let (typ, body) = self.call1(&typ, body);
            return Const::from_value(&self.sctx, &typ, &body, vec.len()).into();
        }
        // The same argument is often repeated so each is computed once.
        let mut cache: HashMap<Vec<u8>, (Type, Vec<u8>)> = HashMap::new();
        let mut b = DynamicValueBuilder::new();
        for i in 0..vec.len() {
            let (typ, body) = superdb_vector::value_at(&mut sb, vec, i);
            if !cache.contains_key(body) {
                let out = self.call1(&typ, body);
                cache.insert(body.to_vec(), out);
            }
            let (t, v) = &cache[body];
            b.write(t, v);
        }
        b.build(&self.sctx)
    }
}

/// Go's `lookupType`: the type of the type value `b`.
fn lookup_type(sctx: &superdb::Context, b: &[u8]) -> Result<Type, String> {
    sctx.lookup_by_value(b).map_err(|e| e.to_string())
}

/// Go's `isTypeType`.
fn is_type_type(typ: &Type) -> bool {
    *typ.under() == Type::TYPE
}

/// Go's `isListOf`: whether `typ` is an array of `elem` (or an empty
/// array).
fn is_list_of(typ: &Type, elem: &Type) -> bool {
    let TypeView::Array(inner) = view(typ.under()) else {
        return false;
    };
    let inner = inner.under();
    inner == elem || *inner == Type::NONE
}

/// The `named_type` function, which returns a named type from its name and
/// type arguments (Go's `namedType`).
pub struct NamedTypeFn {
    sctx: superdb::Context,
}

impl Function for NamedTypeFn {
    fn call(&mut self, args: &[Any]) -> Any {
        if let Some(vec) = catch_first(&self.sctx, CATCH_ALL, args, "named_type") {
            return vec;
        }
        let (names, types) = (&args[0], &args[1]);
        if *names.typ().under() != Type::STRING {
            return ErrorVec::new_wrapped(&self.sctx, "named_type: name must be a string", names)
                .into();
        }
        if !is_type_type(&types.typ()) {
            return ErrorVec::new_wrapped(
                &self.sctx,
                "named_type: type must be a type value",
                types,
            )
            .into();
        }
        if names.is_empty() {
            return TypeValue::new_empty(&self.sctx).into();
        }
        let mut sb = Builder::new();
        let mut b = DynamicValueBuilder::new();
        for i in 0..names.len() {
            let name = str_at(names, i);
            let (typ, body) = superdb_vector::value_at(&mut sb, types, i);
            let result = lookup_type(&self.sctx, body)
                .and_then(|t| crate::expr::literalcast::lookup_type_named(&self.sctx, &name, &t));
            match result {
                Ok(named) => b.write(&Type::TYPE, &type_value_bytes(&self.sctx, &named)),
                Err(err) => {
                    let (t, v) = wrap_error(&self.sctx, &format!("named_type: {err}"), &typ, body);
                    b.write(&t, &v);
                }
            }
        }
        b.build(&self.sctx)
    }
}

/// The union of named types formed from a map of type names to types,
/// i.e., `sum_type(map{"A":<T1>,"B":<T2>})` is `<A=T1|B=T2>` (Go's
/// `SumType`).
pub struct SumType {
    sctx: superdb::Context,
}

impl SumType {
    /// Go's `SumType.call`: the sum type for the map of type `typ` with
    /// body `body` or an error.
    fn call1(&self, typ: &Type, body: &[u8]) -> (Type, Vec<u8>) {
        let sctx = &self.sctx;
        let err = |msg: &str| wrap_error(sctx, &format!("sum_type: {msg}"), typ, body);
        let mut types = Vec::new();
        let mut it = Iter::new(body);
        while !it.done() {
            let name = String::from_utf8_lossy(it.next_body()).into_owned();
            // Go panics on a bad type value, which a value of type type
            // never is.
            let t = match sctx.lookup_by_value(it.next_body()) {
                Ok(t) => t,
                Err(e) => return err(&e.to_string()),
            };
            match crate::expr::literalcast::lookup_type_named(sctx, &name, &t) {
                Ok(named) => types.push(named),
                Err(e) => return err(&e),
            }
        }
        let typ = match types.len() {
            0 => return err("empty map"),
            // A union of one type is just that type.
            1 => types.pop().unwrap(),
            _ => match sctx.lookup_type_union(&types) {
                Some(u) => u,
                None => return err("invalid union type"),
            },
        };
        (Type::TYPE, type_value_bytes(sctx, &typ))
    }
}

impl Function for SumType {
    fn call(&mut self, args: &[Any]) -> Any {
        let vec = &args[0];
        if let Some(vec) = catch(&self.sctx, CATCH_ALL, vec, "sum_type") {
            return vec;
        }
        let ok = match view(vec.typ().under()) {
            TypeView::Map(k, v) => *k.under() == Type::STRING && *v.under() == Type::TYPE,
            _ => false,
        };
        if !ok {
            return ErrorVec::new_wrapped(
                &self.sctx,
                "sum_type: argument is not a map of strings to types",
                vec,
            )
            .into();
        }
        if vec.is_empty() {
            return TypeValue::new_empty(&self.sctx).into();
        }
        let mut sb = Builder::new();
        if let Any::Const(_) = vec {
            let (typ, body) = superdb_vector::value_at(&mut sb, vec, 0);
            let (typ, body) = self.call1(&typ, body);
            return Const::from_value(&self.sctx, &typ, &body, vec.len()).into();
        }
        let mut b = DynamicValueBuilder::new();
        for i in 0..vec.len() {
            let (typ, body) = superdb_vector::value_at(&mut sb, vec, i);
            let (t, v) = self.call1(&typ, body);
            b.write(&t, &v);
        }
        b.build(&self.sctx)
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::tests::run;

    #[test]
    fn single() {
        assert_eq!(
            run("array_type", &[&["<int64>", "<string>", "<int64>"]]),
            ["<[int64]>", "<[string]>", "<[int64]>"]
        );
        assert_eq!(run("set_type", &[&["<int64>"]]), ["<set[int64]>"]);
        assert_eq!(run("error_type", &[&["<int64>"]]), ["<error(int64)>"]);
        assert_eq!(
            run(
                "option_type",
                &[&["<int64>", "<missing>", "<option(int64)>"]]
            ),
            [
                "<option(int64)>",
                r#"error({message:"option_type: invalid option type",on:<missing>})"#,
                r#"error({message:"option_type: invalid option type",on:<option(int64)>})"#,
            ]
        );
        assert_eq!(
            run("array_type", &[&["1"]]),
            [r#"error({message:"array_type: argument must be a type value",on:1})"#]
        );
        assert_eq!(run("array_type", &[&["null"]]), ["null"]);
        assert_eq!(
            run("array_type", &[&["error(1)"]]),
            [r#"error({message:"array_type: error value encountered",on:error(1)})"#]
        );
    }

    #[test]
    fn record_and_map() {
        assert_eq!(
            run("record_type", &[&["{x:<int64>,y:<[string]>}", "{}"]]),
            ["<{x:int64,y:[string]}>", "<{}>"]
        );
        assert_eq!(
            run("map_type", &[&["{key:<string>,value:<int64>}"]]),
            ["<map{string:int64}>"]
        );
        assert_eq!(
            run("map_type", &[&["{key:<string>}"]]),
            [
                r#"error({message:"map_type: argument must be a record of the form {key:<type>,value:<type>}",on:{key:<string>}})"#
            ]
        );
    }

    #[test]
    fn union_and_enum() {
        assert_eq!(
            run(
                "union_type",
                &[&[
                    "[<int64>,<string>,<int64>]",
                    "[<int64|string>,<bool>]",
                    "[<int64>]"
                ]]
            ),
            ["<int64|string>", "<int64|bool|string>", "<int64>"]
        );
        assert_eq!(
            run("union_type", &[&["[]"]]),
            [r#"error({message:"union_type: empty array",on:[]})"#]
        );
        assert_eq!(
            run("enum_type", &[&["[\"red\",\"green\"]", "[\"a\",\"a\"]"]]),
            [
                "<enum(red,green)>",
                r#"error({message:"enum_type: duplicate symbol a",on:["a","a"]})"#
            ]
        );
    }

    #[test]
    fn named_and_sum() {
        assert_eq!(
            run(
                "named_type",
                &[
                    &["\"P\"", "\"P\"", "\"P\""],
                    &["<int64>", "<int64>", "<string>"]
                ]
            ),
            [
                "<P>",
                "<P>",
                r#"error({message:"named_type: type \"P\" redefined",on:<string>})"#
            ]
        );
        assert_eq!(
            run(
                "sum_type",
                &[&[
                    "map{\"A\":<int64>,\"B\":<string>}",
                    "map{\"C\":<int64>}",
                    "map{}::map{string:type}"
                ]]
            ),
            [
                "<A|B>",
                "<C>",
                r#"error({message:"sum_type: empty map",on:map{}::map{string:type}})"#
            ]
        );
        assert_eq!(
            run("sum_type", &[&["1"]]),
            [r#"error({message:"sum_type: argument is not a map of strings to types",on:1})"#]
        );
    }
}

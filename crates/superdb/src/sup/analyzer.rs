//! The SUP analyzer, which types a syntax tree of values in a context, and
//! the builder, which turns the typed tree into a [`Value`].
//!
//! Go source: `sup/analyzer.go` and `sup/builder.go`.  The error messages
//! are Go's.

use std::cell::RefCell;
use std::sync::Arc;

use super::ast::{AstType, AstValue, Decl, TypeName};
use super::literal;
use super::parser::quote;
use super::text::Text;
use crate::context::{check_decimal, Context};
use crate::error::{Error, Result};
use crate::types::{Field, NamedType, Primitive, Type};
use crate::value::Value;

/// A value typed by the analyzer (Go's `sup.Value`).  Each holds its type,
/// which may be a named type.
#[derive(Debug)]
enum Typed {
    Primitive(Type, String),
    Record(Type, Vec<Typed>),
    Array(Type, Vec<Typed>),
    Set(Type, Vec<Typed>),
    Union(Type, Box<Typed>),
    Enum(Type, String),
    Map(Type, Vec<(Typed, Typed)>),
    Null(Type),
    TypeValue(Type, Type),
    Error(Type, Box<Typed>),
    /// A super value: its type, its value, and its subtype.
    Super(Type, Box<Typed>, Type),
    Missing(Type),
    None(Type),
    /// An option value (`None` for a none).
    Option(Type, Option<Box<Typed>>),
}

impl Typed {
    /// Moves the typed value out of `self`, leaving a null.
    fn take(&mut self) -> Typed {
        std::mem::replace(self, Typed::Null(Type::NULL))
    }

    fn take_parts(&mut self, out: &mut Vec<Typed>) {
        match self {
            Typed::Record(_, vals) | Typed::Array(_, vals) | Typed::Set(_, vals) => {
                out.append(vals)
            }
            Typed::Map(_, entries) => {
                for (k, v) in std::mem::take(entries) {
                    out.push(k);
                    out.push(v);
                }
            }
            Typed::Union(_, v)
            | Typed::Error(_, v)
            | Typed::Super(_, v, _)
            | Typed::Option(_, Some(v)) => out.push(v.take()),
            _ => {}
        }
    }

    fn typ(&self) -> &Type {
        match self {
            Typed::Primitive(t, _)
            | Typed::Record(t, _)
            | Typed::Array(t, _)
            | Typed::Set(t, _)
            | Typed::Union(t, ..)
            | Typed::Enum(t, _)
            | Typed::Map(t, _)
            | Typed::Null(t)
            | Typed::TypeValue(t, _)
            | Typed::Error(t, _)
            | Typed::Super(t, ..)
            | Typed::Missing(t)
            | Typed::None(t)
            | Typed::Option(t, _) => t,
        }
    }
}

pub(super) fn err<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Message(msg.into()))
}

/// Go's `FormatType` of a type quoted with `%q`.
fn qtype(t: &Type) -> String {
    quote(&format_type(t))
}

pub(super) fn format_type(t: &Type) -> String {
    super::format_type(t)
}

/// Go's `TypeUnder`, which is nil for a named type that's being declared
/// (e.g., in a recursive type's definition).
fn under(mut t: &Type) -> Option<&Type> {
    loop {
        match t {
            Type::Named(n) => t = n.try_inner()?,
            Type::Ref(r) => t = &r.1,
            t => return Some(t),
        }
    }
}

fn is_option(t: &Type) -> bool {
    matches!(under(t), Some(Type::Option(_)))
}

fn union_has(t: &Type, member: &Type) -> bool {
    matches!(under(t), Some(Type::Union(types)) if types.contains(member))
}

/// Returns an error if a type under an option can't be `t`: missing, none
/// or another option type, named or not.
pub(super) fn check_option_type(t: &Type) -> Result<()> {
    match under(t) {
        Some(under) if matches!(under, Type::Option(_)) => err(format!(
            "option some type cannot be type {}",
            format_type(under)
        )),
        _ => check_some_type(t),
    }
}

/// Returns an error if the type of an optional field can't be `t`: missing
/// or none.  (Unlike in `option(t)`, `t` may be an option type, which the
/// field's type then is.)
pub(super) fn check_some_type(t: &Type) -> Result<()> {
    match under(t) {
        Some(under) if *under == Type::MISSING || *under == Type::NONE => err(format!(
            "option some type cannot be type {}",
            format_type(under)
        )),
        _ => Ok(()),
    }
}

pub(crate) struct Analyzer<'a> {
    pub(super) sctx: &'a Context,
    /// What the text has declared before the value being analyzed.
    pub(super) text: &'a RefCell<Text>,
}

impl<'a> Analyzer<'a> {
    pub(crate) fn new(sctx: &'a Context, text: &'a RefCell<Text>) -> Analyzer<'a> {
        Analyzer { sctx, text }
    }

    /// Types `val` and builds its value.
    pub(crate) fn convert_and_build(&self, val: &AstValue) -> Result<Value> {
        let typed = self.convert_value(val)?;
        crate::stack::grow(|| build(&typed))
    }

    fn convert_value(&self, val: &AstValue) -> Result<Typed> {
        crate::stack::grow(|| self.convert_value_inner(val))
    }

    fn convert_value_inner(&self, val: &AstValue) -> Result<Typed> {
        match val {
            AstValue::Decls(decls, val) => {
                self.bind_decls(decls)?;
                self.convert_value(val)
            }
            AstValue::Decorated(val, typ) => {
                let decorator = self.convert_type(typ)?;
                let v = self.convert_value(val)?;
                self.decorate(v, &decorator)
            }
            AstValue::Primitive(name, text) => self.convert_primitive(name, text),
            AstValue::TypeValue(t) => self.convert_type_value(t),
            AstValue::Record(fields) => {
                let mut vals = Vec::with_capacity(fields.len());
                let mut tfields = Vec::with_capacity(fields.len());
                for f in fields {
                    let mut val = self.convert_value(&f.value)?;
                    let mut typ = val.typ().clone();
                    let under = typ.under();
                    if f.opt && !is_option(&typ) && *under != Type::MISSING && *under != Type::NONE
                    {
                        // Wrap the type in an option type if it isn't one
                        // already.  A missing value is left as is and
                        // caught when the record is built.
                        typ = self.lookup_option(&typ)?;
                        val = Typed::Option(typ.clone(), Some(Box::new(val)));
                    }
                    tfields.push(Field::new(f.name.clone(), typ));
                    vals.push(val);
                }
                Ok(Typed::Record(self.sctx.lookup_type_record(tfields)?, vals))
            }
            AstValue::Array(elems) => {
                let (elems, elem) = self.convert_elems(elems)?;
                Ok(Typed::Array(self.sctx.lookup_type_array(&elem), elems))
            }
            AstValue::Set(elems) => {
                let (elems, elem) = self.convert_elems(elems)?;
                Ok(Typed::Set(self.sctx.lookup_type_set(&elem), elems))
            }
            AstValue::Map(entries) => {
                let mut keys = Vec::with_capacity(entries.len());
                let mut vals = Vec::with_capacity(entries.len());
                for (k, v) in entries {
                    keys.push(self.convert_value(k)?);
                    vals.push(self.convert_value(v)?);
                }
                let (keys, key_type) = self.normalize_elems(keys)?;
                let (vals, val_type) = self.normalize_elems(vals)?;
                Ok(Typed::Map(
                    self.sctx.lookup_type_map(&key_type, &val_type),
                    keys.into_iter().zip(vals).collect(),
                ))
            }
            AstValue::Error(val) => {
                let v = self.convert_value(val)?;
                Ok(Typed::Error(
                    self.sctx.lookup_type_error(v.typ()),
                    Box::new(v),
                ))
            }
            AstValue::Super(val, typ) => {
                let v = self.convert_value(val)?;
                let sub = self.convert_type(typ)?;
                let t = self.sctx.lookup_type_super(v.typ())?;
                Ok(Typed::Super(t, Box::new(v), sub))
            }
            AstValue::Some(val) => {
                let v = self.convert_value(val)?;
                let under = v.typ().under();
                if *under == Type::MISSING || *under == Type::NONE {
                    return err(format!(
                        "some() cannot contain a {} value",
                        format_type(under)
                    ));
                }
                if is_option(v.typ()) {
                    return err("some() cannot contain an option value");
                }
                let t = self.lookup_option(v.typ())?;
                Ok(Typed::Option(t, Some(Box::new(v))))
            }
            // Go's analyzer panics on the nil value its parser leaves.
            AstValue::Nil => err("value expected"),
        }
    }

    fn bind_decls(&self, decls: &[Decl]) -> Result<()> {
        for decl in decls {
            if let Decl::Scope(prefix, scope) = decl {
                self.text.borrow_mut().declare_scope(prefix, scope)?;
            }
        }
        if self.text.borrow().has_scoped(decls) {
            return self.bind_block(decls);
        }
        let globals = decls.iter().filter_map(|d| match d {
            Decl::Type(name, typ) => Some((name.name.as_str(), typ)),
            Decl::Scope(..) => None,
        });
        self.bind_type_decls(&globals.collect::<Vec<_>>())
    }

    /// Go's `bindTypeDecls`.  As in Go, the declarations of names that
    /// aren't bound yet are bound first, in order, and then the others are
    /// checked against their bindings.  (Go deadlocks on a name declared
    /// twice in one block; here the second is checked against the first;
    /// see port/DIVERGENCES.md.)
    fn bind_type_decls(&self, decls: &[(&str, &AstType)]) -> Result<()> {
        let mut declared: Vec<(Arc<NamedType>, Option<crate::NamedPatch>)> = Vec::new();
        for (name, _) in decls {
            if let Some((named, _)) = declared.iter().find(|(n, _)| n.name() == *name) {
                let named = named.clone();
                declared.push((named, None));
                continue;
            }
            let (named, patch) = self.sctx.declare_type_named(name)?;
            declared.push((named, patch));
        }
        let binds: Vec<bool> = declared.iter().map(|(_, p)| p.is_some()).collect();
        // Go converts every declaration it binds, binding it to missing if
        // its type fails, and returns the last failure.  Here a failed
        // declaration isn't bound, and its patch is kept until the block
        // fails, when dropping the patches forgets the names declared
        // here.
        let mut binding_err = None;
        for (k, (_, typ)) in decls.iter().enumerate() {
            let Some(patch) = declared[k].1.take() else {
                continue;
            };
            match self.convert_type(typ) {
                Ok(typ) if binding_err.is_none() => {
                    if let Err(e) = self.sctx.bind_type_named(patch, &typ) {
                        binding_err = Some(e);
                    }
                }
                Ok(_) => declared[k].1 = Some(patch),
                Err(e) => {
                    binding_err = Some(e);
                    declared[k].1 = Some(patch);
                }
            }
        }
        if let Some(e) = binding_err {
            return Err(e);
        }
        // The declarations of names bound already (or declared earlier in
        // the block) must match their bindings.
        for (k, (_, typ)) in decls.iter().enumerate() {
            if binds[k] {
                continue;
            }
            let typ = self.convert_type(typ)?;
            let named = &declared[k].0;
            if *named.inner() != typ {
                return err(format!("type {} redefined", quote(named.name())));
            }
        }
        Ok(())
    }

    fn convert_primitive(&self, name: &str, text: &str) -> Result<Typed> {
        let Some(p) = Primitive::from_name(name) else {
            return err(format!("no such primitive type: {}", quote(name)));
        };
        Ok(match p {
            Primitive::Null => Typed::Null(Type::NULL),
            Primitive::Missing => Typed::Missing(Type::MISSING),
            Primitive::None => Typed::None(Type::NONE),
            p => Typed::Primitive(Type::Primitive(p), text.to_string()),
        })
    }

    fn convert_type_value(&self, t: &AstType) -> Result<Typed> {
        Ok(Typed::TypeValue(Type::TYPE, self.convert_type(t)?))
    }

    fn convert_elems(&self, elems: &[AstValue]) -> Result<(Vec<Typed>, Type)> {
        let mut out = Vec::with_capacity(elems.len());
        for e in elems {
            out.push(self.convert_value(e)?);
        }
        self.normalize_elems(out)
    }

    /// Go's `normalizeElems`: the element type of values (the union of
    /// their types if they differ), with the values decorated with it.
    fn normalize_elems(&self, vals: Vec<Typed>) -> Result<(Vec<Typed>, Type)> {
        if vals.is_empty() {
            return Ok((vals, Type::NONE));
        }
        let types: Vec<Type> = vals.iter().map(|v| v.typ().clone()).collect();
        let unique = crate::types::unique_types(crate::types::flatten(types));
        match unique.len() {
            0 => return Ok((vals, Type::NONE)),
            1 => return Ok((vals, unique.into_iter().next().unwrap())),
            _ => {}
        }
        let Some(union) = self.sctx.lookup_type_union(&unique) else {
            return err("anonymous union inside union");
        };
        let mut out = Vec::with_capacity(vals.len());
        for v in vals {
            out.push(self.decorate(v, &union)?);
        }
        Ok((out, union))
    }

    fn lookup_option(&self, t: &Type) -> Result<Type> {
        self.sctx.try_lookup_type_option(t)
    }

    fn decorate(&self, val: Typed, typ: &Type) -> Result<Typed> {
        crate::stack::grow(|| self.decorate_inner(val, typ))
    }

    fn decorate_inner(&self, val: Typed, typ: &Type) -> Result<Typed> {
        // Decorating a value with any (e.g., 1::any) makes it a value of
        // type super(all) as no value has type any.
        let typ = &self.sctx.any_to_super(typ);
        if val.typ() == typ {
            return Ok(val);
        }
        let under = typ.under();
        match &val {
            Typed::Missing(_) => {
                if *under != Type::MISSING && !union_has(typ, &Type::MISSING) {
                    return err(format!(
                        "missing value cannot be decorated with {}",
                        qtype(typ)
                    ));
                }
            }
            // As with cast, decorating none with a union type that doesn't
            // contain none is shorthand for the none of option(union).
            Typed::None(_) if matches!(under, Type::Union(_)) && !union_has(typ, &Type::NONE) => {
                return Ok(Typed::Option(self.lookup_option(typ)?, None));
            }
            _ => {}
        }
        if matches!(under, Type::Union(_)) {
            return self.create_union(val, typ);
        }
        if typ.is_super_all() {
            return Ok(self.create_any(val));
        }
        let mut val = val;
        // As with cast in the runtime, decorating a union value with a
        // non-union type decorates the union's underlying value, e.g., the
        // elements of [1,none] (which are normalized to the union
        // (int64|none)) decorated with option(int64) become option values.
        if let Typed::Union(_, v) = &mut val {
            return self.decorate(v.take(), typ);
        }
        if let Type::Option(inner) = under {
            return match &mut val {
                Typed::Option(_, None) => Ok(Typed::Option(typ.clone(), None)),
                Typed::Option(_, Some(v)) => {
                    let v = self.decorate(v.take(), inner)?;
                    Ok(Typed::Option(typ.clone(), Some(Box::new(v))))
                }
                Typed::None(_) => Ok(Typed::Option(typ.clone(), None)),
                _ => {
                    let v = self.decorate(val, inner)?;
                    Ok(Typed::Option(typ.clone(), Some(Box::new(v))))
                }
            };
        }
        match &mut val {
            Typed::Missing(_) => {
                if *under != Type::MISSING {
                    return err(format!(
                        "missing value cannot be decorated with {}",
                        qtype(typ)
                    ));
                }
                Ok(Typed::Missing(typ.clone()))
            }
            Typed::None(_) => {
                // Decorating a none with a non-option type T is shorthand
                // for decorating it with option(T), unless T is a none type.
                if *under == Type::NONE {
                    return Ok(Typed::None(typ.clone()));
                }
                if *under == Type::MISSING {
                    return err(format!(
                        "none value cannot be decorated with {}",
                        qtype(typ)
                    ));
                }
                Ok(Typed::Option(self.lookup_option(typ)?, None))
            }
            Typed::Null(_) => {
                if *under != Type::NULL {
                    return err(format!("illegal null value decorator: {}", qtype(typ)));
                }
                Ok(Typed::Null(typ.clone()))
            }
            Typed::Primitive(t, text) => self.decorate_primitive(t, std::mem::take(text), typ),
            Typed::Record(t, fields) => self.decorate_record(t, std::mem::take(fields), typ),
            Typed::Array(_, elems) => {
                let Type::Array(inner) = under else {
                    return err(format!("set decorator not an array: {}", qtype(typ)));
                };
                let elems = self.decorate_all(std::mem::take(elems), inner)?;
                Ok(Typed::Array(typ.clone(), elems))
            }
            Typed::Set(_, elems) => {
                let Type::Set(inner) = under else {
                    return err(format!("set decorator not a set: {}", qtype(typ)));
                };
                let elems = self.decorate_all(std::mem::take(elems), inner)?;
                Ok(Typed::Set(typ.clone(), elems))
            }
            Typed::Map(_, entries) => {
                let Type::Map(kv) = under else {
                    return err(format!("map decorator not a map: {}", qtype(typ)));
                };
                let mut out = Vec::with_capacity(entries.len());
                for (k, v) in std::mem::take(entries) {
                    out.push((self.decorate(k, &kv.0)?, self.decorate(v, &kv.1)?));
                }
                Ok(Typed::Map(typ.clone(), out))
            }
            Typed::TypeValue(_, t) => {
                if *under != Type::TYPE {
                    return err(format!(
                        "cannot apply decorator ({}) to a type value",
                        qtype(typ)
                    ));
                }
                Ok(Typed::TypeValue(typ.clone(), t.clone()))
            }
            Typed::Error(_, v) => {
                let Type::Error(inner) = under else {
                    return err(format!("error decorator not an error type: {}", qtype(typ)));
                };
                let v = self.decorate(v.take(), inner)?;
                Ok(Typed::Error(typ.clone(), Box::new(v)))
            }
            Typed::Super(..) => err(format!("super values cannot be decorated: {}", qtype(typ))),
            Typed::Option(_, v) => {
                if v.is_some() {
                    // typ isn't an option type, which is handled above.
                    return err("cannot decorate an option value with a non-option type");
                }
                // Go's Optionize panics on missing and none.
                let t = if typ.is_option_type() {
                    typ.clone()
                } else {
                    self.lookup_option(typ)?
                };
                Ok(Typed::Option(t, None))
            }
            // Go panics decorating an enum value with another type.
            Typed::Enum(t, _) => err(format!(
                "type mismatch: {} cannot be used as {}",
                qtype(t),
                qtype(typ)
            )),
            Typed::Union(..) => unreachable!("union values are handled above"),
        }
    }

    fn decorate_all(&self, vals: Vec<Typed>, typ: &Type) -> Result<Vec<Typed>> {
        let mut out = Vec::with_capacity(vals.len());
        for v in vals {
            out.push(self.decorate(v, typ)?);
        }
        Ok(out)
    }

    fn create_union(&self, val: Typed, decorator: &Type) -> Result<Typed> {
        let Type::Union(members) = decorator.under() else {
            unreachable!()
        };
        if val.typ() == decorator {
            return Ok(val);
        }
        let mut val = val;
        // An anonymous union inside another union is unflattened by
        // deunioning its value, which then goes in the flat parent.  A
        // named union (or a ref with a union key) isn't.
        if let Typed::Union(t, v) = &mut val {
            if !matches!(t, Type::Named(_) | Type::Ref(_)) {
                let inner = v.take();
                val = inner;
            }
        }
        let typ = val.typ().clone();
        match members.iter().position(|m| *m == typ) {
            Some(_) => Ok(Typed::Union(decorator.clone(), Box::new(val))),
            None => err(format!(
                "{} is not in union type {}",
                qtype(&typ),
                quote(&format_type(decorator.under()))
            )),
        }
    }

    fn create_any(&self, val: Typed) -> Typed {
        if val.typ().is_super_all() {
            return val;
        }
        let sub = val.typ().clone();
        Typed::Super(self.sctx.super_all(), Box::new(val), sub)
    }

    fn decorate_primitive(&self, t: &Type, text: String, decorator: &Type) -> Result<Typed> {
        if let Type::Enum(symbols) = decorator.under() {
            if *t != Type::STRING {
                return err(format!("enum value must be string: {}", quote(&text)));
            }
            if symbols.contains(&text) {
                return Ok(Typed::Enum(decorator.clone(), text));
            }
            return err(format!(
                "symbol {} not a member of {}",
                quote(&text),
                format_type(decorator.under())
            ));
        }
        let (typ_id, cast_id) = (t.id(), decorator.id());
        let is_int = |id: u32| id <= Primitive::Int128.id();
        let is_float = |id: u32| (Primitive::Float16.id()..=Primitive::Float64.id()).contains(&id);
        if !(typ_id == cast_id
            || is_int(typ_id) && (is_int(cast_id) || is_float(cast_id))
            || is_float(typ_id) && is_float(cast_id))
        {
            return err(format!(
                "type mismatch: {} cannot be used as {}",
                qtype(t),
                qtype(decorator)
            ));
        }
        Ok(Typed::Primitive(decorator.clone(), text))
    }

    fn decorate_record(&self, t: &Type, mut vals: Vec<Typed>, decorator: &Type) -> Result<Typed> {
        let Type::Record(fields) = decorator.under() else {
            return err(format!(
                "record decorator not a record: {}",
                qtype(decorator)
            ));
        };
        let Type::Record(have) = t.under() else {
            unreachable!()
        };
        let nvals = vals.len();
        let mut slots: Vec<Option<Typed>> = vals.drain(..).map(Some).collect();
        let mut out = Vec::with_capacity(fields.len());
        let mut matched = 0;
        for f in fields.iter() {
            let Some(k) = have.iter().position(|h| h.name == f.name) else {
                if !is_option(&f.ty) {
                    return err(format!(
                        "non-optional field {} of record decorator {} not present in record value",
                        quote(&f.name),
                        qtype(decorator)
                    ));
                }
                out.push(Typed::Option(f.ty.clone(), None));
                continue;
            };
            matched += 1;
            let v = slots[k].take().expect("record field matched once");
            out.push(self.decorate(v, &f.ty)?);
        }
        if matched != nvals {
            return err(format!(
                "record decorator incompatible with record value: {}",
                qtype(decorator)
            ));
        }
        Ok(Typed::Record(decorator.clone(), out))
    }

    pub(super) fn convert_name(&self, name: &TypeName) -> Result<Type> {
        self.text.borrow().resolve(self.sctx, name)
    }

    /// Go's `convertType`.
    pub(crate) fn convert_type(&self, typ: &AstType) -> Result<Type> {
        crate::stack::grow(|| self.convert_type_inner(typ))
    }

    fn convert_type_inner(&self, typ: &AstType) -> Result<Type> {
        let sctx = self.sctx;
        Ok(match typ {
            AstType::Primitive(name) => match Primitive::from_name(name) {
                Some(p) => Type::Primitive(p),
                None => return err(format!("no such primitive type: {}", quote(name))),
            },
            AstType::Record(fields) => {
                let mut out = Vec::with_capacity(fields.len());
                for f in fields {
                    let mut t = self.convert_type(&f.typ)?;
                    if f.opt {
                        check_some_type(&t)?;
                        // Go's Optionize: a named option type stays as is.
                        if !t.is_option_type() {
                            t = self.lookup_option(&t)?;
                        }
                    }
                    out.push(Field::new(f.name.clone(), t));
                }
                sctx.lookup_type_record(out)?
            }
            AstType::Array(t) => sctx.lookup_type_array(&self.convert_type(t)?),
            AstType::Set(t) => sctx.lookup_type_set(&self.convert_type(t)?),
            AstType::Map(k, v) => {
                let k = self.convert_type(k)?;
                let v = self.convert_type(v)?;
                sctx.lookup_type_map(&k, &v)
            }
            AstType::Union(types) => {
                let mut out: Vec<Type> = Vec::with_capacity(types.len());
                for t in types {
                    let t = self.convert_type(t)?;
                    if out.contains(&t) {
                        return err(format!("duplicate type in union: {}", format_type(&t)));
                    }
                    out.push(t);
                }
                match sctx.lookup_type_union(&out) {
                    Some(t) => t,
                    None => return err("anonymous union inside union"),
                }
            }
            AstType::Enum(symbols) => {
                if symbols.is_empty() {
                    return err("enum body is empty");
                }
                sctx.lookup_type_enum(symbols.clone())
            }
            AstType::Error(t) => sctx.lookup_type_error(&self.convert_type(t)?),
            AstType::Name(name) => self.convert_name(name)?,
            AstType::Super(t) => sctx.lookup_type_super(&self.convert_type(t)?)?,
            AstType::Decimal(precision, scale) => {
                check_decimal(*precision, *scale)?;
                sctx.lookup_type_decimal(*precision as u32, *scale as u32)
            }
            AstType::TableRef(table, key) => {
                let Some(table) = literal::parse_uuid(table.as_bytes()) else {
                    return err(format!("invalid UUID format: {table}"));
                };
                let key = self.convert_type(key)?;
                sctx.lookup_type_ref(&table, &key)
            }
            AstType::Option(t) => {
                let t = self.convert_type(t)?;
                check_option_type(&t)?;
                self.lookup_option(&t)?
            }
            AstType::Nil => return err("unknown type in Analyzer.convertType: <nil>"),
        })
    }
}

/// Go's `Build`: the value of a typed value.
fn build(val: &Typed) -> Result<Value> {
    crate::stack::grow(|| build_as(val, val.typ()))
}

/// Builds `val` as a value of `typ`, which is `val`'s type or the type
/// under one of the named and ref types around it.
fn build_as(val: &Typed, typ: &Type) -> Result<Value> {
    crate::stack::grow(|| {
        if let Type::Named(n) = typ {
            let inner = build_as(val, n.inner())?;
            return Ok(Value::Named(n.clone(), Box::new(inner)));
        }
        if let Type::Ref(r) = typ {
            let inner = build_as(val, &r.1)?;
            return Ok(Value::Ref(r.clone(), Box::new(inner)));
        }
        Ok(match val {
            Typed::Primitive(_, text) => build_primitive(typ, text)?,
            Typed::Record(_, vals) => {
                let Type::Record(fields) = typ else {
                    unreachable!()
                };
                let mut out = Vec::with_capacity(vals.len());
                for (f, v) in fields.iter().zip(vals) {
                    if *v.typ().under() == Type::MISSING {
                        return err(format!("missing value assigned to field {}", f.name));
                    }
                    out.push((f.name.clone(), build(v)?));
                }
                Value::Record(out)
            }
            Typed::Array(_, vals) | Typed::Set(_, vals) => {
                let elem = match typ {
                    Type::Array(t) | Type::Set(t) => (**t).clone(),
                    _ => unreachable!(),
                };
                let mut out = Vec::with_capacity(vals.len());
                for v in vals {
                    out.push(build(v)?);
                }
                if matches!(val, Typed::Set(..)) {
                    Value::Set(elem, crate::value::normalize_set(out)?)
                } else {
                    Value::Array(elem, out)
                }
            }
            Typed::Map(_, entries) => {
                let Type::Map(kv) = typ else { unreachable!() };
                let mut out = Vec::with_capacity(entries.len());
                for (k, v) in entries {
                    out.push((build(k)?, build(v)?));
                }
                Value::Map(
                    kv.0.clone(),
                    kv.1.clone(),
                    crate::value::normalize_map(out)?,
                )
            }
            Typed::Union(_, v) => Value::Union(typ.clone(), Box::new(build(v)?)),
            Typed::Enum(_, name) => {
                let Type::Enum(symbols) = typ else {
                    return err("enum value is not of type enum");
                };
                match symbols.iter().position(|s| s == name) {
                    Some(k) => Value::Enum(typ.clone(), k as u32),
                    None => {
                        return err(format!(
                            "symbol {} not a member of {}",
                            quote(name),
                            format_type(typ)
                        ))
                    }
                }
            }
            Typed::TypeValue(_, t) => Value::Type(t.clone()),
            Typed::Error(_, v) => Value::Error(Box::new(build(v)?)),
            Typed::Super(_, v, sub) => {
                let Type::Super(inner) = typ else {
                    unreachable!()
                };
                let v = build(v)?;
                if !crate::value::fits_subtype(&v, sub) {
                    return err(format!(
                        "value {} of a super type can't be a value of its subtype {}",
                        super::format_value(&v),
                        quote(&format_type(sub))
                    ));
                }
                Value::Super((**inner).clone(), Box::new(v), sub.clone())
            }
            Typed::Option(_, v) => {
                let Type::Option(inner) = typ else {
                    unreachable!()
                };
                let v = match v {
                    Some(v) => Some(Box::new(build(v)?)),
                    None => None,
                };
                Value::Option((**inner).clone(), v)
            }
            Typed::Missing(_) => Value::Missing,
            Typed::None(_) => Value::None,
            Typed::Null(_) => Value::Null,
        })
    })
}

/// Go's `BuildPrimitive`: the value of the literal `text` of primitive
/// type `typ`.
pub(crate) fn build_primitive(typ: &Type, text: &str) -> Result<Value> {
    let Type::Primitive(p) = typ else {
        return err(format!("unknown primitive: {}", format_type(typ)));
    };
    use Primitive as P;
    let uint = || {
        literal::parse_uint(text)
            .ok_or_else(|| Error::msg(format!("invalid unsigned integer: {text}")))
    };
    let int =
        || literal::parse_int(text).ok_or_else(|| Error::msg(format!("invalid integer: {text}")));
    let float = |bits| {
        literal::parse_float(text, bits)
            .ok_or_else(|| Error::msg(format!("invalid floating point: {text}")))
    };
    // An integer out of the range of its type is an error.  (Go keeps it
    // and writes a value that doesn't fit its type; see
    // port/DIVERGENCES.md.)
    let range = || Error::msg(format!("value out of range for {}: {text}", p.name()));
    Ok(match p {
        P::Uint8 => Value::Uint8(uint()?.try_into().map_err(|_| range())?),
        P::Uint16 => Value::Uint16(uint()?.try_into().map_err(|_| range())?),
        P::Uint32 => Value::Uint32(uint()?.try_into().map_err(|_| range())?),
        P::Uint64 => Value::Uint64(uint()?),
        P::Int8 => Value::Int8(int()?.try_into().map_err(|_| range())?),
        P::Int16 => Value::Int16(int()?.try_into().map_err(|_| range())?),
        P::Int32 => Value::Int32(int()?.try_into().map_err(|_| range())?),
        P::Int64 => Value::Int64(int()?),
        // Durations and times out of the range of int64 nanoseconds are
        // errors.  (Go's arithmetic wraps; see port/DIVERGENCES.md.)
        P::Duration => match literal::parse_duration(text) {
            Some(d) => Value::Duration(
                d.try_into()
                    .map_err(|_| Error::msg(format!("duration overflow: {text}")))?,
            ),
            None => return err(format!("invalid duration: {text}")),
        },
        P::Timestamp => match literal::parse_time(text) {
            Some(ts) if ts > i128::from(i64::MAX) => {
                return err(format!("time overflow: {text} (max: 2262-04-11T23:47:16Z)"))
            }
            Some(ts) if ts < i128::from(i64::MIN) => {
                return err(format!("time overflow: {text} (min: 1677-09-21T00:12:43Z)"))
            }
            Some(ts) => Value::Timestamp(ts as i64),
            None => return err(format!("invalid ISO time: {text}")),
        },
        P::Float16 => {
            let h = crate::value::f32_to_f16(float(32)? as f32);
            Value::Float16(crate::value::f16_to_f32(h))
        }
        P::Float32 => Value::Float32(float(32)? as f32),
        P::Float64 => Value::Float64(float(64)?),
        P::Bool => match text {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => return err(format!("invalid bool: {text}")),
        },
        P::Bytes => {
            let Some(hex) = text.strip_prefix("0x") else {
                return err(format!("invalid bytes: {text}"));
            };
            match literal::decode_hex(hex) {
                Ok(b) => Value::Bytes(b),
                Err(e) => return err(format!("invalid bytes: {text} ({e})")),
            }
        }
        P::String => Value::String(crate::nfc(text).into_owned()),
        P::Uuid => match literal::parse_uuid(text.as_bytes()) {
            Some(u) => Value::Uuid(u),
            None => return err(format!("invalid uuid: {text}")),
        },
        P::Ip => match literal::parse_addr(text) {
            Some(ip) => Value::Ip(ip),
            None => return err(format!("ParseAddr({}): unable to parse IP", quote(text))),
        },
        P::Net => match literal::parse_prefix(text) {
            Some((ip, bits)) => Value::Net(ip, bits),
            None => return err(format!("invalid network: {text}")),
        },
        P::Missing => Value::Missing,
        P::None => Value::None,
        P::Null => {
            if !text.is_empty() {
                return err(format!("invalid text body of null value: {}", quote(text)));
            }
            Value::Null
        }
        P::Type => {
            return err(format!(
                "type values should not be encoded as primitives: {}",
                quote(text)
            ))
        }
        _ => return err(format!("unknown primitive: {}", format_type(typ))),
    })
}
/// Drops the parts of a typed value iteratively, so a deeply nested one
/// doesn't overflow the stack.
impl Drop for Typed {
    fn drop(&mut self) {
        let mut parts = Vec::new();
        self.take_parts(&mut parts);
        while let Some(mut t) = parts.pop() {
            t.take_parts(&mut parts);
        }
    }
}

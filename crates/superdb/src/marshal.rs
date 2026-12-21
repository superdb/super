//! Marshaling Rust values to super-structured values as Go's `super.Marshal`
//! marshals the Go values they port.
//!
//! Go: `marshal.go` in the root package (`Marshaler`, `encodeValue`,
//! `encodeAny`, `encodeArray`, `encodeMap`, `encodeRecord`, `lookupType`,
//! `lookupTypeRecord`, `lookupTypeNamed` and `fieldName`).
//!
//! Go types a value by reflection on its Go type, so these rules differ from
//! those of the serde serializer ([`crate::to_value_untyped`]), which infers
//! a type from the value alone:
//!
//! * An empty slice is an empty array of the slice's static element type
//!   ([`Marshal::lookup_type`]), where an interface is `null`.  So `[]Expr{}`
//!   is `[]::[null]`.
//! * A nil interface, pointer or map is `null` ([`Option`]'s `None`).
//! * A slice whose elements have different types is an array of the union
//!   of those types, in canonical order, with each element a union value.
//! * A map's entries are ordered by the encodings of their keys, tag
//!   included, as `NormalizeMap` orders them, and a map whose keys or values
//!   have different types is an error.
//! * A struct is a record of its fields, named by [`field_name`].
//!
//! The static type of a leaf type (e.g., [`IpAddr`], [`Timestamp`], [`Type`]
//! and [`Value`]) is the type of its values, where Go's `lookupType` gives
//! some of them other types (see port/DIVERGENCES.md).
//!
//! Reflection doesn't exist in Rust, so a Rust type implements [`Marshal`]
//! (a struct with [`Marshaler::encode_record`] and
//! [`Marshaler::lookup_type_record`]) to say what Go type it ports.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;

use crate::context::Context;
use crate::error::{Error, Result};
use crate::ser::Timestamp;
use crate::types::{unique_types, Field, Type};
use crate::value::Value;

/// A Rust type that marshals as the Go type it ports does under Go's
/// `super.Marshal`.
pub trait Marshal {
    /// Go's `Marshaler.lookupType` for the Go type, before any named type
    /// is derived from it: the type Go gives it without a value, which
    /// types the elements of an empty array.  An interface's is `null`.
    fn lookup_type(m: &Marshaler) -> Result<Type>;

    /// Go's `Marshaler.encodeAny` (or a `CustomMarshaler`'s
    /// `MarshalSuper`): the value, before any named type is derived from
    /// the Go type.  Its types are in `m`'s context.
    fn encode_any(&self, m: &Marshaler) -> Result<Value>;

    /// [`Marshal::encode_any`] and the value's type.  A type whose values
    /// nest other values implements it from its parts' types, so that
    /// marshaling a deep value types each part once, as Go's values carry
    /// their types, rather than once per level above it.
    fn encode_typed(&self, m: &Marshaler) -> Result<(Value, Type)> {
        let v = self.encode_any(m)?;
        let t = v.try_typ(&m.sctx)?;
        Ok((v, t))
    }

    /// The name and package path of the Go type, from which the marshaler
    /// derives a named type if it decorates or binds names (see
    /// [`Marshaler::decorate`]).  It's `None` for a type with no name, an
    /// interface, and a type Go never names (e.g., `nano.Ts`).
    fn go_type() -> Option<GoType> {
        None
    }
}

/// The name and package path of a Go type (Go's `reflect.Type.Name` and
/// `PkgPath`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GoType {
    /// The type's name, e.g., `Foo`.
    pub name: &'static str,
    /// The type's package path, e.g., `github.com/acme/bar`.
    pub path: &'static str,
}

/// How the marshaler names the types of the Go types it marshals (Go's
/// `TypeStyle`).  For a `struct Foo` in package `bar` at import path
/// `github.com/acme/bar`, the name is `Foo` for `Simple`, `bar.Foo` for
/// `Package`, and `github.com/acme/bar.Foo` for `Full`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TypeStyle {
    /// No named types.
    #[default]
    None,
    /// The type's name.
    Simple,
    /// The package name and the type's name.
    Package,
    /// The package path and the type's name.
    Full,
}

fn type_full(t: GoType) -> String {
    format!("{}.{}", t.path, t.name)
}

/// Go's `fieldName`: the name of a Go struct field in a record, which is
/// the part before any comma of its `super` tag, else of its `json` tag,
/// else the field's name.  A field named `-` is left out of the record.
pub fn field_name<'a>(
    super_tag: Option<&'a str>,
    json_tag: Option<&'a str>,
    name: &'a str,
) -> &'a str {
    let tag = match super_tag {
        Some(t) if !t.is_empty() => Some(t),
        _ => json_tag,
    };
    match tag.and_then(|t| t.split(',').next()) {
        Some(s) if !s.is_empty() => s,
        _ => name,
    }
}

/// Go's `super.Marshaler`: marshals Rust values into a [`Context`].
pub struct Marshaler {
    sctx: Context,
    style: TypeStyle,
    bindings: Option<HashMap<String, String>>,
}

/// Go's `super.Marshal`: marshals `v` with a new [`Marshaler`] for `sctx`.
pub fn marshal<T: Marshal + ?Sized>(sctx: &Context, v: &T) -> Result<Value> {
    Marshaler::new(sctx).marshal(v)
}

impl Marshaler {
    /// Go's `NewMarshaler`.
    pub fn new(sctx: &Context) -> Marshaler {
        Marshaler {
            sctx: sctx.clone(),
            style: TypeStyle::None,
            bindings: None,
        }
    }

    /// Returns the context of the marshaled values' types.
    pub fn context(&self) -> &Context {
        &self.sctx
    }

    /// Go's `Decorate`: names the types of Go types in `style` (see
    /// [`TypeStyle`]).  A binding (see [`Marshaler::named_bindings`])
    /// takes precedence.
    pub fn decorate(&mut self, style: TypeStyle) {
        self.style = style;
    }

    /// Go's `NamedBindings`: names the type of each Go type in `bindings`,
    /// given as (name, Go type) pairs, which add to earlier ones.
    pub fn named_bindings(&mut self, bindings: &[(&str, GoType)]) {
        let m = self.bindings.get_or_insert_with(HashMap::new);
        for (name, t) in bindings {
            m.insert(type_full(*t), name.to_string());
        }
    }

    /// Go's `Marshal`: the value of `v`.
    pub fn marshal<T: Marshal + ?Sized>(&self, v: &T) -> Result<Value> {
        self.encode_value(v)
    }

    /// Go's `MarshalCustom`: a record with the names `names` of the values
    /// of `vals`.
    pub fn marshal_custom(&self, names: &[&str], vals: &[&dyn MarshalDyn]) -> Result<Value> {
        if names.len() != vals.len() {
            return Err(Error::msg("names and vals have different lengths"));
        }
        let fields = names
            .iter()
            .zip(vals)
            .map(|(n, v)| Ok((*n, v.encode_value_dyn(self)?)))
            .collect::<Result<Vec<_>>>()?;
        self.encode_record(fields)
    }

    /// Go's `encodeValue`: the value of `v`, with the named type of its Go
    /// type if the marshaler names it.
    pub fn encode_value<T: Marshal + ?Sized>(&self, v: &T) -> Result<Value> {
        Ok(self.encode_value_typed(v)?.0)
    }

    /// [`Marshaler::encode_value`] and the value's type.
    pub fn encode_value_typed<T: Marshal + ?Sized>(&self, v: &T) -> Result<(Value, Type)> {
        let (val, typ) = v.encode_typed(self)?;
        if matches!(val, Value::Named(..)) {
            // We already have a named type.
            return Ok((val, typ));
        }
        match self.lookup_type_named(T::go_type(), &typ)? {
            Type::Named(n) => Ok((Value::Named(n.clone(), Box::new(val)), Type::Named(n))),
            _ => Ok((val, typ)),
        }
    }

    /// Go's `lookupType`: the type of the Go type `T` without a value, with
    /// its named type if the marshaler names it.
    pub fn lookup_type<T: Marshal + ?Sized>(&self) -> Result<Type> {
        let typ = T::lookup_type(self)?;
        self.lookup_type_named(T::go_type(), &typ)
    }

    /// Go's `encodeRecord`: the record of the `(name, value)` pairs of a Go
    /// struct's fields, in order, leaving out unexported fields and those
    /// named `-` (see [`field_name`]).  The values are typically
    /// [`Marshaler::encode_value`]'s.
    pub fn encode_record(&self, fields: Vec<(&str, Value)>) -> Result<Value> {
        let fields = fields
            .into_iter()
            .map(|(n, v)| {
                let t = v.try_typ(&self.sctx)?;
                Ok((n, v, t))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(self.encode_record_typed(fields)?.0)
    }

    /// [`Marshaler::encode_record`] of `(name, value, type)` triples, where
    /// each type is its value's, and the record's type.
    pub fn encode_record_typed(&self, fields: Vec<(&str, Value, Type)>) -> Result<(Value, Type)> {
        let types = fields
            .iter()
            .map(|(n, _, t)| Field::new(*n, t.clone()))
            .collect();
        // Fail as Go does on duplicate field names.
        let typ = self.sctx.lookup_type_record(types)?;
        let val = Value::Record(
            fields
                .into_iter()
                .map(|(n, v, _)| (n.to_string(), v))
                .collect(),
        );
        Ok((val, typ))
    }

    /// Go's `lookupTypeRecord`: the record type of a Go struct from the
    /// `(name, type)` pairs of its fields, which are typically
    /// [`Marshaler::lookup_type`]'s.
    pub fn lookup_type_record(&self, fields: Vec<(&str, Type)>) -> Result<Type> {
        self.sctx
            .lookup_type_record(fields.into_iter().map(|(n, t)| Field::new(n, t)).collect())
    }

    /// Go's `encodeArray`: an array of the values of `vals`, whose Go
    /// element type is `T`.  If they have different types, the array's
    /// type is the union of them and each element is a union value.
    pub fn encode_array<T: Marshal>(&self, vals: &[T]) -> Result<Value> {
        Ok(self.encode_array_typed(vals)?.0)
    }

    /// [`Marshaler::encode_array`] and the array's type.
    pub fn encode_array_typed<T: Marshal>(&self, vals: &[T]) -> Result<(Value, Type)> {
        let (vals, types): (Vec<Value>, Vec<Type>) = vals
            .iter()
            .map(|v| self.encode_value_typed(v))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .unzip();
        let unique = unique_types(types.clone());
        let (elem, vals) = match unique.len() {
            // If the slice was empty, look up the type without a value.
            0 => (self.lookup_type::<T>()?, vals),
            1 => (types[0].clone(), vals),
            _ => {
                let union = self.sctx.must_lookup_type_union(&unique);
                let vals = vals
                    .into_iter()
                    .map(|v| Value::Union(union.clone(), Box::new(v)))
                    .collect();
                (union, vals)
            }
        };
        let typ = self.sctx.lookup_type_array(&elem);
        Ok((Value::Array(elem, vals), typ))
    }

    /// Go's `encodeMap`: a map of the entries of `entries`, whose Go key
    /// and value types are `K` and `V`, ordered by the encodings of their
    /// keys (Go's `NormalizeMap`, which also drops duplicate keys).
    pub fn encode_map<'a, K, V>(
        &self,
        entries: impl IntoIterator<Item = (&'a K, &'a V)>,
    ) -> Result<Value>
    where
        K: Marshal + 'a,
        V: Marshal + 'a,
    {
        Ok(self.encode_map_typed(entries)?.0)
    }

    /// [`Marshaler::encode_map`] and the map's type.
    pub fn encode_map_typed<'a, K, V>(
        &self,
        entries: impl IntoIterator<Item = (&'a K, &'a V)>,
    ) -> Result<(Value, Type)>
    where
        K: Marshal + 'a,
        V: Marshal + 'a,
    {
        let (mut last_key, mut last_val): (Option<Type>, Option<Type>) = (None, None);
        let mut out = Vec::new();
        for (k, v) in entries {
            let (k, kt) = self.encode_value_typed(k)?;
            if last_key.as_ref().is_some_and(|t| *t != kt) {
                return Err(Error::msg("map has mixed key types"));
            }
            last_key = Some(kt);
            let (v, vt) = self.encode_value_typed(v)?;
            if last_val.as_ref().is_some_and(|t| *t != vt) {
                return Err(Error::msg("map has mixed value types"));
            }
            last_val = Some(vt);
            out.push((tag_and_body(&k)?, k, v));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.dedup_by(|b, a| a.0 == b.0);
        let (kt, vt) = match (last_key, last_val) {
            (Some(k), Some(v)) => (k, v),
            // The map is empty, so look up its types.
            _ => (self.lookup_type::<K>()?, self.lookup_type::<V>()?),
        };
        let typ = self.sctx.lookup_type_map(&kt, &vt);
        let val = Value::Map(kt, vt, out.into_iter().map(|(_, k, v)| (k, v)).collect());
        Ok((val, typ))
    }

    /// Go's `lookupTypeNamed`: the named type for `typ` with a name derived
    /// from the Go type `t`, or `typ` if no name is derived.
    fn lookup_type_named(&self, t: Option<GoType>, typ: &Type) -> Result<Type> {
        if self.style == TypeStyle::None && self.bindings.is_none() {
            return Ok(typ.clone());
        }
        let Some(t) = t else {
            return Ok(typ.clone());
        };
        let mut named = self
            .bindings
            .as_ref()
            .and_then(|b| b.get(&type_full(t)).cloned())
            .unwrap_or_default();
        if named.is_empty() {
            named = match self.style {
                TypeStyle::None => String::new(),
                TypeStyle::Simple => t.name.to_string(),
                TypeStyle::Package => {
                    let pkg = t.path.rsplit('/').next().unwrap_or(t.path);
                    format!("{pkg}.{}", t.name)
                }
                TypeStyle::Full => type_full(t),
            };
        }
        if named.is_empty() {
            return Ok(typ.clone());
        }
        self.sctx.lookup_type_named(&named, typ)
    }
}

/// An object-safe [`Marshal`], for [`Marshaler::marshal_custom`].
pub trait MarshalDyn {
    /// [`Marshaler::encode_value`] of the value.
    fn encode_value_dyn(&self, m: &Marshaler) -> Result<Value>;
}

impl<T: Marshal> MarshalDyn for T {
    fn encode_value_dyn(&self, m: &Marshaler) -> Result<Value> {
        m.encode_value(self)
    }
}

/// Returns a value's encoding as scode's `NextTagAndBody` gives it: the
/// body's length as a uvarint tag, then the body.  Go: `scode.Append`.
fn tag_and_body(v: &Value) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    v.encode_body(&mut body)?;
    let mut out = Vec::with_capacity(body.len() + 2);
    crate::varint::put_uvarint(&mut out, body.len() as u64);
    out.extend_from_slice(&body);
    Ok(out)
}

macro_rules! primitive {
    ($($t:ty => $typ:ident, $v:expr;)*) => {
        $(
            impl Marshal for $t {
                fn lookup_type(_: &Marshaler) -> Result<Type> {
                    Ok(Type::$typ)
                }
                fn encode_any(&self, _: &Marshaler) -> Result<Value> {
                    #[allow(clippy::redundant_closure_call)]
                    Ok(($v)(self))
                }
            }
        )*
    };
}

primitive! {
    String => STRING, |v: &String| Value::String(v.clone());
    str => STRING, |v: &str| Value::String(v.to_string());
    bool => BOOL, |v: &bool| Value::Bool(*v);
    i8 => INT8, |v: &i8| Value::Int8(*v);
    i16 => INT16, |v: &i16| Value::Int16(*v);
    i32 => INT32, |v: &i32| Value::Int32(*v);
    // Go's int and int64.
    i64 => INT64, |v: &i64| Value::Int64(*v);
    isize => INT64, |v: &isize| Value::Int64(*v as i64);
    u8 => UINT8, |v: &u8| Value::Uint8(*v);
    u16 => UINT16, |v: &u16| Value::Uint16(*v);
    u32 => UINT32, |v: &u32| Value::Uint32(*v);
    // Go's uint and uint64.
    u64 => UINT64, |v: &u64| Value::Uint64(*v);
    usize => UINT64, |v: &usize| Value::Uint64(*v as u64);
    f32 => FLOAT32, |v: &f32| Value::Float32(*v);
    f64 => FLOAT64, |v: &f64| Value::Float64(*v);
    // Go's nano.Ts and time.Time, which Go never names.  (Go's static
    // type of nano.Ts is int64 and of time.Time a record; see
    // port/DIVERGENCES.md.)
    Timestamp => TIMESTAMP, |v: &Timestamp| Value::Timestamp(v.0);
    // Go's netip.Addr (and net.IP).  (Go's static type of netip.Addr is a
    // record of its unexported fields.)
    IpAddr => IP, |v: &IpAddr| Value::Ip(*v);
}

/// Go's `super.Type`, an interface whose values are type values.  Its
/// static type is `type`, the type of its values.  (Go's is `null`: its
/// `lookupType` means to give it `super(all)` but compares its package path
/// with `"super"`, which never matches.)
impl Marshal for Type {
    fn lookup_type(_: &Marshaler) -> Result<Type> {
        Ok(Type::TYPE)
    }
    fn encode_any(&self, m: &Marshaler) -> Result<Value> {
        Ok(Value::Type(m.sctx.translate_type(self)?))
    }
}

/// Go's `super.Value`, which is a value of `super(all)` (Go's struct has
/// no named type and Go never names it).  Its static type is `super(all)`,
/// the type of its values.  (Go's is a record of the struct's unexported
/// fields, `{typ:null,base:uint8,len:uint64}`.)
impl Marshal for Value {
    fn lookup_type(m: &Marshaler) -> Result<Type> {
        Ok(m.sctx.super_all())
    }
    fn encode_any(&self, m: &Marshaler) -> Result<Value> {
        let sub = self.try_typ(&m.sctx)?;
        Ok(Value::Super(Type::ALL, Box::new(self.clone()), sub))
    }
}

/// A Go pointer (or an interface, which a Rust enum ports): `None` is nil,
/// which is `null`, and otherwise it's the value pointed to.
impl<T: Marshal> Marshal for Option<T> {
    fn lookup_type(m: &Marshaler) -> Result<Type> {
        m.lookup_type::<T>()
    }
    fn encode_any(&self, m: &Marshaler) -> Result<Value> {
        Ok(self.encode_typed(m)?.0)
    }
    fn encode_typed(&self, m: &Marshaler) -> Result<(Value, Type)> {
        match self {
            None => Ok((Value::Null, Type::NULL)),
            Some(v) => m.encode_value_typed(v),
        }
    }
}

impl<T: Marshal + ?Sized> Marshal for Box<T> {
    fn lookup_type(m: &Marshaler) -> Result<Type> {
        m.lookup_type::<T>()
    }
    fn encode_any(&self, m: &Marshaler) -> Result<Value> {
        m.encode_value(&**self)
    }
    fn encode_typed(&self, m: &Marshaler) -> Result<(Value, Type)> {
        m.encode_value_typed(&**self)
    }
}

impl<T: Marshal + ?Sized> Marshal for &T {
    fn lookup_type(m: &Marshaler) -> Result<Type> {
        m.lookup_type::<T>()
    }
    fn encode_any(&self, m: &Marshaler) -> Result<Value> {
        m.encode_value(&**self)
    }
    fn encode_typed(&self, m: &Marshaler) -> Result<(Value, Type)> {
        m.encode_value_typed(&**self)
    }
}

/// A Go slice or array.  (Go marshals a `[]byte` as `bytes`, but a Rust
/// `Vec<u8>` is an array of `uint8` here; a type that ports a `[]byte`
/// implements [`Marshal`] itself.)
impl<T: Marshal> Marshal for [T] {
    fn lookup_type(m: &Marshaler) -> Result<Type> {
        Ok(m.sctx.lookup_type_array(&m.lookup_type::<T>()?))
    }
    fn encode_any(&self, m: &Marshaler) -> Result<Value> {
        m.encode_array(self)
    }
    fn encode_typed(&self, m: &Marshaler) -> Result<(Value, Type)> {
        m.encode_array_typed(self)
    }
}

impl<T: Marshal> Marshal for Vec<T> {
    fn lookup_type(m: &Marshaler) -> Result<Type> {
        <[T]>::lookup_type(m)
    }
    fn encode_any(&self, m: &Marshaler) -> Result<Value> {
        m.encode_array(self)
    }
    fn encode_typed(&self, m: &Marshaler) -> Result<(Value, Type)> {
        m.encode_array_typed(self)
    }
}

impl<T: Marshal, const N: usize> Marshal for [T; N] {
    fn lookup_type(m: &Marshaler) -> Result<Type> {
        <[T]>::lookup_type(m)
    }
    fn encode_any(&self, m: &Marshaler) -> Result<Value> {
        m.encode_array(self)
    }
    fn encode_typed(&self, m: &Marshaler) -> Result<(Value, Type)> {
        m.encode_array_typed(self)
    }
}

/// A Go map (which Go iterates in random order, but whose entries the
/// marshaler orders).
impl<K: Marshal, V: Marshal> Marshal for BTreeMap<K, V> {
    fn lookup_type(m: &Marshaler) -> Result<Type> {
        Ok(m.sctx
            .lookup_type_map(&m.lookup_type::<K>()?, &m.lookup_type::<V>()?))
    }
    fn encode_any(&self, m: &Marshaler) -> Result<Value> {
        m.encode_map(self)
    }
    fn encode_typed(&self, m: &Marshaler) -> Result<(Value, Type)> {
        m.encode_map_typed(self)
    }
}

impl<K: Marshal, V: Marshal, S> Marshal for HashMap<K, V, S> {
    fn lookup_type(m: &Marshaler) -> Result<Type> {
        Ok(m.sctx
            .lookup_type_map(&m.lookup_type::<K>()?, &m.lookup_type::<V>()?))
    }
    fn encode_any(&self, m: &Marshaler) -> Result<Value> {
        m.encode_map(self)
    }
    fn encode_typed(&self, m: &Marshaler) -> Result<(Value, Type)> {
        m.encode_map_typed(self)
    }
}

#[cfg(test)]
mod tests;

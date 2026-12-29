//! Super-structured values.

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use crate::context::Context;
use crate::error::{Error, Result};
use crate::types::{Field, Kind, NamedType, Primitive, Type, TypeRef};
use crate::typevalue::{decode_type_value, encode_type_value};
use crate::varint::{decode_int, decode_uint, put_body, put_int, put_uint, Cursor};

/// A super-structured value.
///
/// A value knows its type (see [`Value::typ`]).  Where the type of a value
/// can't be derived from its parts (e.g., the element type of an empty array
/// or the union type of a union value), the value holds that type.  (Go's
/// `super.Value` is a type and a body; this is a tree whose complex types
/// are created in a [`Context`] when they're asked for.)
pub enum Value {
    #[allow(missing_docs)]
    Uint8(u8),
    #[allow(missing_docs)]
    Uint16(u16),
    #[allow(missing_docs)]
    Uint32(u32),
    #[allow(missing_docs)]
    Uint64(u64),
    #[allow(missing_docs)]
    Int8(i8),
    #[allow(missing_docs)]
    Int16(i16),
    #[allow(missing_docs)]
    Int32(i32),
    #[allow(missing_docs)]
    Int64(i64),
    /// A duration in nanoseconds.
    Duration(i64),
    /// A timestamp in nanoseconds since the Unix epoch.
    Timestamp(i64),
    /// A float16 value, held as an `f32`.
    Float16(f32),
    #[allow(missing_docs)]
    Float32(f32),
    #[allow(missing_docs)]
    Float64(f64),
    #[allow(missing_docs)]
    Bool(bool),
    #[allow(missing_docs)]
    Bytes(Vec<u8>),
    #[allow(missing_docs)]
    String(String),
    /// An IP address.  `None` is Go's zero `netip.Addr`, whose body is
    /// empty.
    Ip(IpAddr),
    /// A network: an address, masked by the prefix, and the prefix length.
    Net(IpAddr, u8),
    #[allow(missing_docs)]
    Uuid([u8; 16]),
    /// A type value.
    Type(Type),
    /// The null value.
    Null,
    /// The missing value (e.g., a field absent from a value of a fused type).
    Missing,
    /// The none value.
    None,
    /// A record with its fields in order.
    Record(Vec<(String, Value)>),
    /// An array with its element type.
    Array(Type, Vec<Value>),
    /// A set with its element type.
    Set(Type, Vec<Value>),
    /// A map with its key type, value type, and entries.
    Map(Type, Type, Vec<(Value, Value)>),
    /// A union value with the union type, whose members include the type of
    /// the value.
    Union(Type, Box<Value>),
    /// An enum value with its enum type and the index of its symbol.
    Enum(Type, u32),
    /// An error value.
    Error(Box<Value>),
    /// A value of a named type, whose underlying type is the type of the
    /// value.
    Named(Arc<NamedType>, Box<Value>),
    /// A value of a ref type: a key, whose type is the ref type's key type.
    Ref(Arc<TypeRef>, Box<Value>),
    /// A value of an option type with the option's inner type.
    Option(Type, Option<Box<Value>>),
    /// A value of a super type: the fused type, the value as a value of the
    /// fused type (or of its actual type if the fused type is `all`), and the
    /// actual type of the value.
    Super(Type, Box<Value>, Type),
    /// A value of a type whose values are reserved by the BSUP specification
    /// (e.g., `int128` or `decimal`), with its body.
    Reserved(Type, Vec<u8>),
}

impl Value {
    /// Returns a record value.
    pub fn record<I, S>(fields: I) -> Value
    where
        I: IntoIterator<Item = (S, Value)>,
        S: Into<String>,
    {
        Value::Record(fields.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }

    /// Returns the types of the type values in the value, which may repeat.
    pub fn types_in_type_values(&self) -> Vec<&Type> {
        let mut out = Vec::new();
        let mut todo = vec![self];
        while let Some(v) = todo.pop() {
            match v {
                Value::Type(t) => out.push(t),
                Value::Super(_, v, t) => {
                    out.push(t);
                    todo.push(v);
                }
                Value::Record(fields) => todo.extend(fields.iter().map(|f| &f.1)),
                Value::Array(_, vs) | Value::Set(_, vs) => todo.extend(vs),
                Value::Map(_, _, entries) => todo.extend(entries.iter().flat_map(|(k, v)| [k, v])),
                Value::Union(_, v)
                | Value::Error(v)
                | Value::Named(_, v)
                | Value::Ref(_, v)
                | Value::Option(_, Some(v)) => todo.push(v),
                _ => {}
            }
        }
        out
    }

    /// Returns the type of the value in `sctx`.
    ///
    /// # Panics
    ///
    /// Panics if the value has no type in `sctx` (see [`Value::try_typ`]).
    pub fn typ(&self, sctx: &Context) -> Type {
        self.try_typ(sctx).unwrap_or_else(|err| panic!("{err}"))
    }

    /// Returns the type of the value in `sctx`.  It fails if the value has
    /// no type there: if a record value has two fields with the same name,
    /// or if a type in the value binds a name `sctx` binds to another type.
    pub fn try_typ(&self, sctx: &Context) -> Result<Type> {
        crate::stack::grow(|| {
            Ok(match self {
                Value::Uint8(_) => Type::UINT8,
                Value::Uint16(_) => Type::UINT16,
                Value::Uint32(_) => Type::UINT32,
                Value::Uint64(_) => Type::UINT64,
                Value::Int8(_) => Type::INT8,
                Value::Int16(_) => Type::INT16,
                Value::Int32(_) => Type::INT32,
                Value::Int64(_) => Type::INT64,
                Value::Duration(_) => Type::DURATION,
                Value::Timestamp(_) => Type::TIMESTAMP,
                Value::Float16(_) => Type::FLOAT16,
                Value::Float32(_) => Type::FLOAT32,
                Value::Float64(_) => Type::FLOAT64,
                Value::Bool(_) => Type::BOOL,
                Value::Bytes(_) => Type::BYTES,
                Value::String(_) => Type::STRING,
                Value::Ip(_) => Type::IP,
                Value::Net(..) => Type::NET,
                Value::Uuid(_) => Type::UUID,
                Value::Type(_) => Type::TYPE,
                Value::Null => Type::NULL,
                Value::Missing => Type::MISSING,
                Value::None => Type::NONE,
                Value::Record(fields) => {
                    let mut tf = Vec::with_capacity(fields.len());
                    for (name, v) in fields {
                        tf.push(Field::new(name.clone(), v.try_typ(sctx)?));
                    }
                    sctx.lookup_type_record(tf)?
                }
                Value::Array(elem, _) => sctx.lookup_type_array(&sctx.translate_type(elem)?),
                Value::Set(elem, _) => sctx.lookup_type_set(&sctx.translate_type(elem)?),
                Value::Map(k, v, _) => {
                    sctx.lookup_type_map(&sctx.translate_type(k)?, &sctx.translate_type(v)?)
                }
                Value::Union(t, _) | Value::Enum(t, _) | Value::Reserved(t, _) => {
                    sctx.translate_type(t)?
                }
                Value::Error(v) => sctx.lookup_type_error(&v.try_typ(sctx)?),
                Value::Named(n, _) => sctx.translate_type(&Type::Named(n.clone()))?,
                Value::Ref(r, _) => sctx.translate_type(&Type::Ref(r.clone()))?,
                Value::Option(t, _) => sctx.try_lookup_type_option(&sctx.translate_type(t)?)?,
                Value::Super(t, ..) => sctx.lookup_type_super(t)?,
            })
        })
    }

    /// Moves the value out of `self`, leaving null.
    pub(crate) fn take(&mut self) -> Value {
        std::mem::replace(self, Value::Null)
    }

    /// True if the value has no values as parts.
    fn is_leaf(&self) -> bool {
        match self {
            Value::Record(fields) => fields.is_empty(),
            Value::Array(_, vals) | Value::Set(_, vals) => vals.is_empty(),
            Value::Map(_, _, entries) => entries.is_empty(),
            Value::Union(..)
            | Value::Error(_)
            | Value::Named(..)
            | Value::Ref(..)
            | Value::Option(_, Some(_))
            | Value::Super(..) => false,
            _ => true,
        }
    }

    /// Moves the values that are parts of the value and have parts of
    /// their own into `out`, dropping the others.
    fn take_parts(&mut self, out: &mut Vec<Value>) {
        let keep = |v: &Value| !v.is_leaf();
        match self {
            Value::Record(fields) => out.extend(
                std::mem::take(fields)
                    .into_iter()
                    .map(|(_, v)| v)
                    .filter(keep),
            ),
            Value::Array(_, vals) | Value::Set(_, vals) => {
                out.extend(std::mem::take(vals).into_iter().filter(keep))
            }
            Value::Map(_, _, entries) => {
                for (k, v) in std::mem::take(entries) {
                    out.extend([k, v].into_iter().filter(keep));
                }
            }
            Value::Union(_, v)
            | Value::Error(v)
            | Value::Named(_, v)
            | Value::Ref(_, v)
            | Value::Option(_, Some(v))
            | Value::Super(_, v, _)
                if !v.is_leaf() =>
            {
                out.push(v.take())
            }
            _ => {}
        }
    }

    /// Returns true if the value is a value of type `t`, without creating
    /// any types.
    pub fn has_type(&self, t: &Type) -> bool {
        crate::stack::grow(|| match (self, t) {
            (Value::Record(fields), Type::Record(tf)) => {
                fields.len() == tf.len()
                    && fields
                        .iter()
                        .zip(tf.iter())
                        .all(|((n, v), f)| *n == f.name && v.has_type(&f.ty))
            }
            (Value::Record(_), _) => false,
            (Value::Array(e, _), Type::Array(te)) | (Value::Set(e, _), Type::Set(te)) => *e == **te,
            (Value::Map(k, v, _), Type::Map(kv)) => *k == kv.0 && *v == kv.1,
            (Value::Union(u, _), t) | (Value::Enum(u, _), t) | (Value::Reserved(u, _), t) => u == t,
            (Value::Error(v), Type::Error(te)) => v.has_type(te),
            (Value::Named(n, _), Type::Named(tn)) => **n == **tn,
            (Value::Ref(r, _), t @ Type::Ref(_)) => Type::Ref(r.clone()) == *t,
            (Value::Option(i, _), Type::Option(ti)) | (Value::Super(i, ..), Type::Super(ti)) => {
                *i == **ti
            }
            (
                Value::Array(..)
                | Value::Set(..)
                | Value::Map(..)
                | Value::Error(_)
                | Value::Named(..)
                | Value::Ref(..)
                | Value::Option(..)
                | Value::Super(..),
                _,
            ) => false,
            (v, Type::Primitive(p)) => v.primitive() == Some(*p),
            _ => false,
        })
    }

    /// Returns the primitive type of a value of a primitive type.
    pub(crate) fn primitive(&self) -> Option<Primitive> {
        use Primitive as P;
        Some(match self {
            Value::Uint8(_) => P::Uint8,
            Value::Uint16(_) => P::Uint16,
            Value::Uint32(_) => P::Uint32,
            Value::Uint64(_) => P::Uint64,
            Value::Int8(_) => P::Int8,
            Value::Int16(_) => P::Int16,
            Value::Int32(_) => P::Int32,
            Value::Int64(_) => P::Int64,
            Value::Duration(_) => P::Duration,
            Value::Timestamp(_) => P::Timestamp,
            Value::Float16(_) => P::Float16,
            Value::Float32(_) => P::Float32,
            Value::Float64(_) => P::Float64,
            Value::Bool(_) => P::Bool,
            Value::Bytes(_) => P::Bytes,
            Value::String(_) => P::String,
            Value::Ip(_) => P::Ip,
            Value::Net(..) => P::Net,
            Value::Uuid(_) => P::Uuid,
            Value::Type(_) => P::Type,
            Value::Null => P::Null,
            Value::Missing => P::Missing,
            Value::None => P::None,
            _ => return None,
        })
    }

    /// Returns true if a value of a super type is in the value.
    pub(crate) fn contains_super(&self) -> bool {
        // A primitive value is answered without checking the stack.
        if self.primitive().is_some() {
            return false;
        }
        crate::stack::grow(|| match self {
            Value::Super(..) => true,
            Value::Record(fields) => fields.iter().any(|(_, v)| v.contains_super()),
            Value::Array(t, vals) | Value::Set(t, vals) => {
                has_super(t) || vals.iter().any(Value::contains_super)
            }
            Value::Map(k, v, entries) => {
                has_super(k)
                    || has_super(v)
                    || entries
                        .iter()
                        .any(|(k, v)| k.contains_super() || v.contains_super())
            }
            Value::Union(t, v) => has_super(t) || v.contains_super(),
            Value::Option(t, v) => has_super(t) || v.as_ref().is_some_and(|v| v.contains_super()),
            Value::Error(v) | Value::Named(_, v) | Value::Ref(_, v) => v.contains_super(),
            _ => false,
        })
    }

    /// Returns true if the value is null, missing, none, or an option
    /// without a value (looking through union, named, and super values).
    pub fn is_absent(&self) -> bool {
        matches!(
            self.under(),
            Value::Null | Value::Missing | Value::None | Value::Option(_, None)
        )
    }

    /// Returns the value inside union, named, ref, option, and super values.
    pub fn under(&self) -> &Value {
        let mut v = self;
        while let Value::Union(_, x)
        | Value::Named(_, x)
        | Value::Ref(_, x)
        | Value::Option(_, Some(x))
        | Value::Super(_, x, _) = v
        {
            v = x;
        }
        v
    }

    /// Returns the value with each value of a super type replaced by the
    /// value of its subtype (the value's actual type), as Go's
    /// `SuperDefuse` does to a value (as `super -s` does to its output): a
    /// record field that defuses to missing is dropped, a value of a union
    /// type is replaced by its member's defused value, a container's
    /// element type becomes the union of its defused elements' types (none
    /// if it has none), and an option gets its value's type.  A value of
    /// a named type is a barrier, as in Go.  New types are created in
    /// `sctx`.
    ///
    /// It fails if a map's defused keys can't be encoded to sort them.
    pub fn defuse(&self, sctx: &Context) -> Result<Value> {
        defuse(Some(sctx), self)
    }

    /// Like [`Value::defuse`] but creates no types: a container whose
    /// element type would be computed from its defused values (the union of
    /// their types) keeps its fused element type, which has a super type in
    /// it, and an option value keeps its fused type (and SUP formats a
    /// none's type as defused).  SUP formatting uses
    /// it, treating such an element type as implied by the values, since
    /// creating types per value in a throwaway context leaks recursive
    /// named types and can fail on values that mix contexts' bindings.
    pub(crate) fn defuse_for_display(&self) -> Value {
        // It doesn't fail: a map whose keys can't be sorted is left as is.
        defuse(None, self).unwrap_or_else(|_| self.clone())
    }

    /// Returns the kind of the value's type (that of a named type's
    /// underlying type), which needs no context.
    fn kind(&self) -> Kind {
        crate::stack::grow(|| match self {
            Value::Record(_) => Kind::Record,
            Value::Array(..) => Kind::Array,
            Value::Set(..) => Kind::Set,
            Value::Map(..) => Kind::Map,
            Value::Union(..) => Kind::Union,
            Value::Enum(..) => Kind::Enum,
            Value::Error(_) => Kind::Error,
            Value::Named(n, _) => n.inner().kind(),
            Value::Ref(r, _) => r.1.kind(),
            Value::Option(..) => Kind::Option,
            Value::Super(..) => Kind::Super,
            Value::Reserved(t, _) => t.kind(),
            _ => Kind::Primitive,
        })
    }

    /// Returns the symbol of an enum value.
    pub fn enum_symbol(&self) -> Option<&str> {
        match self {
            Value::Enum(Type::Enum(symbols), k) => symbols.get(*k as usize).map(String::as_str),
            _ => None,
        }
    }

    /// Returns the field `name` of a record value.
    pub fn field(&self, name: &str) -> Option<&Value> {
        match self.under() {
            Value::Record(fields) => fields.iter().find(|(n, _)| n == name).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Appends the body of the value to `buf`.
    pub fn encode_body(&self, buf: &mut Vec<u8>) -> Result<()> {
        self.encode(buf, false, 0, 1).map(|_| ())
    }

    /// Like [`Value::encode_body`], but checks as it encodes that each part
    /// of the value is a value of the type its container gives it (e.g.,
    /// that each element of an array is a value of the array's element
    /// type) and that no record has two fields with the same name, which
    /// BSUP can't encode.  (The type of a container value is the type it
    /// holds, not one derived from its parts, so a value can be built whose
    /// parts don't agree with it.)
    ///
    /// It also fails if the value (or a type value in it) is nested more
    /// than [`crate::MAX_DEPTH`] deep, as a reader would when decoding it,
    /// and returns the depth of the value's deepest part.
    pub(crate) fn encode_checked(&self, buf: &mut Vec<u8>) -> Result<usize> {
        self.encode(buf, true, 0, 1)
    }

    /// Encodes the body of the value, at `depth` in the value being
    /// encoded, and returns the depth of its deepest part.  `depth` counts
    /// every part, as a column frame nests their vectors.  `level` counts
    /// the parts a reader limits to [`crate::MAX_DEPTH`]: as the SUP parser
    /// counts values, the value is at level 1, and a union, option, named,
    /// ref or super value is at the level of the value it wraps.
    fn encode(&self, buf: &mut Vec<u8>, check: bool, depth: usize, level: usize) -> Result<usize> {
        if check && level > crate::MAX_DEPTH {
            return Err(Error::msg(format!(
                "value nested more than {} deep",
                crate::MAX_DEPTH
            )));
        }
        let deepest = std::cell::Cell::new(depth);
        let type_value = |t: &Type| match check {
            true => crate::typevalue::encode_type_value_checked(t, crate::typedefs::MAX_TYPE_DEPTH),
            false => encode_type_value(t),
        };
        // A part that isn't a value of the type `t` its container gives it.
        let fits = |v: &Value, t: &Type| {
            if !check || v.has_type(t) {
                return Ok(());
            }
            Err(Error::msg(format!(
                "value {v} isn't a value of type {t} of its container"
            )))
        };
        // A part of a container, a level deeper.
        let put_value = |buf: &mut Vec<u8>, v: &Value| {
            let d = self::put_value(buf, v, check, depth + 1, level + 1)?;
            deepest.set(deepest.get().max(d));
            Ok::<(), Error>(())
        };
        // The value a wrapper wraps, at the wrapper's level.
        let put_wrapped = |buf: &mut Vec<u8>, v: &Value| {
            let d = self::put_value(buf, v, check, depth + 1, level)?;
            deepest.set(deepest.get().max(d));
            Ok::<(), Error>(())
        };
        let encode = |buf: &mut Vec<u8>, v: &Value, level: usize| {
            let d = v.encode(buf, check, depth + 1, level)?;
            deepest.set(deepest.get().max(d));
            Ok::<(), Error>(())
        };
        crate::stack::grow(|| {
            match self {
                Value::Uint8(v) => put_uint(buf, u64::from(*v)),
                Value::Uint16(v) => put_uint(buf, u64::from(*v)),
                Value::Uint32(v) => put_uint(buf, u64::from(*v)),
                Value::Uint64(v) => put_uint(buf, *v),
                Value::Int8(v) => put_int(buf, i64::from(*v)),
                Value::Int16(v) => put_int(buf, i64::from(*v)),
                Value::Int32(v) => put_int(buf, i64::from(*v)),
                Value::Int64(v) | Value::Duration(v) | Value::Timestamp(v) => put_int(buf, *v),
                Value::Float16(v) => buf.extend_from_slice(&f32_to_f16(*v).to_le_bytes()),
                Value::Float32(v) => buf.extend_from_slice(&v.to_le_bytes()),
                Value::Float64(v) => buf.extend_from_slice(&v.to_le_bytes()),
                Value::Bool(v) => buf.push(u8::from(*v)),
                Value::Bytes(b) => buf.extend_from_slice(b),
                Value::String(s) => buf.extend_from_slice(s.as_bytes()),
                Value::Ip(ip) => put_ip(buf, ip),
                Value::Net(ip, prefix) => {
                    let (addr, mask) = net_bytes(ip, *prefix)?;
                    buf.extend_from_slice(&addr);
                    buf.extend_from_slice(&mask);
                }
                Value::Uuid(u) => buf.extend_from_slice(u),
                Value::Type(t) => buf.extend_from_slice(&type_value(t)?),
                Value::Null | Value::Missing | Value::None => {}
                Value::Record(fields) => {
                    for (_, v) in fields {
                        put_value(buf, v)?;
                    }
                }
                Value::Array(t, vals) => {
                    for v in vals {
                        fits(v, t)?;
                        put_value(buf, v)?;
                    }
                }
                // A set or map with one element needs no sorting (which
                // would take time quadratic in the depth of nested ones).
                Value::Set(t, vals) if vals.len() < 2 => {
                    for v in vals {
                        fits(v, t)?;
                        put_value(buf, v)?;
                    }
                }
                Value::Map(kt, vt, entries) if entries.len() < 2 => {
                    for (k, v) in entries {
                        fits(k, kt)?;
                        fits(v, vt)?;
                        put_value(buf, k)?;
                        put_value(buf, v)?;
                    }
                }
                Value::Set(t, vals) => {
                    let mut elems = Vec::with_capacity(vals.len());
                    for v in vals {
                        fits(v, t)?;
                        let mut b = Vec::new();
                        put_value(&mut b, v)?;
                        elems.push(b);
                    }
                    elems.sort();
                    elems.dedup();
                    for e in elems {
                        buf.extend_from_slice(&e);
                    }
                }
                Value::Map(kt, vt, entries) => {
                    let mut kvs = Vec::with_capacity(entries.len());
                    for (k, v) in entries {
                        fits(k, kt)?;
                        fits(v, vt)?;
                        let mut kb = Vec::new();
                        put_value(&mut kb, k)?;
                        let mut vb = Vec::new();
                        put_value(&mut vb, v)?;
                        kvs.push((kb, vb));
                    }
                    // Sort stably by key and keep the first entry of each key.
                    kvs.sort_by(|a, b| a.0.cmp(&b.0));
                    kvs.dedup_by(|a, b| a.0 == b.0);
                    for (k, v) in kvs {
                        buf.extend_from_slice(&k);
                        buf.extend_from_slice(&v);
                    }
                }
                Value::Union(t, v) => {
                    let tag = match t {
                        Type::Union(members) => members.iter().position(|m| v.has_type(m)),
                        _ => None,
                    }
                    .ok_or_else(|| Error::msg(format!("value {v} is not a member of union {t}")))?;
                    let mut b = Vec::new();
                    put_uint(&mut b, tag as u64);
                    put_body(buf, &b);
                    put_wrapped(buf, v)?;
                }
                Value::Enum(t, k) => {
                    if !matches!(t, Type::Enum(symbols) if (*k as usize) < symbols.len()) {
                        return Err(Error::msg("enum index out of range"));
                    }
                    put_uint(buf, u64::from(*k));
                }
                // error(v) nests v as the SUP parser counts.
                Value::Error(v) => encode(buf, v, level + 1)?,
                Value::Named(n, v) => {
                    fits(v, n.inner())?;
                    encode(buf, v, level)?
                }
                Value::Ref(r, v) => {
                    fits(v, &r.1)?;
                    encode(buf, v, level)?
                }
                Value::Option(t, v) => match v {
                    Some(v) => {
                        fits(v, t)?;
                        put_body(buf, &[]);
                        put_wrapped(buf, v)?;
                    }
                    None => put_body(buf, &[1]),
                },
                Value::Super(f, v, sub) => {
                    if *f != Type::ALL {
                        fits(v, f)?;
                    } else if check {
                        // The records of a super(all) value aren't
                        // matched to a type, which would check their
                        // field names.
                        check_field_names(v)?;
                    }
                    put_wrapped(buf, v)?;
                    put_body(buf, &type_value(sub)?);
                }
                Value::Reserved(_, b) => buf.extend_from_slice(b),
            }
            Ok(deepest.get())
        })
    }

    /// Decodes the body of a value of type `ty`, decoding type values into
    /// `sctx`.
    pub fn decode(sctx: &Context, ty: &Type, body: &[u8]) -> Result<Value> {
        decode(sctx, ty, body, 1)
    }

    /// Checks that `body` is the body of a value of type `ty`, as
    /// [`Value::decode`] would, without making the value: `decode` fails on
    /// `body` if and only if `check` does.  Type values in it are decoded
    /// into `sctx`, as `decode` would.  Readers that copy bodies straight
    /// into vectors (as Go's do) check them first, so a malformed input is
    /// an error rather than a panic in a vector builder.
    pub fn check(sctx: &Context, ty: &Type, body: &[u8]) -> Result<()> {
        check_at(sctx, ty, body, 1, 0)
    }
}

/// Returns true if `t` has a super type outside the body of a named type.
///
/// Each type finds out once, so this takes constant time but the first
/// time it's asked of a type.
pub(crate) fn has_super(t: &Type) -> bool {
    use crate::types::Flag::HasSuper;
    crate::stack::grow(|| match t {
        Type::Super(_) => true,
        Type::Record(a) => a.flag(HasSuper, |fields| fields.iter().any(|f| has_super(&f.ty))),
        Type::Array(a) | Type::Set(a) | Type::Error(a) | Type::Option(a) => {
            a.flag(HasSuper, has_super)
        }
        Type::Map(a) => a.flag(HasSuper, |kv| has_super(&kv.0) || has_super(&kv.1)),
        Type::Union(a) => a.flag(HasSuper, |types| types.iter().any(has_super)),
        _ => false,
    })
}

/// [`Value::defuse`] in `sctx`, or [`Value::defuse_for_display`] if it's
/// `None`: Go's `SuperDefuse` on a value.  A value without a super type in
/// it is unchanged, and so is a value of a named type (a barrier to
/// defusing, as in Go).
fn defuse(sctx: Option<&Context>, val: &Value) -> Result<Value> {
    let mut d = Defuser {
        sctx,
        supers: HashMap::new(),
        types: HashMap::new(),
        err: None,
    };
    let v = d.defuse(val);
    match d.err {
        Some(err) => Err(err),
        None => Ok(v),
    }
}

/// Defuses a value.  It remembers which of the value's parts have values
/// of super types in them and which records are values of which types, by
/// their addresses, so each is found once: defusing a part looks at those
/// of each part in it, which would otherwise take time quadratic in the
/// depth of nesting.  The addresses are of parts of the value being
/// defused, which outlives the `Defuser`; a value made while defusing is
/// defused by a `Defuser` of its own.
struct Defuser<'a> {
    sctx: Option<&'a Context>,
    /// Whether a part has a value of a super type in it, by its address.
    supers: HashMap<usize, bool>,
    /// Whether a record or error is a value of a type, by their
    /// addresses.
    types: HashMap<(usize, usize), bool>,
    /// The first error, from sorting a map's defused entries by their
    /// keys.
    err: Option<Error>,
}

fn addr<T>(t: &T) -> usize {
    t as *const T as usize
}

impl Defuser<'_> {
    /// [`Value::contains_super`], remembered.
    fn contains_super(&mut self, v: &Value) -> bool {
        if let Some(&b) = self.supers.get(&addr(v)) {
            return b;
        }
        let b = crate::stack::grow(|| match v {
            Value::Super(..) => true,
            Value::Record(fields) => fields.iter().any(|(_, v)| self.contains_super(v)),
            Value::Array(t, vals) | Value::Set(t, vals) => {
                has_super(t) || vals.iter().any(|v| self.contains_super(v))
            }
            Value::Map(k, v, entries) => {
                has_super(k)
                    || has_super(v)
                    || entries
                        .iter()
                        .any(|(k, v)| self.contains_super(k) || self.contains_super(v))
            }
            Value::Union(t, v) => has_super(t) || self.contains_super(v),
            Value::Option(t, v) => {
                has_super(t) || v.as_ref().is_some_and(|v| self.contains_super(v))
            }
            Value::Error(v) | Value::Named(_, v) | Value::Ref(_, v) => self.contains_super(v),
            _ => false,
        });
        self.supers.insert(addr(v), b);
        b
    }

    /// [`Value::has_type`], remembered for records and errors (whose
    /// parts it looks at).
    fn has_type(&mut self, v: &Value, t: &Type) -> bool {
        if !matches!(
            (v, t),
            (Value::Record(_), Type::Record(_)) | (Value::Error(_), Type::Error(_))
        ) {
            return v.has_type(t);
        }
        if let Some(&b) = self.types.get(&(addr(v), addr(t))) {
            return b;
        }
        let b = crate::stack::grow(|| match (v, t) {
            (Value::Record(fields), Type::Record(tf)) => {
                fields.len() == tf.len()
                    && fields
                        .iter()
                        .zip(tf.iter())
                        .all(|((n, v), f)| *n == f.name && self.has_type(v, &f.ty))
            }
            (Value::Error(v), Type::Error(te)) => self.has_type(v, te),
            _ => unreachable!(),
        });
        self.types.insert((addr(v), addr(t)), b);
        b
    }

    fn defuse(&mut self, val: &Value) -> Value {
        if !self.contains_super(val) {
            return val.clone();
        }
        let sctx = self.sctx;
        crate::stack::grow(|| match val {
            Value::Super(_, v, sub) => self.defuse_to(v, sub),
            // A field whose value defuses to missing is dropped.
            Value::Record(fields) => Value::Record(
                fields
                    .iter()
                    .map(|(n, v)| (n.clone(), self.defuse(v)))
                    .filter(|(_, v)| !matches!(v, Value::Missing))
                    .collect(),
            ),
            Value::Array(t, vals) => {
                let vals: Vec<Value> = vals.iter().map(|v| self.defuse(v)).collect();
                let e = defused_elem(sctx, t, &vals);
                Value::Array(e.clone(), wrap_elems(sctx, &e, vals))
            }
            Value::Set(t, vals) => {
                let vals: Vec<Value> = vals.iter().map(|v| self.defuse(v)).collect();
                let e = defused_elem(sctx, t, &vals);
                let vals = wrap_elems(sctx, &e, vals);
                Value::Set(e, sort_set(vals))
            }
            Value::Map(k, v, entries) => {
                let (keys, vals): (Vec<Value>, Vec<Value>) = entries
                    .iter()
                    .map(|(k, v)| (self.defuse(k), self.defuse(v)))
                    .unzip();
                let (kt, vt) = (defused_elem(sctx, k, &keys), defused_elem(sctx, v, &vals));
                let keys = wrap_elems(sctx, &kt, keys);
                let vals = wrap_elems(sctx, &vt, vals);
                let entries: Vec<(Value, Value)> = keys.into_iter().zip(vals).collect();
                // Sorting by the keys' encodings fails if a key can't be
                // encoded; for display, the entries are left in order.
                let entries = match normalize_map(entries.clone()) {
                    Ok(entries) => entries,
                    Err(err) => {
                        if sctx.is_some() && self.err.is_none() {
                            self.err = Some(err);
                        }
                        entries
                    }
                };
                Value::Map(kt, vt, entries)
            }
            // A value of a union type is defused to the defused value of its
            // member type.
            Value::Union(_, v) => self.defuse(v),
            Value::Error(v) => Value::Error(Box::new(self.defuse(v))),
            // A some gets the type of its defused value, and a none its type
            // with each super type replaced by its fused type, unless it has
            // super(all) in it.
            Value::Option(t, Some(v)) => {
                let v = self.defuse(v);
                let t = match sctx {
                    Some(sctx) => v.typ(sctx),
                    None => t.clone(),
                };
                Value::Option(t, Some(Box::new(v)))
            }
            Value::Option(t, None) => Value::Option(
                sctx.and_then(|sctx| defuse_type(sctx, t))
                    .unwrap_or_else(|| t.clone()),
                None,
            ),
            v => v.clone(),
        })
    }

    /// Converts `v`, a value of a super type's fused type, to a value of its
    /// subtype `sub`.
    fn defuse_to(&mut self, v: &Value, sub: &Type) -> Value {
        crate::stack::grow(|| {
            if self.has_type(v, sub) {
                return self.defuse(v);
            }
            match (v, sub) {
                // A nested value of a super type is converted to its own
                // subtype, and then to `sub` unless that's the same type
                // (converting a value to a type it has doesn't change it).
                (Value::Super(_, inner, s), _) => {
                    let d = self.defuse_to(inner, s);
                    if s == sub {
                        return d;
                    }
                    // `d` is new, so a Defuser of its own remembers its parts.
                    let mut dd = Defuser {
                        sctx: self.sctx,
                        supers: HashMap::new(),
                        types: HashMap::new(),
                        err: None,
                    };
                    let v = dd.defuse_to(&d, sub);
                    if self.err.is_none() {
                        self.err = dd.err;
                    }
                    v
                }
                (Value::Union(_, inner), _) if !matches!(sub, Type::Union(_)) => {
                    self.defuse_to(inner, sub)
                }
                (_, Type::Union(members)) => {
                    let inner = match v {
                        Value::Union(_, inner) => inner,
                        v => v,
                    };
                    // The member is the type of the value defused on its own
                    // (e.g., for a record with super fields, the record of the
                    // fields' subtypes), else one of its kind.
                    let d = self.defuse(inner);
                    if members.iter().any(|m| d.has_type(m)) {
                        return Value::Union(sub.clone(), Box::new(d));
                    }
                    let kind = inner.kind();
                    match members.iter().find(|m| m.kind() == kind && !m.is_named()) {
                        Some(m) => Value::Union(sub.clone(), Box::new(self.defuse_to(inner, m))),
                        // A union with no option member takes a some's
                        // value, as a type without the option does (below).
                        None => match inner {
                            Value::Option(_, Some(x)) => self.defuse_to(x, sub),
                            _ => d,
                        },
                    }
                }
                (Value::Record(fields), Type::Record(sf)) => Value::Record(
                    sf.iter()
                        .filter_map(|f| {
                            fields
                                .iter()
                                .find(|(n, _)| *n == f.name)
                                .map(|(n, v)| (n.clone(), self.defuse_to(v, &f.ty)))
                        })
                        .collect(),
                ),
                (Value::Array(_, vals), Type::Array(e)) => Value::Array(
                    (**e).clone(),
                    vals.iter().map(|v| self.defuse_to(v, e)).collect(),
                ),
                // The elements of a set and the keys of a map are sorted
                // again, since their encodings change with their types.
                (Value::Set(_, vals), Type::Set(e)) => Value::Set(
                    (**e).clone(),
                    sort_set(vals.iter().map(|v| self.defuse_to(v, e)).collect()),
                ),
                (Value::Map(_, _, entries), Type::Map(kv)) => {
                    let entries: Vec<(Value, Value)> = entries
                        .iter()
                        .map(|(k, v)| (self.defuse_to(k, &kv.0), self.defuse_to(v, &kv.1)))
                        .collect();
                    let entries = match normalize_map(entries.clone()) {
                        Ok(entries) => entries,
                        Err(err) => {
                            if self.sctx.is_some() && self.err.is_none() {
                                self.err = Some(err);
                            }
                            entries
                        }
                    };
                    Value::Map(kv.0.clone(), kv.1.clone(), entries)
                }
                (Value::Option(_, Some(x)), Type::Option(t)) => {
                    Value::Option((**t).clone(), Some(Box::new(self.defuse_to(x, t))))
                }
                (Value::Option(_, None), Type::Option(t)) => Value::Option((**t).clone(), None),
                (Value::Option(_, Some(x)), _) => self.defuse_to(x, sub),
                (Value::Error(x), Type::Error(t)) => Value::Error(Box::new(self.defuse_to(x, t))),
                (Value::Enum(Type::Enum(symbols), k), Type::Enum(sub_symbols)) => {
                    let name = &symbols[*k as usize];
                    match sub_symbols.iter().position(|s| s == name) {
                        Some(k) => Value::Enum(sub.clone(), k as u32),
                        None => v.clone(),
                    }
                }
                _ => self.defuse(v),
            }
        })
    }
}

/// Go's `SuperDefuse.defuseType`: `t` with each super type replaced by its
/// fused type, or `None` if `t` has `super(all)` in it.
pub(crate) fn defuse_type(sctx: &Context, t: &Type) -> Option<Type> {
    if !has_super(t) {
        return Some(t.clone());
    }
    crate::stack::grow(|| {
        Some(match t {
            Type::Super(x) if **x == Type::ALL => return None,
            Type::Super(x) => return defuse_type(sctx, x),
            Type::Record(fields) => sctx
                .lookup_type_record(
                    fields
                        .iter()
                        .map(|f| Some(Field::new(f.name.clone(), defuse_type(sctx, &f.ty)?)))
                        .collect::<Option<Vec<Field>>>()?,
                )
                .ok()?,
            Type::Array(x) => sctx.lookup_type_array(&defuse_type(sctx, x)?),
            Type::Set(x) => sctx.lookup_type_set(&defuse_type(sctx, x)?),
            Type::Map(kv) => {
                sctx.lookup_type_map(&defuse_type(sctx, &kv.0)?, &defuse_type(sctx, &kv.1)?)
            }
            Type::Union(types) => sctx
                .unique_union(
                    types
                        .iter()
                        .map(|t| defuse_type(sctx, t))
                        .collect::<Option<Vec<Type>>>()?,
                )
                .ok()?,
            Type::Option(x) => sctx.try_lookup_type_option(&defuse_type(sctx, x)?).ok()?,
            Type::Error(x) => sctx.lookup_type_error(&defuse_type(sctx, x)?),
            t => t.clone(),
        })
    })
}

/// Returns the element type of a container whose element type was `t` and
/// whose elements, now defused, are `vals`: the union of their types (or
/// their type if they have one).  Without a context, it's `t`.
fn defused_elem(sctx: Option<&Context>, t: &Type, vals: &[Value]) -> Type {
    // The element type of an empty container is none if it has a super
    // type in it, as in Go, and is kept otherwise (e.g., the key type of a
    // map whose value type is a super type).
    if vals.is_empty() {
        return match has_super(t) {
            true => Type::NONE,
            false => t.clone(),
        };
    }
    let Some(sctx) = sctx else {
        return t.clone();
    };
    sctx.unique_union(vals.iter().map(|v| v.typ(sctx)))
        .unwrap_or(Type::NONE)
}

/// Returns the defused elements `vals` of a container whose element type
/// is now `e`: if `e` is a union of their types, each is a value of it.
/// Without a context, the container keeps its fused element type and its
/// elements are left as they are.
fn wrap_elems(sctx: Option<&Context>, e: &Type, vals: Vec<Value>) -> Vec<Value> {
    if sctx.is_none() || !matches!(e, Type::Union(_)) {
        return vals;
    }
    vals.into_iter()
        .map(|v| Value::Union(e.clone(), Box::new(v)))
        .collect()
}

/// Sorts the defused elements of a set as Go does: by their encodings, as
/// values of the set's element type.  Without a context, a set keeps its
/// fused element type, and its elements are sorted by their kinds and then
/// their encodings.
fn sort_set(vals: Vec<Value>) -> Vec<Value> {
    if vals.len() < 2 {
        return vals;
    }
    let mut keyed: Vec<((u8, Vec<u8>), Value)> = vals
        .into_iter()
        .map(|v| {
            let mut b = Vec::new();
            let _ = put_value(&mut b, &v, false, 0, 0);
            // The canonical order of their types (see compare_types): a
            // union's tag, then named types, primitive types by ID, and
            // other types by kind.
            let kind = match &v {
                Value::Union(..) | Value::Named(..) | Value::Ref(..) => 0,
                v => match v.primitive() {
                    Some(p) => 1 + p.id() as u8,
                    None => 0x80 + v.kind() as u8,
                },
            };
            ((kind, b), v)
        })
        .collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    keyed.into_iter().map(|(_, v)| v).collect()
}

/// Returns true if `v`, a value of a super type's fused type, can be a
/// value of its subtype `sub`, matching them as [`defuse_to`] does: a union
/// value by its member, a record by the fields of `sub` (any others must be
/// missing or none), containers by their elements, and a nested value of a super
/// type by its own subtype (it's checked on its own).
pub(crate) fn fits_subtype(v: &Value, sub: &Type) -> bool {
    // Records and errors are matched part by part below, since has_type
    // would walk them all again at each level.
    if !matches!(v, Value::Record(_) | Value::Error(_)) && v.has_type(sub) {
        return true;
    }
    crate::stack::grow(|| match (v, sub) {
        (Value::Super(_, _, s), Type::Union(members)) => s == sub || members.contains(s),
        (Value::Super(_, _, s), _) => s == sub,
        (Value::Union(_, inner), _) if !matches!(sub, Type::Union(_)) => fits_subtype(inner, sub),
        (_, Type::Union(members)) => {
            let inner = match v {
                Value::Union(_, inner) => inner,
                v => v,
            };
            members.iter().any(|m| fits_subtype(inner, m))
        }
        (Value::Record(fields), Type::Record(sf)) => {
            sf.iter().all(|f| {
                fields
                    .iter()
                    .find(|(n, _)| *n == f.name)
                    .is_some_and(|(_, v)| fits_subtype(v, &f.ty))
            }) && fields.iter().all(|(n, v)| {
                sf.iter().any(|f| f.name == *n)
                    || matches!(
                        v.under(),
                        Value::Missing | Value::None | Value::Option(_, None)
                    )
            })
        }
        (Value::Array(_, vals), Type::Array(e)) | (Value::Set(_, vals), Type::Set(e)) => {
            vals.iter().all(|v| fits_subtype(v, e))
        }
        (Value::Map(_, _, entries), Type::Map(kv)) => entries
            .iter()
            .all(|(k, v)| fits_subtype(k, &kv.0) && fits_subtype(v, &kv.1)),
        (Value::Option(_, Some(x)), Type::Option(t)) => fits_subtype(x, t),
        (Value::Option(_, None), Type::Option(_)) => true,
        (Value::Option(_, Some(x)), _) => fits_subtype(x, sub),
        (Value::Error(x), Type::Error(t)) => fits_subtype(x, t),
        (Value::Enum(Type::Enum(symbols), k), Type::Enum(sub_symbols)) => symbols
            .get(*k as usize)
            .is_some_and(|name| sub_symbols.contains(name)),
        _ => false,
    })
}

/// Sorts the values of a set by their encodings and removes duplicates,
/// as the set's BSUP body has them (Go's `NormalizeSet`).
pub(crate) fn normalize_set(vals: Vec<Value>) -> Result<Vec<Value>> {
    if vals.len() < 2 {
        return Ok(vals);
    }
    let mut keyed = Vec::with_capacity(vals.len());
    for v in vals {
        let mut b = Vec::new();
        put_value(&mut b, &v, false, 0, 0)?;
        keyed.push((b, v));
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    keyed.dedup_by(|a, b| a.0 == b.0);
    Ok(keyed.into_iter().map(|(_, v)| v).collect())
}

/// Sorts the entries of a map by the encodings of their keys and keeps the
/// first entry of each key, as the map's BSUP body has them (Go's
/// `NormalizeMap`).
pub(crate) fn normalize_map(entries: Vec<(Value, Value)>) -> Result<Vec<(Value, Value)>> {
    if entries.len() < 2 {
        return Ok(entries);
    }
    let mut keyed = Vec::with_capacity(entries.len());
    for (k, v) in entries {
        let mut b = Vec::new();
        put_value(&mut b, &k, false, 0, 0)?;
        keyed.push((b, (k, v)));
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    keyed.dedup_by(|a, b| a.0 == b.0);
    Ok(keyed.into_iter().map(|(_, e)| e).collect())
}

/// Appends the tagged body of `v`, at `depth` in the value being encoded,
/// and returns the depth of its deepest part.
fn put_value(
    buf: &mut Vec<u8>,
    v: &Value,
    check: bool,
    depth: usize,
    level: usize,
) -> Result<usize> {
    let mut b = Vec::new();
    let d = v.encode(&mut b, check, depth, level)?;
    put_body(buf, &b);
    Ok(d)
}

/// Fails if two fields of a record in `v`, outside its containers of
/// other kinds (which match their parts to types, checking their names),
/// have the same name.
fn check_field_names(v: &Value) -> Result<()> {
    crate::stack::grow(|| match v {
        Value::Record(fields) => {
            check_names(fields)?;
            fields.iter().try_for_each(|(_, v)| check_field_names(v))
        }
        Value::Error(v) => check_field_names(v),
        _ => Ok(()),
    })
}

/// Fails if two of the fields have the same name, without allocating for
/// a record of a few fields.
fn check_names(fields: &[(String, Value)]) -> Result<()> {
    let dup = |name: &str| Err(Error::msg(format!("duplicate field: {name:?}")));
    if fields.len() <= 16 {
        for (k, (a, _)) in fields.iter().enumerate() {
            if fields[k + 1..].iter().any(|(b, _)| a == b) {
                return dup(a);
            }
        }
        return Ok(());
    }
    let mut names: Vec<&str> = fields.iter().map(|(n, _)| n.as_str()).collect();
    names.sort_unstable();
    match names.windows(2).find(|w| w[0] == w[1]) {
        Some(w) => dup(w[0]),
        None => Ok(()),
    }
}

fn put_ip(buf: &mut Vec<u8>, ip: &IpAddr) {
    match ip {
        IpAddr::V4(a) => buf.extend_from_slice(&a.octets()),
        IpAddr::V6(a) => buf.extend_from_slice(&a.octets()),
    }
}

fn net_bytes(ip: &IpAddr, prefix: u8) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut addr = Vec::new();
    put_ip(&mut addr, ip);
    let bits = addr.len() * 8;
    if usize::from(prefix) > bits {
        return Err(Error::msg(format!("bad network prefix length {prefix}")));
    }
    let mut mask = vec![0u8; addr.len()];
    for i in 0..usize::from(prefix) {
        mask[i / 8] |= 0x80 >> (i % 8);
    }
    for (a, m) in addr.iter_mut().zip(&mask) {
        *a &= m;
    }
    Ok((addr, mask))
}

/// Decodes a value of type `ty` at `level`, which counts levels as the
/// SUP parser does, so that what decodes is what it parses: the value is at
/// level 1, a part of a
/// container (or the value in an error) is a level deeper, and the value a
/// union, option, named, ref or super value wraps is at the wrapper's level
/// (see `Value::encode`).
fn decode(sctx: &Context, ty: &Type, body: &[u8], level: usize) -> Result<Value> {
    decode_at(sctx, ty, body, level, 0)
}

/// [`decode`] at `calls` recursive calls deep.  Checking the stack takes a
/// good part of the time to decode a small value, so it's checked every
/// sixteen calls, which fit in the red zone.
fn decode_at(sctx: &Context, ty: &Type, body: &[u8], level: usize, calls: usize) -> Result<Value> {
    if calls % 16 == 0 {
        crate::stack::grow(|| decode_(sctx, ty, body, level, calls))
    } else {
        decode_(sctx, ty, body, level, calls)
    }
}

fn decode_(sctx: &Context, ty: &Type, body: &[u8], level: usize, calls: usize) -> Result<Value> {
    let decode = |sctx, ty, body, level| decode_at(sctx, ty, body, level, calls + 1);
    {
        if level > crate::MAX_DEPTH {
            return Err(Error::malformed("value nested too deeply"));
        }
        let part = level + 1;
        Ok(match ty {
            Type::Primitive(p) => decode_primitive(sctx, *p, body)?,
            Type::Record(fields) => {
                let mut c = Cursor::new(body);
                let mut out = Vec::with_capacity(fields.len());
                for f in fields.iter() {
                    out.push((f.name.clone(), decode(sctx, &f.ty, c.body()?, part)?));
                }
                check_end(&c)?;
                Value::Record(out)
            }
            Type::Array(elem) | Type::Set(elem) => {
                let mut c = Cursor::new(body);
                let mut out = Vec::new();
                while !c.is_empty() {
                    out.push(decode(sctx, elem, c.body()?, part)?);
                }
                if matches!(ty, Type::Array(_)) {
                    Value::Array((**elem).clone(), out)
                } else {
                    Value::Set((**elem).clone(), out)
                }
            }
            Type::Map(kv) => {
                let mut c = Cursor::new(body);
                let mut out = Vec::new();
                while !c.is_empty() {
                    let k = decode(sctx, &kv.0, c.body()?, part)?;
                    let v = decode(sctx, &kv.1, c.body()?, part)?;
                    out.push((k, v));
                }
                Value::Map(kv.0.clone(), kv.1.clone(), out)
            }
            Type::Union(types) => {
                let mut c = Cursor::new(body);
                let tag = decode_uint(c.body()?)?;
                let member = types
                    .get(tag as usize)
                    .ok_or_else(|| Error::malformed(format!("union tag {tag} out of range")))?;
                let v = decode(sctx, member, c.body()?, level)?;
                check_end(&c)?;
                Value::Union(ty.clone(), Box::new(v))
            }
            Type::Enum(symbols) => {
                let k = decode_uint(body)?;
                if k >= symbols.len() as u64 {
                    return Err(Error::malformed("enum index out of range"));
                }
                Value::Enum(ty.clone(), k as u32)
            }
            Type::Error(t) => Value::Error(Box::new(decode(sctx, t, body, part)?)),
            Type::Named(n) => {
                Value::Named(n.clone(), Box::new(decode(sctx, n.inner(), body, level)?))
            }
            Type::Ref(r) => Value::Ref(r.clone(), Box::new(decode(sctx, &r.1, body, level)?)),
            Type::Option(t) => {
                let mut c = Cursor::new(body);
                let tag = decode_uint(c.body()?)?;
                let v = match tag {
                    0 => Some(Box::new(decode(sctx, t, c.body()?, level)?)),
                    1 => None,
                    _ => return Err(Error::malformed("bad option tag")),
                };
                check_end(&c)?;
                Value::Option((**t).clone(), v)
            }
            Type::Super(t) => {
                let mut c = Cursor::new(body);
                let vbody = c.body()?;
                let sub = decode_type_value(sctx, c.body()?)?;
                check_end(&c)?;
                // A value of super(all) is a value of its subtype.
                let as_type = if **t == Type::ALL { &sub } else { &**t };
                let v = decode(sctx, as_type, vbody, level)?;
                Value::Super((**t).clone(), Box::new(v), sub)
            }
            Type::Decimal(..) => Value::Reserved(ty.clone(), body.to_vec()),
        })
    }
}

/// [`Value::check`] at `calls` recursive calls deep, as [`decode_at`].
fn check_at(sctx: &Context, ty: &Type, body: &[u8], level: usize, calls: usize) -> Result<()> {
    if calls % 16 == 0 {
        crate::stack::grow(|| check_(sctx, ty, body, level, calls))
    } else {
        check_(sctx, ty, body, level, calls)
    }
}

/// [`decode_`] without making the value: each arm checks what the arm of
/// `decode_` does, in the same order, so both fail on the same bodies.
fn check_(sctx: &Context, ty: &Type, body: &[u8], level: usize, calls: usize) -> Result<()> {
    let check = |ty, body, level| check_at(sctx, ty, body, level, calls + 1);
    if level > crate::MAX_DEPTH {
        return Err(Error::malformed("value nested too deeply"));
    }
    let part = level + 1;
    match ty {
        Type::Primitive(p) => match p {
            Primitive::Bytes => {}
            Primitive::String => {
                std::str::from_utf8(body)
                    .map_err(|_| Error::malformed("string is not valid UTF-8"))?;
            }
            // The other primitives decode without allocating, but for
            // type values, which `decode` creates in `sctx` too.
            _ => {
                decode_primitive(sctx, *p, body)?;
            }
        },
        Type::Record(fields) => {
            let mut c = Cursor::new(body);
            for f in fields.iter() {
                check(&f.ty, c.body()?, part)?;
            }
            check_end(&c)?;
        }
        Type::Array(elem) | Type::Set(elem) => {
            let mut c = Cursor::new(body);
            while !c.is_empty() {
                check(elem, c.body()?, part)?;
            }
        }
        Type::Map(kv) => {
            let mut c = Cursor::new(body);
            while !c.is_empty() {
                check(&kv.0, c.body()?, part)?;
                check(&kv.1, c.body()?, part)?;
            }
        }
        Type::Union(types) => {
            let mut c = Cursor::new(body);
            let tag = decode_uint(c.body()?)?;
            let member = types
                .get(tag as usize)
                .ok_or_else(|| Error::malformed(format!("union tag {tag} out of range")))?;
            check(member, c.body()?, level)?;
            check_end(&c)?;
        }
        Type::Enum(symbols) => {
            let k = decode_uint(body)?;
            if k >= symbols.len() as u64 {
                return Err(Error::malformed("enum index out of range"));
            }
        }
        Type::Error(t) => check(t, body, part)?,
        Type::Named(n) => check(n.inner(), body, level)?,
        Type::Ref(r) => check(&r.1, body, level)?,
        Type::Option(t) => {
            let mut c = Cursor::new(body);
            let tag = decode_uint(c.body()?)?;
            match tag {
                0 => check(t, c.body()?, level)?,
                1 => {}
                _ => return Err(Error::malformed("bad option tag")),
            }
            check_end(&c)?;
        }
        Type::Super(t) => {
            let mut c = Cursor::new(body);
            let vbody = c.body()?;
            let sub = decode_type_value(sctx, c.body()?)?;
            check_end(&c)?;
            let as_type = if **t == Type::ALL { &sub } else { &**t };
            check(as_type, vbody, level)?;
        }
        Type::Decimal(..) => {}
    }
    Ok(())
}

fn check_end(c: &Cursor) -> Result<()> {
    if c.is_empty() {
        Ok(())
    } else {
        Err(Error::malformed("extra bytes in container"))
    }
}

fn decode_primitive(sctx: &Context, p: Primitive, body: &[u8]) -> Result<Value> {
    use Primitive as P;
    let narrow = |v: u64, max: u64| -> Result<u64> {
        if v > max {
            Err(Error::malformed("integer out of range for its type"))
        } else {
            Ok(v)
        }
    };
    let narrow_int = |v: i64, min: i64, max: i64| -> Result<i64> {
        if v < min || v > max {
            Err(Error::malformed("integer out of range for its type"))
        } else {
            Ok(v)
        }
    };
    let fixed = |n: usize| -> Result<&[u8]> {
        if body.len() == n {
            Ok(body)
        } else {
            Err(Error::malformed(format!(
                "{} body has length {}",
                p.name(),
                body.len()
            )))
        }
    };
    Ok(match p {
        P::Uint8 => Value::Uint8(narrow(decode_uint(body)?, u8::MAX.into())? as u8),
        P::Uint16 => Value::Uint16(narrow(decode_uint(body)?, u16::MAX.into())? as u16),
        P::Uint32 => Value::Uint32(narrow(decode_uint(body)?, u32::MAX.into())? as u32),
        P::Uint64 => Value::Uint64(decode_uint(body)?),
        P::Int8 => {
            Value::Int8(narrow_int(decode_int(body)?, i8::MIN.into(), i8::MAX.into())? as i8)
        }
        P::Int16 => {
            Value::Int16(narrow_int(decode_int(body)?, i16::MIN.into(), i16::MAX.into())? as i16)
        }
        P::Int32 => {
            Value::Int32(narrow_int(decode_int(body)?, i32::MIN.into(), i32::MAX.into())? as i32)
        }
        P::Int64 => Value::Int64(decode_int(body)?),
        P::Duration => Value::Duration(decode_int(body)?),
        P::Timestamp => Value::Timestamp(decode_int(body)?),
        P::Float16 => {
            let b = fixed(2)?;
            Value::Float16(f16_to_f32(u16::from_le_bytes([b[0], b[1]])))
        }
        P::Float32 => {
            let b = fixed(4)?;
            Value::Float32(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        }
        P::Float64 => {
            let b = fixed(8)?;
            let mut a = [0u8; 8];
            a.copy_from_slice(b);
            Value::Float64(f64::from_le_bytes(a))
        }
        P::Bool => match fixed(1)?[0] {
            0 => Value::Bool(false),
            1 => Value::Bool(true),
            _ => return Err(Error::malformed("bad bool body")),
        },
        P::Bytes => Value::Bytes(body.to_vec()),
        P::String => Value::String(
            String::from_utf8(body.to_vec())
                .map_err(|_| Error::malformed("string is not valid UTF-8"))?,
        ),
        P::Ip => Value::Ip(decode_ip(body)?),
        P::Net => {
            if body.len() != 8 && body.len() != 32 {
                return Err(Error::malformed("bad net body"));
            }
            let (addr, mask) = body.split_at(body.len() / 2);
            let mut prefix = 0u32;
            for &b in mask {
                prefix += b.leading_ones();
                if b != 0xff {
                    break;
                }
            }
            Value::Net(decode_ip(addr)?, prefix as u8)
        }
        P::Uuid => {
            let mut u = [0u8; 16];
            u.copy_from_slice(fixed(16)?);
            Value::Uuid(u)
        }
        P::Type => Value::Type(decode_type_value(sctx, body)?),
        P::Null => Value::Null,
        P::Missing => Value::Missing,
        P::None => Value::None,
        P::All => {
            return Err(Error::malformed(
                "value of type all outside of a super value",
            ))
        }
        // No value has type any (the vector builders have none for it).
        P::Any => return Err(Error::malformed("value of type any")),
        _ => Value::Reserved(Type::Primitive(p), body.to_vec()),
    })
}

/// Decodes an IP address as Go's `netip.Addr.UnmarshalBinary` does, except
/// that an empty body, which Go decodes as its zero `Addr`, is an error:
/// Go formats the zero `Addr` as `invalid IP`, which no reader accepts
/// (see port/DIVERGENCES.md).
pub(crate) fn decode_ip(b: &[u8]) -> Result<IpAddr> {
    match b.len() {
        4 => Ok(IpAddr::V4(Ipv4Addr::new(b[0], b[1], b[2], b[3]))),
        16 => {
            let mut a = [0u8; 16];
            a.copy_from_slice(b);
            Ok(IpAddr::V6(Ipv6Addr::from(a)))
        }
        _ => Err(Error::malformed("bad ip body")),
    }
}

/// Converts an IEEE 754 binary16 value to an `f32`.
pub(crate) fn f16_to_f32(h: u16) -> f32 {
    let sign = u32::from(h >> 15) << 31;
    let exp = u32::from((h >> 10) & 0x1f);
    let frac = u32::from(h & 0x3ff);
    let bits = match (exp, frac) {
        (0, 0) => sign,
        (0, _) => {
            // Subnormal: normalize it.
            let mut e = 127 - 15 + 1;
            let mut f = frac;
            while f & 0x400 == 0 {
                f <<= 1;
                e -= 1;
            }
            sign | (e << 23) | ((f & 0x3ff) << 13)
        }
        (0x1f, 0) => sign | 0x7f80_0000,
        (0x1f, _) => sign | 0x7fc0_0000 | (frac << 13),
        _ => sign | ((exp + 127 - 15) << 23) | (frac << 13),
    };
    f32::from_bits(bits)
}

/// Converts an `f32` to the nearest IEEE 754 binary16 value (rounding half
/// to even).
pub(crate) fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let frac = bits & 0x7f_ffff;
    if exp == 0xff {
        return sign | 0x7c00 | if frac != 0 { 0x200 } else { 0 };
    }
    let e = exp - 127 + 15;
    if e >= 0x1f {
        return sign | 0x7c00;
    }
    if e <= 0 {
        if e < -10 {
            return sign;
        }
        let f = frac | 0x80_0000;
        let shift = (14 - e) as u32;
        let half = 1u32 << (shift - 1);
        let mut h = f >> shift;
        let rem = f & ((1 << shift) - 1);
        if rem > half || (rem == half && h & 1 == 1) {
            h += 1;
        }
        return sign | h as u16;
    }
    let mut h = ((e as u32) << 10) | (frac >> 13);
    let rem = frac & 0x1fff;
    if rem > 0x1000 || (rem == 0x1000 && h & 1 == 1) {
        h += 1;
    }
    sign | h as u16
}

pub(crate) fn quote_string(s: &mut String, v: &str) {
    s.push('"');
    for c in v.chars() {
        match c {
            '"' => s.push_str("\\\""),
            '\\' => s.push_str("\\\\"),
            '\n' => s.push_str("\\n"),
            '\r' => s.push_str("\\r"),
            '\t' => s.push_str("\\t"),
            '\u{8}' => s.push_str("\\b"),
            '\u{c}' => s.push_str("\\f"),
            c if (c as u32) < 0x20 => s.push_str(&format!("\\u{:04x}", c as u32)),
            c => s.push(c),
        }
    }
    s.push('"');
}

/// Formats a value in SUP syntax (see [`crate::sup`]).
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&crate::sup::format_value(self))
    }
}

// Value's Clone, PartialEq, and Debug are those that derive would make,
// but they grow the stack as they recurse, so a deeply nested value
// doesn't overflow it.

impl Clone for Value {
    #[allow(clippy::clone_on_copy)]
    fn clone(&self) -> Value {
        crate::stack::grow(|| match self {
            Value::Uint8(a0) => Value::Uint8(a0.clone()),
            Value::Uint16(a0) => Value::Uint16(a0.clone()),
            Value::Uint32(a0) => Value::Uint32(a0.clone()),
            Value::Uint64(a0) => Value::Uint64(a0.clone()),
            Value::Int8(a0) => Value::Int8(a0.clone()),
            Value::Int16(a0) => Value::Int16(a0.clone()),
            Value::Int32(a0) => Value::Int32(a0.clone()),
            Value::Int64(a0) => Value::Int64(a0.clone()),
            Value::Duration(a0) => Value::Duration(a0.clone()),
            Value::Timestamp(a0) => Value::Timestamp(a0.clone()),
            Value::Float16(a0) => Value::Float16(a0.clone()),
            Value::Float32(a0) => Value::Float32(a0.clone()),
            Value::Float64(a0) => Value::Float64(a0.clone()),
            Value::Bool(a0) => Value::Bool(a0.clone()),
            Value::Bytes(a0) => Value::Bytes(a0.clone()),
            Value::String(a0) => Value::String(a0.clone()),
            Value::Ip(a0) => Value::Ip(a0.clone()),
            Value::Net(a0, a1) => Value::Net(a0.clone(), a1.clone()),
            Value::Uuid(a0) => Value::Uuid(a0.clone()),
            Value::Type(a0) => Value::Type(a0.clone()),
            Value::Null => Value::Null,
            Value::Missing => Value::Missing,
            Value::None => Value::None,
            Value::Record(a0) => Value::Record(a0.clone()),
            Value::Array(a0, a1) => Value::Array(a0.clone(), a1.clone()),
            Value::Set(a0, a1) => Value::Set(a0.clone(), a1.clone()),
            Value::Map(a0, a1, a2) => Value::Map(a0.clone(), a1.clone(), a2.clone()),
            Value::Union(a0, a1) => Value::Union(a0.clone(), a1.clone()),
            Value::Enum(a0, a1) => Value::Enum(a0.clone(), a1.clone()),
            Value::Error(a0) => Value::Error(a0.clone()),
            Value::Named(a0, a1) => Value::Named(a0.clone(), a1.clone()),
            Value::Ref(a0, a1) => Value::Ref(a0.clone(), a1.clone()),
            Value::Option(a0, a1) => Value::Option(a0.clone(), a1.clone()),
            Value::Super(a0, a1, a2) => Value::Super(a0.clone(), a1.clone(), a2.clone()),
            Value::Reserved(a0, a1) => Value::Reserved(a0.clone(), a1.clone()),
        })
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Value) -> bool {
        crate::stack::grow(|| match (self, other) {
            (Value::Uint8(a0), Value::Uint8(b0)) => a0 == b0,
            (Value::Uint16(a0), Value::Uint16(b0)) => a0 == b0,
            (Value::Uint32(a0), Value::Uint32(b0)) => a0 == b0,
            (Value::Uint64(a0), Value::Uint64(b0)) => a0 == b0,
            (Value::Int8(a0), Value::Int8(b0)) => a0 == b0,
            (Value::Int16(a0), Value::Int16(b0)) => a0 == b0,
            (Value::Int32(a0), Value::Int32(b0)) => a0 == b0,
            (Value::Int64(a0), Value::Int64(b0)) => a0 == b0,
            (Value::Duration(a0), Value::Duration(b0)) => a0 == b0,
            (Value::Timestamp(a0), Value::Timestamp(b0)) => a0 == b0,
            (Value::Float16(a0), Value::Float16(b0)) => a0 == b0,
            (Value::Float32(a0), Value::Float32(b0)) => a0 == b0,
            (Value::Float64(a0), Value::Float64(b0)) => a0 == b0,
            (Value::Bool(a0), Value::Bool(b0)) => a0 == b0,
            (Value::Bytes(a0), Value::Bytes(b0)) => a0 == b0,
            (Value::String(a0), Value::String(b0)) => a0 == b0,
            (Value::Ip(a0), Value::Ip(b0)) => a0 == b0,
            (Value::Net(a0, a1), Value::Net(b0, b1)) => a0 == b0 && a1 == b1,
            (Value::Uuid(a0), Value::Uuid(b0)) => a0 == b0,
            (Value::Type(a0), Value::Type(b0)) => a0 == b0,
            (Value::Null, Value::Null) => true,
            (Value::Missing, Value::Missing) => true,
            (Value::None, Value::None) => true,
            (Value::Record(a0), Value::Record(b0)) => a0 == b0,
            (Value::Array(a0, a1), Value::Array(b0, b1)) => a0 == b0 && a1 == b1,
            (Value::Set(a0, a1), Value::Set(b0, b1)) => a0 == b0 && a1 == b1,
            (Value::Map(a0, a1, a2), Value::Map(b0, b1, b2)) => a0 == b0 && a1 == b1 && a2 == b2,
            (Value::Union(a0, a1), Value::Union(b0, b1)) => a0 == b0 && a1 == b1,
            (Value::Enum(a0, a1), Value::Enum(b0, b1)) => a0 == b0 && a1 == b1,
            (Value::Error(a0), Value::Error(b0)) => a0 == b0,
            (Value::Named(a0, a1), Value::Named(b0, b1)) => a0 == b0 && a1 == b1,
            (Value::Ref(a0, a1), Value::Ref(b0, b1)) => a0 == b0 && a1 == b1,
            (Value::Option(a0, a1), Value::Option(b0, b1)) => a0 == b0 && a1 == b1,
            (Value::Super(a0, a1, a2), Value::Super(b0, b1, b2)) => {
                a0 == b0 && a1 == b1 && a2 == b2
            }
            (Value::Reserved(a0, a1), Value::Reserved(b0, b1)) => a0 == b0 && a1 == b1,
            _ => false,
        })
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        crate::stack::grow(|| match self {
            Value::Uint8(a0) => f.debug_tuple("Uint8").field(a0).finish(),
            Value::Uint16(a0) => f.debug_tuple("Uint16").field(a0).finish(),
            Value::Uint32(a0) => f.debug_tuple("Uint32").field(a0).finish(),
            Value::Uint64(a0) => f.debug_tuple("Uint64").field(a0).finish(),
            Value::Int8(a0) => f.debug_tuple("Int8").field(a0).finish(),
            Value::Int16(a0) => f.debug_tuple("Int16").field(a0).finish(),
            Value::Int32(a0) => f.debug_tuple("Int32").field(a0).finish(),
            Value::Int64(a0) => f.debug_tuple("Int64").field(a0).finish(),
            Value::Duration(a0) => f.debug_tuple("Duration").field(a0).finish(),
            Value::Timestamp(a0) => f.debug_tuple("Timestamp").field(a0).finish(),
            Value::Float16(a0) => f.debug_tuple("Float16").field(a0).finish(),
            Value::Float32(a0) => f.debug_tuple("Float32").field(a0).finish(),
            Value::Float64(a0) => f.debug_tuple("Float64").field(a0).finish(),
            Value::Bool(a0) => f.debug_tuple("Bool").field(a0).finish(),
            Value::Bytes(a0) => f.debug_tuple("Bytes").field(a0).finish(),
            Value::String(a0) => f.debug_tuple("String").field(a0).finish(),
            Value::Ip(a0) => f.debug_tuple("Ip").field(a0).finish(),
            Value::Net(a0, a1) => f.debug_tuple("Net").field(a0).field(a1).finish(),
            Value::Uuid(a0) => f.debug_tuple("Uuid").field(a0).finish(),
            Value::Type(a0) => f.debug_tuple("Type").field(a0).finish(),
            Value::Null => f.write_str("Null"),
            Value::Missing => f.write_str("Missing"),
            Value::None => f.write_str("None"),
            Value::Record(a0) => f.debug_tuple("Record").field(a0).finish(),
            Value::Array(a0, a1) => f.debug_tuple("Array").field(a0).field(a1).finish(),
            Value::Set(a0, a1) => f.debug_tuple("Set").field(a0).field(a1).finish(),
            Value::Map(a0, a1, a2) => f.debug_tuple("Map").field(a0).field(a1).field(a2).finish(),
            Value::Union(a0, a1) => f.debug_tuple("Union").field(a0).field(a1).finish(),
            Value::Enum(a0, a1) => f.debug_tuple("Enum").field(a0).field(a1).finish(),
            Value::Error(a0) => f.debug_tuple("Error").field(a0).finish(),
            Value::Named(a0, a1) => f.debug_tuple("Named").field(a0).field(a1).finish(),
            Value::Ref(a0, a1) => f.debug_tuple("Ref").field(a0).field(a1).finish(),
            Value::Option(a0, a1) => f.debug_tuple("Option").field(a0).field(a1).finish(),
            Value::Super(a0, a1, a2) => f
                .debug_tuple("Super")
                .field(a0)
                .field(a1)
                .field(a2)
                .finish(),
            Value::Reserved(a0, a1) => f.debug_tuple("Reserved").field(a0).field(a1).finish(),
        })
    }
}

/// Drops the parts of a value iteratively, so a deeply nested value doesn't
/// overflow the stack as the derived drop would.  (So a `Value` can't be
/// taken apart by moving its parts out in a pattern: match on a reference
/// and use [`std::mem::take`] or [`Value::take`] instead.)
impl Drop for Value {
    fn drop(&mut self) {
        // A value whose parts have no parts of their own (a record of
        // primitive values, say) is dropped no deeper than this, so
        // needn't be taken apart.
        let shallow = match self {
            Value::Record(fields) => fields.iter().all(|(_, v)| v.is_leaf()),
            Value::Array(_, vals) | Value::Set(_, vals) => vals.iter().all(Value::is_leaf),
            _ => self.is_leaf(),
        };
        if shallow {
            return;
        }
        let mut parts = Vec::new();
        self.take_parts(&mut parts);
        while let Some(mut v) = parts.pop() {
            v.take_parts(&mut parts);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(sctx: &Context, v: Value) {
        let mut body = Vec::new();
        v.encode_body(&mut body).unwrap();
        let got = Value::decode(sctx, &v.typ(sctx), &body).unwrap_or_else(|e| panic!("{v}: {e}"));
        assert_eq!(got, v, "{v}");
    }

    #[test]
    fn roundtrips() {
        let sctx = Context::new();
        let u = sctx.must_lookup_type_union(&[Type::INT64, Type::STRING]);
        let rec = sctx
            .lookup_type_record(vec![Field::new("x", Type::INT32)])
            .unwrap();
        let Type::Named(point) = sctx.lookup_type_named("Point", &rec).unwrap() else {
            unreachable!()
        };
        let enm = sctx.lookup_type_enum(vec!["a".to_string(), "b".to_string()]);
        for v in [
            Value::Uint8(255),
            Value::Int16(-300),
            Value::Int64(i64::MIN),
            Value::Float16(1.5),
            Value::Float32(-2.25),
            Value::Float64(3.0e100),
            Value::Bool(true),
            Value::Bytes(vec![]),
            Value::String("héllo".into()),
            Value::Ip("10.0.0.1".parse().unwrap()),
            Value::Ip("::1".parse().unwrap()),
            Value::Net("10.1.0.0".parse().unwrap(), 16),
            Value::Uuid([7; 16]),
            Value::Type(u.clone()),
            Value::Null,
            Value::record([
                ("a", Value::Int64(1)),
                ("b", Value::Array(Type::NONE, vec![])),
            ]),
            Value::Array(
                u.clone(),
                vec![Value::Union(u.clone(), Box::new(Value::String("x".into())))],
            ),
            Value::Set(Type::INT64, vec![Value::Int64(1), Value::Int64(2)]),
            Value::Map(
                Type::STRING,
                Type::INT64,
                vec![(Value::String("k".into()), Value::Int64(1))],
            ),
            Value::Enum(enm, 1),
            Value::Error(Box::new(Value::String("oops".into()))),
            Value::Named(
                point.clone(),
                Box::new(Value::record([("x", Value::Int32(7))])),
            ),
            Value::Option(Type::INT64, Some(Box::new(Value::Int64(5)))),
            Value::Option(Type::INT64, None),
            Value::Super(Type::ALL, Box::new(Value::Int64(3)), Type::INT64),
            Value::Super(
                u.clone(),
                Box::new(Value::Union(u.clone(), Box::new(Value::Int64(1)))),
                Type::INT64,
            ),
        ] {
            roundtrip(&sctx, v);
        }
    }

    /// A map whose defused keys can't be encoded (to sort them) is an
    /// error, not a map without its entries.
    #[test]
    fn defusing_a_map_of_bad_keys_is_an_error() {
        let sctx = Context::new();
        let k = sctx.lookup_type_super(&Type::NET).unwrap();
        let key = |prefix| {
            let net = Value::Net(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 0)), prefix);
            Value::Super(Type::NET, Box::new(net), Type::NET)
        };
        let m = Value::Map(
            k,
            Type::INT64,
            vec![(key(40), Value::Int64(1)), (key(8), Value::Int64(2))],
        );
        let err = m.defuse(&sctx).unwrap_err();
        assert!(
            err.to_string().contains("bad network prefix length 40"),
            "{err}"
        );
        // Formatting shows the entries.
        assert_eq!(
            crate::sup::format_value(&m),
            "map{10.0.0.0/40:1,10.0.0.0/8:2}"
        );
    }

    /// A ref value is a value only of its own ref type, not of a ref type
    /// with another table or key type.
    #[test]
    fn ref_values_have_their_own_types() {
        let sctx = Context::new();
        let (a, b) = ([1; 16], [2; 16]);
        let t = sctx.lookup_type_ref(&a, &Type::INT64);
        let v = match &t {
            Type::Ref(r) => Value::Ref(r.clone(), Box::new(Value::Int64(1))),
            _ => unreachable!(),
        };
        assert!(v.has_type(&t));
        assert!(!v.has_type(&sctx.lookup_type_ref(&b, &Type::INT64)));
        assert!(!v.has_type(&sctx.lookup_type_ref(&a, &Type::STRING)));
        assert!(!v.has_type(&Type::INT64));
    }

    /// An empty container of values of super types defuses to one of
    /// none, as in Go, not one of the fused type.
    #[test]
    fn defusing_empty_containers() {
        let sctx = Context::new();
        for (text, want) in [
            ("{a:[]::[super(int64|null)]}", "{a:[none]}"),
            ("{a:set[]::set[super(int64|null)]}", "{a:set[none]}"),
            (
                "{a:map{}::map{string:super(int64|null)}}",
                "{a:map{string:none}}",
            ),
            (
                "{a:map{}::map{super(int64|null):[string]}}",
                "{a:map{none:[string]}}",
            ),
            (
                "{a:map{}::map{{x:string}:{y:super(int64|null)}}}",
                "{a:map{{x:string}:none}}",
            ),
        ] {
            let v = crate::sup::parse_value(&sctx, text).unwrap();
            let t = v.defuse(&sctx).unwrap().typ(&sctx);
            assert_eq!(crate::sup::format_type(&t), want, "{text}");
        }
    }

    /// Go decodes an empty IP body as its zero netip.Addr, which it
    /// formats as `invalid IP`; Rust rejects it.
    #[test]
    fn empty_ip_is_an_error() {
        let sctx = Context::new();
        for body in [&[][..], &[1, 2, 3]] {
            let err = Value::decode(&sctx, &Type::IP, body).unwrap_err();
            assert_eq!(err.to_string(), "malformed BSUP: bad ip body");
        }
        // Nor is an empty address a network's.
        assert!(Value::decode(&sctx, &Type::NET, &[]).is_err());
        assert!(Value::decode(&sctx, &Type::NET, &[24]).is_err());
    }

    #[test]
    fn set_normalized() {
        let v = Value::Set(
            Type::INT64,
            vec![Value::Int64(2), Value::Int64(1), Value::Int64(2)],
        );
        let mut body = Vec::new();
        v.encode_body(&mut body).unwrap();
        let sctx = Context::new();
        assert_eq!(
            Value::decode(&sctx, &v.typ(&sctx), &body).unwrap(),
            Value::Set(Type::INT64, vec![Value::Int64(1), Value::Int64(2)])
        );
    }

    #[test]
    fn float16() {
        for v in [
            0.0f32,
            1.0,
            -2.5,
            65504.0,
            0.000061035156,
            5.9604645e-8,
            f32::INFINITY,
        ] {
            assert_eq!(f16_to_f32(f32_to_f16(v)), v);
        }
        assert!(f16_to_f32(f32_to_f16(f32::NAN)).is_nan());
    }

    #[test]
    fn display() {
        let v = Value::record([
            ("a", Value::Int64(1)),
            ("b", Value::Float64(2.0)),
            ("c", Value::Int32(3)),
            ("d d", Value::String("x\"y".into())),
        ]);
        assert_eq!(v.to_string(), r#"{a:1,b:2.,c:3::int32,"d d":"x\"y"}"#);
    }
}

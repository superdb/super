//! The super-structured type system.
//!
//! Go source: `type.go`, `complex.go`, and `primitive.go` in the root
//! package.  The types are interned by a [`Context`](crate::Context) (`context.rs`).

use std::cmp::Ordering;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock, RwLock};

use crate::error::{Error, Result};
use crate::identity::Identity;

/// A primitive type, whose discriminant is its BSUP type ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
#[allow(missing_docs)]
pub enum Primitive {
    Uint8 = 0,
    Uint16 = 1,
    Uint32 = 2,
    Uint64 = 3,
    Uint128 = 4,
    Int8 = 5,
    Int16 = 6,
    Int32 = 7,
    Int64 = 8,
    Int128 = 9,
    Duration = 10,
    Timestamp0 = 11,
    Timestamp3 = 12,
    Timestamp6 = 13,
    Timestamp = 14,
    TimestampNtz0 = 15,
    TimestampNtz3 = 16,
    TimestampNtz6 = 17,
    TimestampNtz = 18,
    Date = 19,
    Time0 = 20,
    Time3 = 21,
    Time6 = 22,
    Time = 23,
    Float16 = 24,
    Float32 = 25,
    Float64 = 26,
    Bool = 27,
    Bytes = 28,
    String = 29,
    Ip = 30,
    Net = 31,
    Interval = 32,
    Uuid = 33,
    Geometry = 34,
    Geography = 35,
    Type = 36,
    Null = 37,
    Missing = 38,
    None = 39,
    All = 40,
    Any = 41,
}

/// The lowest type ID of a complex type in a typedefs table.
pub const FIRST_COMPLEX_ID: u32 = 48;

const PRIMITIVES: [Primitive; 42] = {
    use Primitive::*;
    [
        Uint8,
        Uint16,
        Uint32,
        Uint64,
        Uint128,
        Int8,
        Int16,
        Int32,
        Int64,
        Int128,
        Duration,
        Timestamp0,
        Timestamp3,
        Timestamp6,
        Timestamp,
        TimestampNtz0,
        TimestampNtz3,
        TimestampNtz6,
        TimestampNtz,
        Date,
        Time0,
        Time3,
        Time6,
        Time,
        Float16,
        Float32,
        Float64,
        Bool,
        Bytes,
        String,
        Ip,
        Net,
        Interval,
        Uuid,
        Geometry,
        Geography,
        Type,
        Null,
        Missing,
        None,
        All,
        Any,
    ]
};

impl Primitive {
    /// Returns the primitive type with BSUP type ID `id`.
    pub fn from_id(id: u32) -> Option<Primitive> {
        PRIMITIVES.get(id as usize).copied()
    }

    /// Returns the BSUP type ID of the type.
    pub fn id(self) -> u32 {
        self as u32
    }

    /// Returns the SUP name of the type.
    pub fn name(self) -> &'static str {
        use Primitive::*;
        match self {
            Uint8 => "uint8",
            Uint16 => "uint16",
            Uint32 => "uint32",
            Uint64 => "uint64",
            Uint128 => "uint128",
            Int8 => "int8",
            Int16 => "int16",
            Int32 => "int32",
            Int64 => "int64",
            Int128 => "int128",
            Duration => "duration",
            Timestamp0 => "timestamp(0)",
            Timestamp3 => "timestamp(3)",
            Timestamp6 => "timestamp(6)",
            Timestamp => "timestamp",
            TimestampNtz0 => "timestamp_ntz(0)",
            TimestampNtz3 => "timestamp_ntz(3)",
            TimestampNtz6 => "timestamp_ntz(6)",
            TimestampNtz => "timestamp_ntz",
            Date => "date",
            Time0 => "time(0)",
            Time3 => "time(3)",
            Time6 => "time(6)",
            Time => "time",
            Float16 => "float16",
            Float32 => "float32",
            Float64 => "float64",
            Bool => "bool",
            Bytes => "bytes",
            String => "string",
            Ip => "ip",
            Net => "net",
            Interval => "interval",
            Uuid => "uuid",
            Geometry => "geometry",
            Geography => "geography",
            Type => "type",
            Null => "null",
            Missing => "missing",
            None => "none",
            All => "all",
            Any => "any",
        }
    }

    /// Returns the primitive type whose SUP name is `name`.
    pub fn from_name(name: &str) -> Option<Primitive> {
        PRIMITIVES.iter().copied().find(|p| p.name() == name)
    }

    /// Returns true if values of the type have a defined body (i.e., the
    /// type isn't reserved by the BSUP specification).
    pub fn has_body(self) -> bool {
        use Primitive::*;
        !matches!(
            self,
            Uint128
                | Int128
                | Timestamp0
                | Timestamp3
                | Timestamp6
                | TimestampNtz0
                | TimestampNtz3
                | TimestampNtz6
                | TimestampNtz
                | Date
                | Time0
                | Time3
                | Time6
                | Time
                | Interval
                | Geometry
                | Geography
                | Any
        )
    }
}

/// A field of a record type.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Field {
    /// The name of the field.
    pub name: String,
    /// The type of the field.
    pub ty: Type,
}

impl Field {
    /// Returns a field with `name` and type `ty`.
    pub fn new(name: impl Into<String>, ty: Type) -> Field {
        Field {
            name: name.into(),
            ty,
        }
    }
}

/// A complex type interned by a [`Context`](crate::Context): its type ID in the context and
/// its parts (`T`), which it dereferences to.
///
/// Go has a struct for each kind of complex type (`TypeRecord`,
/// `TypeArray`, ...); here they share this one, and the aliases
/// [`TypeRecord`], [`TypeWrapped`], ... name them.  The context returns one
/// `Arc` for each distinct type, so types of one context are equal if and
/// only if they have the same ID (Go compares their pointers).
pub struct Interned<T: TypeParts> {
    id: u32,
    ctx: u64,
    hash: u64,
    body: T,
    /// Properties of the type that take a walk of it to find out (see
    /// [`Flag`]), two bits each: 0 if it isn't known yet, 1 if the type
    /// doesn't have it, and 2 if it does.
    flags: std::sync::atomic::AtomicU8,
}

/// A property of a type cached in its [`Interned`], found out once so
/// that asking it at each level of a deep type takes linear time.
#[derive(Clone, Copy)]
pub(crate) enum Flag {
    /// It has a super type outside the body of a named type.
    HasSuper = 0,
    /// Go's `Implied` (in the SUP formatter).
    Implied = 2,
    /// Go's `isShortType` (in the SUP formatter).
    Short = 4,
}

/// The parts of a complex type (the `T` of [`Interned`]): its fields, its
/// element type, and so on.  (Sealed: only the crate's types have parts.)
pub trait TypeParts: sealed::Sealed {
    /// Moves the types among the parts into `out`.
    #[doc(hidden)]
    fn take_types(&mut self, out: &mut Vec<Type>);
}

mod sealed {
    pub trait Sealed {}
}

macro_rules! type_parts {
    ($t:ty, |$s:ident, $out:ident| $body:expr) => {
        impl sealed::Sealed for $t {}
        impl TypeParts for $t {
            fn take_types(&mut self, $out: &mut Vec<Type>) {
                let $s = self;
                $body
            }
        }
    };
}

type_parts!(Type, |s, out| out.push(std::mem::replace(s, Type::NULL)));
type_parts!(Vec<Field>, |s, out| out.extend(
    s.iter_mut()
        .map(|f| std::mem::replace(&mut f.ty, Type::NULL))
));
type_parts!((Type, Type), |s, out| {
    out.push(std::mem::replace(&mut s.0, Type::NULL));
    out.push(std::mem::replace(&mut s.1, Type::NULL));
});
type_parts!(Vec<Type>, |s, out| out.append(s));
type_parts!(([u8; 16], Type), |s, out| out
    .push(std::mem::replace(&mut s.1, Type::NULL)));
type_parts!(Vec<String>, |_s, _out| ());
type_parts!((u32, u32), |_s, _out| ());

/// A type's parts are dropped iteratively, so a deeply nested type doesn't
/// overflow the stack as the derived drop would.
impl<T: TypeParts> Drop for Interned<T> {
    fn drop(&mut self) {
        let mut out = Vec::new();
        self.body.take_types(&mut out);
        drop_types(out);
    }
}

impl Drop for NamedType {
    fn drop(&mut self) {
        if let Some(t) = self.inner.take() {
            drop_types(vec![t]);
        }
    }
}

/// Drops `types` and, without recursing, the parts of those that are
/// dropped (the types no one else holds).
fn drop_types(mut types: Vec<Type>) {
    while let Some(mut t) = types.pop() {
        match &mut t {
            Type::Primitive(_) => {}
            Type::Record(a) => take_unique(a, &mut types),
            Type::Array(a) | Type::Set(a) | Type::Error(a) | Type::Super(a) | Type::Option(a) => {
                take_unique(a, &mut types)
            }
            Type::Map(a) => take_unique(a, &mut types),
            Type::Union(a) => take_unique(a, &mut types),
            Type::Enum(a) => take_unique(a, &mut types),
            Type::Ref(a) => take_unique(a, &mut types),
            Type::Decimal(a) => take_unique(a, &mut types),
            Type::Named(n) => {
                if let Some(n) = Arc::get_mut(n) {
                    if let Some(inner) = n.inner.take() {
                        types.push(inner);
                    }
                }
            }
        }
    }
}

/// Moves the parts of the type `a` into `out` if `a` is its only holder.
fn take_unique<T: TypeParts>(a: &mut Arc<Interned<T>>, out: &mut Vec<Type>) {
    if let Some(i) = Arc::get_mut(a) {
        i.body.take_types(out);
    }
}

impl<T: TypeParts> Interned<T> {
    pub(crate) fn new(id: u32, ctx: u64, hash: u64, body: T) -> Arc<Interned<T>> {
        Arc::new(Interned {
            id,
            ctx,
            hash,
            body,
            flags: std::sync::atomic::AtomicU8::new(0),
        })
    }

    /// Returns whether the type has the property `flag`, finding out with
    /// `f` the first time.
    pub(crate) fn flag(&self, flag: Flag, f: impl FnOnce(&T) -> bool) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        let shift = flag as u8;
        match (self.flags.load(Relaxed) >> shift) & 3 {
            1 => false,
            2 => true,
            _ => {
                let b = f(&self.body);
                self.flags
                    .fetch_or((if b { 2 } else { 1 }) << shift, Relaxed);
                b
            }
        }
    }

    /// Returns the type ID of the type in its context.
    pub fn id(&self) -> u32 {
        self.id
    }
}

impl<T: TypeParts> std::ops::Deref for Interned<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.body
    }
}

impl PartialEq<Type> for Interned<Type> {
    fn eq(&self, other: &Type) -> bool {
        self.body == *other
    }
}

impl PartialEq<Interned<Type>> for Type {
    fn eq(&self, other: &Interned<Type>) -> bool {
        *self == other.body
    }
}

impl<T: TypeParts + fmt::Debug> fmt::Debug for Interned<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.body.fmt(f)
    }
}

/// Go's `TypeRecord`: the fields of a record type.
pub type TypeRecord = Interned<Vec<Field>>;
/// Go's `TypeArray`, `TypeSet`, `TypeError`, `TypeSuper`, and `TypeOption`:
/// the inner type of a type that wraps one type.
pub type TypeWrapped = Interned<Type>;
/// Go's `TypeMap`: the key and value types of a map type.
pub type TypeMap = Interned<(Type, Type)>;
/// Go's `TypeUnion`: the member types of a union type, in tag order.
pub type TypeUnion = Interned<Vec<Type>>;
/// Go's `TypeEnum`: the symbols of an enum type.
pub type TypeEnum = Interned<Vec<String>>;
/// Go's `TypeDecimal`: the precision and scale of a decimal type.
pub type TypeDecimal = Interned<(u32, u32)>;

/// Go's `TypeRef`: the table ID (a UUID) and the key type of a ref type.
pub type TypeRef = Interned<([u8; 16], Type)>;

impl PartialEq for TypeRef {
    fn eq(&self, other: &TypeRef) -> bool {
        self.body == other.body
    }
}

/// Go's `TypeNamed`: a named type, which binds a name to a type in a
/// [`Context`](crate::Context).  The type may refer to the named type (i.e., it may be
/// recursive), which is why it's bound after the named type is declared.
pub struct NamedType {
    id: u32,
    ctx: u64,
    name: String,
    inner: OnceLock<Type>,
    /// Set when the type is bound to a type that isn't named, or to a
    /// named type that's set too, so that a chain of named types needn't
    /// be followed to its end to see that it ends in a type that isn't
    /// named (see `named_cycle` in `context.rs`).
    grounded: OnceLock<()>,
    /// The hash of the type's scope, name and definition, which a global
    /// type gets when it's first needed.
    identity: OnceLock<Identity>,
    /// The types of the cycle the type is in, if any, which is set with
    /// the identity.
    cycle: OnceLock<Arc<[Arc<NamedType>]>>,
    /// The scope and labels of a type that isn't global.
    scoped: Option<Box<Scoped>>,
}

/// Set once a type has a label.
static LABELS: AtomicBool = AtomicBool::new(false);

/// Whether any type has had a label since the process started.  A writer of
/// type values, which have no labels, has nothing more to do until then.
pub fn labels_exist() -> bool {
    LABELS.load(AtomicOrdering::Relaxed)
}

struct Scoped {
    scope: Arc<str>,
    /// The labels of this version of the type, in order.  Data can name a
    /// version by a label, and different data may label it differently, or
    /// give other versions its labels, so labels are never part of what a
    /// type is.
    labels: RwLock<Vec<u32>>,
}

impl NamedType {
    pub(crate) fn declare(id: u32, ctx: u64, name: String) -> Arc<NamedType> {
        Arc::new(NamedType {
            id,
            ctx,
            name,
            inner: OnceLock::new(),
            grounded: OnceLock::new(),
            identity: OnceLock::new(),
            cycle: OnceLock::new(),
            scoped: None,
        })
    }

    pub(crate) fn declare_scoped(
        id: u32,
        ctx: u64,
        scope: Arc<str>,
        name: String,
        identity: Identity,
    ) -> Arc<NamedType> {
        Arc::new(NamedType {
            id,
            ctx,
            name,
            inner: OnceLock::new(),
            grounded: OnceLock::new(),
            identity: OnceLock::from(identity),
            cycle: OnceLock::new(),
            scoped: Some(Box::new(Scoped {
                scope,
                labels: RwLock::default(),
            })),
        })
    }

    /// The serial number of the type's context.
    pub(crate) fn ctx(&self) -> u64 {
        self.ctx
    }

    /// Returns the scope of the type, which is empty for a global type.
    pub fn scope(&self) -> &str {
        self.scoped.as_ref().map_or("", |s| &s.scope)
    }

    /// Returns the labels of the type that are known, in order.
    pub fn labels(&self) -> Vec<u32> {
        match &self.scoped {
            Some(s) => s.labels.read().unwrap_or_else(|e| e.into_inner()).clone(),
            None => Vec::new(),
        }
    }

    /// Adds `label` and returns true if the type didn't have it.
    pub(crate) fn add_label(&self, label: u32) -> bool {
        let Some(s) = &self.scoped else {
            return false;
        };
        let mut labels = s.labels.write().unwrap_or_else(|e| e.into_inner());
        match labels.binary_search(&label) {
            Ok(_) => false,
            Err(i) => {
                labels.insert(i, label);
                LABELS.store(true, AtomicOrdering::Relaxed);
                true
            }
        }
    }

    /// The type's identity, or `None` if it's a global type whose identity
    /// hasn't been needed.
    pub(crate) fn identity(&self) -> Option<&Identity> {
        self.identity.get()
    }

    pub(crate) fn set_identity(&self, identity: Identity) {
        let _ = self.identity.set(identity);
    }

    /// The types of the cycle the type is in, or none if it isn't in one.
    /// The type must have an identity.
    pub(crate) fn cycle(&self) -> &[Arc<NamedType>] {
        self.cycle.get().map_or(&[], |c| c)
    }

    pub(crate) fn set_cycle(&self, cycle: Arc<[Arc<NamedType>]>) {
        let _ = self.cycle.set(cycle);
    }

    /// Returns the name of the type.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the type ID of the named type itself (Go's `NamedID` and
    /// `TypeID`), as opposed to that of its underlying type.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Returns the underlying type.
    ///
    /// # Panics
    ///
    /// Panics if the named type was declared but isn't bound yet, which
    /// happens only while its context is binding it.
    pub fn inner(&self) -> &Type {
        self.inner.get().expect("named type is not bound")
    }

    /// Returns the underlying type, or `None` if it isn't bound yet.
    pub fn try_inner(&self) -> Option<&Type> {
        self.inner.get()
    }

    /// Binds the named type to `inner`.
    pub(crate) fn bind(&self, inner: Type) {
        let grounded = match &inner {
            Type::Named(n) => n.is_grounded(),
            _ => true,
        };
        if grounded {
            let _ = self.grounded.set(());
        }
        let _ = self.inner.set(inner);
    }

    /// True if the type is bound to a chain of named types that ends in a
    /// type that isn't named (though it may be false for one that does).
    pub(crate) fn is_grounded(&self) -> bool {
        self.grounded.get().is_some()
    }

    /// Go's `TypeNamed.Wait`, which waits until the named type is bound.
    /// A thread declares and binds named types while it holds its
    /// context's binder (see [`Context`](crate::Context)), and so does a
    /// thread that looks one up to compare its binding, so an unbound named
    /// type it finds is one it declared itself and hasn't bound: e.g., for
    /// a type value that defines a name again inside its own definition.
    /// That's an error.  (Go doesn't wait in that case and returns an
    /// unbound type or fails.)
    pub(crate) fn wait(&self) -> crate::Result<()> {
        match self.inner.get() {
            Some(_) => Ok(()),
            None => Err(crate::Error::malformed(format!(
                "named type {:?} is used in its own definition",
                self.name
            ))),
        }
    }
}

impl PartialEq for NamedType {
    fn eq(&self, other: &NamedType) -> bool {
        if self.ctx == other.ctx {
            return self.id == other.id;
        }
        if self.scoped.is_some() || other.scoped.is_some() {
            return (self.scope(), &self.name, self.identity())
                == (other.scope(), &other.name, other.identity());
        }
        self.name == other.name
            && crate::typevalue::encode_named(self).ok()
                == crate::typevalue::encode_named(other).ok()
    }
}

/// Formats the type for an error, e.g., `acme.com/billing.User@2`, or
/// `acme.com/billing.User@h9c1e4b` if the type has no label.  A global type
/// is just its name.
impl fmt::Display for NamedType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&crate::identity::family_name(self.scope(), &self.name))?;
        if self.scoped.is_none() {
            return Ok(());
        }
        match (self.labels().first(), self.identity()) {
            (Some(label), _) => write!(f, "@{label}"),
            (None, Some(id)) => write!(f, "@h{}", &crate::identity::hex(id)[..6]),
            (None, None) => Ok(()),
        }
    }
}

impl fmt::Debug for NamedType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Named({:?})", self.name)
    }
}

/// A super-structured type.
///
/// A complex type (any but a primitive type) is created by a [`Context`](crate::Context),
/// which interns it, so a context has one type for each distinct type and
/// gives each its type ID as Go's `super.Context` does.  Types of one
/// context are equal if and only if they have the same ID.  Types of two
/// contexts are equal if their type values are (Go's types from two
/// contexts are never equal; see `port/DIVERGENCES.md`).  Cloning a type
/// is cheap.
#[derive(Clone)]
pub enum Type {
    /// A primitive type.
    Primitive(Primitive),
    /// A record type: an ordered list of fields with unique names.
    Record(Arc<TypeRecord>),
    /// An array type with its element type.
    Array(Arc<TypeWrapped>),
    /// A set type with its element type.
    Set(Arc<TypeWrapped>),
    /// A map type with its key type and value type.
    Map(Arc<TypeMap>),
    /// A union type with its member types in canonical order (see
    /// [`compare_types`]).
    Union(Arc<TypeUnion>),
    /// An enum type with its symbols.
    Enum(Arc<TypeEnum>),
    /// An error type with the type of its values.
    Error(Arc<TypeWrapped>),
    /// A named type.
    Named(Arc<NamedType>),
    /// A ref type: the type of a reference to a row of a table, which is
    /// the value of the row's primary key.  Like a named type, it acts as
    /// its key type (its kind and ID are those of its key type), but it
    /// has a type ID of its own.
    Ref(Arc<TypeRef>),
    /// A super type with its fused type.
    Super(Arc<TypeWrapped>),
    /// An option type with the type of its values when they're present.
    Option(Arc<TypeWrapped>),
    /// A decimal type with its precision and scale.  (Decimal values are
    /// reserved and not yet defined.)
    Decimal(Arc<TypeDecimal>),
}

/// The kind of a type, which orders types in canonical order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[allow(missing_docs)]
pub enum Kind {
    Primitive,
    Record,
    Array,
    Set,
    Map,
    Union,
    Enum,
    Error,
    Super,
    Option,
    Decimal,
}

#[allow(missing_docs)]
impl Type {
    pub const UINT8: Type = Type::Primitive(Primitive::Uint8);
    pub const UINT16: Type = Type::Primitive(Primitive::Uint16);
    pub const UINT32: Type = Type::Primitive(Primitive::Uint32);
    pub const UINT64: Type = Type::Primitive(Primitive::Uint64);
    pub const INT8: Type = Type::Primitive(Primitive::Int8);
    pub const INT16: Type = Type::Primitive(Primitive::Int16);
    pub const INT32: Type = Type::Primitive(Primitive::Int32);
    pub const INT64: Type = Type::Primitive(Primitive::Int64);
    pub const DURATION: Type = Type::Primitive(Primitive::Duration);
    pub const TIMESTAMP: Type = Type::Primitive(Primitive::Timestamp);
    pub const FLOAT16: Type = Type::Primitive(Primitive::Float16);
    pub const FLOAT32: Type = Type::Primitive(Primitive::Float32);
    pub const FLOAT64: Type = Type::Primitive(Primitive::Float64);
    pub const BOOL: Type = Type::Primitive(Primitive::Bool);
    pub const BYTES: Type = Type::Primitive(Primitive::Bytes);
    pub const STRING: Type = Type::Primitive(Primitive::String);
    pub const IP: Type = Type::Primitive(Primitive::Ip);
    pub const NET: Type = Type::Primitive(Primitive::Net);
    pub const UUID: Type = Type::Primitive(Primitive::Uuid);
    pub const TYPE: Type = Type::Primitive(Primitive::Type);
    pub const NULL: Type = Type::Primitive(Primitive::Null);
    pub const MISSING: Type = Type::Primitive(Primitive::Missing);
    pub const NONE: Type = Type::Primitive(Primitive::None);
    pub const ALL: Type = Type::Primitive(Primitive::All);
    pub const ANY: Type = Type::Primitive(Primitive::Any);
}

impl Type {
    /// Returns the kind of the type, or the kind of the underlying type of a
    /// named type.
    pub fn kind(&self) -> Kind {
        match self {
            Type::Primitive(_) => Kind::Primitive,
            Type::Record(_) => Kind::Record,
            Type::Array(_) => Kind::Array,
            Type::Set(_) => Kind::Set,
            Type::Map(_) => Kind::Map,
            Type::Union(_) => Kind::Union,
            Type::Enum(_) => Kind::Enum,
            Type::Error(_) => Kind::Error,
            Type::Named(n) => n.inner().kind(),
            Type::Ref(r) => r.1.kind(),
            Type::Super(_) => Kind::Super,
            Type::Option(_) => Kind::Option,
            Type::Decimal(..) => Kind::Decimal,
        }
    }

    /// Go's `TypeID`: the type ID of the type in its context (or its BSUP
    /// ID if it's primitive).  A named type has its own ID.
    pub fn type_id(&self) -> u32 {
        match self {
            Type::Primitive(p) => p.id(),
            Type::Record(t) => t.id,
            Type::Array(t) | Type::Set(t) | Type::Error(t) | Type::Super(t) | Type::Option(t) => {
                t.id
            }
            Type::Map(t) => t.id,
            Type::Union(t) => t.id,
            Type::Enum(t) => t.id,
            Type::Named(t) => t.id,
            Type::Ref(t) => t.id,
            Type::Decimal(t) => t.id,
        }
    }

    /// Go's `Type.ID`: the type ID of the type, which for a named type is
    /// the ID of its underlying type.
    pub fn id(&self) -> u32 {
        match self {
            Type::Named(n) => n.inner().id(),
            Type::Ref(r) => r.1.id(),
            t => t.type_id(),
        }
    }

    /// Returns the serial number of the context of a complex type (see
    /// [`Context::is_local`]).
    pub(crate) fn ctx(&self) -> Option<u64> {
        match self {
            Type::Primitive(_) => None,
            Type::Record(t) => Some(t.ctx),
            Type::Array(t) | Type::Set(t) | Type::Error(t) | Type::Super(t) | Type::Option(t) => {
                Some(t.ctx)
            }
            Type::Map(t) => Some(t.ctx),
            Type::Union(t) => Some(t.ctx),
            Type::Enum(t) => Some(t.ctx),
            Type::Named(t) => Some(t.ctx),
            Type::Ref(t) => Some(t.ctx),
            Type::Decimal(t) => Some(t.ctx),
        }
    }

    /// Returns a hash of the structure of the type, which is the same for
    /// equal types of different contexts.  (A named type's is the hash of
    /// its name, so a recursive type has a finite hash.)
    pub(crate) fn hash_value(&self) -> u64 {
        match self {
            Type::Primitive(p) => hash_parts(|h| {
                h.write_u8(0xff);
                h.write_u32(p.id());
            }),
            Type::Record(t) => t.hash,
            Type::Array(t) | Type::Set(t) | Type::Error(t) | Type::Super(t) | Type::Option(t) => {
                t.hash
            }
            Type::Map(t) => t.hash,
            Type::Union(t) => t.hash,
            Type::Enum(t) => t.hash,
            Type::Named(n) => match &n.scoped {
                None => named_hash(&n.name),
                Some(s) => hash_parts(|h| {
                    h.write_u8(Kind::Decimal as u8 + 3);
                    s.scope.hash(h);
                    n.name.hash(h);
                    n.identity().hash(h);
                }),
            },
            Type::Ref(t) => t.hash,
            Type::Decimal(t) => t.hash,
        }
    }

    /// Returns the underlying type of a named or ref type (following
    /// named and ref types around it) or the type itself (Go's
    /// `TypeUnder`).
    pub fn under(&self) -> &Type {
        let mut t = self;
        loop {
            match t {
                Type::Named(n) => t = n.inner(),
                Type::Ref(r) => t = &r.1,
                t => return t,
            }
        }
    }

    /// Reports whether the type is an option type or a named (or ref) type
    /// whose underlying type is one (Go's `IsOptionType`).  A named type
    /// that isn't bound yet isn't an option type.
    pub fn is_option_type(&self) -> bool {
        let mut t = self;
        loop {
            match t {
                Type::Named(n) => match n.try_inner() {
                    Some(inner) => t = inner,
                    None => return false,
                },
                Type::Ref(r) => t = &r.1,
                Type::Option(_) => return true,
                _ => return false,
            }
        }
    }

    /// Returns the primitive type if the type is primitive.
    pub fn primitive(&self) -> Option<Primitive> {
        match self {
            Type::Primitive(p) => Some(*p),
            _ => None,
        }
    }

    /// Returns the fields of a record type.
    pub fn fields(&self) -> Option<&[Field]> {
        match self {
            Type::Record(fields) => Some(fields),
            _ => None,
        }
    }

    /// Returns true if the type is a named type.
    pub fn is_named(&self) -> bool {
        matches!(self, Type::Named(_))
    }

    /// Returns the tag of `member` in a union type.
    pub fn union_tag(&self, member: &Type) -> Option<usize> {
        match self {
            Type::Union(types) => types.iter().position(|t| t == member),
            _ => None,
        }
    }

    /// Returns true if the type is `super(all)` (Go's `IsSuperAll`).
    /// A named type that isn't bound yet isn't.
    pub fn is_super_all(&self) -> bool {
        let mut t = self;
        loop {
            match t {
                Type::Named(n) => match n.try_inner() {
                    Some(inner) => t = inner,
                    None => return false,
                },
                Type::Ref(r) => t = &r.1,
                t => return matches!(t, Type::Super(t) if **t == Type::ALL),
            }
        }
    }
}

/// Returns the hash that `f` computes.
pub(crate) fn hash_parts(f: impl FnOnce(&mut DefaultHasher)) -> u64 {
    let mut h = DefaultHasher::new();
    f(&mut h);
    h.finish()
}

pub(crate) fn named_hash(name: &str) -> u64 {
    hash_parts(|h| {
        h.write_u8(Kind::Decimal as u8 + 1);
        name.hash(h);
    })
}

/// Go's `CheckTypeName`.
pub(crate) fn check_type_name(name: &str) -> Result<()> {
    if Primitive::from_name(name).is_some() {
        return Err(Error::msg(format!(
            "named type collides with primitive type: {name}"
        )));
    }
    Ok(())
}

/// Flattens, deduplicates, and sorts `types` in canonical order.
pub(crate) fn flatten(types: impl IntoIterator<Item = Type>) -> Vec<Type> {
    let mut out = Vec::new();
    fn add(out: &mut Vec<Type>, t: Type) {
        if let Type::Union(members) = &t {
            for m in members.iter() {
                add(out, m.clone());
            }
        } else {
            out.push(t);
        }
    }
    for t in types {
        add(&mut out, t);
    }
    unique_types(out)
}

/// Go's `UniqueTypes`: sorts `types` in canonical order and removes
/// duplicates.
pub fn unique_types(mut types: Vec<Type>) -> Vec<Type> {
    types.sort_by(compare_types);
    types.dedup();
    types
}

impl PartialEq for Type {
    fn eq(&self, other: &Type) -> bool {
        match (self, other) {
            (Type::Primitive(a), Type::Primitive(b)) => a == b,
            (Type::Primitive(_), _) | (_, Type::Primitive(_)) => false,
            _ => {
                if self.ctx() == other.ctx() {
                    return self.type_id() == other.type_id();
                }
                // Types of different contexts are equal if their type values
                // are, which compares named types by their bindings and
                // terminates for recursive types.
                self.hash_value() == other.hash_value()
                    && crate::typevalue::encode_type_value(self).ok()
                        == crate::typevalue::encode_type_value(other).ok()
            }
        }
    }
}

impl Eq for Type {}

impl Hash for Type {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash_value());
    }
}

/// Go's `CompareTypes`: compares types in the canonical order of SuperDB,
/// which orders the members of a union type: named types first (by scope,
/// name and version), then by kind, then by the type's parts.  It doesn't look inside a named
/// type, so it can order types while a named type isn't bound yet.
pub fn compare_types(a: &Type, b: &Type) -> Ordering {
    crate::stack::grow(|| {
        if a == b {
            return Ordering::Equal;
        }
        match (a, b) {
            (Type::Named(x), Type::Named(y)) => {
                // Go returns -1 for two named types with the same name, which
                // can't happen in one context.  Order them by their type values
                // so the order is total.
                let scopes = x.scope().cmp(y.scope());
                return scopes.then_with(|| x.name.cmp(&y.name)).then_with(|| {
                    if x.scoped.is_some() {
                        return x.identity().cmp(&y.identity());
                    }
                    crate::typevalue::encode_type_value(a)
                        .ok()
                        .cmp(&crate::typevalue::encode_type_value(b).ok())
                });
            }
            (Type::Named(_), _) => return Ordering::Less,
            (_, Type::Named(_)) => return Ordering::Greater,
            // Ref types come next, ordered by table and then key type.
            (Type::Ref(x), Type::Ref(y)) => {
                return x.0.cmp(&y.0).then_with(|| compare_types(&x.1, &y.1));
            }
            (Type::Ref(_), _) => return Ordering::Less,
            (_, Type::Ref(_)) => return Ordering::Greater,
            _ => {}
        }
        let kind = a.kind().cmp(&b.kind());
        if kind != Ordering::Equal {
            return kind;
        }
        match (a, b) {
            (Type::Primitive(x), Type::Primitive(y)) => x.cmp(y),
            (Type::Record(x), Type::Record(y)) => x
                .len()
                .cmp(&y.len())
                .then_with(|| {
                    x.iter()
                        .zip(y.iter())
                        .map(|(f, g)| f.name.cmp(&g.name))
                        .find(|o| o.is_ne())
                        .unwrap_or(Ordering::Equal)
                })
                .then_with(|| {
                    x.iter()
                        .zip(y.iter())
                        .map(|(f, g)| compare_types(&f.ty, &g.ty))
                        .find(|o| o.is_ne())
                        .unwrap_or(Ordering::Equal)
                }),
            (Type::Array(x), Type::Array(y))
            | (Type::Set(x), Type::Set(y))
            | (Type::Error(x), Type::Error(y))
            | (Type::Super(x), Type::Super(y))
            | (Type::Option(x), Type::Option(y)) => compare_types(x, y),
            (Type::Map(x), Type::Map(y)) => {
                compare_types(&x.0, &y.0).then_with(|| compare_types(&x.1, &y.1))
            }
            (Type::Union(x), Type::Union(y)) => x.len().cmp(&y.len()).then_with(|| {
                x.iter()
                    .zip(y.iter())
                    .map(|(s, t)| compare_types(s, t))
                    .find(|o| o.is_ne())
                    .unwrap_or(Ordering::Equal)
            }),
            (Type::Enum(x), Type::Enum(y)) => {
                x.len().cmp(&y.len()).then_with(|| x.iter().cmp(y.iter()))
            }
            (Type::Decimal(x), Type::Decimal(y)) => x.0.cmp(&y.0).then(x.1.cmp(&y.1)),
            _ => Ordering::Equal,
        }
    })
}

/// Formats a type like its SUP syntax but with the first occurrence of each
/// named type formatted as its definition (`name=type`).
impl fmt::Debug for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = String::new();
        format_type(&mut s, self, &mut Some(HashMap::new()));
        f.write_str(&s)
    }
}

/// Formats a type in SUP syntax, where a named type is formatted as its
/// name (see [`Type::declarations`] for its definition).
impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&crate::sup::format_type(self))
    }
}

impl Type {
    /// Returns the SUP type declarations (`type name=type`) of the named
    /// types in the type, in an order in which each declaration follows the
    /// declarations of the named types it refers to.
    pub fn declarations(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        declare(self, &mut seen, &mut out);
        out
    }
}

pub(crate) fn declare(
    t: &Type,
    seen: &mut std::collections::HashSet<String>,
    out: &mut Vec<String>,
) {
    crate::stack::grow(|| match t {
        Type::Primitive(_) | Type::Enum(_) | Type::Decimal(_) => {}
        Type::Record(fields) => fields.iter().for_each(|f| declare(&f.ty, seen, out)),
        Type::Array(x) | Type::Set(x) | Type::Error(x) | Type::Super(x) | Type::Option(x) => {
            declare(x, seen, out)
        }
        Type::Map(kv) => {
            declare(&kv.0, seen, out);
            declare(&kv.1, seen, out);
        }
        Type::Union(types) => types.iter().for_each(|t| declare(t, seen, out)),
        Type::Ref(r) => declare(&r.1, seen, out),
        Type::Named(n) => {
            if seen.insert(n.name.clone()) {
                declare(n.inner(), seen, out);
                let mut s = String::from("type ");
                format_type_name(&mut s, &n.name);
                s.push('=');
                s.push_str(&crate::sup::format_type(n.inner()));
                out.push(s);
            }
        }
    })
}

pub(crate) fn format_type(s: &mut String, t: &Type, defs: &mut Option<HashMap<String, ()>>) {
    crate::stack::grow(|| match t {
        Type::Primitive(p) => s.push_str(p.name()),
        Type::Record(fields) => {
            s.push('{');
            for (i, field) in fields.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                format_field_name(s, &field.name);
                match &field.ty {
                    Type::Option(inner) => {
                        s.push_str("?:");
                        format_type(s, inner, defs);
                    }
                    t => {
                        s.push(':');
                        format_type(s, t, defs);
                    }
                }
            }
            s.push('}');
        }
        Type::Array(t) => {
            s.push('[');
            format_type(s, t, defs);
            s.push(']');
        }
        Type::Set(t) => {
            s.push_str("set[");
            format_type(s, t, defs);
            s.push(']');
        }
        Type::Map(kv) => {
            s.push_str("map{");
            format_type(s, &kv.0, defs);
            s.push(':');
            format_type(s, &kv.1, defs);
            s.push('}');
        }
        Type::Union(types) => {
            for (i, t) in types.iter().enumerate() {
                if i > 0 {
                    s.push('|');
                }
                let paren = matches!(t, Type::Named(_))
                    && defs
                        .as_ref()
                        .is_some_and(|d| !d.contains_key(named_name(t)));
                if paren {
                    s.push('(');
                }
                format_type(s, t, defs);
                if paren {
                    s.push(')');
                }
            }
        }
        Type::Enum(symbols) => {
            s.push_str("enum(");
            for (i, sym) in symbols.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                format_field_name(s, sym);
            }
            s.push(')');
        }
        Type::Error(t) => {
            s.push_str("error(");
            format_type(s, t, defs);
            s.push(')');
        }
        Type::Named(n) => {
            format_type_name(s, &n.name);
            if let Some(d) = defs {
                if d.insert(n.name.clone(), ()).is_none() {
                    s.push('=');
                    match n.inner.get() {
                        Some(inner) => format_type(s, inner, defs),
                        None => s.push('?'),
                    }
                }
            }
        }
        Type::Ref(r) => {
            s.push_str("ref(");
            s.push_str(&format_uuid(&r.0));
            s.push(',');
            format_type(s, &r.1, defs);
            s.push(')');
        }
        Type::Super(t) => {
            s.push_str("super(");
            format_type(s, t, defs);
            s.push(')');
        }
        Type::Option(t) => {
            s.push_str("option(");
            format_type(s, t, defs);
            s.push(')');
        }
        Type::Decimal(d) => s.push_str(&format!("decimal({},{})", d.0, d.1)),
    })
}

/// Formats a UUID in its canonical text form
/// (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`).
pub(crate) fn format_uuid(u: &[u8; 16]) -> String {
    let mut s = String::with_capacity(36);
    for (i, b) in u.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            s.push('-');
        }
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn named_name(t: &Type) -> &str {
    match t {
        Type::Named(n) => &n.name,
        _ => "",
    }
}

pub(crate) fn is_identifier(name: &str) -> bool {
    crate::sup::is_identifier(name)
}

pub(crate) fn format_field_name(s: &mut String, name: &str) {
    if is_identifier(name) {
        s.push_str(name);
    } else {
        crate::value::quote_string(s, name);
    }
}

pub(crate) fn format_type_name(s: &mut String, name: &str) {
    if is_identifier(name) {
        s.push_str(name);
    } else {
        crate::value::quote_string(s, name);
    }
}

/// Returns true if `types` has a type more than once.
// A type's hash and equality depend only on its immutable identity, not
// on the caches inside it.
#[allow(clippy::mutable_key_type)]
pub(crate) fn has_duplicates(types: &[Type]) -> bool {
    let mut seen = std::collections::HashSet::with_capacity(types.len());
    !types.iter().all(|t| seen.insert(t))
}

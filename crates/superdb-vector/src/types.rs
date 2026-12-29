//! The seam between this crate and the `superdb` crate's types.
//!
//! Go's vector package holds `super.Type` pointers interned by a
//! `super.Context` and compares types by identity.  `superdb`'s [`Context`]
//! interns types the same way, and types of one context compare by their
//! IDs.  This module is the only one that looks inside a `superdb::Type`:
//! the rest of the crate takes types apart only through [`view`] and the
//! helpers below.
//!
//! Go source: the parts of the root package (`context.go`, `type.go`,
//! `complex.go`, `primitive.go`) that the vector package uses.

use std::fmt;

pub use superdb::{Context, Field, Primitive, Type, TypeDefs, TypeDefsEncoder, TypeIdMap};

use superdb::NamedType;

/// The lowest type ID of a complex type (Go's `super.IDTypeComplex`).
pub const ID_TYPE_COMPLEX: u32 = 48;

/// Go's `super.OptionSomeTag`.
pub const OPTION_SOME_TAG: u32 = 0;
/// Go's `super.OptionNoneTag`.
pub const OPTION_NONE_TAG: u32 = 1;

/// A view of the structure of a type, which is the only way the rest of this
/// crate takes a type apart.
#[derive(Clone, Copy, Debug)]
pub enum TypeView<'a> {
    /// A primitive type.
    Primitive(Primitive),
    /// A record type and its fields.
    Record(&'a [Field]),
    /// An array type and its element type.
    Array(&'a Type),
    /// A set type and its element type.
    Set(&'a Type),
    /// A map type and its key and value types.
    Map(&'a Type, &'a Type),
    /// A union type and its member types in tag order.
    Union(&'a [Type]),
    /// An enum type and its symbols.
    Enum(&'a [String]),
    /// An error type and the type of its values.
    Error(&'a Type),
    /// A named type and its underlying type.
    Named(&'a NamedType, &'a Type),
    /// A ref type, its table ID and its key type.
    Ref(&'a [u8; 16], &'a Type),
    /// A super type and its fused type.
    Super(&'a Type),
    /// An option type and the type of its values.
    Option(&'a Type),
    /// A decimal type (whose values are reserved).
    Decimal,
}

/// Returns the structure of `t`.
pub fn view(t: &Type) -> TypeView<'_> {
    match t {
        Type::Primitive(p) => TypeView::Primitive(*p),
        Type::Record(fields) => TypeView::Record(fields),
        Type::Array(e) => TypeView::Array(e),
        Type::Set(e) => TypeView::Set(e),
        Type::Map(kv) => TypeView::Map(&kv.0, &kv.1),
        Type::Union(types) => TypeView::Union(types),
        Type::Enum(symbols) => TypeView::Enum(symbols),
        Type::Error(t) => TypeView::Error(t),
        Type::Named(n) => TypeView::Named(n, n.inner()),
        Type::Ref(r) => TypeView::Ref(&r.0, &r.1),
        Type::Super(t) => TypeView::Super(t),
        Type::Option(t) => TypeView::Option(t),
        Type::Decimal(_) => TypeView::Decimal,
    }
}

/// Go's `super.TypeUnder`: `t` with any named and ref types around it
/// removed.
pub fn type_under(t: &Type) -> &Type {
    t.under()
}

/// Go's `super.InnerType`: the element type of an array or set type.
pub fn inner_type(t: &Type) -> Option<&Type> {
    match view(type_under(t)) {
        TypeView::Array(e) | TypeView::Set(e) => Some(e),
        _ => None,
    }
}

/// Go's `TypeUnion.TagOf`: the tag of `member` in union type `union`, or
/// `None` if it isn't a member (or `union` isn't a union type).
pub fn union_tag_of(union: &Type, member: &Type) -> Option<usize> {
    union.union_tag(member)
}

/// The member types of union type `t` in tag order.
///
/// # Panics
///
/// Panics if `t` isn't a union type.
pub fn union_types(t: &Type) -> &[Type] {
    match view(t) {
        TypeView::Union(types) => types,
        _ => panic!("not a union type: {t}"),
    }
}

/// The fields of record type `t`.
///
/// # Panics
///
/// Panics if `t` isn't a record type.
pub fn record_fields(t: &Type) -> &[Field] {
    match view(t) {
        TypeView::Record(fields) => fields,
        _ => panic!("not a record type: {t}"),
    }
}

/// The inner type of option type `t` (Go's `TypeOption.Type`).
///
/// # Panics
///
/// Panics if `t` isn't an option type.
pub fn option_inner(t: &Type) -> &Type {
    match view(t) {
        TypeView::Option(inner) => inner,
        _ => panic!("not an option type: {t}"),
    }
}

/// The fused type of super type `t` (Go's `TypeSuper.Type`).
///
/// # Panics
///
/// Panics if `t` isn't a super type.
pub fn super_inner(t: &Type) -> &Type {
    match view(t) {
        TypeView::Super(inner) => inner,
        _ => panic!("not a super type: {t}"),
    }
}

/// Go's `super.IsUnimplemented`: true if `t` is a reserved primitive type (or
/// a decimal type) whose values aren't implemented yet.
pub fn is_unimplemented(t: &Type) -> bool {
    match view(type_under(t)) {
        TypeView::Primitive(p) => !p.has_body() && p != Primitive::Any,
        TypeView::Decimal => true,
        _ => false,
    }
}

/// Returns the SUP text of `t` (Go's `sup.FormatType`).
pub fn format_type(t: &Type) -> String {
    t.to_string()
}

/// Decodes the body of a value of type `t` into a `superdb` value.  The
/// types of any type values in it are in a context of their own.  It fails
/// if `body` isn't a valid body of `t`, or if the value is nested more
/// deeply than `superdb` decodes (see [`superdb::MAX_DEPTH`]).
pub fn decode_value(t: &Type, body: &[u8]) -> superdb::Result<superdb::Value> {
    superdb::Value::decode(&Context::new(), t, body)
}

/// Returns the body of `v`.
///
/// # Panics
///
/// Panics if `v` can't be encoded (e.g., a union value whose type isn't a
/// member of its union type).
pub fn encode_value(v: &superdb::Value) -> Vec<u8> {
    let mut b = Vec::new();
    v.encode_body(&mut b)
        .unwrap_or_else(|err| panic!("can't encode value {v}: {err}"));
    b
}

/// Go's `super.DuplicateFieldError`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DuplicateFieldError {
    /// The name (or dotted path) of the duplicate field.
    pub name: String,
}

impl fmt::Display for DuplicateFieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "duplicate field: {:?}", self.name)
    }
}

impl std::error::Error for DuplicateFieldError {}

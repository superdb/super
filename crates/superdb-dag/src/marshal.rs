//! Marshaling DAG values to super-structured values as Go does.
//!
//! Go: `marshal.go` in the root package (`Marshaler.encodeValue` and
//! `Marshaler.lookupType`), as `super compile -dag` uses it, i.e., without
//! a decorator or bindings, so no named types.
//!
//! This is the adapter that PORT.md anticipated.  `superdb`'s serde
//! serializer infers a value's type from the value (an empty `Vec` is an
//! array of `none` and `None` is `none`) and `superdb::to_value` adds named
//! types, while Go types a value by reflection on its Go type:
//!
//! * An empty (or nil) slice is an empty array of the slice's static element
//!   type, where an interface (e.g., `Expr`) is `null`.  So `[]Expr{}` is
//!   `[]::[null]` and `[]*FuncDef{}` is `[]::[{kind:string,...,expr:null}]`.
//! * A nil interface, pointer, or map is `null`.
//! * A slice whose elements have different types is an array of the union
//!   of those types, in canonical order, with each element a union value.
//! * A struct is a record with every field (`omitempty` is ignored).
//!
//! [`Marshal`] reproduces these rules for the Rust DAG types, so a DAG read
//! from Go's BSUP marshals to the value Go wrote.

use std::collections::BTreeMap;

use superdb::{Type, Value, compare_types};

/// A Rust type that marshals to a super-structured value as the Go type it
/// ports does under Go's `super.Marshal`.
pub trait Marshal {
    /// Returns the type Go gives this Go type without a value (Go's
    /// `Marshaler.lookupType`), which types the elements of an empty array.
    /// An interface's type is `null`.
    fn static_type() -> Type;

    /// Returns the value Go's `Marshaler.encodeValue` produces.
    fn marshal(&self) -> Value;
}

impl Marshal for String {
    fn static_type() -> Type {
        Type::STRING
    }
    fn marshal(&self) -> Value {
        Value::String(self.clone())
    }
}

impl Marshal for bool {
    fn static_type() -> Type {
        Type::BOOL
    }
    fn marshal(&self) -> Value {
        Value::Bool(*self)
    }
}

/// Go's `int`, which marshals as `int64`.
impl Marshal for i64 {
    fn static_type() -> Type {
        Type::INT64
    }
    fn marshal(&self) -> Value {
        Value::Int64(*self)
    }
}

/// A Go pointer: nil is `null` and otherwise it's the value it points to.
/// (A Go interface is an enum here, whose static type is `null`, so an
/// `Option` of one has static type `null` too.)
impl<T: Marshal> Marshal for Option<T> {
    fn static_type() -> Type {
        T::static_type()
    }
    fn marshal(&self) -> Value {
        match self {
            None => Value::Null,
            Some(v) => v.marshal(),
        }
    }
}

impl<T: Marshal> Marshal for Box<T> {
    fn static_type() -> Type {
        T::static_type()
    }
    fn marshal(&self) -> Value {
        (**self).marshal()
    }
}

/// A Go slice (other than `[]byte`).  Go: `Marshaler.encodeArray`.
impl<T: Marshal> Marshal for Vec<T> {
    fn static_type() -> Type {
        Type::array(T::static_type())
    }
    fn marshal(&self) -> Value {
        if self.is_empty() {
            return Value::Array(T::static_type(), Vec::new());
        }
        let vals: Vec<Value> = self.iter().map(Marshal::marshal).collect();
        let types: Vec<Type> = vals.iter().map(Value::typ).collect();
        let unique = unique_types(types.clone());
        if unique.len() == 1 {
            return Value::Array(unique.into_iter().next().unwrap(), vals);
        }
        // Go's Context.LookupTypeUnion keeps the members as given (sorted,
        // not flattened), so build the union type directly.
        let union = Type::Union(unique.into());
        let vals = vals
            .into_iter()
            .map(|v| Value::Union(union.clone(), Box::new(v)))
            .collect();
        Value::Array(union, vals)
    }
}

/// A Go map.  Go: `Marshaler.encodeMap`, whose entries `NormalizeMap` sorts
/// by the bytes of each key's encoding, tag included.  The tag is the body's
/// length, so shorter string keys come first: `a`, `zz`, `mmm`, not the
/// lexical order of a `BTreeMap`.  Go fails on a map whose keys or values
/// have different types, which the DAG's maps can't have.
impl<K: Marshal, V: Marshal> Marshal for BTreeMap<K, V> {
    fn static_type() -> Type {
        Type::map(K::static_type(), V::static_type())
    }
    fn marshal(&self) -> Value {
        let mut entries: Vec<(Value, Value)> = self
            .iter()
            .map(|(k, v)| (k.marshal(), v.marshal()))
            .collect();
        entries.sort_by_cached_key(|(k, _)| tag_and_body(k));
        let (kt, vt) = match entries.first() {
            Some((k, v)) => (k.typ(), v.typ()),
            None => (K::static_type(), V::static_type()),
        };
        Value::Map(kt, vt, entries)
    }
}

/// Returns a value's encoding as scode's `NextTagAndBody` gives it: the
/// body's length as a uvarint tag, then the body.  Go: `scode.Append`.
fn tag_and_body(v: &Value) -> Vec<u8> {
    let mut body = Vec::new();
    v.encode_body(&mut body)
        .expect("a map key of the DAG encodes");
    let mut out = Vec::with_capacity(body.len() + 2);
    let mut n = body.len() as u64;
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
    out.extend_from_slice(&body);
    out
}

/// Go's `UniqueTypes`: sorts types in canonical order and removes
/// duplicates.
fn unique_types(mut types: Vec<Type>) -> Vec<Type> {
    types.sort_by(compare_types);
    types.dedup();
    types
}

/// Returns a record type from `(name, type)` pairs, which are unique.
pub(crate) fn record_type(fields: Vec<(&str, Type)>) -> Type {
    Type::record(
        fields
            .into_iter()
            .map(|(n, t)| superdb::Field::new(n, t))
            .collect(),
    )
    .expect("Go struct fields have unique names")
}

/// Declares a struct ported from a Go struct and implements [`Marshal`] for
/// it as Go marshals the Go struct: a record of all its fields, in order,
/// named by their JSON tags.
///
/// A Go struct with a `Kind string` field tagged `unpack:""` (one that
/// `unpack.go` registers) is declared with `[kind]` after its name.  The
/// Rust struct omits the field, since Go always sets it to the struct's
/// name, and [`Marshal`] writes it first, as `kind: "Name"`.  The enums for
/// Go's interfaces (see [`go_interface`]) use it as their serde tag.
macro_rules! go_struct {
    (@kind $name:ident) => { None };
    (@kind $name:ident kind) => { Some(stringify!($name)) };
    // A struct's fields must all be known, so a Go field the struct lacks
    // fails the read.
    (@def [] $(#[$meta:meta])* $name:ident {
        $( $(#[$fmeta:meta])* pub $field:ident : $ty:ty => $go:literal ),*
    }) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct $name {
            $( $(#[$fmeta])* #[serde(rename = $go)] pub $field: $ty, )*
        }
    };
    // A `[kind]` struct also has a `kind` field, except where an enum read
    // it as the tag, so it reads through a struct that has one and checks
    // it names the struct.
    (@def [kind] $(#[$meta:meta])* $name:ident {
        $( $(#[$fmeta:meta])* pub $field:ident : $ty:ty => $go:literal ),*
    }) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq)]
        pub struct $name {
            $( $(#[$fmeta])* pub $field: $ty, )*
        }

        const _: () = {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Shadow {
                #[serde(rename = "kind")]
                __kind: Option<String>,
                $( #[serde(rename = $go)] $field: $ty, )*
            }

            impl<'de> serde::Deserialize<'de> for $name {
                fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                    let s = Shadow::deserialize(d)?;
                    if let Some(kind) = &s.__kind {
                        if kind != stringify!($name) {
                            return Err(<D::Error as serde::de::Error>::custom(format!(
                                "kind {kind:?} where {} was expected",
                                stringify!($name)
                            )));
                        }
                    }
                    Ok($name { $( $field: s.$field, )* })
                }
            }
        };
    };
    (
        $(#[$meta:meta])*
        pub struct $name:ident $([$kind:ident])? {
            $(
                $(#[$fmeta:meta])*
                pub $field:ident : $ty:ty => $go:literal
            ),* $(,)?
        }
    ) => {
        go_struct!(@def [$($kind)?] $(#[$meta])* $name {
            $( $(#[$fmeta])* pub $field: $ty => $go ),*
        });

        impl $name {
            /// The Go struct's `Kind`, if it has one.
            pub const KIND: Option<&'static str> = go_struct!(@kind $name $($kind)?);
        }

        impl $crate::marshal::Marshal for $name {
            fn static_type() -> superdb::Type {
                #[allow(unused_mut)]
                let mut fields: Vec<(&str, superdb::Type)> = Vec::new();
                if Self::KIND.is_some() {
                    fields.push(("kind", superdb::Type::STRING));
                }
                $( fields.push(($go, <$ty as $crate::marshal::Marshal>::static_type())); )*
                $crate::marshal::record_type(fields)
            }
            fn marshal(&self) -> superdb::Value {
                #[allow(unused_mut)]
                let mut fields: Vec<(String, superdb::Value)> = Vec::new();
                if let Some(kind) = Self::KIND {
                    fields.push(("kind".into(), superdb::Value::String(kind.into())));
                }
                $( fields.push(($go.into(), $crate::marshal::Marshal::marshal(&self.$field))); )*
                superdb::Value::Record(fields)
            }
        }
    };
}

/// Declares an enum for a Go interface whose implementations are `[kind]`
/// structs (see [`go_struct`]).  A variant holds a `Box`, as the Go
/// interface holds a pointer, and is named for its struct, whose name is
/// the value of the `kind` field that serde reads the variant from (Go's
/// `unpack.go` maps kinds to types the same way).  The enum's static type
/// is `null`, as a Go interface's is.
macro_rules! go_interface {
    (
        $(#[$meta:meta])*
        pub enum $name:ident { $($variant:ident),* $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, serde::Deserialize)]
        #[serde(tag = "kind")]
        pub enum $name {
            $(
                #[allow(missing_docs)]
                $variant(Box<$variant>),
            )*
        }

        impl $name {
            /// Returns the kind of the value (its Go type's name).
            pub fn kind(&self) -> &'static str {
                match self {
                    $( $name::$variant(_) => stringify!($variant), )*
                }
            }
        }

        $(
            impl From<$variant> for $name {
                fn from(v: $variant) -> Self {
                    $name::$variant(Box::new(v))
                }
            }
        )*

        impl $crate::marshal::Marshal for $name {
            fn static_type() -> superdb::Type {
                superdb::Type::NULL
            }
            fn marshal(&self) -> superdb::Value {
                match self {
                    $( $name::$variant(v) => $crate::marshal::Marshal::marshal(&**v), )*
                }
            }
        }
    };
}

pub(crate) use {go_interface, go_struct};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_vec_has_static_element_type() {
        let v: Vec<Vec<String>> = Vec::new();
        assert_eq!(v.marshal().to_string(), "[]::[[string]]");
    }

    #[test]
    fn mixed_vec_is_array_of_union() {
        let v = vec![Some("a".to_string()), None];
        let m = v.marshal();
        assert_eq!(
            m.typ(),
            Type::array(Type::union([Type::STRING, Type::NULL]).unwrap())
        );
        let Value::Array(_, vals) = &m else { panic!() };
        assert!(vals.iter().all(|v| matches!(v, Value::Union(..))));
    }

    #[test]
    fn same_type_vec_is_not_union() {
        let v = vec!["a".to_string(), "b".to_string()];
        assert_eq!(v.marshal().typ(), Type::array(Type::STRING));
    }

    #[test]
    fn empty_map_has_static_types() {
        let m: BTreeMap<String, Vec<String>> = BTreeMap::new();
        assert_eq!(
            m.marshal().typ(),
            Type::map(Type::STRING, Type::array(Type::STRING))
        );
    }

    #[test]
    fn map_entries_in_encoded_key_order() {
        let m: BTreeMap<String, bool> = ["zz", "a", "mmm", "b"]
            .into_iter()
            .map(|k| (k.to_string(), true))
            .collect();
        let Value::Map(_, _, entries) = m.marshal() else {
            panic!()
        };
        let keys: Vec<Value> = entries.into_iter().map(|(k, _)| k).collect();
        let want: Vec<Value> = ["a", "b", "zz", "mmm"]
            .into_iter()
            .map(|k| Value::String(k.into()))
            .collect();
        assert_eq!(keys, want);
    }
}

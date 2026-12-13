//! Marshaling DAG values to super-structured values as Go does.
//!
//! Go: `marshal.go` in the root package, as `super compile -dag` uses it,
//! i.e., without a decorator or bindings, so no named types.  The
//! marshaler is `superdb`'s port of it ([`superdb::marshal`]); this module
//! declares the DAG's Go structs and interfaces and implements
//! [`Marshal`] for them as Go's reflection sees them.

pub use superdb::Marshal;
use superdb::{Context, Result, Value};

/// Go's `super.Marshal` of `v` with a new context, as `super compile -dag`
/// marshals a DAG.
pub fn marshal<T: Marshal + ?Sized>(v: &T) -> Result<Value> {
    superdb::marshal(&Context::new(), v)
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

        impl superdb::Marshal for $name {
            fn lookup_type(m: &superdb::Marshaler) -> superdb::Result<superdb::Type> {
                #[allow(unused_mut)]
                let mut fields: Vec<(&str, superdb::Type)> = Vec::new();
                if Self::KIND.is_some() {
                    fields.push(("kind", m.lookup_type::<String>()?));
                }
                $( fields.push(($go, m.lookup_type::<$ty>()?)); )*
                m.lookup_type_record(fields)
            }
            fn encode_any(&self, m: &superdb::Marshaler) -> superdb::Result<superdb::Value> {
                #[allow(unused_mut)]
                let mut fields: Vec<(&str, superdb::Value)> = Vec::new();
                if let Some(kind) = Self::KIND {
                    fields.push(("kind", m.encode_value(kind)?));
                }
                $( fields.push(($go, m.encode_value(&self.$field)?)); )*
                m.encode_record(fields)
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

        impl superdb::Marshal for $name {
            fn lookup_type(_: &superdb::Marshaler) -> superdb::Result<superdb::Type> {
                Ok(superdb::Type::NULL)
            }
            fn encode_any(&self, m: &superdb::Marshaler) -> superdb::Result<superdb::Value> {
                match self {
                    $( $name::$variant(v) => m.encode_value(&**v), )*
                }
            }
        }
    };
}

pub(crate) use {go_interface, go_struct};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use superdb::Value;

    use super::marshal;

    fn typ(v: &Value) -> String {
        v.typ(&superdb::Context::new()).to_string()
    }

    #[test]
    fn empty_vec_has_static_element_type() {
        let v: Vec<Vec<String>> = Vec::new();
        assert_eq!(marshal(&v).unwrap().to_string(), "[]::[[string]]");
    }

    #[test]
    fn mixed_vec_is_array_of_union() {
        let v = vec![Some("a".to_string()), None];
        let m = marshal(&v).unwrap();
        assert_eq!(typ(&m), "[string|null]");
        let Value::Array(_, vals) = &m else { panic!() };
        assert!(vals.iter().all(|v| matches!(v, Value::Union(..))));
    }

    #[test]
    fn same_type_vec_is_not_union() {
        let v = vec!["a".to_string(), "b".to_string()];
        assert_eq!(typ(&marshal(&v).unwrap()), "[string]");
    }

    #[test]
    fn empty_map_has_static_types() {
        let m: BTreeMap<String, Vec<String>> = BTreeMap::new();
        assert_eq!(typ(&marshal(&m).unwrap()), "map{string:[string]}");
    }

    #[test]
    fn map_entries_in_encoded_key_order() {
        let m: BTreeMap<String, bool> = ["zz", "a", "mmm", "b"]
            .into_iter()
            .map(|k| (k.to_string(), true))
            .collect();
        let Value::Map(_, _, entries) = &marshal(&m).unwrap() else {
            panic!()
        };
        let keys: Vec<Value> = entries.iter().map(|(k, _)| k.clone()).collect();
        let want: Vec<Value> = ["a", "b", "zz", "mmm"]
            .into_iter()
            .map(|k| Value::String(k.into()))
            .collect();
        assert_eq!(keys, want);
    }
}

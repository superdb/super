//! The types of the syntax trees of SuperSQL queries.
//!
//! Go: `compiler/ast` (one Rust module per Go file: `decl`, `expr`, `loc`,
//! `op`, `sql`, `stmt`, `type` (here `types`), `unpack`, `value`).
//!
//! Go represents the AST with structs and interfaces.  Here a Go struct is
//! a Rust struct with the same name and fields, a Go interface (`Expr`,
//! `Op`, `Type`, ...) is an enum with a variant for each Go type that
//! implements it, a pointer or interface field that may be nil is an
//! `Option`, and Go's `int` is `i64`.  The enum variants hold their nodes
//! in `Arc`s, as Go's interfaces hold pointers to them: a clone shares the
//! node, as Go's parser shares a pointer to a memoized result, and
//! `Arc::make_mut` copies a shared node to change it.  (Which fields may be nil
//! comes from the grammar and from `super compile` output for the test
//! corpus.)
//!
//! Not yet ported: Go's `Node` interface (`Pos`/`End`; see [`Loc`]) and
//! `Seq.Prepend`.  Go's `Copy` and `CopySeq` are `Clone`, whose copy
//! shares its nodes until one is changed.  `Drop`, `PartialEq` and `Debug`
//! handle trees of any depth on any thread (see `deep.rs`).
//!
//! Go serializes the AST with each node's `kind` field naming its type
//! (e.g., `{kind:"BinaryExpr",op:"+",lhs:...,rhs:...,loc:{...}}`), which is
//! how `super compile` writes it and how Go's `unpack` package reads it
//! back into the right type.  Here the enums read it the same way, through
//! serde's internally tagged enums (`#[serde(tag = "kind")]`) and the
//! `superdb` crate's serde deserializer, and [`Marshal`] writes it as Go
//! does.  See [`unmarshal`] and [`marshal`].

/// Returns its first argument as a string unless a second (a string
/// literal) is given.
macro_rules! name_or {
    ($default:ident) => {
        stringify!($default)
    };
    ($default:ident, $name:literal) => {
        $name
    };
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

/// Whether [`Marshal`] leaves out a field: if its `skip_serializing_if` is
/// "is_default" and it has its type's default value.
macro_rules! skip_field {
    ($field:expr) => {
        false
    };
    ($field:expr, "is_default") => {
        $crate::ast::is_default(&$field)
    };
}

/// Defines an AST struct, its serde `Deserialize` impl and its [`Marshal`]
/// impl, which writes the struct as a record with a field for each Rust
/// field in order, named by its `#[serde(rename)]` if it has one.  The
/// `Deserialize` impl rejects a record with a field the struct doesn't
/// have, so a field missing from a port is an error when the AST is read.
/// A field that Go's struct lacks is marked `#[serde(default,
/// skip_serializing_if = "is_default")]`, which leaves it out of the record
/// when it isn't set.
///
/// `node! { kind struct X {...} }` is for a Go struct whose first field is
/// `Kind string` (holding the struct's name, which `as "..."` overrides),
/// which isn't a Rust field: it's written as the record's first field, and
/// enums read it to choose a variant.  (A field whose type is the struct
/// itself reads `kind` if it's there and checks that it names the struct.)
/// `node! { struct X {...} }` is for other Go structs.
macro_rules! node {
    (
        $(#[$attr:meta])*
        kind struct $name:ident $(as $kind:literal)? {
            $(
                $(#[doc = $doc:literal])*
                $(#[serde(rename = $rename:literal)])?
                $(#[serde(default, skip_serializing_if = $skip:tt)])?
                pub $field:ident : $ty:ty
            ),* $(,)?
        }
    ) => {
        node!(@define [$(#[$attr])*] $name
            [("kind", name_or!($name $(, $kind)?))]
            $( [$(#[doc = $doc])*] [$($rename)?] [$($skip)?] $field $ty )*);
    };
    (
        $(#[$attr:meta])*
        struct $name:ident {
            $(
                $(#[doc = $doc:literal])*
                $(#[serde(rename = $rename:literal)])?
                $(#[serde(default, skip_serializing_if = $skip:tt)])?
                pub $field:ident : $ty:ty
            ),* $(,)?
        }
    ) => {
        node!(@define [$(#[$attr])*] $name []
            $( [$(#[doc = $doc])*] [$($rename)?] [$($skip)?] $field $ty )*);
    };
    (@define [$($attr:tt)*] $name:ident [$(($kname:literal, $kval:expr))?]
        $( [$($doc:tt)*] [$($rename:literal)?] [$($skip:tt)?] $field:ident $ty:ty )*
    ) => {
        $($attr)*
        #[derive(Clone, Debug, PartialEq)]
        pub struct $name {
            $(
                $($doc)*
                pub $field: $ty,
            )*
        }

        // Reads a record with exactly the struct's fields (and its `kind`,
        // if it has one), so a field missing from the Rust struct is an
        // error rather than silently dropped.
        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                #[derive(::serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Fields {
                    $(
                        #[serde(rename = $kname, default)]
                        kind: Option<String>,
                    )?
                    $(
                        $(#[serde(rename = $rename)])?
                        $(#[serde(default, skip_serializing_if = $skip)])?
                        $field: $ty,
                    )*
                }
                let f = <Fields as ::serde::Deserialize>::deserialize(d)?;
                $(
                    if let Some(k) = &f.kind {
                        let want = $kval;
                        if k != want {
                            return Err(<D::Error as ::serde::de::Error>::custom(format!(
                                "kind {k:?} is not {want:?}"
                            )));
                        }
                    }
                )?
                Ok($name { $($field: f.$field),* })
            }
        }

        impl $crate::ast::Marshal for $name {
            fn marshal(&self) -> ::superdb::Value {
                let mut fields = vec![
                    $(($kname.to_string(), ::superdb::Value::String($kval.to_string())),)?
                ];
                $(
                    if !skip_field!(self.$field $(, $skip)?) {
                        fields.push((name_or!($field $(, $rename)?).to_string(),
                                     $crate::ast::Marshal::marshal(&self.$field)));
                    }
                )*
                ::superdb::Value::Record(fields)
            }
            fn static_type() -> ::superdb::Type {
                $crate::ast::marshal::record_type(vec![
                    $(($kname, ::superdb::Type::STRING),)?
                    $((name_or!($field $(, $rename)?),
                       <$ty as $crate::ast::Marshal>::static_type()),)*
                ])
            }
        }
    };
}

/// Defines the enum for a Go interface, with a variant for each Go type
/// that implements it (`Name` for `Name(Arc<Name>)` or `Name(Type)` for
/// `Name(Arc<Type>)`).  The variants hold `Arc`s as the Go interfaces hold
/// pointers, so a field of an enum type needs no box.  Its
/// serde `Deserialize` impl chooses the variant named by a record's `kind`
/// field, and its [`Marshal`] impl writes the variant's value, whose static
/// type is `null` as for any Go interface.
macro_rules! node_enum {
    (
        $(#[$attr:meta])*
        pub enum $name:ident {
            $( $(#[doc = $doc:literal])* $variant:ident $(($ty:ty))? ),* $(,)?
        }
    ) => {
        $(#[$attr])*
        #[derive(Clone, ::serde::Deserialize)]
        #[serde(tag = "kind")]
        pub enum $name {
            $( $(#[doc = $doc])* $variant(std::sync::Arc<variant_type!($variant $(, $ty)?)>), )*
        }

        stack_safe!($name { $($variant),* });

        impl $crate::ast::Marshal for $name {
            fn marshal(&self) -> ::superdb::Value {
                $crate::ast::deep::grow(|| match self {
                    $( Self::$variant(x) => $crate::ast::Marshal::marshal(x), )*
                })
            }
            fn static_type() -> ::superdb::Type {
                ::superdb::Type::NULL
            }
        }

        $(
            impl From<variant_type!($variant $(, $ty)?)> for $name {
                fn from(x: variant_type!($variant $(, $ty)?)) -> Self {
                    Self::$variant(std::sync::Arc::new(x))
                }
            }
        )*
    };
}

/// Defines `Drop`, `PartialEq` and `Debug` for an enum whose variants
/// hold the AST's nodes in `Arc`s, so that trees of any depth drop,
/// compare and print without overflowing the stack (see `deep.rs`).  (A
/// derived `Clone` shares the node, so it doesn't recurse.)
/// They work as derived ones would.  The enum must implement
/// `deep::Placeholder`.
macro_rules! stack_safe {
    ($name:ident { $($variant:ident),* }) => {
        impl PartialEq for $name {
            fn eq(&self, other: &Self) -> bool {
                $crate::ast::deep::grow(|| match (self, other) {
                    $( (Self::$variant(a), Self::$variant(b)) => a == b, )*
                    #[allow(unreachable_patterns)]
                    _ => false,
                })
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                $crate::ast::deep::grow(|| match self {
                    $( Self::$variant(x) => f.debug_tuple(stringify!($variant)).field(x).finish(), )*
                })
            }
        }

        impl Drop for $name {
            fn drop(&mut self) {
                if $crate::ast::deep::low() {
                    let v = std::mem::replace(
                        self,
                        <Self as $crate::ast::deep::Placeholder>::placeholder(),
                    );
                    $crate::ast::deep::drop_on_new_stack(v);
                }
            }
        }
    };
}

macro_rules! variant_type {
    ($variant:ident) => {
        $variant
    };
    ($variant:ident, $ty:ty) => {
        $ty
    };
}

// The modules follow the macros, which are in scope for them.
mod decl;
pub(crate) mod deep;
mod expr;
mod loc;
mod marshal;
mod op;
mod sql;
mod stmt;
mod types;
mod unpack;
mod value;

pub use decl::*;
pub use expr::*;
pub use loc::*;
pub use marshal::Marshal;
pub use op::*;
pub use sql::*;
pub use stmt::*;
pub use types::*;
pub use unpack::*;
pub use value::*;

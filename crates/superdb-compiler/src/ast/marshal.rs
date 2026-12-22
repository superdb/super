//! Conversion of AST values to super-structured values exactly as Go's
//! `super.Marshal` converts the Go AST, which is what `super compile`
//! writes.
//!
//! Go: `marshal.go` in the root package (`encodeValue`, `encodeArray`,
//! `encodeRecord` and `lookupType`), for the subset of Go types that the
//! AST uses and with `Marshaler` options left at their defaults (no named
//! types).
//!
//! The `superdb` crate's serde serializers don't produce these values: Go
//! writes a nil pointer or interface as `null` where serde writes an
//! `Option`'s `None` as `none`, and Go gives an empty slice the static type
//! of its elements (e.g., `[{lhs:null,rhs:null,loc:{...}}]` for an empty
//! `[]Assignment`) where serde has no static type for it.  So AST nodes
//! implement [`Marshal`] (via the `node!` macros in [`crate::ast`]) and are
//! read back with serde.

use std::sync::OnceLock;

use superdb::{Context, Field, Type, Value};

/// The context of the types of marshaled values.  (The AST's types are a
/// small fixed set, so one context holds them all.)
fn ctx() -> &'static Context {
    static CTX: OnceLock<Context> = OnceLock::new();
    CTX.get_or_init(Context::new)
}

/// A Rust type that converts to a super-structured value as Go's
/// `super.Marshal` converts the Go type it ports.
pub trait Marshal {
    /// Returns the value of `self` (Go's `Marshaler.encodeValue`).
    fn marshal(&self) -> Value;

    /// Returns the type Go derives from the Go type alone (Go's
    /// `Marshaler.lookupType`), which is the element type of an empty
    /// slice.  An interface type is `null`.
    fn static_type() -> Type;
}

impl Marshal for String {
    fn marshal(&self) -> Value {
        Value::String(self.clone())
    }
    fn static_type() -> Type {
        Type::STRING
    }
}

impl Marshal for bool {
    fn marshal(&self) -> Value {
        Value::Bool(*self)
    }
    fn static_type() -> Type {
        Type::BOOL
    }
}

/// Go's `int`, which is 64 bits on the platforms super runs on.
impl Marshal for i64 {
    fn marshal(&self) -> Value {
        Value::Int64(*self)
    }
    fn static_type() -> Type {
        Type::INT64
    }
}

impl<T: Marshal> Marshal for std::sync::Arc<T> {
    fn marshal(&self) -> Value {
        (**self).marshal()
    }
    fn static_type() -> Type {
        T::static_type()
    }
}

/// A nil pointer or interface is `null`, and the static type of a pointer
/// is that of its element.
impl<T: Marshal> Marshal for Option<T> {
    fn marshal(&self) -> Value {
        match self {
            Some(v) => v.marshal(),
            None => Value::Null,
        }
    }
    fn static_type() -> Type {
        T::static_type()
    }
}

/// A slice is an array whose element type is the elements' type if they
/// all have the same one, the union of their types if they don't, and the
/// static element type if there are no elements (Go's `encodeArray`).  Go
/// writes a nil slice as an empty one.
impl<T: Marshal> Marshal for Vec<T> {
    fn marshal(&self) -> Value {
        let vals: Vec<Value> = self.iter().map(Marshal::marshal).collect();
        let types: Vec<Type> = vals.iter().map(|v| v.typ(ctx())).collect();
        let mut unique = types.clone();
        unique.sort_by(superdb::compare_types);
        unique.dedup();
        match unique.len() {
            0 => Value::Array(T::static_type(), vals),
            1 => Value::Array(unique.pop().unwrap(), vals),
            _ => {
                let union = ctx().must_lookup_type_union(&unique);
                let vals = vals
                    .into_iter()
                    .map(|v| Value::Union(union.clone(), Box::new(v)))
                    .collect();
                Value::Array(union, vals)
            }
        }
    }
    fn static_type() -> Type {
        ctx().lookup_type_array(&T::static_type())
    }
}

/// Returns a record type with `fields` (used by the `node!` macros).
#[doc(hidden)]
pub fn record_type(fields: Vec<(&'static str, Type)>) -> Type {
    ctx().must_lookup_type_record(
        fields
            .into_iter()
            .map(|(name, ty)| Field::new(name, ty))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::Marshal;
    use crate::ast::{Assignment, ID, Loc, OutputOp, PassOp, Seq, SortExpr, SortOp};

    fn id(name: &str) -> ID {
        ID {
            name: name.into(),
            loc: Loc::new(1, 2),
        }
    }

    #[test]
    fn nil_is_null() {
        let e = SortExpr {
            expr: crate::ast::IDExpr { id: id("a") }.into(),
            order: Some(id("desc")),
            nulls: None,
            loc: Loc::default(),
        };
        assert_eq!(
            e.marshal().to_string(),
            r#"{expr:{kind:"IDExpr",id:{name:"a",loc:{first:1,last:2}}},order:{name:"desc",loc:{first:1,last:2}},nulls:null,loc:{first:0,last:0}}"#
        );
    }

    #[test]
    fn empty_slice_has_static_type() {
        let empty: Vec<Assignment> = Vec::new();
        assert_eq!(
            empty.marshal().to_string(),
            "[]::[{lhs:null,rhs:null,loc:{first:int64,last:int64}}]"
        );
        let empty: Vec<Option<ID>> = Vec::new();
        assert_eq!(
            empty.marshal().to_string(),
            "[]::[{name:string,loc:{first:int64,last:int64}}]"
        );
        let empty: Seq = Vec::new();
        assert_eq!(empty.marshal().to_string(), "[]::[null]");
    }

    #[test]
    fn mixed_slice_is_union() {
        let seq: Seq = vec![
            OutputOp {
                name: id("o"),
                loc: Loc::default(),
            }
            .into(),
            PassOp {
                loc: Loc::default(),
            }
            .into(),
            SortOp {
                exprs: Vec::new(),
                reverse: true,
                loc: Loc::default(),
            }
            .into(),
        ];
        let v = seq.marshal();
        assert_eq!(
            v.typ(&superdb::Context::new()).to_string(),
            "[{kind:string,loc:{first:int64,last:int64}}|{kind:string,name:{name:string,loc:{first:int64,last:int64}},loc:{first:int64,last:int64}}|{kind:string,exprs:[{expr:null,order:{name:string,loc:{first:int64,last:int64}},nulls:{name:string,loc:{first:int64,last:int64}},loc:{first:int64,last:int64}}],reverse:bool,loc:{first:int64,last:int64}}]"
        );
        assert_eq!(crate::ast::unmarshal(&v).unwrap(), seq);
    }
}

//! Rust types for SuperDB's compiled query DAG.
//!
//! This crate is the port of Go's `compiler/dag` package: the seam between
//! the compiler and the runtime.  Go's `super compile -dag -f bsup` (and
//! `-O` for the optimized DAG, `-P n` for the parallelized one) writes a
//! [`Main`] as one super-structured value, which [`Main::from_bsup`] reads
//! through `superdb`'s serde support and [`Main::to_bsup`] writes back as
//! the same value.
//!
//! Go's interfaces are enums ([`Op`], [`Expr`], [`RecordElem`],
//! [`VectorElem`]) whose variants are named for the Go types that
//! implement them.  Go writes the type's name in each value's `kind` field,
//! which serde reads as the enum's tag, as Go's `unpack.go` does.  Go
//! structs keep their names, and their fields keep Go's names in snake
//! case.  A Go interface or pointer field, which may be nil, is an
//! `Option`.
//!
//! | Module      | Go source                                    |
//! |-------------|----------------------------------------------|
//! | `op`        | `compiler/dag/op.go`                         |
//! | `expr`      | `compiler/dag/expr.go`                       |
//! | the enums   | `compiler/dag/unpack.go`                     |
//! | `field`     | `pkg/field` (`Chain`, `Path`, `AssertPath`)  |
//! | `order`     | `order` (`Which`, `Nulls`)                   |
//! | `typedefs`  | `TypeDefs` in the root package's `context.go` |
//! | `marshal`   | `Marshaler` in the root package's `marshal.go` |
//!
//! Writing doesn't use serde: Go's marshaler types values by their Go types
//! (e.g., an empty `[]Expr` is `[]::[null]`), which serde can't express, so
//! `superdb`'s port of Go's marshaler ([`Marshal`]) reproduces it (see
//! [`marshal`]).

mod deep;
pub mod expr;
pub mod field;
pub mod marshal;
pub mod op;
pub mod order;
pub mod typedefs;
mod uuid;

pub use expr::*;
pub use field::{AssertPath, Chain, ChainElem, GuardPath, Path, TypeNeed, TypePath};
pub use marshal::Marshal;
pub use op::*;
pub use order::{Nulls, Which};
pub use typedefs::TypeDefs;
pub use uuid::Uuid;

use superdb::bsup::{Reader, Writer};
use superdb::{Error, Result, Value};

impl Main {
    /// Reads the DAG in `value`, as `super compile -dag` writes it.
    pub fn from_value(value: &Value) -> Result<Main> {
        superdb::from_value(value)
    }

    /// Reads the DAG in the BSUP in `bytes`, which must hold exactly one
    /// value, as `super compile -dag -f bsup` writes it.
    pub fn from_bsup(bytes: &[u8]) -> Result<Main> {
        let mut r = Reader::new(bytes);
        let Some(v) = r.next_value()? else {
            return Err(Error::Message("no DAG value in BSUP input".into()));
        };
        if r.next_value()?.is_some() {
            return Err(Error::Message("more than one value in BSUP DAG".into()));
        }
        Main::from_value(&v)
    }

    /// Returns the DAG as the value Go's marshaler gives it.
    pub fn to_value(&self) -> Result<Value> {
        marshal::marshal(self)
    }

    /// Returns the BSUP encoding of the DAG's value.
    pub fn to_bsup(&self) -> Result<Vec<u8>> {
        let mut w = Writer::new(Vec::new());
        w.write_value(&self.to_value()?)?;
        w.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty() -> Main {
        Main {
            types: TypeDefs(Vec::new()),
            funcs: Vec::new(),
            materialized_defs: Vec::new(),
            body: Vec::new(),
            ref_commits: Vec::new(),
        }
    }

    #[test]
    fn from_bsup_one_value() {
        let bsup = empty().to_bsup().unwrap();
        assert_eq!(Main::from_bsup(&bsup).unwrap(), empty());
    }

    #[test]
    fn from_bsup_rejects_extra_values() {
        let v = empty().to_value().unwrap();
        let mut w = Writer::new(Vec::new());
        w.write_value(&v).unwrap();
        w.write_value(&v).unwrap();
        let bsup = w.finish().unwrap();
        let err = Main::from_bsup(&bsup).unwrap_err();
        assert!(err.to_string().contains("more than one value"), "{err}");
    }

    #[test]
    fn from_bsup_rejects_no_value() {
        assert!(Main::from_bsup(&[]).is_err());
    }

    fn rec(fields: &[(&str, Value)]) -> Value {
        Value::Record(
            fields
                .iter()
                .map(|(n, v)| (n.to_string(), v.clone()))
                .collect(),
        )
    }

    fn s(v: &str) -> Value {
        Value::String(v.into())
    }

    #[test]
    fn unknown_field_in_enum_variant() {
        let ok = rec(&[("kind", s("HeadOp")), ("count", Value::Int64(1))]);
        assert!(superdb::from_value::<Op>(&ok).is_ok());
        let bad = rec(&[
            ("kind", s("HeadOp")),
            ("count", Value::Int64(1)),
            ("bogus", s("x")),
        ]);
        let err = superdb::from_value::<Op>(&bad).unwrap_err();
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    #[test]
    fn unknown_field_in_kind_struct() {
        let ok = rec(&[
            ("kind", s("Assignment")),
            ("lhs", Value::Null),
            ("rhs", Value::Null),
        ]);
        assert!(superdb::from_value::<Assignment>(&ok).is_ok());
        let bad = rec(&[
            ("kind", s("Assignment")),
            ("lhs", Value::Null),
            ("rhs", Value::Null),
            ("bogus", s("x")),
        ]);
        let err = superdb::from_value::<Assignment>(&bad).unwrap_err();
        assert!(err.to_string().contains("bogus"), "{err}");
        let wrong = rec(&[
            ("kind", s("HeadOp")),
            ("lhs", Value::Null),
            ("rhs", Value::Null),
        ]);
        let err = superdb::from_value::<Assignment>(&wrong).unwrap_err();
        assert!(err.to_string().contains("HeadOp"), "{err}");
    }

    #[test]
    fn unknown_field_in_plain_struct() {
        let ok = rec(&[
            ("ID", s("x")),
            ("Noneish", Value::Bool(false)),
            ("Nullish", Value::Bool(false)),
        ]);
        assert!(superdb::from_value::<ChainElem>(&ok).is_ok());
        let bad = rec(&[
            ("ID", s("x")),
            ("Noneish", Value::Bool(false)),
            ("Nullish", Value::Bool(false)),
            ("bogus", s("x")),
        ]);
        let err = superdb::from_value::<ChainElem>(&bad).unwrap_err();
        assert!(err.to_string().contains("bogus"), "{err}");
    }
}

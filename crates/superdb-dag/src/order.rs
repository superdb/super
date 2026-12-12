//! Sort order and the position of nulls.
//!
//! Go: `order/which.go` (`Which`) and `order/nulls.go` (`Nulls`).  Both
//! marshal as strings: `Which` is a Go string type and `Nulls` has a custom
//! marshaler (`MarshalSuper`).

use serde::Deserialize;
use superdb::{Type, Value};

use crate::marshal::Marshal;

/// A sort direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum Which {
    /// Go's `order.Asc`.
    #[serde(rename = "asc")]
    Asc,
    /// Go's `order.Desc`.
    #[serde(rename = "desc")]
    Desc,
}

impl Which {
    /// Returns the string Go's `Which` holds.
    pub fn as_str(self) -> &'static str {
        match self {
            Which::Asc => "asc",
            Which::Desc => "desc",
        }
    }
}

impl Marshal for Which {
    fn lookup_type(_: &superdb::Marshaler) -> superdb::Result<Type> {
        Ok(Type::STRING)
    }
    fn encode_any(&self, _: &superdb::Marshaler) -> superdb::Result<Value> {
        Ok(Value::String(self.as_str().into()))
    }
}

/// Where nulls sort.  Go's `Nulls` is a bool that's false for last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum Nulls {
    /// Go's `order.NullsLast`.
    #[serde(rename = "last")]
    Last,
    /// Go's `order.NullsFirst`.
    #[serde(rename = "first")]
    First,
}

impl Nulls {
    /// Returns the string Go's `Nulls.String` returns.
    pub fn as_str(self) -> &'static str {
        match self {
            Nulls::Last => "last",
            Nulls::First => "first",
        }
    }
}

impl Marshal for Nulls {
    // Go's lookupType doesn't consult the custom marshaler and sees a
    // bool, so the static type of a SortExpr (e.g., in an empty
    // []SortExpr) has `nulls:bool` even though its values are strings.
    fn lookup_type(_: &superdb::Marshaler) -> superdb::Result<Type> {
        Ok(Type::BOOL)
    }
    fn encode_any(&self, _: &superdb::Marshaler) -> superdb::Result<Value> {
        Ok(Value::String(self.as_str().into()))
    }
}

//! Literal values.
//!
//! Go: `compiler/ast/value.go`.  Only `Primitive` and `TypeValue` are
//! produced by the parser (and `DoubleQuoteExpr`, which is also a
//! [`Value`]).

use super::{DoubleQuoteExpr, Loc, Type, TypeDecl};

node_enum! {
    pub enum Value {
        Array,
        DeclsValue,
        Decorated,
        DoubleQuoteExpr,
        Error,
        Map,
        Primitive,
        Record,
        Set,
        /// Go's `ast.Some`, renamed in Rust so it doesn't shadow
        /// `Option::Some`.
        Some(SomeValue),
        Super,
        TypeValue,
    }
}

node! {
    kind struct DeclsValue {
        pub value: Value,
        pub decls: Vec<TypeDecl>,
    }
}

node! {
    kind struct Decorated {
        pub value: Value,
        #[serde(rename = "type")]
        pub typ: Type,
    }
}

node! {
    kind struct Primitive {
        #[serde(rename = "type")]
        pub typ: String,
        pub text: String,
        pub loc: Loc,
    }
}

node! {
    kind struct Record {
        pub fields: Vec<Field>,
    }
}

node! {
    struct Field {
        pub name: String,
        pub value: Value,
        pub opt: bool,
    }
}

node! {
    kind struct Array {
        pub elements: Vec<Value>,
    }
}

node! {
    kind struct Set {
        pub elements: Vec<Value>,
    }
}

node! {
    kind struct Map {
        pub entries: Vec<Entry>,
    }
}

node! {
    struct Entry {
        pub key: Value,
        pub value: Value,
    }
}

node! {
    kind struct TypeValue {
        pub value: Type,
        pub loc: Loc,
    }
}

node! {
    kind struct Error {
        pub value: Value,
    }
}

node! {
    kind struct Super {
        pub value: Value,
        #[serde(rename = "type")]
        pub typ: Option<TypeValue>,
    }
}

node! {
    /// Go's `ast.Some`.
    kind struct SomeValue as "Some" {
        pub value: Value,
    }
}

//! Types.
//!
//! Go: `compiler/ast/type.go`.

use super::{Loc, Text};

node_enum! {
    pub enum Type {
        TypePrimitive,
        TypeRecord,
        TypeArray,
        TypeSet,
        TypeUnion,
        TypeEnum,
        TypeMap,
        TypeError,
        TypeSuper,
        TypeOption,
        TypeRef,
        TypeTableRef,
        TypeDecimal,
        DateTypeHack,
    }
}

node! {
    kind struct TypePrimitive {
        pub name: String,
        pub loc: Loc,
    }
}

node! {
    kind struct TypeRecord {
        pub fields: Vec<TypeField>,
        pub loc: Loc,
    }
}

node! {
    struct TypeField {
        pub name: String,
        #[serde(rename = "type")]
        pub typ: Type,
        pub opt: bool,
        pub loc: Loc,
    }
}

node! {
    kind struct TypeArray {
        #[serde(rename = "type")]
        pub typ: Type,
        pub loc: Loc,
    }
}

node! {
    kind struct TypeSet {
        #[serde(rename = "type")]
        pub typ: Type,
        pub loc: Loc,
    }
}

node! {
    kind struct TypeUnion {
        pub types: Vec<Type>,
        pub loc: Loc,
    }
}

node! {
    kind struct TypeEnum {
        pub symbols: Vec<Text>,
        pub loc: Loc,
    }
}

node! {
    kind struct TypeMap {
        pub key_type: Type,
        pub val_type: Type,
        pub loc: Loc,
    }
}

node! {
    kind struct TypeError {
        #[serde(rename = "type")]
        pub typ: Type,
        pub loc: Loc,
    }
}

node! {
    kind struct TypeSuper {
        #[serde(rename = "type")]
        pub typ: Type,
        pub loc: Loc,
    }
}

node! {
    kind struct TypeOption {
        #[serde(rename = "type")]
        pub typ: Type,
        pub loc: Loc,
    }
}

node! {
    kind struct TypeRef {
        pub name: String,
        pub loc: Loc,
    }
}

node! {
    /// The type of refs to the rows of a table, i.e.,
    /// `ref(<table-id>,<key-type>)`.
    kind struct TypeTableRef {
        pub table: String,
        #[serde(rename = "type")]
        pub typ: Type,
        pub loc: Loc,
    }
}

node! {
    kind struct TypeDecimal {
        pub precision: i64,
        pub scale: i64,
        pub loc: Loc,
    }
}

node! {
    /// A hack that allows us to express a "date" type until we get proper
    /// coverage of SQL date/time types natively in the super-structured
    /// data model.
    kind struct DateTypeHack {
        pub loc: Loc,
    }
}

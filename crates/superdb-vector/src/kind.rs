//! Vector kinds, forms, and the operator codes of the runtime's vector
//! functions.
//!
//! Go source: `vector/kind.go`.

use std::fmt;

use crate::Any;

/// The kind of a vector (Go's `vector.Kind`).  The discriminants are Go's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
#[allow(missing_docs)]
pub enum Kind {
    Invalid = 0,
    Int = 1,
    Uint = 2,
    Float = 3,
    String = 4,
    Bytes = 5,
    Ip = 6,
    Net = 7,
    Type = 8,
    Null = 9,
    Error = 10,
    Array = 11,
    Set = 12,
    Map = 13,
    Record = 14,
    Bool = 15,
    Union = 16,
    Enum = 17,
    Super = 19,
    Missing = 20,
    Option = 21,
    None = 22,
    Uuid = 23,
}

impl Kind {
    /// Go's `KindFromString`.
    pub fn from_string(v: &str) -> Kind {
        match v {
            "Int" => Kind::Int,
            "Uint" => Kind::Uint,
            "Float" => Kind::Float,
            "Bytes" => Kind::Bytes,
            "String" => Kind::String,
            "TypeValue" => Kind::Type,
            "Array" => Kind::Array,
            "Set" => Kind::Set,
            "Map" => Kind::Map,
            "Record" => Kind::Record,
            "Null" => Kind::Null,
            "Missing" => Kind::Missing,
            "None" => Kind::None,
            "UUID" => Kind::Uuid,
            "Option" => Kind::Option,
            _ => Kind::Invalid,
        }
    }
}

/// The form of a vector (Go's `vector.Form`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
#[allow(missing_docs)]
pub enum Form {
    Flat = 0,
    Dict = 1,
    View = 2,
    Const = 3,
}

/// Go's `FormOf`: the form of `v`, or `None` if it has none.
pub fn form_of(v: &Any) -> Option<Form> {
    match v {
        // XXX IP, Net (as in Go)
        Any::Int(_)
        | Any::Uint(_)
        | Any::Float(_)
        | Any::Bytes(_)
        | Any::String(_)
        | Any::TypeValue(_) => Some(Form::Flat),
        Any::Dict(_) => Some(Form::Dict),
        Any::View(_) => Some(Form::View),
        Any::Const(_) => Some(Form::Const),
        _ => None,
    }
}

impl fmt::Display for Form {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Form::Flat => "Flat",
            Form::Dict => "Dict",
            Form::View => "View",
            Form::Const => "Const",
        })
    }
}

#[allow(missing_docs)]
pub const COMP_LT: i32 = 0;
#[allow(missing_docs)]
pub const COMP_LE: i32 = 1;
#[allow(missing_docs)]
pub const COMP_GT: i32 = 2;
#[allow(missing_docs)]
pub const COMP_GE: i32 = 3;
#[allow(missing_docs)]
pub const COMP_EQ: i32 = 4;
#[allow(missing_docs)]
pub const COMP_NE: i32 = 6;

/// Go's `CompareOpFromString`.
///
/// # Panics
///
/// Panics if `op` isn't a comparison operator.
pub fn compare_op_from_string(op: &str) -> i32 {
    match op {
        "<" => COMP_LT,
        "<=" => COMP_LE,
        ">" => COMP_GT,
        ">=" => COMP_GE,
        "==" => COMP_EQ,
        "!=" => COMP_NE,
        _ => panic!("CompareOpFromString"),
    }
}

/// Go's `CompareOpToString`.
///
/// # Panics
///
/// Panics if `op` isn't a comparison operator code.
pub fn compare_op_to_string(op: i32) -> &'static str {
    match op {
        COMP_LT => "<",
        COMP_LE => "<=",
        COMP_GT => ">",
        COMP_GE => ">=",
        COMP_EQ => "==",
        COMP_NE => "!=",
        _ => panic!("CompareOpToString"),
    }
}

#[allow(missing_docs)]
pub const ARITH_ADD: i32 = 0;
#[allow(missing_docs)]
pub const ARITH_SUB: i32 = 1;
#[allow(missing_docs)]
pub const ARITH_MUL: i32 = 2;
#[allow(missing_docs)]
pub const ARITH_DIV: i32 = 3;
#[allow(missing_docs)]
pub const ARITH_MOD: i32 = 4;

/// Go's `ArithOpFromString`.
///
/// # Panics
///
/// Panics if `op` isn't an arithmetic operator.
pub fn arith_op_from_string(op: &str) -> i32 {
    match op {
        "+" => ARITH_ADD,
        "-" => ARITH_SUB,
        "*" => ARITH_MUL,
        "/" => ARITH_DIV,
        "%" => ARITH_MOD,
        _ => panic!("{op}"),
    }
}

/// Go's `ArithOpToString`.
///
/// # Panics
///
/// Panics if `op` isn't an arithmetic operator code.
pub fn arith_op_to_string(op: i32) -> &'static str {
    match op {
        ARITH_ADD => "+",
        ARITH_SUB => "-",
        ARITH_MUL => "*",
        ARITH_DIV => "/",
        ARITH_MOD => "%",
        _ => panic!("{op}"),
    }
}

/// Go's `FuncCode`: packs an operator, a kind and the forms of the
/// operands into a code (op:4, kind:3, left:2, right:2).
pub fn func_code(op: i32, kind: Kind, lform: Form, rform: Form) -> i32 {
    lform as i32 | (rform as i32) << 2 | (kind as i32) << 4 | op << 8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ops_round_trip() {
        for op in ["<", "<=", ">", ">=", "==", "!="] {
            assert_eq!(compare_op_to_string(compare_op_from_string(op)), op);
        }
        for op in ["+", "-", "*", "/", "%"] {
            assert_eq!(arith_op_to_string(arith_op_from_string(op)), op);
        }
        assert_eq!(compare_op_from_string("!="), 6);
        assert_eq!(Kind::from_string("UUID"), Kind::Uuid);
        assert_eq!(Kind::from_string("Bool"), Kind::Invalid);
        // Go: int(lform) | int(rform)<<2 | int(kind)<<4 | op<<8.
        assert_eq!(
            func_code(ARITH_MUL, Kind::Float, Form::View, Form::Const),
            2 | 3 << 2 | 3 << 4 | 2 << 8
        );
    }
}

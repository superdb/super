//! The syntax tree of SUP values and types, which the parser produces and
//! the analyzer types.
//!
//! Go source: the value and type nodes of `compiler/ast` that `sup` uses.

/// A SUP type expression.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AstType {
    /// A primitive type by name (Go's `TypePrimitive`).
    Primitive(String),
    Record(Vec<TypeField>),
    Array(Box<AstType>),
    Set(Box<AstType>),
    Map(Box<AstType>, Box<AstType>),
    Union(Vec<AstType>),
    Enum(Vec<String>),
    Error(Box<AstType>),
    /// A reference to a named type (Go's `TypeRef`).
    Name(TypeName),
    Super(Box<AstType>),
    Decimal(u64, u64),
    /// A ref type: a table ID and a key type (Go's `TypeTableRef`).
    TableRef(String, Box<AstType>),
    Option(Box<AstType>),
    /// Where Go's parser leaves a nil type (e.g., `map{:int64}`), which
    /// its analyzer rejects.
    Nil,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TypeField {
    pub(crate) name: String,
    pub(crate) typ: AstType,
    pub(crate) opt: bool,
}

/// A SUP value expression.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AstValue {
    /// A primitive literal with the name of its type, which its syntax
    /// implies.
    Primitive(&'static str, String),
    Record(Vec<Field>),
    Array(Vec<AstValue>),
    Set(Vec<AstValue>),
    Map(Vec<(AstValue, AstValue)>),
    TypeValue(AstType),
    Error(Box<AstValue>),
    /// `super(value, <type>)`.
    Super(Box<AstValue>, AstType),
    Some(Box<AstValue>),
    /// A value with a decorator, which may be empty (e.g., `1::` followed
    /// by no type).
    Decorated(Box<AstValue>, AstType),
    /// A value preceded by type declarations.
    Decls(Vec<Decl>, Box<AstValue>),
    /// Where Go's parser leaves a nil value (e.g., `{a:}` at the end of the
    /// input), which panics its analyzer.
    Nil,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Field {
    pub(crate) name: String,
    pub(crate) value: AstValue,
    pub(crate) opt: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Decl {
    /// `scope prefix="scope"`.
    Scope(String, String),
    /// `type name=type`.
    Type(TypeName, AstType),
}

/// `name`, or `prefix.name` or `prefix.name@version` of a type in a scope.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TypeName {
    pub(crate) prefix: Option<String>,
    pub(crate) name: String,
    pub(crate) version: Option<Version>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Version {
    Label(u32),
    /// The start of the type's identity in hex, after the `h`.
    Hash(String),
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Version::Label(l) => write!(f, "{l}"),
            Version::Hash(h) => write!(f, "h{h}"),
        }
    }
}

// The ASTs are dropped iteratively, so deeply nested ones don't overflow
// the stack.

impl Drop for AstType {
    fn drop(&mut self) {
        fn take(t: &mut AstType) -> AstType {
            std::mem::replace(t, AstType::Nil)
        }
        fn parts(t: &mut AstType, out: &mut Vec<AstType>) {
            match t {
                AstType::Record(fields) => {
                    out.extend(std::mem::take(fields).into_iter().map(|f| f.typ))
                }
                AstType::Union(types) => out.append(types),
                AstType::Map(k, v) => {
                    out.push(take(k));
                    out.push(take(v));
                }
                AstType::Array(t)
                | AstType::Set(t)
                | AstType::Error(t)
                | AstType::Super(t)
                | AstType::TableRef(_, t)
                | AstType::Option(t) => out.push(take(t)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        parts(self, &mut out);
        while let Some(mut t) = out.pop() {
            parts(&mut t, &mut out);
        }
    }
}

impl Drop for AstValue {
    fn drop(&mut self) {
        fn take(v: &mut AstValue) -> AstValue {
            std::mem::replace(v, AstValue::Nil)
        }
        fn parts(v: &mut AstValue, out: &mut Vec<AstValue>) {
            match v {
                AstValue::Record(fields) => {
                    out.extend(std::mem::take(fields).into_iter().map(|f| f.value))
                }
                AstValue::Array(vals) | AstValue::Set(vals) => out.append(vals),
                AstValue::Map(entries) => {
                    for (k, v) in std::mem::take(entries) {
                        out.push(k);
                        out.push(v);
                    }
                }
                AstValue::Error(v)
                | AstValue::Some(v)
                | AstValue::Super(v, _)
                | AstValue::Decorated(v, _)
                | AstValue::Decls(_, v) => out.push(take(v)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        parts(self, &mut out);
        while let Some(mut v) = out.pop() {
            parts(&mut v, &mut out);
        }
    }
}

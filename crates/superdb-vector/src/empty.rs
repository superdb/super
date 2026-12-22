//! Empty vectors of a type.
//!
//! Go source: `vector/empty.go`.

use crate::Kind;
use crate::types::{Primitive, Type, TypeView, is_unimplemented, view};

/// A vector of zero length with a type.  These are needed for recursive
/// types and for the members of a union with no values.
#[derive(Clone, Debug)]
pub struct Empty {
    pub(crate) typ: Type,
}

impl Empty {
    /// Go's `NewEmpty`.
    pub fn new(typ: Type) -> Empty {
        Empty { typ }
    }
}

/// Go's `kindOf`: the vector kind of a vector of type `typ`.
///
/// # Panics
///
/// Panics if no vector has type `typ` (e.g., `any`).
pub fn kind_of(typ: &Type) -> Kind {
    if is_unimplemented(typ) {
        // No values of these types exist so any kind will do.
        return Kind::Bytes;
    }
    match view(typ) {
        TypeView::Primitive(p) => {
            use Primitive::*;
            match p {
                Uint8 | Uint16 | Uint32 | Uint64 => Kind::Uint,
                Int8 | Int16 | Int32 | Int64 | Duration | Timestamp => Kind::Int,
                Float16 | Float32 | Float64 => Kind::Float,
                Bool => Kind::Bool,
                Bytes => Kind::Bytes,
                String => Kind::String,
                Ip => Kind::Ip,
                Uuid => Kind::Uuid,
                Net => Kind::Net,
                Type => Kind::Type,
                Null => Kind::Null,
                Missing => Kind::Missing,
                None => Kind::None,
                _ => panic!("{typ}"),
            }
        }
        TypeView::Record(_) => Kind::Record,
        TypeView::Array(_) => Kind::Array,
        TypeView::Set(_) => Kind::Set,
        TypeView::Map(..) => Kind::Map,
        TypeView::Union(_) => Kind::Union,
        TypeView::Enum(_) => Kind::Enum,
        TypeView::Error(_) => Kind::Error,
        TypeView::Super(_) => Kind::Super,
        TypeView::Option(_) => Kind::Option,
        TypeView::Named(_, inner) | TypeView::Ref(_, inner) => {
            crate::stack::grow(|| kind_of(inner))
        }
        TypeView::Decimal => Kind::Bytes,
    }
}

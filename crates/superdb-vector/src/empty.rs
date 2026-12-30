//! Empty vectors of a type.
//!
//! Go source: `vector/empty.go`.

use crate::types::{Context, Primitive, Type, TypeView, is_unimplemented, view};
use crate::{
    Any, Array, BytesTable, Enum, Error, Float, Int, Kind, Map, Named, NoneVec, OptionVec, Record,
    Set, StringVec, TypeValue, Uint, under,
};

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

/// `vec`, or if it's an [`Empty`] (which may be named), a vector of its type
/// with no values in the form of that type's vectors (e.g., an [`Int`]), so
/// that code that matches on the form of a vector needn't handle an
/// [`Empty`].  The vectors nested in it are [`Empty`], as its type may be
/// recursive.
///
/// An [`Empty`] of a union or super type stays one: a function applied to
/// no values of each member has no result type, and a super vector needs the
/// context of the query.
pub fn fill_empty(vec: &Any) -> Any {
    match vec {
        Any::Empty(e) => fill(&e.typ),
        Any::Named(n) if matches!(under(&n.any), Any::Empty(_)) => fill(&n.typ),
        _ => vec.clone(),
    }
}

fn fill(typ: &Type) -> Any {
    let empty = |t: &Type| -> Any { Empty::new(t.clone()).into() };
    let t = || typ.clone();
    if is_unimplemented(typ) && !matches!(view(typ), TypeView::Named(..)) {
        return empty(typ);
    }
    match view(typ) {
        TypeView::Primitive(p) => {
            use Primitive::*;
            match p {
                Uint8 | Uint16 | Uint32 | Uint64 => Uint::new(t(), vec![]).into(),
                Int8 | Int16 | Int32 | Int64 | Duration | Timestamp => Int::new(t(), vec![]).into(),
                Float16 | Float32 | Float64 => Float::new(t(), vec![]).into(),
                Bool => crate::Bool::new(Default::default()).into(),
                Bytes => crate::Bytes::new(BytesTable::new_empty(0)).into(),
                String => StringVec::new_empty(0).into(),
                Ip => crate::Ip::new(vec![]).into(),
                Uuid => crate::Uuid::new(vec![]).into(),
                Net => crate::Net::new(vec![]).into(),
                Type => TypeValue::new_empty(&Context::new()).into(),
                Null => crate::Null::new(0).into(),
                Missing => crate::Missing::new(0).into(),
                None => NoneVec::new(0).into(),
                _ => empty(typ),
            }
        }
        TypeView::Record(fields) => {
            let fields = fields.iter().map(|f| empty(&f.ty)).collect();
            Record::new(t(), fields, 0).into()
        }
        TypeView::Array(inner) => Array::new(t(), vec![0], empty(inner)).into(),
        TypeView::Set(inner) => Set::new(t(), vec![0], empty(inner)).into(),
        TypeView::Map(k, v) => Map::new(t(), vec![0], empty(k), empty(v)).into(),
        TypeView::Enum(_) => Enum::new(t(), vec![]).into(),
        TypeView::Error(inner) => Error::new(t(), empty(inner)).into(),
        TypeView::Option(inner) => OptionVec::new_some(t(), empty(inner)).into(),
        TypeView::Named(_, inner) | TypeView::Ref(_, inner) => {
            Named::new(t(), crate::stack::grow(|| fill(inner))).into()
        }
        TypeView::Union(_) | TypeView::Super(_) | TypeView::Decimal => empty(typ),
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
                // No values have this type so any kind will do.
                All => Kind::Bytes,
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

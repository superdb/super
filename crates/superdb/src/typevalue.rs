//! Type values: the encoding of a type that doesn't depend on a typedefs
//! table (e.g., the body of a value of type `type`).
//!
//! Go source: `EncodeTypeValue` in `type.go`.  Decoding is
//! [`Context::decode_type_value`] (`context.go`).

use std::collections::HashMap;

use crate::context::Context;
use crate::error::{Error, Result};
use crate::types::{NamedType, Type};
use crate::varint::{put_name, put_uvarint};

pub(crate) const TV_RECORD: u8 = 48;
pub(crate) const TV_ARRAY: u8 = 49;
pub(crate) const TV_SET: u8 = 50;
pub(crate) const TV_MAP: u8 = 51;
pub(crate) const TV_UNION: u8 = 52;
pub(crate) const TV_ENUM: u8 = 53;
pub(crate) const TV_ERROR: u8 = 54;
pub(crate) const TV_NAME_DEF: u8 = 55;
pub(crate) const TV_NAME_REF: u8 = 56;
pub(crate) const TV_SUPER: u8 = 57;
pub(crate) const TV_OPTION: u8 = 58;
pub(crate) const TV_DECIMAL: u8 = 59;
pub(crate) const TV_REF: u8 = 60;

/// Returns the type value of `ty` (Go's `EncodeTypeValue`).  The first
/// occurrence of a named type is its definition and later ones refer to
/// it.  It fails if `ty` binds a name to two types, which can't happen for
/// a type of one context.
pub fn encode_type_value(ty: &Type) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    append(&mut buf, ty, &mut HashMap::new(), None)?;
    Ok(buf)
}

/// Like [`encode_type_value`], but fails if the type is nested more than
/// `max` deep: [`crate::typedefs::MAX_TYPE_DEPTH`] for writers, and
/// [`crate::typedefs::MAX_FUSED_TYPE_DEPTH`], as much as a reader decodes,
/// otherwise.
pub(crate) fn encode_type_value_checked(ty: &Type, max: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    append(&mut buf, ty, &mut HashMap::new(), Some((0, max)))?;
    Ok(buf)
}

/// The type value of a fused type for a super footer, or nothing if it's
/// nested more deeply than a reader allows (in a browser, where the limit
/// is lower), as for a super frame with no values.
pub fn encode_fused_type_value(ty: &Type) -> Vec<u8> {
    match encode_type_value_checked(ty, crate::typedefs::MAX_FUSED_TYPE_DEPTH) {
        Ok(b) => b,
        Err(e) => {
            // A type of one context binds each name once, so depth is the
            // only reason it can't be encoded.
            debug_assert!(!matches!(e, Error::Redefined(_)), "{e}");
            Vec::new()
        }
    }
}

/// Returns the type value of a named type.
pub(crate) fn encode_named(named: &NamedType) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut defs = HashMap::new();
    defs.insert(named.name().to_string(), named.inner().clone());
    buf.push(TV_NAME_DEF);
    put_name(&mut buf, named.name());
    append(&mut buf, named.inner(), &mut defs, None)?;
    Ok(buf)
}

/// Appends the type value of `ty`.  If `depth` is given, it's that of
/// `ty` in the type value and the most it may be.
fn append(
    buf: &mut Vec<u8>,
    ty: &Type,
    defs: &mut HashMap<String, Type>,
    depth: Option<(usize, usize)>,
) -> Result<()> {
    if let Some((d, max)) = depth {
        if d > max {
            return Err(Error::msg(format!(
                "type value nested more than {max} deep"
            )));
        }
    }
    let depth = depth.map(|(d, max)| (d + 1, max));
    crate::stack::grow(|| {
        match ty {
            Type::Primitive(p) => buf.push(p.id() as u8),
            Type::Named(named) => {
                if let Some(prev) = defs.get(named.name()) {
                    if prev != named.inner() {
                        return Err(Error::Redefined(named.name().to_string()));
                    }
                    buf.push(TV_NAME_REF);
                    put_name(buf, named.name());
                } else {
                    defs.insert(named.name().to_string(), named.inner().clone());
                    buf.push(TV_NAME_DEF);
                    put_name(buf, named.name());
                    append(buf, named.inner(), defs, depth)?;
                }
            }
            Type::Record(fields) => {
                buf.push(TV_RECORD);
                put_uvarint(buf, fields.len() as u64);
                for f in fields.iter() {
                    put_name(buf, &f.name);
                    append(buf, &f.ty, defs, depth)?;
                }
            }
            Type::Array(t) => {
                buf.push(TV_ARRAY);
                append(buf, t, defs, depth)?;
            }
            Type::Set(t) => {
                buf.push(TV_SET);
                append(buf, t, defs, depth)?;
            }
            Type::Map(kv) => {
                buf.push(TV_MAP);
                append(buf, &kv.0, defs, depth)?;
                append(buf, &kv.1, defs, depth)?;
            }
            Type::Union(types) => {
                buf.push(TV_UNION);
                put_uvarint(buf, types.len() as u64);
                for t in types.iter() {
                    append(buf, t, defs, depth)?;
                }
            }
            Type::Enum(symbols) => {
                buf.push(TV_ENUM);
                put_uvarint(buf, symbols.len() as u64);
                for s in symbols.iter() {
                    put_name(buf, s);
                }
            }
            Type::Error(t) => {
                buf.push(TV_ERROR);
                append(buf, t, defs, depth)?;
            }
            Type::Super(t) => {
                buf.push(TV_SUPER);
                append(buf, t, defs, depth)?;
            }
            Type::Ref(r) => {
                buf.push(TV_REF);
                buf.extend_from_slice(&r.0);
                append(buf, &r.1, defs, depth)?;
            }
            Type::Option(t) => {
                buf.push(TV_OPTION);
                append(buf, t, defs, depth)?;
            }
            Type::Decimal(d) => {
                buf.push(TV_DECIMAL);
                put_uvarint(buf, u64::from(d.0));
                put_uvarint(buf, u64::from(d.1));
            }
        }
        Ok(())
    })
}

/// Decodes the type value in `buf`, which must hold exactly one type value,
/// into a type of `sctx` (see [`Context::decode_type_value`]).
pub fn decode_type_value(sctx: &Context, buf: &[u8]) -> Result<Type> {
    let (t, rest) = sctx.decode_type_value(buf)?;
    if !rest.is_empty() {
        return Err(Error::malformed("extra bytes after type value"));
    }
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Field, Primitive};

    #[test]
    fn roundtrip() {
        let sctx = Context::new();
        let point = sctx
            .lookup_type_named(
                "Point",
                &sctx.must_lookup_type_record(vec![Field::new("x", Type::FLOAT64)]),
            )
            .unwrap();
        let t = sctx.must_lookup_type_record(vec![
            Field::new("a", point.clone()),
            Field::new("b", sctx.lookup_type_array(&point)),
            Field::new("c", sctx.must_lookup_type_union(&[Type::INT64, Type::NULL])),
            Field::new(
                "d",
                sctx.lookup_type_map(&Type::STRING, &sctx.lookup_type_option(&Type::BYTES)),
            ),
            Field::new("e", sctx.super_all()),
        ]);
        let tv = encode_type_value(&t).unwrap();
        // The second occurrence of Point is a reference.
        assert_eq!(tv.iter().filter(|&&b| b == TV_NAME_REF).count(), 1);
        assert_eq!(decode_type_value(&sctx, &tv).unwrap(), t);
        // Decoding into another context makes an equal type there.
        let other = Context::new();
        let u = decode_type_value(&other, &tv).unwrap();
        assert!(other.is_local(&u));
        assert_eq!(u, t);
        assert_eq!(
            decode_type_value(&sctx, &[Primitive::String.id() as u8]).unwrap(),
            Type::STRING
        );
        assert!(decode_type_value(&sctx, &[TV_NAME_REF, 1, b'x']).is_err());
    }

    #[test]
    fn self_reference() {
        let int64 = Primitive::Int64.id() as u8;
        // E=(L=int64)|(N=E): N names E, which refers to N through a union.
        let tv = [
            &[TV_NAME_DEF, 1, b'E', TV_UNION, 2][..],
            &[TV_NAME_DEF, 1, b'L', int64],
            &[TV_NAME_DEF, 1, b'N', TV_NAME_REF, 1, b'E'],
        ]
        .concat();
        let t = decode_type_value(&Context::new(), &tv).unwrap();
        assert_eq!(format!("{t:?}"), "E=(L=int64)|(N=E)");
        assert_eq!(encode_type_value(&t).unwrap(), tv);
        // A=B where B=A is no type at all.
        let tv = [
            TV_NAME_DEF,
            1,
            b'A',
            TV_NAME_DEF,
            1,
            b'B',
            TV_NAME_REF,
            1,
            b'A',
        ];
        assert!(decode_type_value(&Context::new(), &tv).is_err());
        assert!(decode_type_value(
            &Context::new(),
            &[TV_NAME_DEF, 1, b'A', TV_NAME_REF, 1, b'A']
        )
        .is_err());
    }

    #[test]
    fn union_member_twice() {
        // A union with a member twice is malformed (its vectors can't be
        // built); with two different members it's a union.
        let int64 = Primitive::Int64.id() as u8;
        let string = Primitive::String.id() as u8;
        let sctx = Context::new();
        assert!(decode_type_value(&sctx, &[TV_UNION, 2, int64, string]).is_ok());
        let err = decode_type_value(&sctx, &[TV_UNION, 2, int64, int64]).unwrap_err();
        assert_eq!(err.to_string(), "malformed BSUP: union has a member twice");
    }
}

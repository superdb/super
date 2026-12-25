//! Type values: the encoding of a type that doesn't depend on a typedefs
//! table (e.g., the body of a value of type `type`).
//!
//! Go source: `EncodeTypeValue` in `type.go`.  Decoding is
//! [`Context::decode_type_value`] (`context.go`).

use std::collections::HashMap;
use std::sync::Arc;

use crate::context::Context;
use crate::error::{Error, Result};
use crate::identity::{Def, Graph};
use crate::typedefs::{MAX_ENUM_SYMBOLS, MAX_RECORD_FIELDS, MAX_UNION_TYPES};
use crate::types::{NamedType, Primitive, Type};
use crate::varint::{put_name, put_uvarint, Cursor};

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
pub(crate) const TV_SCOPED_DEF: u8 = 61;
pub(crate) const TV_SCOPED_REF: u8 = 62;

/// Whether the type value `tv` may contain types in scopes.  It's true for
/// all that do and, since it looks for their code anywhere, a few that don't.
pub(crate) fn may_have_scopes(tv: &[u8]) -> bool {
    tv.contains(&TV_SCOPED_DEF)
}

/// The named types defined so far in a type value being encoded.
#[derive(Default)]
struct Defs {
    global: HashMap<String, Type>,
    /// The index of the definition of each type in a scope, by its type ID.
    scoped: HashMap<u32, u64>,
    /// The types in scopes, in order of their definitions.
    types: Vec<Arc<NamedType>>,
    /// Whether to write labels.
    labels: bool,
}

/// Returns the type value of `ty` (Go's `EncodeTypeValue`).  The first
/// occurrence of a named type is its definition and later ones refer to
/// it.  It fails if `ty` binds a name to two types, which can't happen for
/// a type of one context.
pub fn encode_type_value(ty: &Type) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    append(&mut buf, ty, &mut Defs::default(), None)?;
    Ok(buf)
}

/// Like [`encode_type_value`], but fails if the type is nested more than
/// `max` deep: [`crate::typedefs::MAX_TYPE_DEPTH`] for writers, and
/// [`crate::typedefs::MAX_FUSED_TYPE_DEPTH`], as much as a reader decodes,
/// otherwise.
pub(crate) fn encode_type_value_checked(ty: &Type, max: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    append(&mut buf, ty, &mut Defs::default(), Some((0, max)))?;
    Ok(buf)
}

/// Like [`encode_type_value_checked`], but also returns the types in scopes
/// that `ty` contains.
pub(crate) fn encode_scoped(ty: &Type, max: usize) -> Result<(Vec<u8>, Vec<Arc<NamedType>>)> {
    let mut buf = Vec::new();
    let mut defs = Defs::default();
    append(&mut buf, ty, &mut defs, Some((0, max)))?;
    Ok((buf, defs.types))
}

/// The type value of a fused type for a super footer, or nothing if it's
/// nested more deeply than a reader allows (in a browser, where the limit
/// is lower), as for a super frame with no values.  Unlike other type
/// values, it has the lowest label of each type in a scope.
pub fn encode_fused_type_value(ty: &Type) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut defs = Defs {
        labels: true,
        ..Defs::default()
    };
    let depth = Some((0, crate::typedefs::MAX_FUSED_TYPE_DEPTH));
    match append(&mut buf, ty, &mut defs, depth) {
        Ok(()) => buf,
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
    let mut defs = Defs::default();
    defs.global
        .insert(named.name().to_string(), named.inner().clone());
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
    defs: &mut Defs,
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
            Type::Named(named) if !named.scope().is_empty() => {
                if let Some(&i) = defs.scoped.get(&named.id()) {
                    buf.push(TV_SCOPED_REF);
                    put_uvarint(buf, i);
                    return Ok(());
                }
                defs.scoped.insert(named.id(), defs.types.len() as u64);
                defs.types.push(named.clone());
                buf.push(TV_SCOPED_DEF);
                put_name(buf, named.scope());
                put_name(buf, named.name());
                let label = match defs.labels {
                    true => named.labels().first().copied().unwrap_or(0),
                    false => 0,
                };
                put_uvarint(buf, u64::from(label));
                append(buf, named.inner(), defs, depth)?;
            }
            Type::Named(named) => {
                if let Some(prev) = defs.global.get(named.name()) {
                    if prev != named.inner() {
                        return Err(Error::Redefined(named.name().to_string()));
                    }
                    buf.push(TV_NAME_REF);
                    put_name(buf, named.name());
                } else {
                    defs.global
                        .insert(named.name().to_string(), named.inner().clone());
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

/// Decodes the type value at the start of `tv`, which may contain types in
/// scopes, into a type of `sctx` and returns it and the bytes after it.  A
/// label is an error unless `labels` is set.
pub(crate) fn decode_scoped<'a>(
    sctx: &Context,
    tv: &'a [u8],
    labels: bool,
) -> Result<(Type, &'a [u8])> {
    let mut d = Decoder {
        sctx,
        graph: Graph::new(sctx, false),
        c: Cursor::new(tv),
        global: HashMap::new(),
        scoped: Vec::new(),
        labels,
    };
    let malformed = |e| match e {
        Error::Message(m) => Error::Malformed(m),
        e => e,
    };
    let node = d.decode(0).map_err(malformed)?;
    d.graph.finish().map_err(malformed)?;
    let t = d.graph.resolve(node).map_err(malformed)?;
    Ok((t, d.c.buf))
}

struct Decoder<'a, 'b> {
    sctx: &'b Context,
    graph: Graph,
    c: Cursor<'a>,
    /// The global types defined so far.
    global: HashMap<String, usize>,
    /// The types in scopes defined so far.
    scoped: Vec<usize>,
    labels: bool,
}

impl Decoder<'_, '_> {
    fn decode(&mut self, depth: usize) -> Result<usize> {
        crate::stack::grow(|| {
            if depth > crate::typedefs::MAX_FUSED_TYPE_DEPTH {
                return Err(Error::malformed(crate::TYPE_TOO_DEEP));
            }
            let depth = depth + 1;
            let bad = || Error::malformed("bad type value encoding");
            match self.c.byte()? {
                TV_NAME_DEF => {
                    let name = self.c.name()?;
                    self.define("".into(), name, 0, depth)
                }
                TV_NAME_REF => {
                    let name = self.c.name()?;
                    if let Some(&d) = self.global.get(&name) {
                        return Ok(self.graph.named(d));
                    }
                    match self.sctx.lookup_by_name(&name) {
                        Some(t) => Ok(self.graph.typ(t)),
                        None => Err(Error::malformed(format!(
                            "reference to undefined type name {name:?}"
                        ))),
                    }
                }
                TV_SCOPED_DEF => {
                    let scope = self.c.name()?;
                    let name = self.c.name()?;
                    let label = self.c.uvarint_u32()?;
                    if scope.is_empty() {
                        return Err(Error::malformed("empty scope"));
                    }
                    if label != 0 && !self.labels {
                        return Err(Error::malformed("type value has a label"));
                    }
                    self.define(scope, name, label, depth)
                }
                TV_SCOPED_REF => {
                    let i = self.c.uvarint()?;
                    match usize::try_from(i).ok().and_then(|i| self.scoped.get(i)) {
                        Some(&d) => Ok(self.graph.named(d)),
                        None => Err(bad()),
                    }
                }
                TV_RECORD => {
                    let n = self.c.len()?;
                    if n > MAX_RECORD_FIELDS {
                        return Err(bad());
                    }
                    let mut fields = Vec::with_capacity(n.min(1024));
                    for _ in 0..n {
                        let name = self.c.name()?;
                        fields.push((name, self.decode(depth)?));
                    }
                    self.graph.record(fields)
                }
                code @ (TV_ARRAY | TV_SET | TV_ERROR | TV_SUPER | TV_OPTION) => {
                    let inner = self.decode(depth)?;
                    self.graph.wrapped(code, inner)
                }
                TV_MAP => {
                    let key = self.decode(depth)?;
                    let val = self.decode(depth)?;
                    Ok(self.graph.map(key, val))
                }
                TV_UNION => {
                    let n = self.c.len()?;
                    if n > MAX_UNION_TYPES {
                        return Err(bad());
                    }
                    let mut members = Vec::with_capacity(n.min(1024));
                    for _ in 0..n {
                        members.push(self.decode(depth)?);
                    }
                    self.graph.union(members)
                }
                TV_REF => {
                    let table: [u8; 16] = self.c.bytes(16)?.try_into().map_err(|_| bad())?;
                    let key = self.decode(depth)?;
                    Ok(self.graph.ref_type(table, key))
                }
                TV_ENUM => {
                    let n = self.c.len()?;
                    if n > MAX_ENUM_SYMBOLS {
                        return Err(bad());
                    }
                    let mut symbols = Vec::new();
                    for _ in 0..n {
                        symbols.push(self.c.name()?);
                    }
                    Ok(self.graph.typ(self.sctx.lookup_type_enum(symbols)))
                }
                TV_DECIMAL => {
                    let precision = self.c.uvarint()?;
                    let scale = self.c.uvarint()?;
                    crate::check_decimal(precision, scale).map_err(|_| bad())?;
                    let t = self
                        .sctx
                        .lookup_type_decimal(precision as u32, scale as u32);
                    Ok(self.graph.typ(t))
                }
                id => match Primitive::from_id(u32::from(id)) {
                    Some(p) => Ok(self.graph.typ(Type::Primitive(p))),
                    None => Err(Error::malformed(format!("bad type value code {id}"))),
                },
            }
        })
    }

    fn define(&mut self, scope: String, name: String, label: u32, depth: usize) -> Result<usize> {
        let global = scope.is_empty();
        let d = self.graph.declare(Def {
            scope: scope.into(),
            name: name.clone(),
            labels: vec![label],
            claim: None,
        });
        if global {
            if let Some(prev) = self.global.insert(name, d) {
                if !self.graph.has_definition(prev) {
                    return Err(Error::malformed("named type is used in its own definition"));
                }
            }
        } else {
            self.scoped.push(d);
        }
        let inner = self.decode(depth)?;
        self.graph.define(d, inner)?;
        Ok(self.graph.named(d))
    }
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
    use crate::types::Field;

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

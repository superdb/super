//! Encoding of column frames.
//!
//! The values of a column frame are gathered by type into a [`Column`] for
//! each type, a tree of vectors under construction that mirrors the type,
//! and the frame is encoded from the columns as
//! [`super::column::decode_column_frame`] decodes it: the locators
//! describe the vectors in depth-first order, with the segments of each
//! laid out in the data section in the same order.
//!
//! The choices an encoder is free to make follow SuperDB's.  A vector of
//! numbers, strings, bytes, addresses, or networks is a const vector if its
//! values are all the same and a dict vector if they repeat and no more
//! than 256 are distinct, and the bytes of strings and floats are
//! compressed with LZ4 if that makes them smaller.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use super::zonemap::{compare_floats, compare_nets};
use super::{intcomp, lz4};
use crate::error::{Error, Result};
use crate::typedefs::TypeDefsEncoder;
use crate::types::{NamedType, Primitive, Type};
use crate::value::Value;
use crate::varint::{put_body, put_int, put_uint, put_uvarint};

const KIND_PLAIN: u8 = 0;
const KIND_CONST: u8 = 1;
const KIND_DICT: u8 = 2;
const KIND_NONE: u8 = 3;

/// The most values a dict vector may have, as each value is indexed by a
/// byte.
const MAX_DICT: usize = 256;

/// Returns true if values of type `ty` can be in a column frame.  (The
/// values of some primitive types, like `int128` and `decimal`, have no
/// vector encoding yet.)
pub(crate) fn has_vector_encoding(ty: &Type) -> bool {
    fn check<'a>(ty: &'a Type, seen: &mut Vec<&'a Arc<NamedType>>) -> bool {
        crate::stack::grow(|| {
            use Primitive as P;
            match ty {
                Type::Primitive(p) => matches!(
                    p,
                    P::Uint8
                        | P::Uint16
                        | P::Uint32
                        | P::Uint64
                        | P::Int8
                        | P::Int16
                        | P::Int32
                        | P::Int64
                        | P::Duration
                        | P::Timestamp
                        | P::Float16
                        | P::Float32
                        | P::Float64
                        | P::Bool
                        | P::Bytes
                        | P::String
                        | P::Ip
                        | P::Net
                        | P::Uuid
                        | P::Type
                        | P::Null
                        | P::Missing
                        | P::None
                ),
                Type::Record(fields) => fields.iter().all(|f| check(&f.ty, seen)),
                Type::Array(t) | Type::Set(t) | Type::Error(t) | Type::Option(t) => check(t, seen),
                Type::Map(kv) => check(&kv.0, seen) && check(&kv.1, seen),
                Type::Union(types) => types.iter().all(|t| check(t, seen)),
                Type::Enum(_) => true,
                Type::Ref(r) => check(&r.1, seen),
                Type::Named(n) => {
                    if seen.iter().any(|s| Arc::ptr_eq(s, n)) {
                        return true;
                    }
                    seen.push(n);
                    check(n.inner(), seen)
                }
                // The values of super(all) are held as their bodies.
                Type::Super(t) => **t == Type::ALL || check(t, seen),
                Type::Decimal(..) => false,
            }
        })
    }
    check(ty, &mut Vec::new())
}

/// The depth of the deepest vector of the values of `ty`, as a reader
/// counts it: one for the vector of the values, and one more for each
/// level of vectors inside it, where a vector of primitive values or
/// enums may be a dict vector, with a vector of its values inside it.  The
/// vectors of a named type inside itself are counted once (their depth
/// depends on the values).
pub(crate) fn vector_depth(ty: &Type) -> usize {
    fn depth<'a>(ty: &'a Type, seen: &mut Vec<&'a Arc<NamedType>>) -> usize {
        crate::stack::grow(|| {
            1 + match ty {
                Type::Primitive(_) | Type::Enum(_) | Type::Decimal(..) => 1,
                Type::Record(fields) => {
                    fields.iter().map(|f| depth(&f.ty, seen)).max().unwrap_or(0)
                }
                Type::Array(t)
                | Type::Set(t)
                | Type::Error(t)
                | Type::Option(t)
                | Type::Super(t) => depth(t, seen),
                Type::Map(kv) => depth(&kv.0, seen).max(depth(&kv.1, seen)),
                Type::Union(types) => types.iter().map(|t| depth(t, seen)).max().unwrap_or(0),
                Type::Ref(r) => depth(&r.1, seen),
                Type::Named(n) => {
                    if seen.iter().any(|s| Arc::ptr_eq(s, n)) {
                        return 0;
                    }
                    seen.push(n);
                    let d = depth(n.inner(), seen);
                    seen.pop();
                    d
                }
            }
        })
    }
    depth(ty, &mut Vec::new())
}

fn mismatch(v: &Value) -> Error {
    Error::msg(format!("value {v} doesn't have the type of its vector"))
}

/// The vectors of the values of a type as they're gathered.
pub(crate) enum Column {
    /// Integers, durations, and timestamps, held as 64 bits.
    Ints {
        signed: bool,
        vals: Vec<u64>,
    },
    Floats {
        ty: Primitive,
        vals: Vec<f64>,
    },
    Bools(Vec<bool>),
    /// Values held as bytes with the offset of the end of each (after an
    /// initial offset of zero): strings, bytes, addresses, networks,
    /// UUIDs, and the bodies of the values of `super(all)`.
    Bytes {
        ty: Primitive,
        bytes: Vec<u8>,
        offsets: Vec<u32>,
    },
    /// Type values, which are entered in the frame's type values table
    /// when the frame is encoded, in the order SuperDB enters them.
    Types(Vec<Type>),
    /// The values of a type with one value: `null`, `missing`, or `none`.
    Unit(usize),
    Record {
        len: usize,
        fields: Vec<Column>,
    },
    /// Arrays and sets, with the offset of the end of each in `elems`.
    List {
        set: bool,
        offsets: Vec<u32>,
        elems: Box<Column>,
    },
    Map {
        offsets: Vec<u32>,
        keys: Box<Column>,
        vals: Box<Column>,
    },
    Union {
        types: Arc<[Type]>,
        tags: Vec<u32>,
        members: Vec<Column>,
    },
    Enum(Vec<u64>),
    Error(Box<Column>),
    /// The values of a named type, whose column is made when the first
    /// value arrives since the type may refer to itself.
    Named {
        named: Arc<NamedType>,
        inner: Option<Box<Column>>,
    },
    /// The values of a ref type: its keys.
    Ref {
        len: usize,
        inner: Box<Column>,
    },
    Super {
        all: bool,
        inner: Box<Column>,
        /// Entered in the frame's type values table as `Types` are.
        subtypes: Vec<Type>,
    },
    /// Options, with a tag of 1 for each that's none and the values of the
    /// rest in `inner`.
    Option {
        tags: Vec<u32>,
        nones: usize,
        inner: Box<Column>,
    },
}

impl Column {
    /// Returns an empty column for values of type `ty`, which must have a
    /// vector encoding (see [`has_vector_encoding`]).
    pub(crate) fn new(ty: &Type) -> Column {
        crate::stack::grow(|| {
            use Primitive as P;
            match ty {
                Type::Primitive(p) => match p {
                    P::Uint8 | P::Uint16 | P::Uint32 | P::Uint64 => Column::Ints {
                        signed: false,
                        vals: Vec::new(),
                    },
                    P::Int8 | P::Int16 | P::Int32 | P::Int64 | P::Duration | P::Timestamp => {
                        Column::Ints {
                            signed: true,
                            vals: Vec::new(),
                        }
                    }
                    P::Float16 | P::Float32 | P::Float64 => Column::Floats {
                        ty: *p,
                        vals: Vec::new(),
                    },
                    P::Bool => Column::Bools(Vec::new()),
                    P::Type => Column::Types(Vec::new()),
                    P::Null | P::Missing | P::None => Column::Unit(0),
                    _ => Column::Bytes {
                        ty: *p,
                        bytes: Vec::new(),
                        offsets: vec![0],
                    },
                },
                Type::Record(fields) => Column::Record {
                    len: 0,
                    fields: fields.iter().map(|f| Column::new(&f.ty)).collect(),
                },
                Type::Array(elem) | Type::Set(elem) => Column::List {
                    set: matches!(ty, Type::Set(_)),
                    offsets: vec![0],
                    elems: Box::new(Column::new(elem)),
                },
                Type::Map(kv) => Column::Map {
                    offsets: vec![0],
                    keys: Box::new(Column::new(&kv.0)),
                    vals: Box::new(Column::new(&kv.1)),
                },
                Type::Union(types) => Column::Union {
                    types: types.iter().cloned().collect(),
                    tags: Vec::new(),
                    members: types.iter().map(Column::new).collect(),
                },
                Type::Enum(_) => Column::Enum(Vec::new()),
                // Decimals have no vector encoding, so no values are appended.
                Type::Decimal(..) => Column::Unit(0),
                Type::Error(inner) => Column::Error(Box::new(Column::new(inner))),
                Type::Named(n) => Column::Named {
                    named: n.clone(),
                    inner: None,
                },
                Type::Ref(r) => Column::Ref {
                    len: 0,
                    inner: Box::new(Column::new(&r.1)),
                },
                Type::Super(sup) => {
                    let all = **sup == Type::ALL;
                    Column::Super {
                        all,
                        inner: Box::new(Column::new(sup)),
                        subtypes: Vec::new(),
                    }
                }
                Type::Option(inner) => Column::Option {
                    tags: Vec::new(),
                    nones: 0,
                    inner: Box::new(Column::new(inner)),
                },
            }
        })
    }

    /// Appends `v`, whose type is the column's.  `types` is the frame's
    /// table of the types of type values and of the values of super types.
    pub(crate) fn append(&mut self, v: &Value, types: &mut TypeDefsEncoder) -> Result<()> {
        crate::stack::grow(|| {
            match (self, v) {
                (Column::Ints { vals, .. }, v) => vals.push(match v {
                    Value::Uint8(x) => u64::from(*x),
                    Value::Uint16(x) => u64::from(*x),
                    Value::Uint32(x) => u64::from(*x),
                    Value::Uint64(x) => *x,
                    Value::Int8(x) => i64::from(*x) as u64,
                    Value::Int16(x) => i64::from(*x) as u64,
                    Value::Int32(x) => i64::from(*x) as u64,
                    Value::Int64(x) | Value::Duration(x) | Value::Timestamp(x) => *x as u64,
                    _ => return Err(mismatch(v)),
                }),
                (Column::Floats { vals, .. }, v) => vals.push(match v {
                    Value::Float16(x) | Value::Float32(x) => f64::from(*x),
                    Value::Float64(x) => *x,
                    _ => return Err(mismatch(v)),
                }),
                (Column::Bools(vals), Value::Bool(x)) => vals.push(*x),
                (Column::Bytes { bytes, offsets, .. }, v) => {
                    match v {
                        Value::String(s) => bytes.extend_from_slice(s.as_bytes()),
                        Value::Bytes(b) => bytes.extend_from_slice(b),
                        Value::Uuid(u) => bytes.extend_from_slice(u),
                        Value::Ip(_) => v.encode_body(bytes)?,
                        // A network is its address followed by the length of
                        // its prefix (the binary form of Go's netip.Prefix)
                        // rather than its body, which is its address, masked
                        // by its prefix as it is here, followed by its mask.
                        Value::Net(_, prefix) => {
                            let mut body = Vec::new();
                            v.encode_body(&mut body)?;
                            bytes.extend_from_slice(&body[..body.len() / 2]);
                            bytes.push(*prefix);
                        }
                        _ => return Err(mismatch(v)),
                    }
                    offsets.push(offset(bytes.len())?);
                }
                // `types` checks that the type can be entered in a table.
                (Column::Types(ts), Value::Type(t)) => {
                    types.lookup_type(t)?;
                    ts.push(t.clone());
                }
                (Column::Unit(n), Value::Null | Value::Missing | Value::None) => *n += 1,
                (Column::Record { len, fields }, Value::Record(vals)) => {
                    if fields.len() != vals.len() {
                        return Err(mismatch(v));
                    }
                    for (f, (_, v)) in fields.iter_mut().zip(vals) {
                        f.append(v, types)?;
                    }
                    *len += 1;
                }
                (
                    Column::List {
                        set,
                        offsets,
                        elems,
                    },
                    Value::Array(_, vals) | Value::Set(_, vals),
                ) => {
                    let mut n = vals.len();
                    if *set && vals.len() > 1 {
                        // The elements of a set are in the order of their
                        // encodings as rows, without duplicates, as they are
                        // in a row frame.  (One element needs no sorting,
                        // which would take time quadratic in the depth of
                        // nested sets.)
                        let mut keyed = vals
                            .iter()
                            .map(|v| Ok((row(v)?, v)))
                            .collect::<Result<Vec<_>>>()?;
                        keyed.sort_by(|a, b| a.0.cmp(&b.0));
                        keyed.dedup_by(|a, b| a.0 == b.0);
                        n = keyed.len();
                        for (_, v) in keyed {
                            elems.append(v, types)?;
                        }
                    } else {
                        for v in vals {
                            elems.append(v, types)?;
                        }
                    }
                    let end = offsets.last().copied().unwrap_or(0) as usize + n;
                    offsets.push(offset(end)?);
                }
                (
                    Column::Map {
                        offsets,
                        keys,
                        vals,
                    },
                    Value::Map(_, _, entries),
                ) => {
                    // The entries of a map are in the order of the encodings
                    // of their keys as rows, with the first entry of each key,
                    // as they are in a row frame.  (One entry needs no
                    // sorting.)
                    let n = if entries.len() > 1 {
                        let mut keyed = entries
                            .iter()
                            .map(|(k, v)| Ok((row(k)?, k, v)))
                            .collect::<Result<Vec<_>>>()?;
                        keyed.sort_by(|a, b| a.0.cmp(&b.0));
                        keyed.dedup_by(|a, b| a.0 == b.0);
                        let n = keyed.len();
                        for (_, k, v) in keyed {
                            keys.append(k, types)?;
                            vals.append(v, types)?;
                        }
                        n
                    } else {
                        for (k, v) in entries {
                            keys.append(k, types)?;
                            vals.append(v, types)?;
                        }
                        entries.len()
                    };
                    let end = offsets.last().copied().unwrap_or(0) as usize + n;
                    offsets.push(offset(end)?);
                }
                (
                    Column::Union {
                        types: members_of,
                        tags,
                        members,
                    },
                    Value::Union(_, inner),
                ) => {
                    let tag = member(members_of, inner).ok_or_else(|| mismatch(v))?;
                    members[tag].append(inner, types)?;
                    tags.push(tag as u32);
                }
                (Column::Enum(vals), Value::Enum(_, k)) => vals.push(u64::from(*k)),
                (Column::Error(col), Value::Error(inner)) => col.append(inner, types)?,
                (Column::Ref { len, inner: col }, Value::Ref(_, inner)) => {
                    col.append(inner, types)?;
                    *len += 1;
                }
                (Column::Named { named, inner: col }, Value::Named(_, inner)) => col
                    .get_or_insert_with(|| Box::new(Column::new(named.inner())))
                    .append(inner, types)?,
                (
                    Column::Super {
                        all,
                        inner: col,
                        subtypes,
                    },
                    Value::Super(_, inner, sub),
                ) => {
                    if *all {
                        // The value is held as its body.
                        let Column::Bytes { bytes, offsets, .. } = &mut **col else {
                            unreachable!()
                        };
                        inner.encode_body(bytes)?;
                        offsets.push(offset(bytes.len())?);
                    } else {
                        col.append(inner, types)?;
                    }
                    types.lookup_type(sub)?;
                    subtypes.push(sub.clone());
                }
                (Column::Option { tags, nones, inner }, Value::Option(_, opt)) => match opt {
                    Some(v) => {
                        inner.append(v, types)?;
                        tags.push(0);
                    }
                    None => {
                        *nones += 1;
                        tags.push(1);
                    }
                },
                (_, v) => return Err(mismatch(v)),
            }
            Ok(())
        })
    }
}

/// Returns the encoding of `v` in a row: its body after the body's length.
fn row(v: &Value) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    v.encode_body(&mut body)?;
    let mut row = Vec::with_capacity(body.len() + 2);
    put_body(&mut row, &body);
    Ok(row)
}

fn offset(n: usize) -> Result<u32> {
    u32::try_from(n).map_err(|_| Error::msg("too many bytes or values in a vector"))
}

/// Returns the index of the member of a union that's the type of `v`.
fn member(types: &[Type], v: &Value) -> Option<usize> {
    types.iter().position(|t| v.has_type(t))
}

/// The sections of a column frame that follow its header.
pub(crate) struct ColumnFrame {
    pub(crate) vector_typedefs: Vec<u8>,
    pub(crate) locators: Vec<u8>,
    pub(crate) data: Vec<u8>,
}

/// Encodes a column frame of the values in `roots`, which has the column
/// of each type of value with the type, where `tags` has the index in
/// `roots` of the column of each value in order.
///
/// The types of type values and of the subtypes of values of super types
/// are entered in `types`, the frame's type values table, as the vectors
/// are encoded, depth first, as SuperDB enters them.
pub(crate) fn encode_column_frame(
    roots: Vec<(Type, Column)>,
    tags: &[u32],
    types: &mut TypeDefsEncoder,
) -> Result<ColumnFrame> {
    let mut vtypes = TypeDefsEncoder::new();
    let mut e = Encoder {
        loc: Vec::new(),
        data: Vec::new(),
        types,
    };
    put_uvarint(&mut e.loc, roots.len() as u64);
    for (ty, _) in &roots {
        put_uvarint(&mut e.loc, u64::from(vtypes.lookup_type(ty)?));
    }
    if roots.len() > 1 {
        e.uint32s(tags);
    }
    for (_, col) in roots {
        e.vector(col)?;
    }
    Ok(ColumnFrame {
        vector_typedefs: vtypes.bytes(),
        locators: e.loc,
        data: e.data,
    })
}

struct Encoder<'a> {
    loc: Vec<u8>,
    data: Vec<u8>,
    /// The frame's type values table.
    types: &'a mut TypeDefsEncoder,
}

/// How the values of a vector of integers or strings are encoded.
enum Plan {
    Plain,
    /// All the values are the same.
    Const,
    /// The index of the first of each distinct value, the number of each,
    /// and the index in those of each value.
    Dict(Vec<usize>, Vec<u32>, Vec<u8>),
}

/// Returns how to encode the `n` values whose keys `key` returns.
fn plan<K: std::hash::Hash + Eq>(n: usize, key: impl Fn(usize) -> K) -> Plan {
    if n == 0 {
        return Plan::Plain;
    }
    let mut seen: HashMap<K, u8> = HashMap::new();
    let mut firsts = Vec::new();
    let mut counts: Vec<u32> = Vec::new();
    let mut index = Vec::with_capacity(n);
    for i in 0..n {
        let next = firsts.len();
        let k = match seen.entry(key(i)) {
            std::collections::hash_map::Entry::Occupied(e) => *e.get(),
            std::collections::hash_map::Entry::Vacant(e) => {
                // As in SuperDB, a dict has fewer values than the vector.
                if next == MAX_DICT || next + 1 == n {
                    return Plan::Plain;
                }
                firsts.push(i);
                counts.push(0);
                *e.insert(next as u8)
            }
        };
        counts[usize::from(k)] += 1;
        index.push(k);
    }
    if firsts.len() == 1 {
        Plan::Const
    } else {
        Plan::Dict(firsts, counts, index)
    }
}

impl Encoder<'_> {
    /// Appends a segment and its locator.  The segment is compressed if
    /// `compress` is set and that makes it smaller.
    fn segment(&mut self, bytes: &[u8], compress: bool) {
        if compress {
            if let Some(compressed) = lz4::compress(bytes) {
                self.loc.push(1);
                put_uvarint(&mut self.loc, bytes.len() as u64);
                put_uvarint(&mut self.loc, compressed.len() as u64);
                self.data.extend_from_slice(&compressed);
                return;
            }
        }
        self.loc.push(0);
        put_uvarint(&mut self.loc, bytes.len() as u64);
        self.data.extend_from_slice(bytes);
    }

    /// The IDs of `ts` in the frame's type values table.
    fn lookup_types(&mut self, ts: &[Type]) -> Result<Vec<u32>> {
        ts.iter().map(|t| self.types.lookup_type(t)).collect()
    }

    /// Appends a plain vector of type values.
    fn types(&mut self, ts: &[Type]) -> Result<()> {
        let ids = self.lookup_types(ts)?;
        self.loc.push(KIND_PLAIN);
        self.count(ids.len());
        self.uint32s(&ids);
        Ok(())
    }

    fn uint32s(&mut self, vals: &[u32]) {
        self.segment(&intcomp::compress_uint32s(vals), false);
    }

    fn count(&mut self, n: usize) {
        put_uvarint(&mut self.loc, n as u64);
    }

    /// Appends a const vector of `n` values with `body`.
    fn constant(&mut self, n: usize, body: &[u8]) {
        self.loc.push(KIND_CONST);
        self.count(n);
        put_uvarint(&mut self.loc, body.len() as u64 + 1);
        self.loc.extend_from_slice(body);
    }

    /// Appends a plain vector of integers, signed (as their bits) or
    /// unsigned, which Go compresses with different codecs.
    fn ints(&mut self, vals: &[u64], signed: bool) {
        self.loc.push(KIND_PLAIN);
        self.count(vals.len());
        let seg = if signed {
            intcomp::compress_int64s(vals)
        } else {
            intcomp::compress_uint64s(vals)
        };
        self.segment(&seg, false);
    }

    /// Appends a plain vector of floats.
    fn floats(&mut self, vals: &[f64]) {
        self.loc.push(KIND_PLAIN);
        self.count(vals.len());
        let bytes: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        self.segment(&bytes, true);
    }

    fn bytes(&mut self, bytes: &[u8], offsets: &[u32]) {
        self.loc.push(KIND_PLAIN);
        self.count(offsets.len() - 1);
        self.segment(bytes, true);
        self.uint32s(offsets);
    }

    fn dict(&mut self, counts: &[u32], index: &[u8]) {
        self.uint32s(counts);
        self.segment(index, false);
    }

    /// Appends a const vector of no values with no body.
    fn empty_const(&mut self) {
        self.loc.push(KIND_CONST);
        self.count(0);
        put_uvarint(&mut self.loc, 0);
    }

    /// Appends the vector of `col`.
    fn vector(&mut self, col: Column) -> Result<()> {
        crate::stack::grow(|| {
            match col {
                Column::Ints { signed, vals } => match plan(vals.len(), |i| vals[i]) {
                    Plan::Plain => self.ints(&vals, signed),
                    Plan::Const => {
                        let mut body = Vec::new();
                        if signed {
                            put_int(&mut body, vals[0] as i64);
                        } else {
                            put_uint(&mut body, vals[0]);
                        }
                        self.constant(vals.len(), &body);
                    }
                    Plan::Dict(firsts, counts, index) => {
                        self.loc.push(KIND_DICT);
                        let distinct: Vec<u64> = firsts.iter().map(|&i| vals[i]).collect();
                        self.ints(&distinct, signed);
                        self.dict(&counts, &index);
                    }
                },
                Column::Floats { ty, vals } => {
                    // Floats are the same value if their bits are, so zeros of
                    // different signs and different NaNs are kept apart.
                    match plan(vals.len(), |i| vals[i].to_bits()) {
                        Plan::Plain => self.floats(&vals),
                        Plan::Const => {
                            let v = match ty {
                                Primitive::Float16 => Value::Float16(vals[0] as f32),
                                Primitive::Float32 => Value::Float32(vals[0] as f32),
                                _ => Value::Float64(vals[0]),
                            };
                            self.constant(vals.len(), &body(&v));
                        }
                        Plan::Dict(firsts, counts, index) => {
                            self.loc.push(KIND_DICT);
                            let distinct: Vec<f64> = firsts.iter().map(|&i| vals[i]).collect();
                            self.floats(&distinct);
                            self.dict(&counts, &index);
                        }
                    }
                }
                Column::Bools(vals) => {
                    self.loc.push(KIND_PLAIN);
                    self.count(vals.len());
                    // A bit for each value in 64-bit words.
                    let mut words = vec![0u64; vals.len().div_ceil(64)];
                    for (i, _) in vals.iter().enumerate().filter(|(_, &v)| v) {
                        words[i / 64] |= 1 << (i % 64);
                    }
                    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
                    // Go compresses the bits (bsup/bool.go).
                    self.segment(&bytes, true);
                }
                Column::Bytes { ty, bytes, offsets } => {
                    let n = offsets.len() - 1;
                    let val = |i: usize| &bytes[offsets[i] as usize..offsets[i + 1] as usize];
                    // UUIDs and the bodies of super(all) are always plain.
                    if matches!(ty, Primitive::Uuid | Primitive::All) {
                        {
                            self.bytes(&bytes, &offsets);
                            return Ok(());
                        }
                    }
                    if n == 0 && ty == Primitive::String {
                        // SuperDB writes a string vector with no values as a
                        // const vector.
                        {
                            self.constant(0, &[]);
                            return Ok(());
                        }
                    }
                    match plan(n, val) {
                        Plan::Plain => self.bytes(&bytes, &offsets),
                        // The body of a network differs from its bytes here.
                        Plan::Const if ty == Primitive::Net => match net(val(0)) {
                            Some(v) => self.constant(n, &body(&v)),
                            None => self.bytes(&bytes, &offsets),
                        },
                        Plan::Const => self.constant(n, val(0)),
                        Plan::Dict(firsts, counts, index) => {
                            self.loc.push(KIND_DICT);
                            let mut distinct = Vec::new();
                            let mut ends = vec![0u32];
                            for &i in &firsts {
                                distinct.extend_from_slice(val(i));
                                ends.push(distinct.len() as u32);
                            }
                            self.bytes(&distinct, &ends);
                            self.dict(&counts, &index);
                        }
                    }
                }
                // As SuperDB does, type values are a dict or const vector
                // when they can be, with the types of a dict's values
                // entered in the table in order, and a const's type in its
                // body, and only types with labels in the table.
                Column::Types(ts) => match plan(ts.len(), |i| &ts[i]) {
                    Plan::Plain => self.types(&ts)?,
                    Plan::Const => {
                        if crate::labels_exist() {
                            self.types.enter_labels(&ts[0])?;
                        }
                        self.constant(ts.len(), &body(&Value::Type(ts[0].clone())));
                    }
                    Plan::Dict(firsts, counts, index) => {
                        self.loc.push(KIND_DICT);
                        let distinct: Vec<Type> = firsts.iter().map(|&i| ts[i].clone()).collect();
                        self.types(&distinct)?;
                        self.dict(&counts, &index);
                    }
                },
                Column::Unit(n) => {
                    self.loc.push(KIND_PLAIN);
                    self.count(n);
                }
                Column::Record { len, fields } => {
                    self.loc.push(KIND_PLAIN);
                    if fields.is_empty() {
                        self.count(len);
                    }
                    for f in fields {
                        self.vector(f)?;
                    }
                }
                Column::List { offsets, elems, .. } => {
                    self.loc.push(KIND_PLAIN);
                    self.count(offsets.len() - 1);
                    self.uint32s(&offsets);
                    self.vector(*elems)?;
                }
                Column::Map {
                    offsets,
                    keys,
                    vals,
                } => {
                    self.loc.push(KIND_PLAIN);
                    self.count(offsets.len() - 1);
                    self.uint32s(&offsets);
                    self.vector(*keys)?;
                    self.vector(*vals)?;
                }
                Column::Union { tags, members, .. } => {
                    self.loc.push(KIND_PLAIN);
                    self.count(tags.len());
                    if members.len() == 2 {
                        self.uint32s(&runs(&tags));
                    } else {
                        self.uint32s(&tags);
                    }
                    for m in members {
                        self.vector(m)?;
                    }
                }
                Column::Enum(vals) => {
                    self.loc.push(KIND_PLAIN);
                    self.count(vals.len());
                    self.segment(&intcomp::compress_uint64s(&vals), false);
                }
                Column::Error(inner) => {
                    self.loc.push(KIND_PLAIN);
                    self.vector(*inner)?;
                }
                // As SuperDB does, a ref vector with no values is written as a
                // const vector of no values with no body.
                Column::Ref { len: 0, .. } => self.empty_const(),
                Column::Ref { inner, .. } => {
                    self.loc.push(KIND_PLAIN);
                    self.vector(*inner)?;
                }
                Column::Named { inner, .. } => match inner {
                    Some(inner) => {
                        self.loc.push(KIND_PLAIN);
                        self.vector(*inner)?;
                    }
                    // As SuperDB does, a named vector with no values is written
                    // as a const vector of no values with no body (which also
                    // ends the empty vectors of a type that refers to itself).
                    None => self.empty_const(),
                },
                Column::Super {
                    inner, subtypes, ..
                } => {
                    self.loc.push(KIND_PLAIN);
                    self.vector(*inner)?;
                    let ids = self.lookup_types(&subtypes)?;
                    self.uint32s(&ids);
                }
                Column::Option { tags, nones, inner } => {
                    self.loc.push(KIND_PLAIN);
                    self.count(tags.len());
                    // Tags are needed only to tell the values from the nones.
                    if nones == 0 || nones == tags.len() {
                        self.uint32s(&[]);
                    } else {
                        self.uint32s(&tags);
                    }
                    if nones > 0 && nones == tags.len() {
                        self.loc.push(KIND_NONE);
                        self.count(nones);
                    } else {
                        self.vector(*inner)?;
                    }
                }
            }
            Ok(())
        })
    }
}

/// Returns the body of `v`, which is a primitive value.
fn body(v: &Value) -> Vec<u8> {
    let mut body = Vec::new();
    v.encode_body(&mut body)
        .expect("a primitive value has a body");
    body
}

/// Returns the address in `bytes`.
fn ip(bytes: &[u8]) -> Option<Value> {
    crate::value::decode_ip(bytes).ok().map(Value::Ip)
}

/// Returns the network in `bytes`: its address and the length of its
/// prefix.
fn net(bytes: &[u8]) -> Option<Value> {
    let (prefix, addr) = bytes.split_last()?;
    match ip(addr)? {
        Value::Ip(ip) => Some(Value::Net(ip, *prefix)),
        _ => None,
    }
}

/// Reports the least and greatest values of the vectors of `col`, whose
/// values have type `ty`, to `collect` with the path of each from `path`
/// (see [`super::zonemap`]).
pub(crate) fn stats(
    col: &Column,
    ty: &Type,
    path: &mut Vec<String>,
    collect: &mut dyn FnMut(&[String], Value, Value),
) {
    crate::stack::grow(|| {
        match (col, ty) {
            (Column::Ints { signed, vals }, Type::Primitive(p)) => {
                use Primitive as P;
                let Some(&first) = vals.first() else {
                    return;
                };
                let (mut min, mut max) = (first, first);
                for &v in vals {
                    let less = |a: u64, b: u64| {
                        if *signed {
                            (a as i64) < b as i64
                        } else {
                            a < b
                        }
                    };
                    if less(v, min) {
                        min = v;
                    }
                    if less(max, v) {
                        max = v;
                    }
                }
                let value = |v: u64| match p {
                    P::Uint8 => Value::Uint8(v as u8),
                    P::Uint16 => Value::Uint16(v as u16),
                    P::Uint32 => Value::Uint32(v as u32),
                    P::Uint64 => Value::Uint64(v),
                    P::Int8 => Value::Int8(v as i8),
                    P::Int16 => Value::Int16(v as i16),
                    P::Int32 => Value::Int32(v as i32),
                    P::Duration => Value::Duration(v as i64),
                    P::Timestamp => Value::Timestamp(v as i64),
                    _ => Value::Int64(v as i64),
                };
                collect(path, value(min), value(max));
            }
            (Column::Floats { ty, vals }, _) => {
                if vals.is_empty() {
                    return;
                }
                // As in super's floatMinMax: NaN orders after every other
                // value, as comparisons do, and equal values (such as -0
                // and 0) keep the first one seen.
                let (mut min, mut max) = (vals[0], vals[0]);
                for &v in &vals[1..] {
                    if compare_floats(v, min) == Ordering::Less {
                        min = v;
                    }
                    if compare_floats(v, max) == Ordering::Greater {
                        max = v;
                    }
                }
                let value = |v: f64| match ty {
                    Primitive::Float16 => Value::Float16(v as f32),
                    Primitive::Float32 => Value::Float32(v as f32),
                    _ => Value::Float64(v),
                };
                collect(path, value(min), value(max));
            }
            (Column::Bytes { ty, bytes, offsets }, _) => {
                let n = offsets.len() - 1;
                let val = |i: usize| &bytes[offsets[i] as usize..offsets[i + 1] as usize];
                if n == 0 {
                    return;
                }
                // Compares the values at i and j.  Addresses are ordered by
                // length (IPv4 before IPv6) and then by their bytes, networks
                // as super's NetEncoder orders them (see `compare_nets`), and
                // everything else by its bytes.
                let compare = |i: usize, j: usize| match ty {
                    Primitive::Ip => (val(i).len(), val(i)).cmp(&(val(j).len(), val(j))),
                    Primitive::Net => match (net(val(i)), net(val(j))) {
                        (Some(Value::Net(ia, ip)), Some(Value::Net(ja, jp))) => {
                            compare_nets((&ia, ip), (&ja, jp))
                        }
                        // The writer's own bytes are always networks.
                        _ => val(i).cmp(val(j)),
                    },
                    _ => val(i).cmp(val(j)),
                };
                let value = |b: &[u8]| match ty {
                    Primitive::String => {
                        std::str::from_utf8(b).ok().map(|s| Value::String(s.into()))
                    }
                    Primitive::Bytes => Some(Value::Bytes(b.to_vec())),
                    Primitive::Uuid => <[u8; 16]>::try_from(b).ok().map(Value::Uuid),
                    Primitive::Ip => ip(b),
                    Primitive::Net => net(b),
                    // The bodies of super(all) aren't values of one type.
                    _ => None,
                };
                let (mut min, mut max) = (0, 0);
                for i in 1..n {
                    if compare(i, min) == Ordering::Less {
                        min = i;
                    }
                    if compare(i, max) == Ordering::Greater {
                        max = i;
                    }
                }
                if let (Some(min), Some(max)) = (value(val(min)), value(val(max))) {
                    collect(path, min, max);
                }
            }
            // Type values have bounds only in a const vector, whose value
            // SuperDB collects as it does that of any const vector.
            (Column::Types(ts), _) => {
                if let Plan::Const = plan(ts.len(), |i| &ts[i]) {
                    collect(path, Value::Type(ts[0].clone()), Value::Type(ts[0].clone()));
                }
            }
            // The bounds of enums are those of the indexes of their symbols.
            (Column::Enum(vals), _) => {
                if let (Some(&min), Some(&max)) = (vals.iter().min(), vals.iter().max()) {
                    collect(path, Value::Uint64(min), Value::Uint64(max));
                }
            }
            (Column::Record { fields, .. }, Type::Record(types)) => {
                for (col, f) in fields.iter().zip(types.iter()) {
                    path.push(f.name.clone());
                    stats(col, &f.ty, path, collect);
                    path.pop();
                }
            }
            (Column::Union { types, members, .. }, _) => {
                for (col, ty) in members.iter().zip(types.iter()) {
                    stats(col, ty, path, collect);
                }
            }
            (Column::Error(col), Type::Error(ty))
            | (Column::Option { inner: col, .. }, Type::Option(ty)) => {
                stats(col, ty, path, collect)
            }
            (
                Column::Named {
                    named,
                    inner: Some(col),
                },
                _,
            ) => stats(col, named.inner(), path, collect),
            // As for a named type, the bounds are those of the keys.
            (Column::Ref { inner, .. }, Type::Ref(r)) => stats(inner, &r.1, path, collect),
            (
                Column::Super {
                    all: false, inner, ..
                },
                Type::Super(ty),
            ) => stats(inner, ty, path, collect),
            // There are no bounds for the values of arrays, sets, and maps, or
            // for bools, type values, and the like.
            _ => {}
        }
    })
}

/// Returns the tags of a union of two types as the lengths of alternating
/// runs of tag 1 and tag 0, starting with tag 1.
fn runs(tags: &[u32]) -> Vec<u32> {
    let mut runs = Vec::new();
    let mut tag = 1;
    let mut run = 0;
    for &t in tags {
        if t != tag {
            runs.push(run);
            tag = t;
            run = 0;
        }
        run += 1;
    }
    runs.push(run);
    runs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::Context;

    #[test]
    fn union_runs() {
        assert_eq!(runs(&[0]), [0, 1]);
        assert_eq!(runs(&[1]), [1]);
        assert_eq!(runs(&[1, 1, 0, 0, 0, 1]), [2, 3, 1]);
        assert_eq!(runs(&[0, 0, 1]), [0, 2, 1]);
    }

    #[test]
    fn plans() {
        let vals = [5u64, 5, 5];
        assert!(matches!(plan(3, |i| vals[i]), Plan::Const));
        let vals = [1u64, 2, 3, 4];
        assert!(matches!(plan(4, |i| vals[i]), Plan::Plain));
        assert!(matches!(plan(1, |i| vals[i]), Plan::Plain));
        let vals = [1u64, 2, 3, 1];
        assert!(matches!(plan(4, |i| vals[i]), Plan::Dict(..)));
        let vals = [7u64, 8, 7, 7, 8, 7];
        match plan(6, |i| vals[i]) {
            Plan::Dict(firsts, counts, index) => {
                assert_eq!(firsts, [0, 1]);
                assert_eq!(counts, [4, 2]);
                assert_eq!(index, [0, 1, 0, 0, 1, 0]);
            }
            _ => panic!("not a dict"),
        }
        // More distinct values than a byte can index.
        let vals: Vec<u64> = (0..2000).map(|i| i % 257).collect();
        assert!(matches!(plan(vals.len(), |i| vals[i]), Plan::Plain));
        let vals: Vec<u64> = (0..2000).map(|i| i % 256).collect();
        assert!(matches!(plan(vals.len(), |i| vals[i]), Plan::Dict(..)));
    }

    /// Types that share a name are different types.
    #[test]
    fn types_with_one_name() {
        let sctx = Context::new();
        let dec = sctx.lookup_type_array(&sctx.lookup_type_decimal(9, 2));
        let deep = (0..20).fold(Type::INT64, |t, _| sctx.lookup_type_array(&t));
        let named = |scope, t: &Type| sctx.lookup_type_scoped(scope, "A", t).unwrap();
        let outer = |inner: Type| named("x.com", &sctx.lookup_type_set(&inner));
        // Another version, and a type in another scope.
        for scope in ["x.com", "y.com"] {
            assert!(!has_vector_encoding(&outer(named(scope, &dec))));
            let t = outer(named(scope, &deep));
            assert_eq!(vector_depth(&t), vector_depth(&deep) + 3);
        }
        // A global type.
        assert!(!has_vector_encoding(&outer(
            sctx.lookup_type_named("A", &dec).unwrap()
        )));
    }

    #[test]
    fn encodable_types() {
        let sctx = Context::new();
        assert!(has_vector_encoding(&sctx.lookup_type_array(&Type::STRING)));
        assert!(has_vector_encoding(&sctx.super_all()));
        assert!(!has_vector_encoding(&sctx.lookup_type_decimal(10, 2)));
        assert!(!has_vector_encoding(
            &sctx.lookup_type_array(&Type::Primitive(Primitive::Int128))
        ));
    }
}

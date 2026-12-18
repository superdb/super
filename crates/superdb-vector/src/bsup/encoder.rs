//! Encoders of the vectors of a column frame (Go's `bsup/encoder.go` and
//! the encoder of each kind of vector in `bsup`).
//!
//! An [`Encoder`] encodes a vector in three passes, as Go's does:
//! [`encode`](Encoder::encode) compresses its segments, [`locate`]
//! (Encoder::locate) writes its locators, depth first, to the frame's
//! locator section, and [`emit`](Encoder::emit) appends its segments to the
//! frame's data section in the order they were located.  Type values are
//! entered in the frame's typedefs table (of type values) as the encoders
//! are made, depth first.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::Arc;

use superdb::Value;
use superdb::bsup::{
    COMPRESSION_LZ4, COMPRESSION_NONE, KIND_CONST, KIND_DICT, KIND_NONE, KIND_PLAIN,
    MAX_LOCATOR_DEPTH, compress_buffer, compress_int64s, compress_uint32s, compress_uint64s,
};

use crate::scode::{self, Addr, Prefix};
use crate::types::{OPTION_SOME_TAG, union_types};
use crate::types::{Primitive, Type, TypeDefsEncoder, TypeView, decode_value, view};
use crate::{Any, BytesTable, Const, Dict, Dynamic, Float, Int, TypeValue, Uint, Union};

/// The callback of [`Encoder::stats`] (Go's `CollectStatsFunc`): the least
/// and greatest values of the column at a path.
pub type CollectStats<'a> = dyn FnMut(&[String], Value, Value) + 'a;

/// Go's `bsup.Encoder`.
pub trait Encoder: Send {
    /// Encodes the vector's segments (Go's `Encode`).
    fn encode(&mut self);
    /// Writes the vector's locators (Go's `Locate`).
    fn locate(&self, w: &mut LocatorWriter);
    /// Reports the least and greatest values of the vector's columns
    /// (Go's `Stats`).
    fn stats(&self, path: &mut Vec<String>, f: &mut CollectStats<'_>);
    /// Appends the vector's segments to the data section (Go's `Emit`).
    fn emit(&self, out: &mut Vec<u8>);
}

/// A segment of the data section (Go's `Segment`, without its offset,
/// which [`LocatorWriter`] tracks).
#[derive(Clone, Copy, Debug)]
pub struct Segment {
    /// The length in the data section.
    pub length: u64,
    /// The length uncompressed.
    pub mem_length: u64,
    /// The compression format.
    pub format: u8,
}

impl Segment {
    /// Go's `fileLength`: the number of bytes the segment occupies in the
    /// data section, which for an uncompressed segment is its length in
    /// memory.
    fn file_length(&self) -> u64 {
        if self.format == COMPRESSION_NONE {
            self.mem_length
        } else {
            self.length
        }
    }
}

/// Go's `LocatorWriter`: encodes the locator section of a column frame.
#[derive(Default)]
pub struct LocatorWriter {
    bytes: Vec<u8>,
    off: u64,
    depth: usize,
    err: Option<String>,
}

impl LocatorWriter {
    /// Go's `Locate`: writes the locators of `enc`, tracking the depth so a
    /// frame the loader would reject as nested too deeply isn't written.
    pub fn locate(&mut self, enc: &dyn Encoder) {
        self.depth += 1;
        if self.depth > MAX_LOCATOR_DEPTH && self.err.is_none() {
            self.err = Some(format!(
                "BSUP vectors nested more than {MAX_LOCATOR_DEPTH} deep"
            ));
        }
        crate::stack::grow(|| enc.locate(self));
        self.depth -= 1;
    }

    /// Go's `Err`.
    pub fn err(&self) -> Option<&str> {
        self.err.as_deref()
    }

    /// Go's `Offset`: the offset in the data section of the next segment.
    pub fn offset(&self) -> u64 {
        self.off
    }

    /// Go's `Bytes`.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Go's `WriteKind`.
    pub fn write_kind(&mut self, kind: u8) {
        self.bytes.push(kind);
    }

    /// Go's `WriteUvarint`.
    pub fn write_uvarint(&mut self, v: u64) {
        scode::put_uvarint(&mut self.bytes, v);
    }

    /// Go's `WriteCount`.
    pub fn write_count(&mut self, n: u32) {
        self.write_uvarint(u64::from(n));
    }

    /// Go's `Segment`: encodes `s`, which starts at the next offset.
    pub fn segment(&mut self, s: Segment) {
        self.bytes.push(s.format);
        self.write_uvarint(s.mem_length);
        if s.format != COMPRESSION_NONE {
            self.write_uvarint(s.length);
        }
        self.off += s.file_length();
    }

    /// Go's `Value`: encodes `b`, distinguishing `None` (a null value) from
    /// an empty body.
    pub fn value(&mut self, b: Option<&[u8]>) {
        match b {
            None => self.write_uvarint(0),
            Some(b) => {
                self.write_uvarint(b.len() as u64 + 1);
                self.bytes.extend_from_slice(b);
            }
        }
    }
}

/// Go's `compressBuffer`: the compression format and bytes of `b`.
fn compress(b: Vec<u8>) -> (u8, Vec<u8>) {
    if b.is_empty() {
        return (COMPRESSION_NONE, b);
    }
    match compress_buffer(&b) {
        Some(z) => (COMPRESSION_LZ4, z),
        None => (COMPRESSION_NONE, b),
    }
}

/// Go's `NewEncoder`: the encoder of `vec`, whose type values are entered
/// in `typedefs`.
pub fn new_encoder(typedefs: &mut TypeDefsEncoder, vec: &Any) -> superdb::Result<Box<dyn Encoder>> {
    crate::stack::grow(|| {
        Ok(match vec {
            Any::Record(r) => {
                let names = crate::types::record_fields(&r.typ);
                let mut fields = Vec::with_capacity(r.fields.len());
                for (f, name) in r.fields.iter().zip(names) {
                    fields.push((name.name.clone(), new_encoder(typedefs, f)?));
                }
                Box::new(RecordEncoder {
                    fields,
                    count: vec.len(),
                }) as Box<dyn Encoder>
            }
            Any::Array(a) => Box::new(ArrayEncoder {
                values: new_encoder(typedefs, &a.values)?,
                offsets: Uint32Encoder::new(a.offsets.clone()),
                count: vec.len(),
            }),
            Any::Set(s) => Box::new(ArrayEncoder {
                values: new_encoder(typedefs, &s.values)?,
                offsets: Uint32Encoder::new(s.offsets.clone()),
                count: vec.len(),
            }),
            Any::Map(m) => Box::new(MapEncoder {
                keys: new_encoder(typedefs, &m.keys)?,
                values: new_encoder(typedefs, &m.values)?,
                offsets: Uint32Encoder::new(m.offsets.clone()),
                count: vec.len(),
            }),
            Any::Union(u) => new_union_encoder(typedefs, u)?,
            Any::Enum(e) => Box::new(UintEncoder::new(Arc::new(e.uint.clone()))),
            Any::Error(e) => Box::new(ErrorEncoder(new_encoder(typedefs, &e.vals)?)),
            Any::Named(n) => Box::new(NamedEncoder {
                encoder: match &n.any {
                    Any::Empty(_) => None,
                    inner => Some(new_encoder(typedefs, inner)?),
                },
            }),
            Any::Super(s) => {
                let subtypes = TypeValueEncoder::new(typedefs, &s.subtypes)?;
                if s.typ.is_super_all() {
                    Box::new(SuperEncoder {
                        values: new_primitive_encoder(typedefs, &s.values, false)?,
                        subtypes,
                        all: true,
                    })
                } else {
                    Box::new(SuperEncoder {
                        values: new_encoder(typedefs, &s.values)?,
                        subtypes,
                        all: false,
                    })
                }
            }
            Any::Option(o) => {
                let (tags, values) = match &o.any {
                    Any::Dynamic(d) => (d.tags.clone(), d.values[OPTION_SOME_TAG as usize].clone()),
                    v => (Vec::new(), v.clone()),
                };
                Box::new(OptionEncoder {
                    none: matches!(values, Any::None(_)),
                    values: new_encoder(typedefs, &values)?,
                    tags: Uint32Encoder::new(tags),
                    count: vec.len(),
                })
            }
            _ => new_primitive_encoder(typedefs, vec, true)?,
        })
    })
}

/// Go's `NewPrimitiveEncoder`: the encoder of a vector of a primitive
/// type, which is converted to a dict or const if it's a `root` (not
/// already the values of a dict) and that makes it smaller.
pub fn new_primitive_encoder(
    typedefs: &mut TypeDefsEncoder,
    vec: &Any,
    root: bool,
) -> superdb::Result<Box<dyn Encoder>> {
    Ok(match vec {
        Any::Dict(d) => Box::new(DictEncoder {
            counts: Uint32Encoder::new(d.counts.clone()),
            values: new_primitive_encoder(typedefs, &d.any, false)?,
            index: d.index.clone(),
        }),
        // An empty vector is encoded as a zero-length const so that its
        // type is preserved.
        Any::Empty(e) => Box::new(ConstEncoder {
            typ: e.typ.clone(),
            body: None,
            len: 0,
        }),
        Any::Const(c) => {
            let mut b = scode::Builder::new();
            let (typ, body) = crate::value_at(&mut b, &c.any, 0);
            let body = match c.any {
                Any::Null(_) => None,
                _ => Some(body.to_vec()),
            };
            Box::new(ConstEncoder {
                typ,
                body,
                len: vec.len(),
            })
        }
        Any::Uint(u) => {
            if root
                && let Some(out) =
                    dict_or_const(&u.values, |vals| Uint::new(u.typ.clone(), vals).into())
            {
                return new_primitive_encoder(typedefs, &out, false);
            }
            Box::new(UintEncoder::new(u.clone()))
        }
        Any::Int(i) => {
            if root
                && let Some(out) =
                    dict_or_const(&i.values, |vals| Int::new(i.typ.clone(), vals).into())
            {
                return new_primitive_encoder(typedefs, &out, false);
            }
            Box::new(IntEncoder {
                vec: i.clone(),
                out: Vec::new(),
                bounds: None,
            })
        }
        Any::Float(f) => {
            if root {
                let keys: Vec<FloatKey> = f.values.iter().map(|&v| FloatKey(v)).collect();
                if let Some(out) = dict_or_const(&keys, |vals| {
                    Float::new(f.typ.clone(), vals.into_iter().map(|k| k.0).collect()).into()
                }) {
                    return new_primitive_encoder(typedefs, &out, false);
                }
            }
            Box::new(FloatEncoder {
                vec: f.clone(),
                out: Vec::new(),
                format: COMPRESSION_NONE,
                bounds: None,
            })
        }
        Any::Bool(b) => {
            let words = b.bits.get_bits();
            let n = b.bits.len();
            let words = &words[..(n as usize).div_ceil(64).min(words.len())];
            Box::new(BoolEncoder {
                bytes: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
                len: n,
                out: Vec::new(),
                format: COMPRESSION_NONE,
                bytes_len: 0,
            })
        }
        Any::String(s) => {
            if root && let Some(out) = bytes_dict(Primitive::String, s.table()) {
                return new_primitive_encoder(typedefs, &out, false);
            }
            Box::new(BytesEncoder::new(Type::STRING, s.table().clone()))
        }
        Any::Bytes(s) => {
            if root && let Some(out) = bytes_dict(Primitive::Bytes, s.table()) {
                return new_primitive_encoder(typedefs, &out, false);
            }
            Box::new(BytesEncoder::new(Type::BYTES, s.table().clone()))
        }
        Any::Uuid(u) => {
            // UUIDs are a bytes table of 16-byte values.
            let mut table = BytesTable::new_empty(u.values.len() as u32);
            for v in &u.values {
                table.append(v);
            }
            Box::new(BytesEncoder::new(Type::UUID, table))
        }
        Any::Ip(ip) => {
            if root && let Some(out) = dict_or_const(&ip.values, |vals| crate::Ip::new(vals).into())
            {
                return new_primitive_encoder(typedefs, &out, false);
            }
            let mut table = BytesTable::new_empty(ip.values.len() as u32);
            for a in &ip.values {
                table.append(&addr_binary(a));
            }
            Box::new(AddrEncoder {
                table: BytesTableEncoder::new(table),
                stats: bounds(&ip.values, compare_addrs)
                    .map(|(lo, hi)| (Value::Ip(lo.expect("ip")), Value::Ip(hi.expect("ip")))),
                len: ip.values.len() as u32,
            })
        }
        Any::Net(net) => {
            if root
                && let Some(out) = dict_or_const(&net.values, |vals| crate::Net::new(vals).into())
            {
                return new_primitive_encoder(typedefs, &out, false);
            }
            let mut table = BytesTable::new_empty(net.values.len() as u32);
            for p in &net.values {
                let mut b = addr_binary(&Some(p.0));
                b.push(p.1);
                table.append(&b);
            }
            Box::new(AddrEncoder {
                table: BytesTableEncoder::new(table),
                stats: bounds(&net.values, compare_prefixes)
                    .map(|(lo, hi)| (Value::Net(lo.0, lo.1), Value::Net(hi.0, hi.1))),
                len: net.values.len() as u32,
            })
        }
        Any::TypeValue(tv) => {
            if root {
                // The IDs in the vector's table, so foreign type values
                // aren't mapped into its context.
                let ids = tv.raw_ids();
                if let Some(out) = dict_or_const(&ids, |vals| tv.with_type_ids(vals).into()) {
                    return new_primitive_encoder(typedefs, &out, false);
                }
            }
            Box::new(TypeValueEncoder::new(typedefs, tv)?)
        }
        Any::Null(_) | Any::Missing(_) | Any::None(_) => Box::new(NoneEncoder(vec.len())),
        _ => {
            return Err(superdb::Error::Message(format!(
                "unsupported vector in BSUP file: {}",
                vec.go_type()
            )));
        }
    })
}

/// Go's `maybeConvertToDictOrConst`: `vals` as a const or dict vector if
/// they repeat and no more than 256 are distinct.
fn dict_or_const<E: Clone + Eq + Hash>(
    vals: &[E],
    vector: impl FnOnce(Vec<E>) -> Any,
) -> Option<Any> {
    let (distinct, index, counts) = comparable_dict(vals)?;
    if !is_valid_dict(vals.len(), distinct.len()) {
        return None;
    }
    let flat = vector(distinct);
    if counts.len() == 1 {
        return Some(Const::new(flat, counts[0]).into());
    }
    Some(Dict::new(flat, index, counts).into())
}

/// Go's `isValidDict`.
fn is_valid_dict(len: usize, card: usize) -> bool {
    card >= 1 && card < len
}

/// Go's `comparableDict`: the distinct values of `vals`, the index of
/// each value in them, and the count of each, or `None` if more than 256
/// are distinct.
fn comparable_dict<E: Clone + Eq + Hash>(vals: &[E]) -> Option<(Vec<E>, Vec<u8>, Vec<u32>)> {
    let mut m: HashMap<&E, u8> = HashMap::new();
    let mut counts: Vec<u32> = Vec::new();
    let mut index = Vec::with_capacity(vals.len());
    let mut distinct = Vec::new();
    for v in vals {
        let tag = match m.get(v) {
            Some(&t) => t,
            None => {
                if counts.len() > usize::from(u8::MAX) {
                    return None;
                }
                let t = counts.len() as u8;
                m.insert(v, t);
                counts.push(0);
                distinct.push(v.clone());
                t
            }
        };
        index.push(tag);
        counts[usize::from(tag)] += 1;
    }
    Some((distinct, index, counts))
}

/// Go's `maybeStringBytesDict`.
fn bytes_dict(prim: Primitive, table: &BytesTable) -> Option<Any> {
    let mut counts: Vec<u32> = Vec::new();
    let mut m: HashMap<&[u8], u8> = HashMap::new();
    let mut index = Vec::with_capacity(table.len() as usize);
    let mut out = BytesTable::new_empty(0);
    for i in 0..table.len() {
        let b = table.bytes(i);
        let tag = match m.get(b) {
            Some(&t) => t,
            None => {
                if counts.len() > usize::from(u8::MAX) {
                    return None;
                }
                let t = counts.len() as u8;
                m.insert(b, t);
                counts.push(0);
                out.append(b);
                t
            }
        };
        index.push(tag);
        counts[usize::from(tag)] += 1;
    }
    if !is_valid_dict(table.len() as usize, out.len() as usize) {
        return None;
    }
    let vec: Any = match prim {
        Primitive::String => crate::StringVec::new(out).into(),
        _ => crate::Bytes::new(out).into(),
    };
    if vec.len() == 1 {
        return Some(Const::new(vec, table.len()).into());
    }
    Some(Dict::new(vec, index, counts).into())
}

/// A float keyed as Go's `map[float64]` keys it (see `vbuild`).
#[derive(Clone, Copy)]
struct FloatKey(f64);

impl PartialEq for FloatKey {
    fn eq(&self, other: &FloatKey) -> bool {
        self.0 == other.0
    }
}

impl Eq for FloatKey {}

impl Hash for FloatKey {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        let v = if self.0 == 0.0 { 0.0 } else { self.0 };
        v.to_bits().hash(h)
    }
}

/// The least and greatest of `vals` by `cmp`, the first of equals.
fn bounds<T: Clone>(vals: &[T], cmp: fn(&T, &T) -> Ordering) -> Option<(T, T)> {
    let first = vals.first()?;
    let (mut lo, mut hi) = (first, first);
    for v in &vals[1..] {
        if cmp(v, lo) == Ordering::Less {
            lo = v;
        }
        if cmp(v, hi) == Ordering::Greater {
            hi = v;
        }
    }
    Some((lo.clone(), hi.clone()))
}

/// Go's `netip.Addr.AppendBinary`.
fn addr_binary(a: &Addr) -> Vec<u8> {
    match a {
        None => Vec::new(),
        Some(IpAddr::V4(a)) => a.octets().to_vec(),
        Some(IpAddr::V6(a)) => a.octets().to_vec(),
    }
}

/// Go's `netip.Addr.BitLen`.
fn bit_len(a: &Addr) -> u32 {
    match a {
        None => 0,
        Some(IpAddr::V4(_)) => 32,
        Some(IpAddr::V6(_)) => 128,
    }
}

/// Go's `netip.Addr.Compare`.
fn compare_addrs(a: &Addr, b: &Addr) -> Ordering {
    bit_len(a)
        .cmp(&bit_len(b))
        .then_with(|| addr_binary(a).cmp(&addr_binary(b)))
}

/// Go's `netip.Prefix.Compare`.
fn compare_prefixes(a: &Prefix, b: &Prefix) -> Ordering {
    let (aa, ba) = (Some(a.0), Some(b.0));
    bit_len(&aa)
        .cmp(&bit_len(&ba))
        .then(a.1.cmp(&b.1))
        .then_with(|| compare_addrs(&aa, &ba))
}

/// Go's `coerce.CompareFloats`: NaN after every other value.
fn compare_floats(a: &f64, b: &f64) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        _ => a.partial_cmp(b).expect("not NaN"),
    }
}

/// Go's `Uint32Encoder`.
pub struct Uint32Encoder {
    vals: Vec<u32>,
    out: Vec<u8>,
}

impl Uint32Encoder {
    /// Go's `NewUint32Encoder`.
    pub fn new(vals: Vec<u32>) -> Uint32Encoder {
        Uint32Encoder {
            vals,
            out: Vec::new(),
        }
    }

    /// Go's `Encode`.
    pub fn encode(&mut self) {
        if !self.vals.is_empty() {
            self.out = compress_uint32s(&self.vals);
        }
    }

    /// Go's `Segment`.
    pub fn segment(&self) -> Segment {
        Segment {
            length: self.vals.len() as u64 * 4,
            mem_length: self.out.len() as u64,
            format: COMPRESSION_NONE,
        }
    }

    /// Go's `Emit`.
    pub fn emit(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.out);
    }
}

/// Go's `IntEncoder`.
struct IntEncoder {
    vec: Arc<Int>,
    out: Vec<u8>,
    bounds: Option<(i64, i64)>,
}

impl Encoder for IntEncoder {
    fn encode(&mut self) {
        let bits: Vec<u64> = self.vec.values.iter().map(|&v| v as u64).collect();
        self.out = compress_int64s(&bits);
        self.bounds = bounds(&self.vec.values, Ord::cmp);
    }

    fn locate(&self, w: &mut LocatorWriter) {
        w.write_kind(KIND_PLAIN);
        w.write_count(self.vec.values.len() as u32);
        w.segment(Segment {
            length: self.vec.values.len() as u64 * 8,
            mem_length: self.out.len() as u64,
            format: COMPRESSION_NONE,
        });
    }

    fn stats(&self, path: &mut Vec<String>, f: &mut CollectStats<'_>) {
        if let Some((lo, hi)) = self.bounds {
            let v = |x: i64| decode_value(&self.vec.typ, &scode::encode_int(x)).expect("int");
            f(path, v(lo), v(hi));
        }
    }

    fn emit(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.out);
    }
}

/// Go's `UintEncoder` (and `EnumEncoder`, whose locators are those of its
/// uint values).
struct UintEncoder {
    vec: Arc<Uint>,
    out: Vec<u8>,
    bounds: Option<(u64, u64)>,
}

impl UintEncoder {
    fn new(vec: Arc<Uint>) -> UintEncoder {
        UintEncoder {
            vec,
            out: Vec::new(),
            bounds: None,
        }
    }
}

impl Encoder for UintEncoder {
    fn encode(&mut self) {
        self.out = compress_uint64s(&self.vec.values);
        self.bounds = bounds(&self.vec.values, Ord::cmp);
    }

    fn locate(&self, w: &mut LocatorWriter) {
        w.write_kind(KIND_PLAIN);
        w.write_count(self.vec.values.len() as u32);
        w.segment(Segment {
            length: self.vec.values.len() as u64 * 8,
            mem_length: self.out.len() as u64,
            format: COMPRESSION_NONE,
        });
    }

    fn stats(&self, path: &mut Vec<String>, f: &mut CollectStats<'_>) {
        if let Some((lo, hi)) = self.bounds {
            let v = |x: u64| decode_value(&self.vec.typ, &scode::encode_uint(x)).expect("uint");
            f(path, v(lo), v(hi));
        }
    }

    fn emit(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.out);
    }
}

/// Go's `FloatEncoder`.
struct FloatEncoder {
    vec: Arc<Float>,
    out: Vec<u8>,
    format: u8,
    bounds: Option<(f64, f64)>,
}

impl Encoder for FloatEncoder {
    fn encode(&mut self) {
        let bytes: Vec<u8> = self
            .vec
            .values
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        (self.format, self.out) = compress(bytes);
        self.bounds = bounds(&self.vec.values, compare_floats);
    }

    fn locate(&self, w: &mut LocatorWriter) {
        w.write_kind(KIND_PLAIN);
        w.write_count(self.vec.values.len() as u32);
        w.segment(Segment {
            length: self.out.len() as u64,
            mem_length: self.vec.values.len() as u64 * 8,
            format: self.format,
        });
    }

    fn stats(&self, path: &mut Vec<String>, f: &mut CollectStats<'_>) {
        if let Some((lo, hi)) = self.bounds {
            let v = |x: f64| {
                let body = match view(&self.vec.typ) {
                    TypeView::Primitive(Primitive::Float16) => scode::encode_float16(x as f32),
                    TypeView::Primitive(Primitive::Float32) => scode::encode_float32(x as f32),
                    _ => scode::encode_float64(x),
                };
                decode_value(&self.vec.typ, &body).expect("float")
            };
            f(path, v(lo), v(hi));
        }
    }

    fn emit(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.out);
    }
}

/// Go's `BoolEncoder`.
struct BoolEncoder {
    bytes: Vec<u8>,
    len: u32,
    out: Vec<u8>,
    format: u8,
    bytes_len: u64,
}

impl Encoder for BoolEncoder {
    fn encode(&mut self) {
        let bytes = std::mem::take(&mut self.bytes);
        self.bytes_len = bytes.len() as u64;
        (self.format, self.out) = compress(bytes);
    }

    fn locate(&self, w: &mut LocatorWriter) {
        w.write_kind(KIND_PLAIN);
        w.write_count(self.len);
        w.segment(Segment {
            length: self.out.len() as u64,
            mem_length: self.bytes_len,
            format: self.format,
        });
    }

    fn stats(&self, _: &mut Vec<String>, _: &mut CollectStats<'_>) {}

    fn emit(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.out);
    }
}

/// Go's `BytesTableEncoder`.
struct BytesTableEncoder {
    table: BytesTable,
    format: u8,
    out: Vec<u8>,
    bytes_len: u64,
    offsets: Uint32Encoder,
}

impl BytesTableEncoder {
    fn new(table: BytesTable) -> BytesTableEncoder {
        BytesTableEncoder {
            table,
            format: COMPRESSION_NONE,
            out: Vec::new(),
            bytes_len: 0,
            offsets: Uint32Encoder::new(Vec::new()),
        }
    }

    fn encode(&mut self) {
        let bytes = self.table.raw_bytes().to_vec();
        self.bytes_len = bytes.len() as u64;
        (self.format, self.out) = compress(bytes);
        let offsets = self.table.raw_offsets();
        self.offsets = Uint32Encoder::new(if offsets.is_empty() {
            vec![0]
        } else {
            offsets.to_vec()
        });
        self.offsets.encode();
    }

    fn locate(&self, w: &mut LocatorWriter) {
        w.segment(Segment {
            length: self.out.len() as u64,
            mem_length: self.bytes_len,
            format: self.format,
        });
        w.segment(self.offsets.segment());
    }

    fn emit(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.out);
        self.offsets.emit(out);
    }
}

/// Go's `BytesEncoder`.
struct BytesEncoder {
    typ: Type,
    bytes: BytesTableEncoder,
    bounds: Option<(Vec<u8>, Vec<u8>)>,
}

impl BytesEncoder {
    fn new(typ: Type, table: BytesTable) -> BytesEncoder {
        BytesEncoder {
            typ,
            bytes: BytesTableEncoder::new(table),
            bounds: None,
        }
    }
}

impl Encoder for BytesEncoder {
    fn encode(&mut self) {
        self.bytes.encode();
        let t = &self.bytes.table;
        if t.is_empty() {
            return;
        }
        let (mut lo, mut hi) = (t.bytes(0), t.bytes(0));
        for i in 0..t.len() {
            let v = t.bytes(i);
            if v < lo {
                lo = v;
            }
            if v > hi {
                hi = v;
            }
        }
        self.bounds = Some((lo.to_vec(), hi.to_vec()));
    }

    fn locate(&self, w: &mut LocatorWriter) {
        w.write_kind(KIND_PLAIN);
        w.write_count(self.bytes.table.len());
        self.bytes.locate(w);
    }

    fn stats(&self, path: &mut Vec<String>, f: &mut CollectStats<'_>) {
        if let Some((lo, hi)) = &self.bounds {
            // A string that isn't UTF-8 has no superdb value (see
            // DIVERGENCES.md), so it has no zone map.
            if let (Ok(lo), Ok(hi)) = (decode_value(&self.typ, lo), decode_value(&self.typ, hi)) {
                f(path, lo, hi);
            }
        }
    }

    fn emit(&self, out: &mut Vec<u8>) {
        self.bytes.emit(out);
    }
}

/// Go's `IPEncoder` and `NetEncoder`.
struct AddrEncoder {
    table: BytesTableEncoder,
    stats: Option<(Value, Value)>,
    len: u32,
}

impl Encoder for AddrEncoder {
    fn encode(&mut self) {
        self.table.encode();
    }

    fn locate(&self, w: &mut LocatorWriter) {
        w.write_kind(KIND_PLAIN);
        w.write_count(self.len);
        self.table.locate(w);
    }

    fn stats(&self, path: &mut Vec<String>, f: &mut CollectStats<'_>) {
        if let Some((lo, hi)) = &self.stats {
            f(path, lo.clone(), hi.clone());
        }
    }

    fn emit(&self, out: &mut Vec<u8>) {
        self.table.emit(out);
    }
}

/// Go's `ConstEncoder`.
struct ConstEncoder {
    typ: Type,
    body: Option<Vec<u8>>,
    len: u32,
}

impl Encoder for ConstEncoder {
    fn encode(&mut self) {}

    fn locate(&self, w: &mut LocatorWriter) {
        w.write_kind(KIND_CONST);
        w.write_count(self.len);
        w.value(self.body.as_deref());
    }

    fn stats(&self, path: &mut Vec<String>, f: &mut CollectStats<'_>) {
        if self.len > 0
            && matches!(self.typ, Type::Primitive(_))
            && let Ok(v) = decode_value(&self.typ, self.body.as_deref().unwrap_or_default())
        {
            f(path, v.clone(), v);
        }
    }

    fn emit(&self, _: &mut Vec<u8>) {}
}

/// Go's `DictEncoder`.
struct DictEncoder {
    values: Box<dyn Encoder>,
    counts: Uint32Encoder,
    index: Vec<u8>,
}

impl Encoder for DictEncoder {
    fn encode(&mut self) {
        self.values.encode();
        self.counts.encode();
    }

    fn locate(&self, w: &mut LocatorWriter) {
        w.write_kind(KIND_DICT);
        w.locate(self.values.as_ref());
        w.segment(self.counts.segment());
        let n = self.index.len() as u64;
        w.segment(Segment {
            length: n,
            mem_length: n,
            format: COMPRESSION_NONE,
        });
    }

    fn stats(&self, path: &mut Vec<String>, f: &mut CollectStats<'_>) {
        self.values.stats(path, f);
    }

    fn emit(&self, out: &mut Vec<u8>) {
        self.values.emit(out);
        self.counts.emit(out);
        out.extend_from_slice(&self.index);
    }
}

/// Go's `RecordEncoder`.
struct RecordEncoder {
    fields: Vec<(String, Box<dyn Encoder>)>,
    count: u32,
}

impl Encoder for RecordEncoder {
    fn encode(&mut self) {
        for (_, f) in &mut self.fields {
            crate::stack::grow(|| f.encode());
        }
    }

    fn locate(&self, w: &mut LocatorWriter) {
        w.write_kind(KIND_PLAIN);
        if self.fields.is_empty() {
            // A record with no fields has no field to get its length from.
            w.write_count(self.count);
            return;
        }
        for (_, f) in &self.fields {
            w.locate(f.as_ref());
        }
    }

    fn stats(&self, path: &mut Vec<String>, f: &mut CollectStats<'_>) {
        for (name, e) in &self.fields {
            path.push(name.clone());
            crate::stack::grow(|| e.stats(path, f));
            path.pop();
        }
    }

    fn emit(&self, out: &mut Vec<u8>) {
        for (_, f) in &self.fields {
            crate::stack::grow(|| f.emit(out));
        }
    }
}

/// Go's `ArrayEncoder` and `SetEncoder`.
struct ArrayEncoder {
    values: Box<dyn Encoder>,
    offsets: Uint32Encoder,
    count: u32,
}

impl Encoder for ArrayEncoder {
    fn encode(&mut self) {
        self.offsets.encode();
        crate::stack::grow(|| self.values.encode());
    }

    fn locate(&self, w: &mut LocatorWriter) {
        w.write_kind(KIND_PLAIN);
        w.write_count(self.count);
        w.segment(self.offsets.segment());
        w.locate(self.values.as_ref());
    }

    // Array and set stats are ignored for now.
    fn stats(&self, _: &mut Vec<String>, _: &mut CollectStats<'_>) {}

    fn emit(&self, out: &mut Vec<u8>) {
        self.offsets.emit(out);
        crate::stack::grow(|| self.values.emit(out));
    }
}

/// Go's `MapEncoder`.
struct MapEncoder {
    keys: Box<dyn Encoder>,
    values: Box<dyn Encoder>,
    offsets: Uint32Encoder,
    count: u32,
}

impl Encoder for MapEncoder {
    fn encode(&mut self) {
        self.offsets.encode();
        crate::stack::grow(|| {
            self.keys.encode();
            self.values.encode();
        });
    }

    fn locate(&self, w: &mut LocatorWriter) {
        w.write_kind(KIND_PLAIN);
        w.write_count(self.count);
        w.segment(self.offsets.segment());
        w.locate(self.keys.as_ref());
        w.locate(self.values.as_ref());
    }

    // Map stats are ignored for now.
    fn stats(&self, _: &mut Vec<String>, _: &mut CollectStats<'_>) {}

    fn emit(&self, out: &mut Vec<u8>) {
        self.offsets.emit(out);
        crate::stack::grow(|| {
            self.keys.emit(out);
            self.values.emit(out);
        });
    }
}

/// Go's `NewUnionEncoder`.
fn new_union_encoder(
    typedefs: &mut TypeDefsEncoder,
    u: &Union,
) -> superdb::Result<Box<dyn Encoder>> {
    let mut values = Vec::with_capacity(u.values().len());
    for v in u.values() {
        values.push(new_encoder(typedefs, v)?);
    }
    let rle_or_tags = if union_types(&u.typ).len() == 2 {
        u.tags_rle()
    } else {
        u.tags().to_vec()
    };
    Ok(Box::new(UnionEncoder {
        values,
        rle_or_tags: Uint32Encoder::new(rle_or_tags),
        count: u.len(),
    }))
}

/// Go's `UnionEncoder`.
struct UnionEncoder {
    values: Vec<Box<dyn Encoder>>,
    rle_or_tags: Uint32Encoder,
    count: u32,
}

impl Encoder for UnionEncoder {
    fn encode(&mut self) {
        self.rle_or_tags.encode();
        for v in &mut self.values {
            crate::stack::grow(|| v.encode());
        }
    }

    fn locate(&self, w: &mut LocatorWriter) {
        w.write_kind(KIND_PLAIN);
        w.write_count(self.count);
        w.segment(self.rle_or_tags.segment());
        for v in &self.values {
            w.locate(v.as_ref());
        }
    }

    fn stats(&self, path: &mut Vec<String>, f: &mut CollectStats<'_>) {
        for v in &self.values {
            crate::stack::grow(|| v.stats(path, f));
        }
    }

    fn emit(&self, out: &mut Vec<u8>) {
        self.rle_or_tags.emit(out);
        for v in &self.values {
            crate::stack::grow(|| v.emit(out));
        }
    }
}

/// Go's `OptionEncoder`.
struct OptionEncoder {
    values: Box<dyn Encoder>,
    tags: Uint32Encoder,
    count: u32,
    /// Set if the values are all none, in which case `values` encodes a
    /// none vector.
    none: bool,
}

impl Encoder for OptionEncoder {
    fn encode(&mut self) {
        self.tags.encode();
        crate::stack::grow(|| self.values.encode());
    }

    fn locate(&self, w: &mut LocatorWriter) {
        w.write_kind(KIND_PLAIN);
        w.write_count(self.count);
        w.segment(self.tags.segment());
        if self.none {
            // The values are all none, which isn't a vector of the
            // option's inner type.
            w.write_kind(KIND_NONE);
            w.write_count(self.count);
            return;
        }
        w.locate(self.values.as_ref());
    }

    fn stats(&self, path: &mut Vec<String>, f: &mut CollectStats<'_>) {
        self.values.stats(path, f);
    }

    fn emit(&self, out: &mut Vec<u8>) {
        self.tags.emit(out);
        crate::stack::grow(|| self.values.emit(out));
    }
}

/// Go's `ErrorEncoder`.
struct ErrorEncoder(Box<dyn Encoder>);

impl Encoder for ErrorEncoder {
    fn encode(&mut self) {
        crate::stack::grow(|| self.0.encode());
    }

    fn locate(&self, w: &mut LocatorWriter) {
        w.write_kind(KIND_PLAIN);
        w.locate(self.0.as_ref());
    }

    fn stats(&self, path: &mut Vec<String>, f: &mut CollectStats<'_>) {
        self.0.stats(path, f);
    }

    fn emit(&self, out: &mut Vec<u8>) {
        crate::stack::grow(|| self.0.emit(out));
    }
}

/// Go's `NamedEncoder`, for named and ref types.
struct NamedEncoder {
    encoder: Option<Box<dyn Encoder>>,
}

impl Encoder for NamedEncoder {
    fn encode(&mut self) {
        if let Some(e) = &mut self.encoder {
            crate::stack::grow(|| e.encode());
        }
    }

    fn locate(&self, w: &mut LocatorWriter) {
        match &self.encoder {
            None => {
                // An empty named or ref vector is an empty const.
                w.write_kind(KIND_CONST);
                w.write_count(0);
                w.value(None);
            }
            Some(e) => {
                w.write_kind(KIND_PLAIN);
                w.locate(e.as_ref());
            }
        }
    }

    fn stats(&self, path: &mut Vec<String>, f: &mut CollectStats<'_>) {
        if let Some(e) = &self.encoder {
            e.stats(path, f);
        }
    }

    fn emit(&self, out: &mut Vec<u8>) {
        if let Some(e) = &self.encoder {
            crate::stack::grow(|| e.emit(out));
        }
    }
}

/// Go's `SuperEncoder` and `AnyEncoder` (for super(all), whose values
/// have no stats).
struct SuperEncoder {
    values: Box<dyn Encoder>,
    subtypes: TypeValueEncoder,
    all: bool,
}

impl Encoder for SuperEncoder {
    fn encode(&mut self) {
        crate::stack::grow(|| self.values.encode());
        self.subtypes.encode();
    }

    fn locate(&self, w: &mut LocatorWriter) {
        w.write_kind(KIND_PLAIN);
        w.locate(self.values.as_ref());
        self.subtypes.locate_ids(w);
    }

    fn stats(&self, path: &mut Vec<String>, f: &mut CollectStats<'_>) {
        if !self.all {
            self.values.stats(path, f);
        }
    }

    fn emit(&self, out: &mut Vec<u8>) {
        crate::stack::grow(|| self.values.emit(out));
        self.subtypes.emit(out);
    }
}

/// Go's `TypeValueEncoder`: the IDs of the types in the frame's typedefs
/// table.
struct TypeValueEncoder {
    encoder: Uint32Encoder,
    count: u32,
}

impl TypeValueEncoder {
    /// Go's `NewTypeValueEncoder`, which enters the types in `typedefs`.
    fn new(typedefs: &mut TypeDefsEncoder, tv: &TypeValue) -> superdb::Result<TypeValueEncoder> {
        let ids = tv.raw_ids();
        let mut mapped = Vec::with_capacity(ids.len());
        let mut seen: HashMap<u32, u32> = HashMap::new();
        for (slot, &id) in ids.iter().enumerate() {
            let m = match seen.get(&id) {
                Some(&m) => m,
                None => {
                    let m = typedefs.lookup_type(&tv.value(slot as u32))?;
                    seen.insert(id, m);
                    m
                }
            };
            mapped.push(m);
        }
        Ok(TypeValueEncoder {
            count: mapped.len() as u32,
            encoder: Uint32Encoder::new(mapped),
        })
    }

    fn encode(&mut self) {
        self.encoder.encode();
    }

    /// Go's `locateIDs`: just the segment of the IDs, which is how the
    /// subtypes of a super vector are located.
    fn locate_ids(&self, w: &mut LocatorWriter) {
        w.segment(self.encoder.segment());
    }

    fn emit(&self, out: &mut Vec<u8>) {
        self.encoder.emit(out);
    }
}

impl Encoder for TypeValueEncoder {
    fn encode(&mut self) {
        TypeValueEncoder::encode(self);
    }

    fn locate(&self, w: &mut LocatorWriter) {
        w.write_kind(KIND_PLAIN);
        w.write_count(self.count);
        self.locate_ids(w);
    }

    fn stats(&self, _: &mut Vec<String>, _: &mut CollectStats<'_>) {}

    fn emit(&self, out: &mut Vec<u8>) {
        TypeValueEncoder::emit(self, out);
    }
}

/// Go's `NullEncoder`, `MissingEncoder` and `NoneEncoder`.
struct NoneEncoder(u32);

impl Encoder for NoneEncoder {
    fn encode(&mut self) {}

    fn locate(&self, w: &mut LocatorWriter) {
        w.write_kind(KIND_PLAIN);
        w.write_count(self.0);
    }

    fn stats(&self, _: &mut Vec<String>, _: &mut CollectStats<'_>) {}

    fn emit(&self, _: &mut Vec<u8>) {}
}

/// Go's `DynamicEncoder`: the encoder of the root vectors of a frame.
pub struct DynamicEncoder {
    /// The frame's typedefs table of type values.
    pub typedefs: TypeDefsEncoder,
    tags: Uint32Encoder,
    types: Vec<Type>,
    values: Vec<Box<dyn Encoder>>,
}

impl DynamicEncoder {
    /// Go's `NewDynamicEncoder`.
    pub fn new(vec: &Dynamic) -> superdb::Result<DynamicEncoder> {
        let mut typedefs = TypeDefsEncoder::new();
        let mut values = Vec::with_capacity(vec.values.len());
        let mut types = Vec::with_capacity(vec.values.len());
        for v in &vec.values {
            values.push(new_encoder(&mut typedefs, v)?);
            types.push(v.typ());
        }
        Ok(DynamicEncoder {
            typedefs,
            tags: Uint32Encoder::new(vec.tags.clone()),
            types,
            values,
        })
    }

    /// Go's `Encode`: encodes the vectors and returns the frame's vector
    /// typedefs table, its locator section and the size of its data
    /// section.
    pub fn encode(&mut self) -> superdb::Result<(Vec<u8>, Vec<u8>, u64)> {
        if self.values.len() > 1 {
            self.tags.encode();
        }
        for v in &mut self.values {
            v.encode();
        }
        let mut types = TypeDefsEncoder::new();
        let mut w = LocatorWriter::default();
        w.write_count(self.values.len() as u32);
        for t in &self.types {
            let id = types.lookup_type(t)?;
            w.write_uvarint(u64::from(id));
        }
        if self.values.len() > 1 {
            w.segment(self.tags.segment());
        }
        for v in &self.values {
            w.locate(v.as_ref());
        }
        if let Some(err) = w.err() {
            return Err(superdb::Error::Message(err.to_string()));
        }
        let off = w.offset();
        Ok((types.bytes(), w.bytes, off))
    }

    /// Go's `Stats`.
    pub fn stats(&self, f: &mut CollectStats<'_>) {
        for v in &self.values {
            v.stats(&mut Vec::new(), f);
        }
    }

    /// Go's `Emit`.
    pub fn emit(&self, out: &mut Vec<u8>) {
        if self.values.len() > 1 {
            self.tags.emit(out);
        }
        for v in &self.values {
            v.emit(out);
        }
    }
}

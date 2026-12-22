//! The serialized encoding of BSUP values (Go's `scode` package) and the
//! primitive encoders and decoders of Go's root package that vectors use.
//!
//! A value is an unsigned varint tag, the length of its body, followed by
//! the body.  The body of a container (record, array, set, map) is a
//! sequence of values; a union or option body is an integer tag followed by
//! the value (absent for an option's none).
//!
//! This belongs in `superdb`, whose encoders are crate-private today.  It's
//! here, as a faithful port, until `superdb` exposes an scode API; then this
//! module should become a re-export.
//!
//! Go source: `scode/{builder,bytes,iter}.go`; `primitive.go` (the
//! `Encode*`/`Decode*` functions); `complex.go` (`NormalizeSet`,
//! `NormalizeMap`, `BeginUnion`, and the decoding of option and union
//! bodies).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ops::Deref;

/// Builds nested BSUP values (Go's `scode.Builder`).
#[derive(Clone, Debug, Default)]
pub struct Builder {
    bytes: Vec<u8>,
    /// The stack of open containers as body offsets within `bytes`.
    containers: Vec<usize>,
    /// How deeply nested the vector serializing into the builder is (see
    /// `Any::serialize`).
    pub(crate) depth: u32,
}

impl Builder {
    /// Returns an empty builder.
    pub fn new() -> Builder {
        Builder::default()
    }

    /// Resets the builder to be empty, releasing its storage.
    pub fn reset(&mut self) {
        self.bytes = Vec::new();
        self.containers.clear();
    }

    /// Resets the builder to be empty, retaining its storage.
    pub fn truncate(&mut self) {
        self.bytes.clear();
        self.containers.clear();
    }

    /// Opens a new container.
    pub fn begin_container(&mut self) {
        // Allocate one byte for the container tag.  When end_container
        // writes the tag, it makes room for a longer one if needed.
        self.bytes.push(0);
        self.containers.push(self.bytes.len());
    }

    /// Closes the most recently opened container.
    ///
    /// # Panics
    ///
    /// Panics if no container is open.
    pub fn end_container(&mut self) {
        let body_off = self.containers.pop().expect("no open container");
        let tag = (self.bytes.len() - body_off) as u64;
        let tag_size = size_of_uvarint(tag);
        let tag_off = body_off - 1;
        if tag_size > 1 {
            // Move the body over to make room for the tag.
            let extra = tag_size - 1;
            self.bytes
                .splice(body_off..body_off, std::iter::repeat_n(0, extra));
        }
        put_uvarint_at(&mut self.bytes[tag_off..], tag);
    }

    /// Replaces the body of the most recently opened container with
    /// `transform` of it.
    ///
    /// # Panics
    ///
    /// Panics if no container is open.
    pub fn transform_container(&mut self, transform: impl FnOnce(&[u8]) -> Vec<u8>) {
        let body_off = *self.containers.last().expect("no open container");
        let body = transform(&self.bytes[body_off..]);
        self.bytes.truncate(body_off);
        self.bytes.extend_from_slice(&body);
    }

    /// Appends `val` as a tagged value.
    pub fn append(&mut self, val: &[u8]) {
        append(&mut self.bytes, val);
    }

    /// Returns the constructed values.
    ///
    /// # Panics
    ///
    /// Panics if a container is open.
    pub fn bytes(&self) -> &[u8] {
        if !self.containers.is_empty() {
            panic!("open container");
        }
        &self.bytes
    }
}

/// Appends `val` to `dst` as a tagged value (Go's `scode.Append`).
pub fn append(dst: &mut Vec<u8>, val: &[u8]) {
    put_uvarint(dst, val.len() as u64);
    dst.extend_from_slice(val);
}

/// Returns the number of bytes in the uvarint encoding of `v`.
pub fn size_of_uvarint(mut v: u64) -> usize {
    let mut n = 1;
    while v >= 0x80 {
        n += 1;
        v >>= 7;
    }
    n
}

/// Appends the uvarint encoding of `v` to `buf`, as scode encodes tags
/// and lengths.
pub fn put_uvarint(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push(v as u8 | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

fn put_uvarint_at(buf: &mut [u8], mut v: u64) {
    let mut i = 0;
    while v >= 0x80 {
        buf[i] = v as u8 | 0x80;
        v >>= 7;
        i += 1;
    }
    buf[i] = v as u8;
}

fn uvarint(buf: &[u8]) -> (u64, usize) {
    let mut v = 0u64;
    for (i, &b) in buf.iter().enumerate().take(10) {
        v |= u64::from(b & 0x7f) << (7 * i);
        if b < 0x80 {
            return (v, i + 1);
        }
    }
    panic!("bad uvarint");
}

/// Returns the body of the first value in `b` (Go's `Bytes.Body`).
pub fn body(b: &[u8]) -> &[u8] {
    Iter::new(b).next_body()
}

/// Iterates over a sequence of tagged values (Go's `scode.Iter`).
#[derive(Clone, Copy, Debug)]
pub struct Iter<'a>(&'a [u8]);

impl<'a> Iter<'a> {
    /// Returns an iterator over the values in `b`.
    pub fn new(b: &'a [u8]) -> Iter<'a> {
        Iter(b)
    }

    /// Returns true if no values remain.
    pub fn done(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the body of the next value.
    ///
    /// # Panics
    ///
    /// Panics if the next value is malformed.
    pub fn next_body(&mut self) -> &'a [u8] {
        let (len, n) = uvarint(self.0);
        let end = n + len as usize;
        let val = &self.0[n..end];
        self.0 = &self.0[end..];
        val
    }

    /// Returns the next value's tag and body.
    ///
    /// # Panics
    ///
    /// Panics if the next value is malformed.
    pub fn next_tag_and_body(&mut self) -> &'a [u8] {
        let (len, n) = uvarint(self.0);
        let end = n + len as usize;
        let val = &self.0[..end];
        self.0 = &self.0[end..];
        val
    }
}

/// A short encoding held inline (e.g., the body of an integer).
#[derive(Clone, Copy, Debug)]
pub struct Small {
    buf: [u8; 16],
    n: u8,
}

impl Deref for Small {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.buf[..self.n as usize]
    }
}

impl Small {
    fn new(b: &[u8]) -> Small {
        let mut buf = [0; 16];
        buf[..b.len()].copy_from_slice(b);
        Small {
            buf,
            n: b.len() as u8,
        }
    }
}

/// Go's `super.EncodeUint`: the body of an unsigned integer, its minimal
/// little-endian bytes.
pub fn encode_uint(mut v: u64) -> Small {
    let mut s = Small { buf: [0; 16], n: 0 };
    while v != 0 {
        s.buf[s.n as usize] = v as u8;
        s.n += 1;
        v >>= 8;
    }
    s
}

/// Go's `super.EncodeInt`: the body of a signed integer, the unsigned
/// encoding of twice its magnitude, plus one if it's negative (Go's
/// `scode.EncodeCountedVarint`).
pub fn encode_int(v: i64) -> Small {
    let u = if v >= 0 {
        (v as u64) << 1
    } else {
        (v.wrapping_neg() as u64).wrapping_shl(1) | 1
    };
    encode_uint(u)
}

/// Go's `super.DecodeUint`.
///
/// As in Go, a body longer than 8 bytes (e.g., of an int128) gives its low
/// 64 bits: Go's loop shifts the higher bytes out.
pub fn decode_uint(b: &[u8]) -> u64 {
    let mut v = 0u64;
    for (i, &c) in b.iter().take(8).enumerate() {
        v |= u64::from(c) << (8 * i);
    }
    v
}

/// Go's `super.DecodeInt`.
pub fn decode_int(b: &[u8]) -> i64 {
    let u = decode_uint(b);
    if u & 1 == 0 {
        (u >> 1) as i64
    } else if u >> 1 == 0 {
        i64::MIN
    } else {
        ((u >> 1) as i64).wrapping_neg()
    }
}

/// Go's `super.EncodeBool`.
pub fn encode_bool(v: bool) -> Small {
    Small::new(&[u8::from(v)])
}

/// Go's `super.DecodeBool`.
pub fn decode_bool(b: &[u8]) -> bool {
    b[0] != 0
}

/// Go's `super.EncodeFloat16`.
pub fn encode_float16(v: f32) -> Small {
    // superdb's float16 conversion is crate-private, so convert through
    // its value encoder.
    let mut b = Vec::new();
    superdb::Value::Float16(v)
        .encode_body(&mut b)
        .expect("float16 encodes");
    Small::new(&b)
}

/// Go's `super.EncodeFloat32`.
pub fn encode_float32(v: f32) -> Small {
    Small::new(&v.to_le_bytes())
}

/// Go's `super.EncodeFloat64`.
pub fn encode_float64(v: f64) -> Small {
    Small::new(&v.to_le_bytes())
}

/// Go's `super.DecodeFloat`: decodes a float16, float32 or float64 body by
/// its length.
pub fn decode_float(b: &[u8]) -> f64 {
    match b.len() {
        2 => match superdb::Value::decode(&superdb::Context::new(), &superdb::Type::FLOAT16, b) {
            Ok(superdb::Value::Float16(v)) => f64::from(v),
            _ => unreachable!(),
        },
        4 => f64::from(f32::from_le_bytes(b.try_into().unwrap())),
        8 => f64::from_le_bytes(b.try_into().unwrap()),
        _ => panic!("float encoding is neither 2, 4 nor 8 bytes"),
    }
}

/// An IP address as Go's `netip.Addr` holds it: `None` is Go's zero
/// `Addr`, which encodes as an empty body.
pub type Addr = Option<IpAddr>;

/// Go's `super.EncodeIP`.
pub fn encode_ip(a: &Addr) -> Small {
    match a {
        Some(IpAddr::V4(a)) => Small::new(&a.octets()),
        Some(IpAddr::V6(a)) => Small::new(&a.octets()),
        None => Small::new(&[]),
    }
}

/// Go's `super.DecodeIP`.  It fails unless the body is 4 or 16 bytes, as
/// `superdb` does.  (Go decodes an empty body to its zero `netip.Addr` and
/// panics on other bad lengths; see port/DIVERGENCES.md.)
pub fn decode_ip(b: &[u8]) -> superdb::Result<IpAddr> {
    ip_from_slice(b).ok_or_else(|| superdb::Error::Malformed("bad ip body".into()))
}

/// Go's `netip.AddrFromSlice`.
fn ip_from_slice(b: &[u8]) -> Option<IpAddr> {
    match b.len() {
        4 => Some(IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(b).unwrap()))),
        16 => Some(IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(b).unwrap()))),
        _ => None,
    }
}

/// A network: an address and a prefix length (Go's `netip.Prefix`).
pub type Prefix = (IpAddr, u8);

/// Go's `super.EncodeNet`: the masked address followed by the mask.
pub fn encode_net(p: &Prefix) -> Vec<u8> {
    let (addr, bits) = *p;
    let mut a = encode_ip(&Some(addr)).to_vec();
    let mut mask = vec![0u8; a.len()];
    for i in 0..usize::from(bits).min(a.len() * 8) {
        mask[i / 8] |= 0x80 >> (i % 8);
    }
    for (x, m) in a.iter_mut().zip(&mask) {
        *x &= m;
    }
    a.extend_from_slice(&mask);
    a
}

/// Go's `super.DecodeNet`.
pub fn decode_net(b: &[u8]) -> Prefix {
    let (addr, mask) = b.split_at(b.len() / 2);
    let mut ones = 0u8;
    for &m in mask {
        ones += m.leading_ones() as u8;
        if m != 0xff {
            break;
        }
    }
    let addr = ip_from_slice(addr).unwrap_or_else(|| {
        panic!("failure trying to decode IP subnet that is not 8 or 32 bytes long")
    });
    (addr, ones)
}

/// Go's `super.EncodeUUID`.
pub fn encode_uuid(u: &[u8; 16]) -> Small {
    Small::new(u)
}

/// Go's `super.DecodeUUID`.
pub fn decode_uuid(b: &[u8]) -> [u8; 16] {
    b.try_into()
        .unwrap_or_else(|_| panic!("failure trying to decode UUID: length {}", b.len()))
}

/// Go's `super.BeginUnion`: opens a union container and appends its tag.
pub fn begin_union(b: &mut Builder, tag: usize) {
    b.begin_container();
    b.append(&encode_uint(tag as u64));
}

/// Go's `TypeUnion.Untag`: the tag and the body of the value in union body
/// `b`.
pub fn untag(b: &[u8]) -> (usize, &[u8]) {
    let mut it = Iter::new(b);
    let tag = decode_uint(it.next_body()) as usize;
    (tag, it.next_body())
}

/// Go's `TypeOption.Decode`: the body of the value in option body `b`, or
/// `None` for an option's none.
pub fn decode_option(b: &[u8]) -> Option<&[u8]> {
    let mut it = Iter::new(b);
    if decode_uint(it.next_body()) == u64::from(crate::types::OPTION_NONE_TAG) {
        return None;
    }
    Some(it.next_body())
}

/// Go's `super.NormalizeMap`: a map body whose entries are sorted by the
/// tagged encodings of their keys, keeping the first entry of each key.
pub fn normalize_map(b: &[u8]) -> Vec<u8> {
    let mut elems = Vec::with_capacity(8);
    let mut it = Iter::new(b);
    while !it.done() {
        let key = it.next_tag_and_body();
        let val = it.next_tag_and_body();
        elems.push((key, val));
    }
    if elems.len() < 2 {
        return b.to_vec();
    }
    // Go uses sort.Slice, which isn't stable, so which of several entries
    // with the same key survives isn't defined there; a stable sort keeps
    // the first.
    elems.sort_by(|a, b| a.0.cmp(b.0));
    let mut norm = Vec::with_capacity(b.len());
    for (k, (key, val)) in elems.iter().enumerate() {
        if k == 0 || *key != elems[k - 1].0 {
            norm.extend_from_slice(key);
            norm.extend_from_slice(val);
        }
    }
    norm
}

/// Go's `super.NormalizeSet`: a set body whose elements are sorted by their
/// tagged encodings and de-duplicated.
pub fn normalize_set(b: &[u8]) -> Vec<u8> {
    let mut it = Iter::new(b);
    let mut prev: Option<&[u8]> = None;
    let mut sorted = true;
    while !it.done() {
        let elem = it.next_tag_and_body();
        if prev.is_some_and(|p| p >= elem) {
            sorted = false;
            break;
        }
        prev = Some(elem);
    }
    if sorted {
        return b.to_vec();
    }
    let mut elems = Vec::with_capacity(8);
    let mut it = Iter::new(b);
    while !it.done() {
        elems.push(it.next_tag_and_body());
    }
    elems.sort();
    elems.dedup();
    elems.concat()
}

#[cfg(test)]
mod tests {

    /// A body longer than 8 bytes gives its low 64 bits, as in Go, rather
    /// than overflowing the shift.
    #[test]
    fn decode_long_body() {
        let mut b = vec![0x01, 0, 0, 0, 0, 0, 0, 0x80];
        assert_eq!(decode_uint(&b), 0x8000_0000_0000_0001);
        b.extend([0xff; 8]);
        assert_eq!(decode_uint(&b), 0x8000_0000_0000_0001);
        assert_eq!(decode_int(&[0x04, 0, 0, 0, 0, 0, 0, 0, 0xff]), 2);
    }

    use super::*;

    #[test]
    fn builder_long_container() {
        // A container body of 199 bytes (a 197-byte value and its 2-byte
        // tag) needs a two-byte tag, which moves the body.
        let mut b = Builder::new();
        b.begin_container();
        b.append(&[7; 197]);
        b.end_container();
        let bytes = b.bytes();
        assert_eq!(&bytes[..2], &[0xc7, 0x01]);
        assert_eq!(bytes.len(), 201);
        assert_eq!(body(bytes).len(), 199);
        assert_eq!(body(body(bytes)), &[7; 197]);
    }

    #[test]
    fn ints() {
        for v in [0i64, 1, -1, 63, -64, 1000, i64::MAX, i64::MIN] {
            assert_eq!(decode_int(&encode_int(v)), v);
            assert_eq!(
                &*encode_int(v),
                &encode_value(&superdb::Value::Int64(v))[..]
            );
        }
        assert!(encode_uint(0).is_empty());
        assert_eq!(decode_uint(&encode_uint(u64::MAX)), u64::MAX);
    }

    #[test]
    fn bad_ip_bodies_are_errors() {
        // Go decodes an empty body to its zero netip.Addr and panics on
        // other bad lengths.
        for body in [&[][..], &[10, 0, 0], &[0; 5], &[0; 17]] {
            let err = decode_ip(body).unwrap_err();
            assert_eq!(err.to_string(), "malformed BSUP: bad ip body");
        }
        let v4 = decode_ip(&[10, 0, 0, 1]).unwrap();
        assert_eq!(v4, "10.0.0.1".parse::<IpAddr>().unwrap());
        assert_eq!(&*encode_ip(&Some(v4)), &[10, 0, 0, 1]);
        let v6: IpAddr = "::1".parse().unwrap();
        assert_eq!(decode_ip(&encode_ip(&Some(v6))).unwrap(), v6);
        // Go's zero netip.Addr still encodes as an empty body.
        assert!(encode_ip(&None).is_empty());
    }

    #[test]
    fn nets() {
        let p: Prefix = ("10.1.2.3".parse().unwrap(), 9);
        let enc = encode_net(&p);
        assert_eq!(
            enc,
            encode_value(&superdb::Value::Net("10.1.2.3".parse().unwrap(), 9))
        );
        assert_eq!(decode_net(&enc), ("10.0.0.0".parse().unwrap(), 9));
    }

    #[test]
    fn normalize() {
        let mut b = Builder::new();
        for v in [3, 1, 3, 2] {
            b.append(&encode_int(v));
        }
        let mut want = Builder::new();
        for v in [1, 2, 3] {
            want.append(&encode_int(v));
        }
        assert_eq!(normalize_set(b.bytes()), want.bytes());
    }

    fn encode_value(v: &superdb::Value) -> Vec<u8> {
        crate::types::encode_value(v)
    }
}

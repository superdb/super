//! Keys of fixed-width values (Go's `vector/vhash/numeric.go`,
//! `comparable.go` and `type.go`).

use std::net::IpAddr;

use superdb_vector::bitvec::Bits;
use superdb_vector::scode::{self, Addr, Prefix};
use superdb_vector::types::{Context, Primitive, Type};
use superdb_vector::{Any, Bool, Float, Int, Ip, Net, TypeValue, Uint, Uuid};

use super::hash::{combine, fmix64, hash128};
use super::key::{Key, bad_vector, hash_rows, resolve};

/// Go's `math.Float64bits(math.NaN())`, the NaN that keys every NaN.
pub(super) const NAN_BITS: u64 = 0x7FF8000000000001;

/// A fixed-width value that a [`FixedKey`] stores.
pub(super) trait Fixed: Copy + Send + Sync + 'static {
    /// Reports whether two values are the same key.
    fn same(self, other: Self) -> bool;
    /// Returns the value's hash.
    fn hash(self) -> u64;
}

impl Fixed for i64 {
    #[inline(always)]
    fn same(self, other: i64) -> bool {
        self == other
    }
    #[inline(always)]
    fn hash(self) -> u64 {
        fmix64(self as u64)
    }
}

impl Fixed for u64 {
    #[inline(always)]
    fn same(self, other: u64) -> bool {
        self == other
    }
    #[inline(always)]
    fn hash(self) -> u64 {
        fmix64(self)
    }
}

impl Fixed for u32 {
    #[inline(always)]
    fn same(self, other: u32) -> bool {
        self == other
    }
    #[inline(always)]
    fn hash(self) -> u64 {
        fmix64(u64::from(self))
    }
}

/// Floats are keyed by their bits, with every NaN made [`NAN_BITS`] by
/// [`FixedKey::float`]'s loader, so -0 and +0 are different keys.
impl Fixed for f64 {
    #[inline(always)]
    fn same(self, other: f64) -> bool {
        self.to_bits() == other.to_bits()
    }
    #[inline(always)]
    fn hash(self) -> u64 {
        fmix64(self.to_bits())
    }
}

impl Fixed for bool {
    #[inline(always)]
    fn same(self, other: bool) -> bool {
        self == other
    }
    #[inline(always)]
    fn hash(self) -> u64 {
        fmix64(u64::from(self))
    }
}

impl Fixed for [u8; 16] {
    #[inline(always)]
    fn same(self, other: [u8; 16]) -> bool {
        self == other
    }
    #[inline(always)]
    fn hash(self) -> u64 {
        let v = u128::from_le_bytes(self);
        hash128(v as u64, (v >> 64) as u64)
    }
}

/// IPv4 addresses and IPv6 addresses (even IPv4-mapped ones) are
/// different keys, as their encodings are.
impl Fixed for Addr {
    #[inline(always)]
    fn same(self, other: Addr) -> bool {
        self == other
    }
    #[inline(always)]
    fn hash(self) -> u64 {
        match self {
            None => fmix64(0),
            Some(ip) => hash_ip(ip),
        }
    }
}

impl Fixed for Prefix {
    #[inline(always)]
    fn same(self, other: Prefix) -> bool {
        self == other
    }
    #[inline(always)]
    fn hash(self) -> u64 {
        combine(hash_ip(self.0), fmix64(u64::from(self.1)))
    }
}

#[inline(always)]
fn hash_ip(ip: IpAddr) -> u64 {
    match ip {
        IpAddr::V4(a) => fmix64(u64::from(u32::from(a)) | 1 << 32),
        IpAddr::V6(a) => {
            let v = u128::from(a);
            hash128(v as u64, (v >> 64) as u64 ^ 2)
        }
    }
}

/// A key of fixed-width values (Go's `numericKey` and `comparableKey`).
/// The input values are the base vector's own when `borrow` can give them
/// as they are, and otherwise converted into a buffer by `load`.
pub(super) struct FixedKey<T: Fixed> {
    typ: Type,
    /// The stored keys.
    vals: Vec<T>,
    /// Returns the values of a base vector.
    borrow: fn(&Any) -> &[T],
    /// Prepares the values of a base vector: returns true if `borrow`
    /// gives them as they're keyed, and otherwise writes them, converted,
    /// into the buffer and returns false.
    load: fn(&Any, &mut Vec<T>) -> bool,
    build: fn(&Type, Vec<T>, &Context) -> Any,

    // The bound input.
    /// The base vector if its values are borrowed.
    base: Option<Any>,
    buf: Vec<T>,
    index: Vec<u32>,
    indexed: bool,
    base_h: Vec<u64>,
}

impl<T: Fixed> FixedKey<T> {
    fn new(
        typ: Type,
        borrow: fn(&Any) -> &[T],
        load: fn(&Any, &mut Vec<T>) -> bool,
        build: fn(&Type, Vec<T>, &Context) -> Any,
    ) -> FixedKey<T> {
        FixedKey {
            typ,
            vals: Vec::new(),
            borrow,
            load,
            build,
            base: None,
            buf: Vec::new(),
            index: Vec::new(),
            indexed: false,
            base_h: Vec::new(),
        }
    }

    /// The input values, by slot of the base.
    #[inline(always)]
    fn input(&self) -> &[T] {
        match &self.base {
            Some(base) => (self.borrow)(base),
            None => &self.buf,
        }
    }

    #[inline(always)]
    fn index(&self) -> Option<&[u32]> {
        self.indexed.then_some(&self.index[..])
    }
}

fn borrowed<T>(_: &Any, _: &mut Vec<T>) -> bool {
    true
}

fn converted<T>(vec: &Any) -> &[T] {
    bad_vector(vec)
}

impl FixedKey<i64> {
    pub(super) fn int(typ: &Type) -> FixedKey<i64> {
        FixedKey::new(
            typ.clone(),
            |vec| match vec {
                Any::Int(v) => &v.values,
                _ => bad_vector(vec),
            },
            borrowed,
            |typ, vals, _| Int::new(typ.clone(), vals).into(),
        )
    }
}

impl FixedKey<u64> {
    pub(super) fn uint(typ: &Type) -> FixedKey<u64> {
        FixedKey::new(
            typ.clone(),
            |vec| match vec {
                Any::Uint(v) => &v.values,
                _ => bad_vector(vec),
            },
            borrowed,
            |typ, vals, _| Uint::new(typ.clone(), vals).into(),
        )
    }
}

impl FixedKey<f64> {
    /// Go's `newFloatKey`.  NaNs are equal whatever their bits (see
    /// `coerce.CompareFloats`), so they're all keyed by [`NAN_BITS`].  A
    /// float16 or float32 is keyed by the value its encoding holds.
    pub(super) fn float(typ: &Type, p: Primitive) -> FixedKey<f64> {
        let load = match p {
            Primitive::Float64 => load_float64,
            Primitive::Float32 => load_float32,
            _ => load_float16,
        };
        FixedKey::new(
            typ.clone(),
            |vec| match vec {
                Any::Float(v) => &v.values,
                _ => bad_vector(vec),
            },
            load,
            |typ, vals, _| Float::new(typ.clone(), vals).into(),
        )
    }
}

fn float_values(vec: &Any) -> &[f64] {
    match vec {
        Any::Float(v) => &v.values,
        _ => bad_vector(vec),
    }
}

/// Borrows float64 values unless one is a NaN other than Go's.
fn load_float64(vec: &Any, buf: &mut Vec<f64>) -> bool {
    let vals = float_values(vec);
    if !vals.iter().any(|v| v.is_nan() && v.to_bits() != NAN_BITS) {
        return true;
    }
    buf.clear();
    buf.extend(vals.iter().map(|&v| normal_nan(v)));
    false
}

fn load_float32(vec: &Any, buf: &mut Vec<f64>) -> bool {
    buf.clear();
    buf.extend(
        float_values(vec)
            .iter()
            .map(|&v| normal_nan(f64::from(v as f32))),
    );
    false
}

fn load_float16(vec: &Any, buf: &mut Vec<f64>) -> bool {
    buf.clear();
    buf.extend(
        float_values(vec)
            .iter()
            .map(|&v| normal_nan(scode::decode_float(&scode::encode_float16(v as f32)))),
    );
    false
}

#[inline(always)]
fn normal_nan(v: f64) -> f64 {
    if v.is_nan() {
        f64::from_bits(NAN_BITS)
    } else {
        v
    }
}

impl FixedKey<bool> {
    pub(super) fn bool() -> FixedKey<bool> {
        FixedKey::new(
            Type::BOOL,
            converted,
            |vec, buf| {
                let Any::Bool(b) = vec else { bad_vector(vec) };
                buf.clear();
                buf.extend((0..b.bits.len()).map(|i| b.bits.is_set(i)));
                false
            },
            |_, vals, _| {
                let mut bits = Bits::new_false(vals.len() as u32);
                for (i, v) in vals.into_iter().enumerate() {
                    if v {
                        bits.set(i as u32);
                    }
                }
                Bool::new(bits).into()
            },
        )
    }
}

impl FixedKey<[u8; 16]> {
    pub(super) fn uuid() -> FixedKey<[u8; 16]> {
        FixedKey::new(
            Type::UUID,
            |vec| match vec {
                Any::Uuid(v) => &v.values,
                _ => bad_vector(vec),
            },
            borrowed,
            |_, vals, _| Uuid::new(vals).into(),
        )
    }
}

impl FixedKey<Addr> {
    pub(super) fn ip() -> FixedKey<Addr> {
        FixedKey::new(
            Type::IP,
            |vec| match vec {
                Any::Ip(v) => &v.values,
                _ => bad_vector(vec),
            },
            borrowed,
            |_, vals, _| Ip::new(vals).into(),
        )
    }
}

impl FixedKey<Prefix> {
    /// A net is keyed by its address masked to its prefix length, as it's
    /// encoded, so nets that differ only in host bits are one key.  (A
    /// vector can hold unmasked addresses, e.g., from a file Go wrote,
    /// whose casts keep them; see DIVERGENCES.md.)
    pub(super) fn net() -> FixedKey<Prefix> {
        FixedKey::new(
            Type::NET,
            converted,
            |vec, buf| {
                let Any::Net(v) = vec else { bad_vector(vec) };
                buf.clear();
                buf.extend(v.values.iter().map(|&(ip, bits)| (mask(ip, bits), bits)));
                false
            },
            |_, vals, _| Net::new(vals).into(),
        )
    }
}

/// Returns `ip` with the bits past the first `bits` cleared.
fn mask(ip: IpAddr, bits: u8) -> IpAddr {
    match ip {
        IpAddr::V4(a) => {
            let m = u32::MAX
                .checked_shl(32 - u32::from(bits.min(32)))
                .unwrap_or(0);
            IpAddr::V4((u32::from(a) & m).into())
        }
        IpAddr::V6(a) => {
            let m = u128::MAX
                .checked_shl(128 - u32::from(bits.min(128)))
                .unwrap_or(0);
            IpAddr::V6((u128::from(a) & m).into())
        }
    }
}

impl<T: Fixed> Key for FixedKey<T> {
    fn bind(&mut self, vec: &Any, outer: Option<&[u32]>) {
        let (base, indexed) = resolve(vec, outer, &mut self.index);
        self.indexed = indexed;
        self.base = (self.load)(base, &mut self.buf).then(|| base.clone());
    }

    fn hash(&mut self, hashes: &mut [u64], first: bool) {
        let mut base_h = std::mem::take(&mut self.base_h);
        let input = self.input();
        hash_rows(
            hashes,
            first,
            input.len(),
            self.index(),
            &mut base_h,
            |slot| input[slot].hash(),
        );
        self.base_h = base_h;
    }

    fn equal(&self, rows: &[u32], key_ids: &[u32], eq: &mut [bool]) {
        let input = self.input();
        let vals = &self.vals[..];
        let it = eq.iter_mut().zip(rows).zip(key_ids);
        match self.index() {
            Some(index) => {
                for ((eq, &row), &id) in it {
                    *eq &= input[index[row as usize] as usize].same(vals[id as usize]);
                }
            }
            None => {
                for ((eq, &row), &id) in it {
                    *eq &= input[row as usize].same(vals[id as usize]);
                }
            }
        }
    }

    fn append(&mut self, rows: &[u32]) {
        let mut vals = std::mem::take(&mut self.vals);
        let input = self.input();
        match self.index() {
            Some(index) => vals.extend(rows.iter().map(|&r| input[index[r as usize] as usize])),
            None => vals.extend(rows.iter().map(|&r| input[r as usize])),
        }
        self.vals = vals;
    }

    fn unbind(&mut self) {
        self.base = None;
    }

    fn vector(&self, sctx: &Context) -> Any {
        (self.build)(&self.typ, self.vals.clone(), sctx)
    }
}

/// A key of type values (Go's `typeKey`), stored as their type IDs in the
/// context of the first type values bound.  Type values of another
/// context are translated into it.
pub(super) struct TypeKey {
    ids: FixedKey<u32>,
    sctx: Option<Context>,
}

impl TypeKey {
    pub(super) fn new() -> TypeKey {
        TypeKey {
            ids: FixedKey::new(Type::TYPE, converted, borrowed, |_, _, _| {
                unreachable!("TypeKey builds its vector")
            }),
            sctx: None,
        }
    }
}

impl Key for TypeKey {
    fn bind(&mut self, vec: &Any, outer: Option<&[u32]>) {
        let k = &mut self.ids;
        let (base, indexed) = resolve(vec, outer, &mut k.index);
        k.indexed = indexed;
        k.base = None;
        let Any::TypeValue(tv) = base else {
            bad_vector(base)
        };
        let sctx = self.sctx.get_or_insert_with(|| tv.sctx().clone());
        k.buf.clear();
        if Context::ptr_eq(sctx, tv.sctx()) {
            k.buf.extend_from_slice(&tv.ids());
        } else {
            k.buf.extend((0..tv.len()).map(|slot| {
                sctx.local_type_id(&tv.value(slot))
                    .unwrap_or_else(|err| panic!("{err}"))
            }));
        }
    }

    fn hash(&mut self, hashes: &mut [u64], first: bool) {
        self.ids.hash(hashes, first);
    }

    fn equal(&self, rows: &[u32], key_ids: &[u32], eq: &mut [bool]) {
        self.ids.equal(rows, key_ids, eq);
    }

    fn append(&mut self, rows: &[u32]) {
        self.ids.append(rows);
    }

    fn unbind(&mut self) {}

    fn vector(&self, sctx: &Context) -> Any {
        match &self.sctx {
            Some(own) if !Context::ptr_eq(own, sctx) => {
                let types: Vec<Type> = self
                    .ids
                    .vals
                    .iter()
                    .map(|&id| own.lookup_type(id).unwrap_or_else(|err| panic!("{err}")))
                    .collect();
                TypeValue::new(sctx, &types).into()
            }
            _ => TypeValue::from_ids(sctx, self.ids.vals.clone()).into(),
        }
    }
}

//! The hash functions of the table (Go's `vector/vhash/hash.go`).
//!
//! Go hashes bytes and comparable values with `hash/maphash` and a random
//! seed.  Rust has no such hash in std (its `DefaultHasher` is SipHash,
//! which is much slower), so bytes are hashed with a port of wyhash
//! (final version 4) and other fixed-width values by [`fmix64`] of their
//! bits.  The seed is fixed, so key IDs are deterministic.

/// The 64-bit finalizer from MurmurHash3 (Go's `fmix64`), which hashes
/// fixed-width values so that the low bits (the slot offset) and the high
/// bits (the salt) are both well distributed.
#[inline(always)]
pub(super) fn fmix64(mut h: u64) -> u64 {
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51afd7ed558ccd);
    h ^= h >> 33;
    h = h.wrapping_mul(0xc4ceb9fe1a85ec53);
    h ^= h >> 33;
    h
}

/// Folds the hash of the next key position, `next`, into the running hash
/// `h` (Go's `combine`).  `h` is scrambled before the XOR so the result
/// depends on key order, and `next` is already well mixed.
#[inline(always)]
pub(super) fn combine(mut h: u64, next: u64) -> u64 {
    h ^= h >> 32;
    h = h.wrapping_mul(0xd6e8feb86659fd93);
    h ^ next
}

const P0: u64 = 0xa0761d6478bd642f;
const P1: u64 = 0xe7037ed1a0b428db;
const P2: u64 = 0x8ebc6af09c88c6e3;
const P3: u64 = 0x589965cc75374cc3;
const SEED: u64 = 0x2d358dccaa6c78a5;

/// wyhash's multiply-and-fold, in its "condom" form (`WYHASH_CONDOM` 1),
/// which folds the operands back in: the plain form is 0 whenever an
/// operand is, so a block equal to a constant it's XORed with (e.g., a
/// UUID whose high half is [`SEED`]) would wipe out the other operand and
/// make every such value collide.
#[inline(always)]
fn mum(a: u64, b: u64) -> u64 {
    let r = u128::from(a) * u128::from(b);
    (a ^ r as u64) ^ (b ^ (r >> 64) as u64)
}

#[inline(always)]
fn r8(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}

#[inline(always)]
fn r4(b: &[u8], i: usize) -> u64 {
    u64::from(u32::from_le_bytes(b[i..i + 4].try_into().unwrap()))
}

/// Returns the hash of `b` (where Go uses `maphash.Bytes`): wyhash.
#[inline]
pub(super) fn hash_bytes(b: &[u8]) -> u64 {
    let len = b.len();
    let mut seed = SEED ^ mum(SEED ^ P0, P1);
    let (a, c);
    if len <= 16 {
        if len >= 4 {
            let q = (len >> 3) << 2;
            a = (r4(b, 0) << 32) | r4(b, q);
            c = (r4(b, len - 4) << 32) | r4(b, len - 4 - q);
        } else if len > 0 {
            a = (u64::from(b[0]) << 16) | (u64::from(b[len >> 1]) << 8) | u64::from(b[len - 1]);
            c = 0;
        } else {
            a = 0;
            c = 0;
        }
    } else {
        let mut i = 0;
        let mut rest = len;
        if rest > 48 {
            let (mut s1, mut s2) = (seed, seed);
            while rest > 48 {
                seed = mum(r8(b, i) ^ P1, r8(b, i + 8) ^ seed);
                s1 = mum(r8(b, i + 16) ^ P2, r8(b, i + 24) ^ s1);
                s2 = mum(r8(b, i + 32) ^ P3, r8(b, i + 40) ^ s2);
                i += 48;
                rest -= 48;
            }
            seed ^= s1 ^ s2;
        }
        while rest > 16 {
            seed = mum(r8(b, i) ^ P1, r8(b, i + 8) ^ seed);
            i += 16;
            rest -= 16;
        }
        a = r8(b, len - 16);
        c = r8(b, len - 8);
    }
    mum(P1 ^ len as u64, mum(a ^ P1, c ^ seed))
}

/// Returns the hash of a 128-bit value.
#[inline(always)]
pub(super) fn hash128(lo: u64, hi: u64) -> u64 {
    mum(P1 ^ 16, mum(lo ^ P1, hi ^ SEED))
}

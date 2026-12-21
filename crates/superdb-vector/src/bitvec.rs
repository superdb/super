//! Bit vectors.
//!
//! Go source: `vector/bitvec/bits.go`, `vector/bitvec/bits_test.go`.
//!
//! Go's `Bits` is a value whose copies share their words, so `Set` on a copy
//! changes the original.  Here `Bits` owns its words and the mutating
//! methods take `&mut self`.

use std::borrow::Cow;
use std::fmt;

/// A vector of bits with a length.  A `Bits` of length zero is Go's `Zero`.
#[derive(Clone, Default)]
pub struct Bits {
    bits: Vec<u64>,
    length: u32,
}

/// Compares lengths and the bits below the length, ignoring any stale
/// bits past it (Go has no equality on `Bits`).
impl PartialEq for Bits {
    fn eq(&self, other: &Bits) -> bool {
        self.length == other.length && self.get_bits() == other.get_bits()
    }
}

impl Eq for Bits {}

/// Go's `bitvec.Zero`.
pub const ZERO: Bits = Bits {
    bits: Vec::new(),
    length: 0,
};

/// Returns the number of words needed for `length` bits.
fn words(length: u32) -> usize {
    length.div_ceil(64) as usize
}

impl Bits {
    /// Returns bits of length `length` whose storage is `bits`, which may
    /// hold more words than needed (e.g., from a file); only the needed
    /// words are kept.
    pub fn new(mut bits: Vec<u64>, length: u32) -> Bits {
        bits.truncate(words(length));
        Bits { bits, length }
    }

    /// Returns `length` false bits.
    pub fn new_false(length: u32) -> Bits {
        Bits {
            bits: vec![0; words(length)],
            length,
        }
    }

    /// Returns `n` true bits.
    pub fn new_true(n: u32) -> Bits {
        Bits {
            bits: vec![!0; words(n)],
            length: n,
        }
    }

    /// The bytes of the bits' buffer.
    pub(crate) fn heap_size(&self) -> usize {
        size_of_val(&self.bits[..])
    }

    /// Returns true if the length is zero.
    pub fn is_zero(&self) -> bool {
        self.length == 0
    }

    /// Returns the words needed for the length with the unused bits
    /// cleared.  (Go's `GetBits` clears them in place.)
    pub fn get_bits(&self) -> Cow<'_, [u64]> {
        let bits = &self.bits[..words(self.length)];
        let unused = 64 - self.length % 64;
        if unused < 64 {
            let mask = !0u64 >> unused;
            let last = bits[bits.len() - 1];
            if last & !mask != 0 {
                let mut out = bits.to_vec();
                *out.last_mut().unwrap() &= mask;
                return Cow::Owned(out);
            }
        }
        Cow::Borrowed(bits)
    }

    /// Returns the bit at `slot`, which is false if the length is zero.
    pub fn is_set(&self, slot: u32) -> bool {
        !self.is_zero() && self.is_set_direct(slot)
    }

    /// Returns the bit at `slot`, which must be less than the length.
    pub fn is_set_direct(&self, slot: u32) -> bool {
        self.bits[(slot >> 6) as usize] & (1 << (slot & 0x3f)) != 0
    }

    /// Sets the bit at `slot`, which must be less than the length.
    pub fn set(&mut self, slot: u32) {
        self.bits[(slot >> 6) as usize] |= 1 << (slot & 0x3f);
    }

    /// Clears the bit at `slot`, which must be less than the length.
    pub fn clear(&mut self, slot: u32) {
        self.bits[(slot >> 6) as usize] &= !(1 << (slot & 0x3f));
    }

    /// Sets the bit at `slot`, which must be less than the length, to `v`.
    pub fn set_to(&mut self, slot: u32, v: bool) {
        let (w, s) = ((slot >> 6) as usize, slot & 0x3f);
        self.bits[w] = self.bits[w] & !(1 << s) | u64::from(v) << s;
    }

    /// Changes the length to `n`.  When the bits grow, the new bits are
    /// false.
    pub fn resize(&mut self, n: u32) {
        if n > self.length {
            // Clear any stale bits past the current length since they
            // become part of the bits.
            let used = words(self.length);
            let r = self.length % 64;
            if r != 0 {
                self.bits[used - 1] &= (1 << r) - 1;
            }
            let end = self.bits.len();
            self.bits[used.min(end)..].fill(0);
            let w = words(n);
            if w > self.bits.len() {
                self.bits.resize(w, 0);
            }
        }
        self.length = n;
    }

    /// Appends `v`.
    pub fn append(&mut self, v: bool) {
        self.length += 1;
        let n = words(self.length);
        if self.bits.len() < n {
            self.bits.resize(n, 0);
        } else {
            self.bits.truncate(n);
        }
        // The storage may hold a stale bit.
        self.set_to(self.length - 1, v);
    }

    /// Shortens the length to `length`, keeping the storage (e.g., after
    /// allocating for a maximum length and setting bits).
    pub fn shorten(&mut self, length: u32) {
        self.length = length;
    }

    /// Returns the length.
    pub fn len(&self) -> u32 {
        self.length
    }

    /// Returns true if the length is zero.
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }

    /// Returns the bits at the slots in `index`.
    pub fn pick(&self, index: &[u32]) -> Bits {
        if self.is_zero() || index.is_empty() {
            return ZERO;
        }
        let mut out = Bits::new_false(index.len() as u32);
        for (k, &slot) in index.iter().enumerate() {
            if self.is_set_direct(slot) {
                out.set(k as u32);
            }
        }
        out
    }

    /// Returns the bits at the slots not in `index`, which is sorted.
    pub fn reverse_pick(&self, index: &[u32]) -> Bits {
        self.pick(&reverse_index(index, self.length))
    }

    /// Returns the number of true bits.
    pub fn true_count(&self) -> u32 {
        if self.is_zero() {
            return 0;
        }
        let used = &self.bits[..words(self.length)];
        let mut n: u32 = used.iter().map(|w| w.count_ones()).sum();
        let tail = self.length % 64;
        if tail > 0 {
            let mask = !0u64 << tail;
            n -= (used[used.len() - 1] & mask).count_ones();
        }
        n
    }
}

/// Formats the bits as a string of 0s and 1s, or "empty".
impl fmt::Display for Bits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_zero() {
            return f.write_str("empty");
        }
        for k in 0..self.length {
            f.write_str(if self.is_set(k) { "1" } else { "0" })?;
        }
        Ok(())
    }
}

impl fmt::Debug for Bits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Returns the complement of `a`.
pub fn not(a: &Bits) -> Bits {
    let mut out = Bits::new_false(a.len());
    for (o, w) in out.bits.iter_mut().zip(&a.bits) {
        *o = !w;
    }
    out
}

/// Returns `a` or `b`, where a zero-length operand acts as all false.
///
/// # Panics
///
/// Panics if `a` and `b` have different nonzero lengths.
pub fn or(a: &Bits, b: &Bits) -> Bits {
    if b.is_zero() {
        return a.clone();
    }
    if a.is_zero() {
        return b.clone();
    }
    if a.len() != b.len() {
        panic!("or'ing two different length bool vectors");
    }
    let mut out = Bits::new_false(a.len());
    for (i, o) in out.bits.iter_mut().enumerate() {
        *o = a.bits[i] | b.bits[i];
    }
    out
}

/// Returns `a` and `b`, where a zero-length operand acts as all false.
///
/// # Panics
///
/// Panics if `a` and `b` have different nonzero lengths.
pub fn and(a: &Bits, b: &Bits) -> Bits {
    if a.is_zero() || b.is_zero() {
        return ZERO;
    }
    if a.len() != b.len() {
        panic!("and'ing two different length bool vectors");
    }
    let mut out = Bits::new_false(a.len());
    for (i, o) in out.bits.iter_mut().enumerate() {
        *o = a.bits[i] & b.bits[i];
    }
    out
}

/// Returns the slots in `0..n` that aren't in `index`, which is sorted.
pub fn reverse_index(mut index: &[u32], n: u32) -> Vec<u32> {
    let mut reverse = Vec::new();
    for i in 0..n {
        if let Some((&first, rest)) = index.split_first()
            && first == i
        {
            index = rest;
            continue;
        }
        reverse.push(i);
    }
    reverse
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ported from bits_test.go.

    #[test]
    fn bits_get_bits() {
        assert_eq!(&*Bits::new(vec![0xff], 4).get_bits(), &[0x0f]);
    }

    #[test]
    fn bits_true_count() {
        assert_eq!(ZERO.true_count(), 0);
        let bits = vec![0xff];
        assert_eq!(Bits::new(bits.clone(), 1).true_count(), 1);
        assert_eq!(Bits::new(bits, 64).true_count(), 8);
        let bits = vec![0xff, 0xff << 56];
        assert_eq!(Bits::new(bits.clone(), 65).true_count(), 8);
        assert_eq!(Bits::new(bits.clone(), 127).true_count(), 15);
        assert_eq!(Bits::new(bits, 128).true_count(), 16);
    }

    #[test]
    fn eq_ignores_bits_past_length() {
        let mut b = Bits::new_true(70);
        b.shorten(3);
        assert_eq!(b, Bits::new_true(3));
        assert_eq!(Bits::new_true(64), Bits::new_true(64));
        assert_ne!(b, Bits::new_true(4));
        assert_ne!(b, Bits::new_false(3));
        assert_ne!(Bits::new_false(3), Bits::new_false(4));
        let mut c = Bits::new_true(3);
        c.clear(1);
        assert_ne!(b, c);
        assert_eq!(Bits::new_false(0), ZERO);
    }

    #[test]
    fn extra_words() {
        // Storage with more words than needed (e.g., after shorten or from
        // a file written that way) must not affect results.
        let mut a = Bits::new_true(200);
        a.shorten(70);
        assert_eq!(a.true_count(), 70);
        assert_eq!(a.get_bits().len(), 2);
        assert_eq!(not(&a).true_count(), 0);
        assert_eq!(or(&a, &Bits::new_false(70)).true_count(), 70);
        assert_eq!(and(&a, &Bits::new_false(70)).true_count(), 0);
        let b = Bits::new(vec![0; 10], 3);
        assert_eq!(not(&b).true_count(), 3);
        // Append doesn't allocate an extra word at a multiple of 64 bits.
        let mut c = Bits::default();
        for _ in 0..64 {
            c.append(true);
        }
        assert_eq!(c.bits.len(), 1);
    }

    // Not in Go.

    #[test]
    fn set_clear_pick() {
        let mut b = Bits::new_false(130);
        b.set(0);
        b.set(64);
        b.set(129);
        b.set_to(5, true);
        b.set_to(64, false);
        b.clear(0);
        assert_eq!(b.true_count(), 2);
        assert!(b.is_set(5) && b.is_set(129) && !b.is_set(0) && !b.is_set(64));
        assert_eq!(b.pick(&[129, 0, 5]).to_string(), "101");
        assert_eq!(b.pick(&[]), ZERO);
        assert_eq!(reverse_index(&[1, 3], 5), vec![0, 2, 4]);
        assert_eq!(
            Bits::new(vec![0b1010], 4).reverse_pick(&[0, 2]).to_string(),
            "11"
        );
    }

    #[test]
    fn resize_clears_stale_bits() {
        let mut b = Bits::new_true(70);
        b.resize(3);
        assert_eq!(b.true_count(), 3);
        b.resize(100);
        assert_eq!(b.true_count(), 3);
        assert_eq!(b.to_string()[..5].to_string(), "11100");
        b.resize(300);
        assert_eq!(b.len(), 300);
        assert_eq!(b.true_count(), 3);
    }

    #[test]
    fn append_overwrites_stale_bit() {
        let mut b = Bits::new_true(10);
        b.shorten(2);
        b.append(false);
        assert_eq!(b.to_string(), "110");
    }
}

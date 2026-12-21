//! A HyperLogLog sketch for dcount, ported from the Go module Go's dcount
//! uses (`github.com/axiomhq/hyperloglog` v0.2.5, with its hash,
//! `github.com/dgryski/go-metro`), so estimates match Go's.
//!
//! Only what dcount uses is here: a sparse sketch of precision 14 that
//! becomes dense as it grows, insertion, merging, estimation, and the
//! binary form of partial results.  (The order of the temporary set in
//! the binary form differs from Go's, whose set iterates in an order of
//! its own; the binary form is internal to a query.)

use std::collections::HashSet;

/// Go's `pp`: the precision of sparse hashes.
const PP: u8 = 25;
/// Go's `mp`.
const MP: u32 = 1 << PP;
/// Go's `version`.
const VERSION: u8 = 2;

/// A HyperLogLog sketch (Go's `hyperloglog.Sketch`).
#[derive(Clone, Debug)]
pub struct Sketch {
    p: u8,
    m: u32,
    alpha: f64,
    /// The sparse representation (Go's `tmpSet` and `sparseList`), or
    /// `None` once dense.
    sparse: Option<Sparse>,
    regs: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
struct Sparse {
    tmp_set: HashSet<u32>,
    list: CompressedList,
}

impl Default for Sketch {
    fn default() -> Sketch {
        Sketch::new()
    }
}

impl Sketch {
    /// Go's `New`: a sparse sketch of precision 14.
    pub fn new() -> Sketch {
        Sketch::with_precision(14, true)
    }

    fn with_precision(p: u8, sparse: bool) -> Sketch {
        let m = 1u32 << p;
        Sketch {
            p,
            m,
            alpha: alpha(f64::from(m)),
            sparse: sparse.then(Sparse::default),
            regs: if sparse {
                Vec::new()
            } else {
                vec![0; m as usize]
            },
        }
    }

    /// Go's `Insert`.
    pub fn insert(&mut self, e: &[u8]) {
        self.insert_hash(metro_hash64(e, 1337));
    }

    /// Go's `InsertHash`.
    fn insert_hash(&mut self, x: u64) {
        let p = self.p;
        if let Some(sparse) = &mut self.sparse {
            if sparse.tmp_set.insert(encode_hash(x, p, PP)) {
                self.maybe_to_normal();
            }
            return;
        }
        let (i, r) = get_pos_val(x, p);
        self.insert_reg(i as u32, r);
    }

    fn insert_reg(&mut self, i: u32, r: u8) {
        let reg = &mut self.regs[i as usize];
        *reg = (*reg).max(r);
    }

    /// Go's `maybeToNormal`.
    fn maybe_to_normal(&mut self) {
        let Some(sparse) = &mut self.sparse else {
            return;
        };
        if (sparse.tmp_set.len() as u64) * 100 > u64::from(self.m) {
            sparse.merge();
            if sparse.list.len() as u64 > u64::from(self.m) {
                self.convert_to_normal();
            }
        }
    }

    /// Go's `toNormal`.
    fn convert_to_normal(&mut self) {
        let Some(mut sparse) = self.sparse.take() else {
            return;
        };
        if !sparse.tmp_set.is_empty() {
            sparse.merge();
        }
        self.regs = vec![0; self.m as usize];
        let mut it = sparse.list.iter();
        while it.has_next() {
            let (i, r) = decode_hash(it.next(), self.p, PP);
            self.insert_reg(i, r);
        }
    }

    /// Go's `Merge`.
    pub fn merge(&mut self, other: &Sketch) {
        if self.p != other.p {
            return;
        }
        if let (Some(sparse), Some(osparse)) = (&mut self.sparse, &other.sparse) {
            sparse.tmp_set.extend(osparse.tmp_set.iter().copied());
            let mut it = osparse.list.iter();
            while it.has_next() {
                sparse.tmp_set.insert(it.next());
            }
            self.maybe_to_normal();
            return;
        }
        if self.sparse.is_some() {
            self.convert_to_normal();
        }
        match &other.sparse {
            Some(osparse) => {
                for &k in &osparse.tmp_set {
                    let (i, r) = decode_hash(k, other.p, PP);
                    self.insert_reg(i, r);
                }
                let mut it = osparse.list.iter();
                while it.has_next() {
                    let (i, r) = decode_hash(it.next(), other.p, PP);
                    self.insert_reg(i, r);
                }
            }
            None => {
                for (i, &v) in other.regs.iter().enumerate() {
                    if v > self.regs[i] {
                        self.regs[i] = v;
                    }
                }
            }
        }
    }

    /// Go's `Estimate`.
    pub fn estimate(&mut self) -> u64 {
        if let Some(sparse) = &mut self.sparse {
            sparse.merge();
            return linear_count(MP, MP - sparse.list.count) as u64;
        }
        let (sum, ez) = sum_and_zeros(&self.regs);
        let m = f64::from(self.m);
        let est = self.alpha * m * (m - ez) / (sum + beta(self.p, ez));
        (est + 0.5) as u64
    }

    /// Go's `MarshalBinary`.
    pub fn marshal(&self) -> Vec<u8> {
        let mut data = vec![VERSION, self.p, 0];
        match &self.sparse {
            Some(sparse) => {
                data.push(1);
                data.extend_from_slice(&(sparse.tmp_set.len() as u32).to_be_bytes());
                let mut keys: Vec<u32> = sparse.tmp_set.iter().copied().collect();
                keys.sort_unstable();
                for k in keys {
                    data.extend_from_slice(&k.to_be_bytes());
                }
                data.extend_from_slice(&sparse.list.count.to_be_bytes());
                data.extend_from_slice(&sparse.list.last.to_be_bytes());
                data.extend_from_slice(&(sparse.list.b.len() as u32).to_be_bytes());
                data.extend_from_slice(&sparse.list.b);
            }
            None => {
                data.push(0);
                data.extend_from_slice(&(self.regs.len() as u32).to_be_bytes());
                data.extend_from_slice(&self.regs);
            }
        }
        data
    }

    /// Go's `UnmarshalBinary`, returning `None` where Go returns an error
    /// (or panics on a malformed sketch).
    pub fn unmarshal(data: &[u8]) -> Option<Sketch> {
        if data.len() < 8 {
            return None;
        }
        let (v, p, b, sparse) = (data[0], data[1], data[2], data[3] == 1);
        if !(4..=18).contains(&p) {
            return None;
        }
        let mut sk = Sketch::with_precision(p, sparse);
        let be32 = |d: &[u8], at: usize| -> Option<u32> {
            Some(u32::from_be_bytes(d.get(at..at + 4)?.try_into().ok()?))
        };
        if sparse {
            let n = be32(data, 4)? as usize;
            let end = n.checked_mul(4)?.checked_add(8)?;
            let s = sk.sparse.as_mut()?;
            for at in (8..end).step_by(4) {
                s.tmp_set.insert(be32(data, at)?);
            }
            let rest = data.get(end..)?;
            if rest.len() < 12 {
                return None;
            }
            s.list.count = be32(rest, 0)?;
            s.list.last = be32(rest, 4)?;
            let sz = be32(rest, 8)? as usize;
            s.list.b = rest.get(12..12 + sz)?.to_vec();
            return Some(sk);
        }
        let regs = if v == 1 {
            let mut regs = Vec::with_capacity((data.len() - 8) * 2);
            for &x in &data[8..] {
                regs.push((x >> 4).wrapping_add(b));
                regs.push(((x << 4) >> 4).wrapping_add(b));
            }
            regs
        } else {
            data[8..].to_vec()
        };
        if regs.len() != sk.m as usize {
            return None;
        }
        sk.regs = regs;
        Some(sk)
    }
}

impl Sparse {
    /// Go's `mergeSparse`.
    fn merge(&mut self) {
        if self.tmp_set.is_empty() {
            return;
        }
        let mut keys: Vec<u32> = self.tmp_set.drain().collect();
        keys.sort_unstable();
        let mut new_list = CompressedList::default();
        let mut it = self.list.iter();
        let mut i = 0;
        while it.has_next() || i < keys.len() {
            if !it.has_next() {
                new_list.append(keys[i]);
                i += 1;
                continue;
            }
            if i >= keys.len() {
                new_list.append(it.next());
                continue;
            }
            let (x1, adv) = it.peek();
            let x2 = keys[i];
            if x1 == x2 {
                new_list.append(x1);
                it.advance(x1, adv);
                i += 1;
            } else if x1 > x2 {
                new_list.append(x2);
                i += 1;
            } else {
                new_list.append(x1);
                it.advance(x1, adv);
            }
        }
        self.list = new_list;
    }
}

/// Go's `compressedList`: sorted values as varint deltas.
#[derive(Clone, Debug, Default)]
struct CompressedList {
    count: u32,
    last: u32,
    b: Vec<u8>,
}

impl CompressedList {
    fn len(&self) -> usize {
        self.b.len()
    }

    fn append(&mut self, x: u32) {
        self.count = self.count.wrapping_add(1);
        let mut d = x.wrapping_sub(self.last);
        while d & 0xffffff80 != 0 {
            self.b.push(((d & 0x7f) | 0x80) as u8);
            d >>= 7;
        }
        self.b.push((d & 0x7f) as u8);
        self.last = x;
    }

    fn decode(&self, i: usize, last: u32) -> (u32, usize) {
        let mut x = 0u32;
        let mut j = i;
        while j < self.b.len() && self.b[j] & 0x80 != 0 {
            x |= u32::from(self.b[j] & 0x7f).wrapping_shl(((j - i) * 7) as u32);
            j += 1;
        }
        if j < self.b.len() {
            x |= u32::from(self.b[j]).wrapping_shl(((j - i) * 7) as u32);
        }
        (x.wrapping_add(last), j + 1)
    }

    fn iter(&self) -> ListIter<'_> {
        ListIter {
            i: 0,
            last: 0,
            v: self,
        }
    }
}

struct ListIter<'a> {
    i: usize,
    last: u32,
    v: &'a CompressedList,
}

impl ListIter<'_> {
    fn has_next(&self) -> bool {
        self.i < self.v.len()
    }

    fn next(&mut self) -> u32 {
        let (n, i) = self.v.decode(self.i, self.last);
        self.last = n;
        self.i = i;
        n
    }

    fn peek(&self) -> (u32, usize) {
        self.v.decode(self.i, self.last)
    }

    fn advance(&mut self, last: u32, i: usize) {
        self.last = last;
        self.i = i;
    }
}

fn bextr(v: u64, start: u8, length: u8) -> u64 {
    (v >> start) & ((1u64 << length) - 1)
}

fn bextr32(v: u32, start: u8, length: u8) -> u32 {
    (v >> start) & ((1u32 << length) - 1)
}

fn alpha(m: f64) -> f64 {
    match m as u32 {
        16 => 0.673,
        32 => 0.697,
        64 => 0.709,
        _ => 0.7213 / (1.0 + 1.079 / m),
    }
}

fn get_pos_val(x: u64, p: u8) -> (u64, u8) {
    let i = bextr(x, 64 - p, p);
    let w = (x << p) | (1u64 << (p - 1));
    (i, w.leading_zeros() as u8 + 1)
}

fn linear_count(m: u32, v: u32) -> f64 {
    let fm = f64::from(m);
    fm * (fm / f64::from(v)).ln()
}

fn get_index(k: u32, p: u8, pp: u8) -> u32 {
    if k & 1 == 1 {
        bextr32(k, 32 - p, p)
    } else {
        bextr32(k, pp - p + 1, p)
    }
}

fn encode_hash(x: u64, p: u8, pp: u8) -> u32 {
    let idx = bextr(x, 64 - pp, pp) as u32;
    if bextr(x, 64 - pp, pp - p) == 0 {
        let zeros = ((bextr(x, 0, 64 - pp) << pp) | ((1u64 << pp) - 1)).leading_zeros() + 1;
        return (idx << 7) | (zeros << 1) | 1;
    }
    idx << 1
}

fn decode_hash(k: u32, p: u8, pp: u8) -> (u32, u8) {
    let r = if k & 1 == 1 {
        bextr32(k, 1, 6) as u8 + pp - p
    } else {
        let shifted = k.wrapping_shl(u32::from(32 - pp + p - 1));
        (u64::from(shifted).leading_zeros() as u8).wrapping_sub(31)
    };
    (get_index(k, p, pp), r)
}

fn sum_and_zeros(regs: &[u8]) -> (f64, f64) {
    let (mut res, mut ez) = (0.0, 0.0);
    for &v in regs {
        if v == 0 {
            ez += 1.0;
        }
        res += 1.0 / 2f64.powi(i32::from(v));
    }
    (res, ez)
}

/// Go's `beta` for the precisions dcount uses.
fn beta(p: u8, ez: f64) -> f64 {
    let c: [f64; 8] = match p {
        14 => [
            -0.371009760230692,
            0.00978811941207509,
            0.185796293324165,
            0.203015527328432,
            -0.116710521803686,
            0.0431106699492820,
            -0.00599583540511831,
            0.000449704299509437,
        ],
        _ => return 0.0,
    };
    let zl = (ez + 1.0).ln();
    c[0] * ez
        + c[1] * zl
        + c[2] * zl.powi(2)
        + c[3] * zl.powi(3)
        + c[4] * zl.powi(4)
        + c[5] * zl.powi(5)
        + c[6] * zl.powi(6)
        + c[7] * zl.powi(7)
}

/// go-metro's `Hash64`.
pub fn metro_hash64(buffer: &[u8], seed: u64) -> u64 {
    const K0: u64 = 0xD6D018F5;
    const K1: u64 = 0xA2AA033B;
    const K2: u64 = 0x62992FC1;
    const K3: u64 = 0x30BC5B29;
    let le64 = |b: &[u8]| u64::from_le_bytes(b[..8].try_into().unwrap());
    let mut ptr = buffer;
    let mut hash = seed.wrapping_add(K2).wrapping_mul(K0);
    if ptr.len() >= 32 {
        let mut v = [hash; 4];
        while ptr.len() >= 32 {
            v[0] = v[0].wrapping_add(le64(&ptr[0..]).wrapping_mul(K0));
            v[0] = v[0].rotate_right(29).wrapping_add(v[2]);
            v[1] = v[1].wrapping_add(le64(&ptr[8..]).wrapping_mul(K1));
            v[1] = v[1].rotate_right(29).wrapping_add(v[3]);
            v[2] = v[2].wrapping_add(le64(&ptr[16..]).wrapping_mul(K2));
            v[2] = v[2].rotate_right(29).wrapping_add(v[0]);
            v[3] = v[3].wrapping_add(le64(&ptr[24..]).wrapping_mul(K3));
            v[3] = v[3].rotate_right(29).wrapping_add(v[1]);
            ptr = &ptr[32..];
        }
        v[2] ^= (v[0].wrapping_add(v[3]).wrapping_mul(K0).wrapping_add(v[1]))
            .rotate_right(37)
            .wrapping_mul(K1);
        v[3] ^= (v[1].wrapping_add(v[2]).wrapping_mul(K1).wrapping_add(v[0]))
            .rotate_right(37)
            .wrapping_mul(K0);
        v[0] ^= (v[0].wrapping_add(v[2]).wrapping_mul(K0).wrapping_add(v[3]))
            .rotate_right(37)
            .wrapping_mul(K1);
        v[1] ^= (v[1].wrapping_add(v[3]).wrapping_mul(K1).wrapping_add(v[2]))
            .rotate_right(37)
            .wrapping_mul(K0);
        hash = hash.wrapping_add(v[0] ^ v[1]);
    }
    if ptr.len() >= 16 {
        let mut v0 = hash.wrapping_add(le64(&ptr[0..]).wrapping_mul(K2));
        v0 = v0.rotate_right(29).wrapping_mul(K3);
        let mut v1 = hash.wrapping_add(le64(&ptr[8..]).wrapping_mul(K2));
        v1 = v1.rotate_right(29).wrapping_mul(K3);
        v0 ^= v0.wrapping_mul(K0).rotate_right(21).wrapping_add(v1);
        v1 ^= v1.wrapping_mul(K3).rotate_right(21).wrapping_add(v0);
        hash = hash.wrapping_add(v1);
        ptr = &ptr[16..];
    }
    if ptr.len() >= 8 {
        hash = hash.wrapping_add(le64(ptr).wrapping_mul(K3));
        ptr = &ptr[8..];
        hash ^= hash.rotate_right(55).wrapping_mul(K1);
    }
    if ptr.len() >= 4 {
        let v = u32::from_le_bytes(ptr[..4].try_into().unwrap());
        hash = hash.wrapping_add(u64::from(v).wrapping_mul(K3));
        hash ^= hash.rotate_right(26).wrapping_mul(K1);
        ptr = &ptr[4..];
    }
    if ptr.len() >= 2 {
        let v = u16::from_le_bytes(ptr[..2].try_into().unwrap());
        hash = hash.wrapping_add(u64::from(v).wrapping_mul(K3));
        ptr = &ptr[2..];
        hash ^= hash.rotate_right(48).wrapping_mul(K1);
    }
    if let Some(&b) = ptr.first() {
        hash = hash.wrapping_add(u64::from(b).wrapping_mul(K3));
        hash ^= hash.rotate_right(37).wrapping_mul(K1);
    }
    hash ^= hash.rotate_right(28);
    hash = hash.wrapping_mul(K0);
    hash ^= hash.rotate_right(29);
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metro_matches_go() {
        // From go-metro's metro_test.go (seed 0 and 1 of the 63-byte key).
        let key = b"012345678901234567890123456789012345678901234567890123456789012";
        let want0 = u64::from_le_bytes([0x6B, 0x75, 0x3D, 0xAE, 0x06, 0x70, 0x4B, 0xAD]);
        let want1 = u64::from_le_bytes([0x3B, 0x0D, 0x48, 0x1C, 0xF4, 0xB9, 0xB8, 0xDF]);
        assert_eq!(metro_hash64(key, 0), want0);
        assert_eq!(metro_hash64(key, 1), want1);
    }

    #[test]
    fn small_counts_are_exact() {
        let mut s = Sketch::new();
        for i in 0..1000u32 {
            s.insert(&i.to_le_bytes());
            s.insert(&i.to_le_bytes());
        }
        assert_eq!(s.estimate(), 1000);
    }

    #[test]
    fn marshal_round_trip_and_merge() {
        let mut a = Sketch::new();
        let mut b = Sketch::new();
        for i in 0..300u32 {
            a.insert(&i.to_le_bytes());
        }
        for i in 200..500u32 {
            b.insert(&i.to_le_bytes());
        }
        let b2 = Sketch::unmarshal(&b.marshal()).unwrap();
        a.merge(&b2);
        assert_eq!(a.estimate(), 500);
        assert!(Sketch::unmarshal(&[1, 2, 3]).is_none());
        assert!(Sketch::unmarshal(&[2, 14, 0, 1, 255, 255, 255, 255]).is_none());
    }

    #[test]
    fn dense_estimate_is_close() {
        let mut s = Sketch::new();
        for i in 0..200_000u32 {
            s.insert(&i.to_le_bytes());
        }
        assert!(s.sparse.is_none());
        let est = s.estimate() as f64;
        assert!((est - 200_000.0).abs() / 200_000.0 < 0.02, "{est}");
    }
}

//! Compression and decompression of LZ4 blocks (see the LZ4 block format at
//! <https://github.com/lz4/lz4/blob/master/doc/lz4_Block_format.md>).

use crate::error::{Error, Result};

/// Decompresses the LZ4 block `src`, whose decompressed length is `n`.
pub(crate) fn decompress(src: &[u8], n: usize) -> Result<Vec<u8>> {
    let bad = || Error::malformed("bad LZ4 block");
    let mut out = Vec::with_capacity(n);
    let mut i = 0;
    while i < src.len() {
        let token = src[i];
        i += 1;
        let mut lit = usize::from(token >> 4);
        if lit == 15 {
            loop {
                let b = *src.get(i).ok_or_else(bad)?;
                i += 1;
                lit += usize::from(b);
                if b != 255 {
                    break;
                }
            }
        }
        let end = i
            .checked_add(lit)
            .filter(|&e| e <= src.len())
            .ok_or_else(bad)?;
        if out.len() + lit > n {
            return Err(bad());
        }
        out.extend_from_slice(&src[i..end]);
        i = end;
        if i == src.len() {
            // The last sequence has literals only.
            break;
        }
        if i + 2 > src.len() {
            return Err(bad());
        }
        let offset = usize::from(u16::from_le_bytes([src[i], src[i + 1]]));
        i += 2;
        if offset == 0 || offset > out.len() {
            return Err(bad());
        }
        let mut len = usize::from(token & 0xf);
        if len == 15 {
            loop {
                let b = *src.get(i).ok_or_else(bad)?;
                i += 1;
                len += usize::from(b);
                if b != 255 {
                    break;
                }
            }
        }
        len += 4;
        if out.len() + len > n {
            return Err(bad());
        }
        let start = out.len() - offset;
        if offset >= len {
            out.extend_from_within(start..start + len);
        } else {
            for k in 0..len {
                let b = out[start + k];
                out.push(b);
            }
        }
    }
    if out.len() != n {
        return Err(Error::malformed(format!(
            "LZ4 block decompressed to {} bytes, expected {n}",
            out.len()
        )));
    }
    Ok(out)
}

// The compressor is a port of the fast block compressor of
// github.com/pierrec/lz4/v4 v4.1.29 (internal/lz4block/block.go), which
// SuperDB uses, so that the column frames written here are byte for byte
// the ones SuperDB writes.

const MIN_MATCH: usize = 4;
const WIN_SIZE_LOG: u32 = 16;
const WIN_SIZE: usize = 1 << WIN_SIZE_LOG;
const WIN_MASK: usize = WIN_SIZE - 1;
const HASH_LOG: u32 = 16;
const HT_SIZE: usize = 1 << HASH_LOG;
/// The last match can't start within the last `MF_LIMIT` bytes.
const MF_LIMIT: usize = 10 + MIN_MATCH;
/// How quickly the compressor starts skipping bytes of incompressible
/// data: it skips `1 + (bytes since the last match >> ADAPT_SKIP_LOG)`.
const ADAPT_SKIP_LOG: usize = 7;

fn le32(src: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(src[i..i + 4].try_into().expect("four bytes"))
}

fn le64(src: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(src[i..i + 8].try_into().expect("eight bytes"))
}

/// Hashes the lower six bytes of `x` into a value less than `HT_SIZE`.
fn block_hash(x: u64) -> u32 {
    const PRIME6BYTES: u64 = 227718039650203;
    ((x << (64 - 48)).wrapping_mul(PRIME6BYTES) >> (64 - HASH_LOG)) as u32
}

/// pierrec's `Compressor`.  Offsets are at most 64KiB, so the table holds
/// the lower 16 bits of positions, relative to the last 64KiB boundary or
/// the one before.
struct Compressor {
    table: Vec<u16>,
    in_use: Vec<u32>,
}

impl Compressor {
    fn new() -> Compressor {
        Compressor {
            table: vec![0; HT_SIZE],
            in_use: vec![0; HT_SIZE / 32],
        }
    }

    /// Makes the compressor as new.  The table is read only where `in_use`
    /// is set, so only that is cleared (as pierrec's `Compressor.reset`).
    fn reset(&mut self) {
        self.in_use.iter_mut().for_each(|w| *w = 0);
    }

    /// Returns the position of a presumptive match for the hash `h`, which
    /// may be negative when `si` is in the first 64KiB.
    fn get(&self, h: u32, si: usize) -> isize {
        let h = h as usize & (HT_SIZE - 1);
        let mut i = 0;
        if self.in_use[h / 32] & (1 << (h % 32)) != 0 {
            i = self.table[h] as isize;
        }
        i += (si & !WIN_MASK) as isize;
        if i >= si as isize {
            // The previous 64KiB block (negative in the first block).
            i -= WIN_SIZE as isize;
        }
        i
    }

    fn put(&mut self, h: u32, si: usize) {
        let h = h as usize & (HT_SIZE - 1);
        self.table[h] = si as u16;
        self.in_use[h / 32] |= 1 << (h % 32);
    }
}

/// Returns true if there's no match of the four bytes `seq` at `offset`
/// before `si`.
fn no_match(src: &[u8], si: usize, offset: isize, seq: u32) -> bool {
    offset <= 0 || offset >= WIN_SIZE as isize || le32(src, si - offset as usize) != seq
}

/// Appends the length `n` beyond 15 of a literal run or a match.
fn put_len(dst: &mut Vec<u8>, mut n: usize) {
    while n >= 0xff {
        dst.push(0xff);
        n -= 0xff;
    }
    dst.push(n as u8);
}

/// Returns `src` compressed as an LZ4 block as SuperDB compresses a
/// segment, or `None` if that doesn't make it smaller.  (SuperDB calls
/// pierrec's `CompressBlock` with a destination one byte shorter than
/// `src`, which fails if the block doesn't fit.)
pub(crate) fn compress(src: &[u8]) -> Option<Vec<u8>> {
    thread_local! {
        // A compressor per thread, as its table is too big to allocate and
        // clear for each of a frame's many small segments (pierrec pools
        // them).
        static COMPRESSOR: std::cell::RefCell<Compressor> =
            std::cell::RefCell::new(Compressor::new());
    }
    COMPRESSOR.with(|c| {
        let mut c = c.borrow_mut();
        c.reset();
        compress_with(&mut c, src)
    })
}

fn compress_with(c: &mut Compressor, src: &[u8]) -> Option<Vec<u8>> {
    if src.is_empty() {
        return None;
    }
    let cap = src.len() - 1;
    let mut dst: Vec<u8> = Vec::with_capacity(cap);
    let (mut si, mut anchor) = (0usize, 0usize);
    let sn = src.len().saturating_sub(MF_LIMIT);
    while si < sn {
        // Hash the next six bytes and check for a match at si, si+1 and
        // si+2, taking the first.
        let mtch = le64(src, si);
        let mut h = block_hash(mtch);
        let h2 = block_hash(mtch >> 8);
        let ref1 = c.get(h, si);
        let ref2 = c.get(h2, si + 1);
        c.put(h, si);
        c.put(h2, si + 1);
        let mut offset = si as isize - ref1;
        if no_match(src, si, offset, mtch as u32) {
            h = block_hash(mtch >> 16);
            let ref3 = c.get(h, si + 2);
            si += 1;
            offset = si as isize - ref2;
            if no_match(src, si, offset, (mtch >> 8) as u32) {
                si += 1;
                offset = si as isize - ref3;
                c.put(h, si);
                if no_match(src, si, offset, (mtch >> 16) as u32) {
                    si += 2 + ((si - anchor) >> ADAPT_SKIP_LOG);
                    continue;
                }
            }
        }
        let offset = offset as usize;
        // A match of four bytes, extended backward over the literals.
        let mut l_len = si - anchor;
        let mut m_len = 4;
        while l_len > 0 && si > offset && src[si - 1] == src[si - offset - 1] {
            si -= 1;
            l_len -= 1;
            m_len += 1;
        }
        let base = si + MIN_MATCH;
        si += m_len;
        // Extend the match eight bytes at a time.
        while si + 8 <= sn {
            let x = le64(src, si) ^ le64(src, si - offset);
            if x == 0 {
                si += 8;
            } else {
                si += (x.trailing_zeros() >> 3) as usize;
                break;
            }
        }
        let m_len = si - base;
        let token = (l_len.min(0xf) << 4 | m_len.min(0xf)) as u8;
        dst.push(token);
        if l_len >= 0xf {
            put_len(&mut dst, l_len - 0xf);
        }
        dst.extend_from_slice(&src[anchor..anchor + l_len]);
        dst.extend_from_slice(&(offset as u16).to_le_bytes());
        if m_len >= 0xf {
            put_len(&mut dst, m_len - 0xf);
        }
        anchor = si;
        if dst.len() > cap {
            return None;
        }
        if si >= sn {
            break;
        }
        // Hash the position two bytes before the end of the match.
        c.put(block_hash(le64(src, si - 2)), si - 2);
    }
    if anchor == 0 {
        // Incompressible.
        return None;
    }
    let l_len = src.len() - anchor;
    dst.push((l_len.min(0xf) << 4) as u8);
    if l_len >= 0xf {
        put_len(&mut dst, l_len - 0xf);
    }
    if dst.len() >= anchor || dst.len() + l_len > cap {
        return None;
    }
    dst.extend_from_slice(&src[anchor..]);
    Some(dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_and_matches() {
        // "abcabcabcabcX": 3 literals, a match of 9 at offset 3, then 1
        // literal.
        let src = [0x35, b'a', b'b', b'c', 3, 0, 0x10, b'X'];
        assert_eq!(decompress(&src, 13).unwrap(), b"abcabcabcabcX");
        assert!(decompress(&src, 12).is_err());
        assert!(decompress(&[0x10, b'a', 0, 0], 5).is_err());
    }

    #[test]
    fn round_trips() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for n in [0, 1, 4, 12, 13, 14, 40, 300, 5000, 70_000, 200_000] {
            // Random bytes, runs, and repeats of varying lengths.
            let random: Vec<u8> = (0..n).map(|_| next() as u8).collect();
            let zeros = vec![0u8; n];
            let words: Vec<u8> = (0..n).map(|i| b"alpha beta gamma "[i % 17]).collect();
            let mut mixed = Vec::new();
            while mixed.len() < n {
                match next() % 3 {
                    0 => mixed.extend((0..next() % 40).map(|_| next() as u8)),
                    1 => mixed.extend(
                        std::iter::repeat((next() % 4) as u8).take((next() % 600) as usize),
                    ),
                    _ => {
                        let len = (next() % 300) as usize;
                        let from = (next() as usize) % (mixed.len() + 1);
                        for k in 0..len.min(mixed.len() - from) {
                            let b = mixed[from + k];
                            mixed.push(b);
                        }
                    }
                }
            }
            mixed.truncate(n);
            for src in [random, zeros, words, mixed] {
                // The thread's compressor, used before on other input,
                // compresses as a new one does.
                assert_eq!(compress(&src), compress_with(&mut Compressor::new(), &src));
                if let Some(c) = compress(&src) {
                    assert!(c.len() < src.len());
                    assert_eq!(decompress(&c, src.len()).unwrap(), src);
                }
            }
        }
        // Repetitive data shrinks, and random data doesn't.
        assert!(compress(&vec![7u8; 10_000]).unwrap().len() < 100);
        let random: Vec<u8> = (0..1000).map(|_| next() as u8).collect();
        assert_eq!(compress(&random), None);
        assert_eq!(compress(&[]), None);
        // As pierrec/lz4 compresses it.
        assert_eq!(
            compress(b"aaaaaaaaaaaaaaaaaaaa").unwrap(),
            [
                0x10, b'a', 1, 0, 0, 2, 0, 0xb0, b'a', b'a', b'a', b'a', b'a', b'a', b'a', b'a',
                b'a', b'a', b'a'
            ]
        );
        assert_eq!(
            compress(b"abcdefgh_abcdefgh_abcdefgh_abcdefgh_xyz").unwrap(),
            [
                0x98, b'a', b'b', b'c', b'd', b'e', b'f', b'g', b'h', b'_', 9, 0, 1, 0x12, 0, 0xd0,
                b'_', b'a', b'b', b'c', b'd', b'e', b'f', b'g', b'h', b'_', b'x', b'y', b'z'
            ]
        );
    }
}

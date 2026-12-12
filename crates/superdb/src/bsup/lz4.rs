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

/// The last match of a block starts at least this many bytes before its
/// end.
const MATCH_LIMIT: usize = 12;
/// The last bytes of a block are literals.
const LAST_LITERALS: usize = 5;
const MIN_MATCH: usize = 4;
const MAX_OFFSET: usize = 65535;
const HASH_BITS: u32 = 14;

fn read32(src: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([src[i], src[i + 1], src[i + 2], src[i + 3]])
}

fn put_len(out: &mut Vec<u8>, mut n: usize) {
    while n >= 255 {
        out.push(255);
        n -= 255;
    }
    out.push(n as u8);
}

/// Appends a sequence of the literals `lit` followed by a match of `len`
/// bytes at `offset` (or by nothing, in the last sequence, if `len` is 0).
fn put_sequence(out: &mut Vec<u8>, lit: &[u8], offset: usize, len: usize) {
    let l = lit.len().min(15);
    let m = if len == 0 {
        0
    } else {
        (len - MIN_MATCH).min(15)
    };
    out.push((l << 4 | m) as u8);
    if l == 15 {
        put_len(out, lit.len() - 15);
    }
    out.extend_from_slice(lit);
    if len > 0 {
        out.extend_from_slice(&(offset as u16).to_le_bytes());
        if m == 15 {
            put_len(out, len - MIN_MATCH - 15);
        }
    }
}

/// Returns `src` compressed as an LZ4 block, with matches found greedily by
/// hashing each four bytes to their last position.
pub(crate) fn compress(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len() / 2 + 16);
    let mut anchor = 0;
    if src.len() > MATCH_LIMIT {
        let mut table = vec![0u32; 1 << HASH_BITS];
        let limit = src.len() - MATCH_LIMIT;
        let match_end = src.len() - LAST_LITERALS;
        let mut i = 0;
        while i < limit {
            let seq = read32(src, i);
            let h = (seq.wrapping_mul(2654435761) >> (32 - HASH_BITS)) as usize;
            // Positions are stored plus one so that zero is empty.
            let cand = table[h] as usize;
            table[h] = (i + 1) as u32;
            if cand == 0 || i + 1 - cand > MAX_OFFSET || read32(src, cand - 1) != seq {
                i += 1;
                continue;
            }
            let from = cand - 1;
            let mut len = MIN_MATCH;
            while i + len < match_end && src[from + len] == src[i + len] {
                len += 1;
            }
            put_sequence(&mut out, &src[anchor..i], i - from, len);
            i += len;
            anchor = i;
        }
    }
    put_sequence(&mut out, &src[anchor..], 0, 0);
    out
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
                let c = compress(&src);
                assert_eq!(decompress(&c, src.len()).unwrap(), src);
            }
        }
        // Repetitive data shrinks.
        assert!(compress(&vec![7u8; 10_000]).len() < 100);
        // The block ends with five literals.
        assert_eq!(
            compress(b"aaaaaaaaaaaaaaaaaaaa"),
            [0x1a, b'a', 1, 0, 0x50, b'a', b'a', b'a', b'a', b'a']
        );
    }
}

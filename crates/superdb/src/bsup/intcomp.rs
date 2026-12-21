//! Encoding and decoding of the integer segments of column frames, which are
//! compressed with the codec of github.com/ronanh/intcomp (`CompressUint32`,
//! `CompressInt64`, and `CompressUint64`): delta bit-packing of blocks of
//! 128 (32-bit) or 256 (64-bit) integers, with any remainder delta-encoded
//! as variable-length bytes.

use crate::error::{Error, Result};

const BLOCK32: usize = 128;
const BLOCK64: usize = 256;

fn bad() -> Error {
    Error::malformed("bad compressed integer segment")
}

/// Decodes a segment of unsigned 32-bit integers.
pub(crate) fn uint32s(bytes: &[u8]) -> Result<Vec<u32>> {
    if bytes.len() % 4 != 0 {
        return Err(bad());
    }
    let words: Vec<u32> = bytes
        .chunks_exact(4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    let mut out = Vec::new();
    // The last word is the compressed length of the last block.
    let mut input = match words.split_last() {
        Some((_, rest)) => rest,
        None => return Ok(out),
    };
    while !input.is_empty() {
        input = if (input[0] as usize) < BLOCK32 {
            varbyte32(input, &mut out)?
        } else {
            binpack32(input, &mut out)?
        };
    }
    Ok(out)
}

/// Decodes a segment of signed 64-bit integers.
pub(crate) fn int64s(bytes: &[u8]) -> Result<Vec<i64>> {
    Ok(words64(bytes, true)?
        .into_iter()
        .map(|v| v as i64)
        .collect())
}

/// Decodes a segment of unsigned 64-bit integers.
pub(crate) fn uint64s(bytes: &[u8]) -> Result<Vec<u64>> {
    words64(bytes, false)
}

fn words64(bytes: &[u8], signed: bool) -> Result<Vec<u64>> {
    if bytes.len() % 8 != 0 {
        return Err(bad());
    }
    let words: Vec<u64> = bytes
        .chunks_exact(8)
        .map(|b| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
        .collect();
    let mut out = Vec::new();
    let mut input = match words.split_last() {
        Some((_, rest)) => rest,
        None => return Ok(out),
    };
    while !input.is_empty() {
        let n = input[0] as u32 as i32;
        input = if n >= 0 && (n as usize) < BLOCK64 {
            varbyte64(input, &mut out, signed)?
        } else {
            binpack64(input, &mut out, signed)?
        };
    }
    Ok(out)
}

/// Decodes a delta variable-byte block of 32-bit integers and returns the
/// input that follows it.
fn varbyte32<'a>(input: &'a [u32], out: &mut Vec<u32>) -> Result<&'a [u32]> {
    let outlen = input[0] as usize;
    let inlen = *input.get(1).ok_or_else(bad)? as usize;
    if inlen < 2 || inlen > input.len() {
        return Err(bad());
    }
    let (block, rest) = input.split_at(inlen);
    let start = out.len();
    let mut prev = 0u32;
    let mut delta = 0u32;
    let mut shift = 0u32;
    for &w in &block[2..] {
        for k in (0..4).rev() {
            let c = (w >> (8 * k)) & 0xff;
            if shift < 32 {
                delta = delta.wrapping_add((c & 0x7f) << shift);
            }
            shift += 7;
            if c & 0x80 == 0 {
                prev = delta.wrapping_add(prev);
                out.push(prev);
                delta = 0;
                shift = 0;
            }
        }
    }
    if out.len() - start != outlen {
        return Err(bad());
    }
    Ok(rest)
}

fn varbyte64<'a>(input: &'a [u64], out: &mut Vec<u64>, _signed: bool) -> Result<&'a [u64]> {
    let outlen = input[0] as u32 as usize;
    let inlen = (input[0] >> 32) as usize;
    if inlen < 1 || inlen > input.len() {
        return Err(bad());
    }
    let (block, rest) = input.split_at(inlen);
    let start = out.len();
    let mut prev = 0u64;
    let mut delta = 0u64;
    let mut shift = 0u32;
    for &w in &block[1..] {
        for k in (0..8).rev() {
            let c = (w >> (8 * k)) & 0xff;
            if shift < 64 {
                delta = delta.wrapping_add((c & 0x7f) << shift);
            }
            shift += 7;
            if c & 0x80 == 0 {
                prev = delta.wrapping_add(prev);
                out.push(prev);
                delta = 0;
                shift = 0;
            }
        }
    }
    if out.len() - start != outlen {
        return Err(bad());
    }
    Ok(rest)
}

/// Returns the `width`-bit integer at index `i` of the bit-packed `words`
/// of `bits`-bit words, packed least-significant bit first.
fn extract(words: &[u64], bits: u32, width: u32, i: usize) -> u64 {
    let off = i as u64 * u64::from(width);
    let word = (off / u64::from(bits)) as usize;
    let shift = (off % u64::from(bits)) as u32;
    let mut v = words[word] >> shift;
    if shift + width > bits {
        v |= words[word + 1] << (bits - shift);
    }
    let mask = if width >= 64 {
        u64::MAX
    } else {
        (1u64 << width) - 1
    };
    v & mask & if bits == 32 { 0xffff_ffff } else { u64::MAX }
}

fn binpack32<'a>(input: &'a [u32], out: &mut Vec<u32>) -> Result<&'a [u32]> {
    if input.len() < 3 {
        return Err(bad());
    }
    let n = input[0] as usize;
    if n % BLOCK32 != 0 {
        return Err(bad());
    }
    let mut prev = input[2];
    let mut pos = 3;
    let mut group = [0u64; 32];
    for _ in 0..n / BLOCK32 {
        let header = *input.get(pos).ok_or_else(bad)?;
        pos += 1;
        for g in 0..4 {
            let shift = 24 - 8 * g;
            let sign = (header >> (shift + 7)) & 1 == 1;
            let width = (header >> shift) & 0x7f;
            if width > 32 {
                return Err(bad());
            }
            let words = input.get(pos..pos + width as usize).ok_or_else(bad)?;
            pos += width as usize;
            if width == 32 {
                // The values are stored as is.
                out.extend_from_slice(words);
                prev = words[31];
                continue;
            }
            for (k, w) in words.iter().enumerate() {
                group[k] = u64::from(*w);
            }
            for i in 0..32 {
                let v = if width == 0 {
                    0
                } else {
                    extract(&group, 32, width, i) as u32
                };
                let d = if sign {
                    (v >> 1) ^ (v & 1).wrapping_neg()
                } else {
                    v
                };
                prev = prev.wrapping_add(d);
                out.push(prev);
            }
        }
    }
    Ok(&input[pos..])
}

fn binpack64<'a>(input: &'a [u64], out: &mut Vec<u64>, signed: bool) -> Result<&'a [u64]> {
    if input.len() < 2 {
        return Err(bad());
    }
    let n = input[0] as u32 as usize;
    if n % BLOCK64 != 0 {
        return Err(bad());
    }
    let mut prev = input[1];
    let mut pos = 2;
    for _ in 0..n / BLOCK64 {
        let header = *input.get(pos).ok_or_else(bad)?;
        pos += 1;
        for g in 0..4u32 {
            let shift = 24 - 8 * g;
            let sign = (header >> (shift + 7)) & 1 == 1;
            let bitlen = ((header >> shift) & 0x7f) as u32;
            // Only the signed codec trims trailing zeros.
            let ntz = if signed {
                ((header >> (56 - 8 * g)) & 0xff) as u32
            } else {
                0
            };
            let width = bitlen
                .checked_sub(ntz)
                .filter(|&w| w <= 64)
                .ok_or_else(bad)?;
            if ntz >= 64 {
                return Err(bad());
            }
            let words = input.get(pos..pos + width as usize).ok_or_else(bad)?;
            pos += width as usize;
            if width == 64 {
                out.extend_from_slice(words);
                prev = words[63];
                continue;
            }
            for i in 0..64 {
                let v = if width == 0 {
                    0
                } else {
                    extract(words, 64, width, i)
                };
                let d = if sign {
                    (v >> 1) ^ (v & 1).wrapping_neg()
                } else {
                    v
                };
                prev = prev.wrapping_add(d << ntz);
                out.push(prev);
            }
        }
    }
    Ok(&input[pos..])
}

/// Encodes a segment of unsigned 32-bit integers.
pub(crate) fn compress_uint32s(vals: &[u32]) -> Vec<u8> {
    let mut out: Vec<u32> = Vec::new();
    if vals.is_empty() {
        return Vec::new();
    }
    let full = vals.len() / BLOCK32 * BLOCK32;
    let mut last = 0;
    if full > 0 {
        last = pack32(&vals[..full], &mut out);
    }
    if full < vals.len() {
        let rest = &vals[full..];
        let start = out.len();
        out.push(rest.len() as u32);
        out.push(0);
        let mut bytes = Vec::with_capacity(rest.len() * 2);
        let mut prev = 0u32;
        for &v in rest {
            put_varbyte(&mut bytes, u64::from(v.wrapping_sub(prev)));
            prev = v;
        }
        for chunk in bytes.chunks(4) {
            // Pad with continuation bytes, which don't end a value.
            let mut b = [0x80u8; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            out.push(u32::from_be_bytes(b));
        }
        last = out.len() - start;
        out[start + 1] = last as u32;
    }
    // The length of the last block ends the segment.
    out.push(last as u32);
    out.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// Encodes a segment of unsigned 64-bit integers (Go's `CompressUint64`).
pub(crate) fn compress_uint64s(vals: &[u64]) -> Vec<u8> {
    compress64(vals, false)
}

/// Encodes a segment of signed 64-bit integers, given as their bits (Go's
/// `CompressInt64`, which differs from `CompressUint64` in that a group
/// whose deltas are all non-negative stores their common trailing zero
/// bits once, in the block header, rather than in each delta).
pub(crate) fn compress_int64s(vals: &[u64]) -> Vec<u8> {
    compress64(vals, true)
}

/// Encodes a segment of 64-bit integers with the signed or unsigned
/// codec.
fn compress64(vals: &[u64], signed: bool) -> Vec<u8> {
    let mut out: Vec<u64> = Vec::new();
    if vals.is_empty() {
        return Vec::new();
    }
    let full = vals.len() / BLOCK64 * BLOCK64;
    let mut last = 0;
    if full > 0 {
        last = pack64(&vals[..full], &mut out, signed);
    }
    if full < vals.len() {
        let rest = &vals[full..];
        let start = out.len();
        out.push(0);
        let mut bytes = Vec::with_capacity(rest.len() * 2);
        let mut prev = 0u64;
        for &v in rest {
            put_varbyte(&mut bytes, v.wrapping_sub(prev));
            prev = v;
        }
        for chunk in bytes.chunks(8) {
            let mut b = [0x80u8; 8];
            b[..chunk.len()].copy_from_slice(chunk);
            out.push(u64::from_be_bytes(b));
        }
        last = out.len() - start;
        out[start] = rest.len() as u64 | (last as u64) << 32;
    }
    out.push(last as u64);
    out.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// Appends `v` in groups of seven bits, low bits first, where the high bit
/// of a byte says another byte follows.
fn put_varbyte(bytes: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        bytes.push(v as u8 | 0x80);
        v >>= 7;
    }
    bytes.push(v as u8);
}

/// Appends a delta bit-packed block of the 32-bit integers `vals`, whose
/// length is a multiple of the block size, and returns the block's length
/// in words.
fn pack32(vals: &[u32], out: &mut Vec<u32>) -> usize {
    let start = out.len();
    out.extend_from_slice(&[vals.len() as u32, 0, vals[0]]);
    let mut prev = vals[0];
    for block in vals.chunks_exact(BLOCK32) {
        let at = out.len();
        out.push(0);
        let mut header = 0u32;
        for (g, group) in block.chunks_exact(32).enumerate() {
            let mut deltas = [0u32; 32];
            let mut p = prev;
            let mut negative = false;
            for (d, &v) in deltas.iter_mut().zip(group) {
                *d = v.wrapping_sub(p);
                negative |= (*d as i32) < 0;
                p = v;
            }
            if negative {
                for d in &mut deltas {
                    *d = (*d << 1) ^ ((*d as i32) >> 31) as u32;
                }
            }
            let width = 32 - deltas.iter().fold(0, |a, d| a | d).leading_zeros();
            header |= (u32::from(negative) << 7 | width) << (24 - 8 * g);
            if width == 32 {
                // The values are stored as is.
                out.extend_from_slice(group);
            } else {
                let mut acc = 0u64;
                let mut bits = 0;
                for &d in &deltas {
                    acc |= u64::from(d) << bits;
                    bits += width;
                    if bits >= 32 {
                        out.push(acc as u32);
                        acc >>= 32;
                        bits -= 32;
                    }
                }
            }
            prev = group[31];
        }
        out[at] = header;
    }
    out[start + 1] = (out.len() - start) as u32;
    out.len() - start
}

/// Appends a delta bit-packed block of the 64-bit integers `vals`, whose
/// length is a multiple of the block size, with the signed codec (see
/// [`compress_int64s`]) or the unsigned one, and returns the block's
/// length in words.
fn pack64(vals: &[u64], out: &mut Vec<u64>, signed: bool) -> usize {
    let start = out.len();
    out.extend_from_slice(&[0, vals[0]]);
    let mut prev = vals[0];
    for block in vals.chunks_exact(BLOCK64) {
        let at = out.len();
        out.push(0);
        let mut header = 0u64;
        for (g, group) in block.chunks_exact(64).enumerate() {
            let mut deltas = [0u64; 64];
            let mut p = prev;
            let mut negative = false;
            for (d, &v) in deltas.iter_mut().zip(group) {
                *d = v.wrapping_sub(p);
                negative |= (*d as i64) < 0;
                p = v;
            }
            if negative {
                for d in &mut deltas {
                    *d = (*d << 1) ^ ((*d as i64) >> 63) as u64;
                }
            }
            let all = deltas.iter().fold(0, |a, d| a | d);
            let bitlen = 64 - all.leading_zeros();
            // Go's signed codec shifts out the trailing zeros the deltas
            // share when none is negative, storing their count (ntz) in
            // bits 56..32 of the header, a byte per group.
            let ntz = if signed && !negative && all != 0 {
                all.trailing_zeros()
            } else {
                0
            };
            if ntz > 0 {
                for d in &mut deltas {
                    *d >>= ntz;
                }
                header |= u64::from(ntz) << (56 - 8 * g);
            }
            let width = bitlen - ntz;
            header |= (u64::from(negative) << 7 | u64::from(bitlen)) << (24 - 8 * g);
            if width == 64 {
                out.extend_from_slice(group);
            } else {
                let mut acc = 0u128;
                let mut bits = 0;
                for &d in &deltas {
                    acc |= u128::from(d) << bits;
                    bits += width;
                    if bits >= 64 {
                        out.push(acc as u64);
                        acc >>= 64;
                        bits -= 64;
                    }
                }
            }
            prev = group[63];
        }
        out[at] = header;
    }
    out[start] = vals.len() as u64 | ((out.len() - start) as u64) << 32;
    out.len() - start
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes32(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn varbyte() {
        // The encoding of [1, 2, 300] by CompressUint32: a varbyte block of
        // 3 values (deltas 1, 1, 298) in 3 words, then the block length.
        // 298 = 0b10_0101010 is the bytes 0xaa, 0x02.
        let block = [3u32, 3, 0x0101_aa02, 3];
        assert_eq!(uint32s(&bytes32(&block)).unwrap(), vec![1, 2, 300]);
        assert!(uint32s(&[]).unwrap().is_empty());
    }

    #[test]
    fn extract_bits() {
        // Three 5-bit values packed into one 32-bit word.
        let w = 3 | (17 << 5) | (31 << 10);
        assert_eq!(extract(&[w, 0], 32, 5, 0), 3);
        assert_eq!(extract(&[w, 0], 32, 5, 1), 17);
        assert_eq!(extract(&[w, 0], 32, 5, 2), 31);
        // A value straddling two words.
        let words = [0xf000_0000u64, 0x1];
        assert_eq!(
            extract(&words, 32, 5, 5),
            ((0xf000_0000u64 >> 25) | (1 << 7)) & 0x1f
        );
    }

    /// A sequence of pseudorandom numbers.
    fn random(seed: u64) -> impl FnMut() -> u64 {
        let mut x = seed | 1;
        move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        }
    }

    #[test]
    fn compress() {
        // The encodings that CompressUint32 and CompressInt64 make.
        assert_eq!(
            compress_uint32s(&[1, 2, 300]),
            bytes32(&[3, 3, 0x0101_aa02, 3])
        );
        assert_eq!(compress_uint32s(&[0, 3]), bytes32(&[2, 3, 0x0003_8080, 3]));
        let words: Vec<u8> = [0x3_0000_0001u64, u64::MAX, 0xff01_8080_8080_8080, 3]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        assert_eq!(compress_uint64s(&[-1i64 as u64]), words);
        assert!(compress_uint32s(&[]).is_empty());
        assert!(compress_uint64s(&[]).is_empty());
        // Values of each shape and length round trip.
        let mut next = random(42);
        for n in [1, 2, 31, 127, 128, 129, 255, 256, 257, 511, 512, 700, 1300] {
            for shape in 0..8 {
                let vals: Vec<u64> = (0..n as u64)
                    .map(|i| match shape {
                        0 => i,
                        1 => 7,
                        2 => next(),
                        3 => next() % 1000,
                        4 => u64::MAX - i * 3,
                        5 => (i * 1000).wrapping_sub(next() % 3),
                        6 => (i * 128) << (next() % 3),
                        _ => {
                            if i % 64 == 5 {
                                next()
                            } else {
                                i
                            }
                        }
                    })
                    .collect();
                assert_eq!(uint64s(&compress_uint64s(&vals)).unwrap(), vals);
                let signed: Vec<i64> = vals.iter().map(|&v| v as i64).collect();
                assert_eq!(int64s(&compress_uint64s(&vals)).unwrap(), signed);
                assert_eq!(int64s(&compress_int64s(&vals)).unwrap(), signed);
                let small: Vec<u32> = vals.iter().map(|&v| v as u32).collect();
                assert_eq!(uint32s(&compress_uint32s(&small)).unwrap(), small);
            }
        }
    }
}

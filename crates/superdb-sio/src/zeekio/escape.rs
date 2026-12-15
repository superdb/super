//! Zeek string escapes (Go's `sio/zeekio/escape.go`).

use crate::util::{decode_rune, is_print};

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// Go's `EscapeZeekHex`: replaces each byte that isn't part of a valid,
/// printable UTF-8 rune with `\xhh`, as Zeek does in its JSON output.
pub fn escape_zeek_hex(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let (mut start, mut i) = (0, 0);
    while i < b.len() {
        let (r, n) = decode_rune(&b[i..]);
        match r {
            Some(c) if is_print(c) => i += n,
            _ => {
                out.extend_from_slice(&b[start..i]);
                let c = b[i];
                out.extend_from_slice(&[
                    b'\\',
                    b'x',
                    HEX_DIGITS[usize::from(c >> 4)],
                    HEX_DIGITS[usize::from(c & 0xf)],
                ]);
                i += 1;
                start = i;
            }
        }
    }
    out.extend_from_slice(&b[start..]);
    out
}

/// Go's `unescapeZeekString`: replaces `\xhh` and the escapes of
/// backslash, quote, and the control characters `\b \f \n \r \t` with
/// the bytes they stand for, leaving any other backslash alone.
pub fn unescape_zeek_string(data: &[u8]) -> Vec<u8> {
    if !data.contains(&b'\\') {
        return data.to_vec();
    }
    let mut buf = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        let mut c = data[i];
        if c == b'\\' && data.len() - i >= 2 {
            let n;
            (c, n) = parse_zeek_escape(&data[i..]);
            i += n;
        } else {
            i += 1;
        }
        buf.push(c);
    }
    buf
}

/// Go's `parseZeekEscape`: the byte an escape at the start of `data`
/// stands for and the escape's length.
fn parse_zeek_escape(data: &[u8]) -> (u8, usize) {
    if data.len() >= 4 && data[1] == b'x' {
        let v1 = unhex(data[2]);
        let v2 = unhex(data[3]);
        // Go checks v1 <= 0xf || v2 <= 0xf, so a single bad hex digit is
        // decoded as Go's Unhex decodes it (as 0xff) and shifted in; see
        // port/DIVERGENCES.md.
        if v1 <= 0xf && v2 <= 0xf {
            return (v1 << 4 | v2, 4);
        }
    } else if data.len() >= 2 {
        let c = unesc(data[1]);
        if c != 0 {
            return (c, 2);
        }
    }
    (data[0], 1)
}

/// Go's `sup.Unhex`: a hex digit's value, or 0xff if it isn't one.
fn unhex(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0xff,
    }
}

fn unesc(c: u8) -> u8 {
    match c {
        b'\\' => b'\\',
        b'"' => b'"',
        b'b' => 0x08,
        b'f' => 0x0c,
        b'n' => b'\n',
        b'r' => b'\r',
        b't' => b'\t',
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescape() {
        assert_eq!(unescape_zeek_string(b"a\\x41b"), b"aAb");
        assert_eq!(unescape_zeek_string(b"\\\\"), b"\\");
        assert_eq!(unescape_zeek_string(b"\\t\\q"), b"\t\\q");
        assert_eq!(unescape_zeek_string(b"\\x4"), b"\\x4");
        // One bad hex digit leaves the escape alone (Go decodes it; see
        // port/DIVERGENCES.md).
        assert_eq!(unescape_zeek_string(b"\\x4g"), b"\\x4g");
    }

    #[test]
    fn escape_hex() {
        assert_eq!(escape_zeek_hex(b"a\xffb"), b"a\\xffb");
        assert_eq!(escape_zeek_hex(b"a\x01"), b"a\\x01");
        assert_eq!(escape_zeek_hex("é".as_bytes()), "é".as_bytes());
    }
}

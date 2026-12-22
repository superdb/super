//! sonic's `unquote.String` (native `unquote` with `F_UNICODE_REPLACE`).

use super::{ERR_EOF, ERR_ESCAPE, ERR_INVAL, ParsingError};

/// Unescapes the contents of a JSON string (without its quotes).  Bytes
/// other than escapes are copied as they are, so invalid UTF-8 stays
/// invalid.  A `\u` escape of a surrogate that isn't the first half of a
/// valid pair becomes U+FFFD.
pub fn unquote(s: &[u8]) -> Result<Vec<u8>, ParsingError> {
    let mut dp = Vec::with_capacity(s.len());
    let mut sp = 0;
    loop {
        // Copy the plain text up to the next backslash.
        let Some(n) = s[sp..].iter().position(|&c| c == b'\\') else {
            dp.extend_from_slice(&s[sp..]);
            return Ok(dp);
        };
        dp.extend_from_slice(&s[sp..sp + n]);
        // Skip the backslash and the escape character.
        sp += n + 2;
        if sp > s.len() {
            return Err(ParsingError::from_code(-ERR_EOF));
        }
        let cc = match s[sp - 1] {
            b'/' => b'/',
            b'"' => b'"',
            b'b' => b'\x08',
            b'f' => b'\x0c',
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'\\' => b'\\',
            b'u' => 0,
            _ => return Err(ParsingError::from_code(-ERR_ESCAPE)),
        };
        if cc != 0 {
            dp.push(cc);
            continue;
        }
        if s.len() - sp < 4 {
            return Err(ParsingError::from_code(-ERR_EOF));
        }
        let Some(mut r0) = unhex16(&s[sp..]) else {
            return Err(ParsingError::from_code(-ERR_INVAL));
        };
        sp += 4;
        // The native code's retry_decode loop.
        loop {
            if !(0xd800..=0xdfff).contains(&r0) {
                push_char(&mut dp, r0);
                break;
            }
            // A surrogate half must be followed by the other half.
            let nb = s.len() - sp;
            if nb < 6 || r0 > 0xdbff || s[sp] != b'\\' || s[sp + 1] != b'u' {
                push_char(&mut dp, 0xfffd);
                break;
            }
            let Some(r1) = unhex16(&s[sp + 2..]) else {
                return Err(ParsingError::from_code(-ERR_INVAL));
            };
            sp += 6;
            if !(0xdc00..=0xdfff).contains(&r1) {
                push_char(&mut dp, 0xfffd);
                r0 = r1;
                continue;
            }
            push_char(&mut dp, 0x10000 + ((r0 - 0xd800) << 10) + (r1 - 0xdc00));
            break;
        }
    }
}

/// The native `unhex16_is` and `unhex16_fast`: the value of four hex
/// digits at the start of `s`.
fn unhex16(s: &[u8]) -> Option<u32> {
    s[..4].iter().try_fold(0, |v, &c| {
        let d = (c as char).to_digit(16)?;
        Some(v << 4 | d)
    })
}

fn push_char(dp: &mut Vec<u8>, r: u32) {
    let c = char::from_u32(r).expect("not a surrogate");
    let mut buf = [0; 4];
    dp.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uq(s: &str) -> Result<String, ParsingError> {
        unquote(s.as_bytes()).map(|b| String::from_utf8(b).unwrap())
    }

    #[test]
    fn escapes() {
        assert_eq!(
            uq(r#"a\"b\\c\/\b\f\n\r\t"#).unwrap(),
            "a\"b\\c/\x08\x0c\n\r\t"
        );
        assert_eq!(uq(r"\u00e9\u20ac\ud83d\ude00").unwrap(), "é€😀");
        // Lone and mismatched surrogates.
        assert_eq!(uq(r"\ud800").unwrap(), "\u{fffd}");
        assert_eq!(uq(r"\udc00x").unwrap(), "\u{fffd}x");
        assert_eq!(uq(r"\ud800\u0041").unwrap(), "\u{fffd}A");
        assert_eq!(uq(r"\ud800\ud800\udc00").unwrap(), "\u{fffd}\u{10000}");
    }

    #[test]
    fn errors() {
        assert_eq!(uq(r"\x"), Err(ParsingError::InvalidEscape));
        assert_eq!(uq(r"\u12"), Err(ParsingError::Eof));
        assert_eq!(uq(r"\u12g4"), Err(ParsingError::InvalidChar));
        assert_eq!(uq(r"\ud800\u12g4"), Err(ParsingError::InvalidChar));
        assert_eq!(uq("\\"), Err(ParsingError::Eof));
    }
}

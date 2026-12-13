//! JSON input and output (Go's `sio/jsonio`).
//!
//! | Rust module    | Go source |
//! |----------------|-----------|
//! | `valreader`    | `sio/jsonio/valreader.go`, `pkg/jsonskip` |
//! | `stream`       | `sio/jsonio/stream.go` |
//! | `reader`       | `sio/jsonio/reader.go` |
//! | `builder`      | `sio/jsonio/jsonvec/{builder,record,array,map,union,materialize}.go` (typing rules only) |
//! | `mappaths`     | `sio/jsonio/jsonvec/mappaths.go` |
//! | `writer`       | `sio/jsonio/writer.go`, `pkg/nano` (`Duration.String`), Go's `encoding/json` encoding of primitives |
//! | `arraywriter`  | `sio/jsonio/arraywriter.go` |
//!
//! The parser is a port of the parts of sonic that Go uses
//! ([`crate::sonic`]).  Go's `jsonvec` builds vectors; until the runtime
//! needs them, [`Reader`] builds `superdb::Value`s with the same types.

mod arraywriter;
mod builder;
mod mappaths;
mod reader;
mod stream;
mod valreader;
mod writer;

use std::fmt;

pub use arraywriter::ArrayWriter;
pub use mappaths::{MAX_MAP_KEY_FRACTION, MIN_MAP_KEYS, MIN_MAP_OBJECTS, MapPaths};
pub use reader::{DEFAULT_BYTE_CAP, DEFAULT_INPUT_CAP, Reader, ReaderOpts};
pub use valreader::ValReader;
pub use writer::{Writer, WriterOpts};

use crate::sonic::ParsingError;

/// An error reading or writing JSON.  Its message is Go's.
#[derive(Debug)]
pub struct Error {
    msg: String,
}

impl Error {
    pub(crate) fn new(msg: impl Into<String>) -> Error {
        Error { msg: msg.into() }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Error {
        Error::new(err.to_string())
    }
}

impl From<ParsingError> for Error {
    fn from(err: ParsingError) -> Error {
        Error::new(err.to_string())
    }
}

/// Go's `strconv.Quote` (as `%q` formats a string), for error messages.
///
/// Go escapes the runes that `unicode.IsPrint` rejects.  Rust's standard
/// library has no Unicode category tables, so this escapes the control
/// characters, the spaces other than U+0020, and the format characters
/// listed below, and takes other runes as printable.  It differs from Go
/// only for unassigned code points and rare format characters.
pub(crate) fn go_quote(b: &[u8]) -> String {
    let mut out = String::from("\"");
    let mut rest = b;
    while !rest.is_empty() {
        let (c, n) = decode_rune(rest);
        match c {
            None => out.push_str(&format!("\\x{:02x}", rest[0])),
            Some('"') => out.push_str("\\\""),
            Some('\\') => out.push_str("\\\\"),
            Some(c) if is_go_print(c) => out.push(c),
            Some('\x07') => out.push_str("\\a"),
            Some('\x08') => out.push_str("\\b"),
            Some('\x0c') => out.push_str("\\f"),
            Some('\n') => out.push_str("\\n"),
            Some('\r') => out.push_str("\\r"),
            Some('\t') => out.push_str("\\t"),
            Some('\x0b') => out.push_str("\\v"),
            Some(c) if (c as u32) < 0x20 || c == '\x7f' => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            Some(c) if (c as u32) < 0x10000 => out.push_str(&format!("\\u{:04x}", c as u32)),
            Some(c) => out.push_str(&format!("\\U{:08x}", c as u32)),
        }
        rest = &rest[n..];
    }
    out.push('"');
    out
}

/// Decodes the first rune of `b` as Go's `utf8.DecodeRune` does: an
/// invalid encoding is `None` with length 1.
fn decode_rune(b: &[u8]) -> (Option<char>, usize) {
    for k in 1..=b.len().min(4) {
        if let Ok(s) = std::str::from_utf8(&b[..k]) {
            return (s.chars().next(), k);
        }
    }
    (None, 1)
}

fn is_go_print(c: char) -> bool {
    let u = c as u32;
    if u < 0x80 {
        return (0x20..0x7f).contains(&u);
    }
    !(c.is_control()
        || (c.is_whitespace())
        || matches!(u,
            0xad | 0x600..=0x605 | 0x61c | 0x6dd | 0x70f | 0x890..=0x891 | 0x8e2
            | 0x180e | 0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x2064
            | 0x2066..=0x206f | 0xfeff | 0xfff9..=0xfffb | 0x110bd | 0x110cd
            | 0x13430..=0x1343f | 0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a
            | 0xe0001 | 0xe0020..=0xe007f
            | 0xe000..=0xf8ff | 0xf0000..=0xffffd | 0x100000..=0x10fffd
            | 0xfdd0..=0xfdef)
        || (u & 0xfffe) == 0xfffe)
}

#[cfg(test)]
mod tests {
    use super::go_quote;

    #[test]
    fn quote() {
        assert_eq!(go_quote(b"a"), r#""a""#);
        assert_eq!(go_quote(b"a\"b\\\n\x01\x7f"), r#""a\"b\\\n\x01\x7f""#);
        assert_eq!(
            go_quote("é\u{a0}\u{200b}😀".as_bytes()),
            "\"é\\u00a0\\u200b😀\""
        );
        assert_eq!(go_quote(b"\xff"), r#""\xff""#);
    }
}

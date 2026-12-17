//! UUIDs, which Go's DAG holds as `uuid.UUID` (the `uuid` package) and
//! marshals as values of type `uuid`.

use std::fmt;

use serde::de::{self, Deserialize, Deserializer, Visitor};
use superdb::{Type, Value};

use crate::marshal::Marshal;

/// A UUID.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Uuid(pub [u8; 16]);

impl Uuid {
    /// Parses the canonical text form, e.g.,
    /// `123e4567-e89b-12d3-a456-426614174000`.
    pub fn parse(s: &str) -> Option<Uuid> {
        let b = s.as_bytes();
        if b.len() != 36 || [8, 13, 18, 23].iter().any(|&i| b[i] != b'-') {
            return None;
        }
        let hex: Vec<u8> = b.iter().copied().filter(|&c| c != b'-').collect();
        // from_str_radix would take a sign.
        if hex.len() != 32 || !hex.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        let mut out = [0u8; 16];
        for (i, pair) in hex.chunks(2).enumerate() {
            let s = std::str::from_utf8(pair).ok()?;
            out[i] = u8::from_str_radix(s, 16).ok()?;
        }
        Some(Uuid(out))
    }

    /// Parses a table or commit ID as Go's `dbid.ParseID` does: a UUID in
    /// any form Go's `uuid.Parse` takes (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`,
    /// with `urn:uuid:` in front or in braces, or 32 hex digits), or `0x`
    /// and 32 hex digits, as SUP prints a UUID's bytes, so one can be
    /// pasted from BSUP output.
    pub fn parse_id(s: &str) -> Option<Uuid> {
        match s.strip_prefix("0x") {
            Some(hex) if s.len() == 34 => decode_hex(hex),
            _ => parse_go_uuid(s),
        }
        .map(Uuid)
    }
}

/// Go 1.27's `uuid.Parse` (`UUID.UnmarshalText`).
fn parse_go_uuid(s: &str) -> Option<[u8; 16]> {
    let mut b = s.as_bytes();
    match b.len() {
        45 => b = b.strip_prefix(b"urn:uuid:").unwrap_or(b),
        38 => {
            b = b.strip_prefix(b"{").unwrap_or(b);
            b = b.strip_suffix(b"}").unwrap_or(b);
        }
        32 => return decode_hex(s),
        _ => {}
    }
    if b.len() != 36 || [8, 13, 18, 23].iter().any(|&i| b[i] != b'-') {
        return None;
    }
    let hex: Vec<u8> = [&b[0..8], &b[9..13], &b[14..18], &b[19..23], &b[24..36]].concat();
    decode_hex(std::str::from_utf8(&hex).ok()?)
}

/// 16 bytes from 32 hex digits of either case (Go's `hex.Decode`).
fn decode_hex(s: &str) -> Option<[u8; 16]> {
    let b = s.as_bytes();
    if b.len() != 32 {
        return None;
    }
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = [0u8; 16];
    for (i, pair) in b.chunks(2).enumerate() {
        out[i] = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(out)
}

impl fmt::Display for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, b) in self.0.iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                f.write_str("-")?;
            }
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

/// Reads a `uuid` value.  superdb passes it to serde as its 16 bytes, except
/// inside the DAG's `kind`-tagged enums, where serde buffers values through
/// `deserialize_any` and superdb passes it as its text, so both are read.
impl<'de> Deserialize<'de> for Uuid {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Uuid, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = Uuid;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a uuid")
            }
            fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Uuid, E> {
                <[u8; 16]>::try_from(v)
                    .map(Uuid)
                    .map_err(|_| E::invalid_length(v.len(), &self))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Uuid, E> {
                Uuid::parse(v).ok_or_else(|| E::invalid_value(de::Unexpected::Str(v), &self))
            }
        }
        d.deserialize_bytes(V)
    }
}

/// Go's `uuid.UUID`, which Go marshals as `uuid`.
impl Marshal for Uuid {
    fn lookup_type(_: &superdb::Marshaler) -> superdb::Result<Type> {
        Ok(Type::UUID)
    }
    fn encode_any(&self, _: &superdb::Marshaler) -> superdb::Result<Value> {
        Ok(Value::Uuid(self.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_display() {
        let s = "123e4567-e89b-12d3-a456-426614174000";
        assert_eq!(Uuid::parse(s).unwrap().to_string(), s);
        assert_eq!(Uuid::parse("123e4567e89b12d3a456426614174000xxxx"), None);
        assert_eq!(Uuid::parse("123e4567-e89b-12d3-a456-42661417400g"), None);
        assert_eq!(Uuid::parse("+23e4567-e89b-12d3-a456-426614174000"), None);
    }

    #[test]
    fn parse_id_forms() {
        let s = "123e4567-e89b-12d3-a456-426614174000";
        let id = Uuid::parse(s);
        assert!(id.is_some());
        for form in [
            s.to_string(),
            s.to_uppercase(),
            format!("urn:uuid:{s}"),
            format!("{{{s}}}"),
            s.replace('-', ""),
            format!("0x{}", s.replace('-', "")),
        ] {
            assert_eq!(Uuid::parse_id(&form), id, "{form}");
        }
        for bad in [
            "",
            "t1",
            "0x+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1",
            "+23e4567-e89b-12d3-a456-426614174000",
            "123e4567-e89b-12d3-a456-42661417400g",
        ] {
            assert_eq!(Uuid::parse_id(bad), None, "{bad}");
        }
    }
}

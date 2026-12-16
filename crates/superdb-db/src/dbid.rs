//! Table and commit IDs in text, and `table@branch` names (Go's `dbid`).

use std::fmt;

use superdb_dag::Uuid;

use crate::error::{Error, Result};

/// Parses a table or commit ID (Go's `dbid.ParseID`): a UUID in any form
/// Go's `uuid.Parse` takes (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`, with
/// `urn:uuid:` in front or in braces, or 32 hex digits), or `0x` and 32
/// hex digits, as SUP prints a UUID's bytes, so one can be pasted from
/// BSUP output.
pub fn parse_id(s: &str) -> Result<Uuid> {
    let id = match s.strip_prefix("0x") {
        Some(hex) if s.len() == 34 => decode_hex(hex),
        _ => parse_uuid(s),
    };
    id.map(Uuid)
        .ok_or_else(|| Error::other(format!("invalid ID: {s}")))
}

/// Parses each of `ss` with [`parse_id`] (Go's `dbid.ParseIDs`).
pub fn parse_ids<S: AsRef<str>>(ss: &[S]) -> Result<Vec<Uuid>> {
    ss.iter().map(|s| parse_id(s.as_ref())).collect()
}

/// Go 1.27's `uuid.Parse` (`UUID.UnmarshalText`).
fn parse_uuid(s: &str) -> Option<[u8; 16]> {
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

/// A table and branch, as `table@branch` names them (Go's
/// `dbid.Committish`).  The branch may also be a commit ID.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Committish {
    pub table: String,
    pub branch: String,
}

impl Committish {
    /// Splits `s` at its last `@` (Go's `ParseCommittish`).  With no `@`,
    /// the branch is empty.
    pub fn parse(s: &str) -> Result<Committish> {
        if s.is_empty() {
            return Err(Error::other("empty table and branch"));
        }
        if s.contains('\'') {
            return Err(Error::other(
                "table and branch names may not contain single quote characters",
            ));
        }
        Ok(match s.rfind('@') {
            Some(i) => Committish {
                table: s[..i].to_string(),
                branch: s[i + 1..].to_string(),
            },
            None => Committish {
                table: s.to_string(),
                branch: String::new(),
            },
        })
    }

    /// The `from` clause of a query of this table and branch, with
    /// `:meta` after it if `meta` isn't empty (Go's `FromSpec`).  A branch
    /// that is a commit ID is left unquoted.
    pub fn from_spec(&self, meta: &str) -> Result<String> {
        if self.table.is_empty() {
            return Err(Error::other("no table"));
        }
        let mut s = if parse_id(&self.branch).is_ok() {
            format!("from '{}'@{}", self.table, self.branch)
        } else {
            format!("from '{}'@'{}'", self.table, self.branch)
        };
        if !meta.is_empty() {
            s.push(':');
            s.push_str(meta);
        }
        Ok(s)
    }

    /// Whether both the table and the branch are empty (Go's `IsZero`).
    pub fn is_zero(&self) -> bool {
        self.table.is_empty() && self.branch.is_empty()
    }
}

/// `table@branch` (Go's `String`).
impl fmt::Display for Committish {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.table, self.branch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Go's TestParseID.
    #[test]
    fn parse_id_go() {
        let id = parse_id("0x01234567890123456789012345678901").unwrap();
        assert_eq!(id.to_string(), "01234567-8901-2345-6789-012345678901");

        // _ isn't a valid hexadecimal digit.
        let s = "0x012345678901234567890123456789012345678_";
        assert_eq!(
            parse_id(s).unwrap_err().to_string(),
            format!("invalid ID: {s}")
        );

        let s = "01a11990-01e2-7cb4-a33f-d3f97191b61a";
        assert_eq!(parse_id(s).unwrap().to_string(), s);

        // Too long.
        let s = "0A42ooXOWFkGit78ZjPVLpDkRgnn";
        assert_eq!(
            parse_id(s).unwrap_err().to_string(),
            format!("invalid ID: {s}")
        );

        // Too short.
        let s = "0A42ooXOWFkGit78ZjPVLpDkRg";
        assert_eq!(
            parse_id(s).unwrap_err().to_string(),
            format!("invalid ID: {s}")
        );
    }

    /// The other forms Go's uuid.Parse takes, and near misses.
    #[test]
    fn parse_id_forms() {
        let want = "01a11990-01e2-7cb4-a33f-d3f97191b61a";
        for s in [
            want,
            "01A11990-01E2-7CB4-A33F-D3F97191B61A",
            "urn:uuid:01a11990-01e2-7cb4-a33f-d3f97191b61a",
            "{01a11990-01e2-7cb4-a33f-d3f97191b61a}",
            "01a1199001e27cb4a33fd3f97191b61a",
            "0x01a1199001e27cb4a33fd3f97191b61a",
        ] {
            assert_eq!(parse_id(s).unwrap().to_string(), want, "{s}");
        }
        for s in [
            "",
            "0x",
            "{01a11990-01e2-7cb4-a33f-d3f97191b61a",
            "(01a11990-01e2-7cb4-a33f-d3f97191b61a)",
            "urn:uuix:01a11990-01e2-7cb4-a33f-d3f97191b61a",
            "01a11990x01e2-7cb4-a33f-d3f97191b61a",
            "01a11990-01e2-7cb4-a33f-d3f97191b61g",
            "+1a11990-01e2-7cb4-a33f-d3f97191b61a",
            "0x01a1199001e27cb4a33fd3f97191b61",
            "0X01a1199001e27cb4a33fd3f97191b61a",
            "01a11990-01e2-7cb4-a33f-d3f97191b61é",
        ] {
            assert!(parse_id(s).is_err(), "{s}");
        }
        let ids = parse_ids(&[want, "0x01a1199001e27cb4a33fd3f97191b61a"]).unwrap();
        assert_eq!(ids[0], ids[1]);
        assert_eq!(
            parse_ids(&[want, "x"]).unwrap_err().to_string(),
            "invalid ID: x"
        );
    }

    #[test]
    fn committish() {
        let c = Committish::parse("a@b@c").unwrap();
        assert_eq!((c.table.as_str(), c.branch.as_str()), ("a@b", "c"));
        assert_eq!(c.to_string(), "a@b@c");
        assert_eq!(c.from_spec("").unwrap(), "from 'a@b'@'c'");
        let c = Committish::parse("t").unwrap();
        assert_eq!(c.branch, "");
        assert_eq!(c.from_spec("log").unwrap(), "from 't'@'':log");
        let id = "01a11990-01e2-7cb4-a33f-d3f97191b61a";
        let c = Committish::parse(&format!("t@{id}")).unwrap();
        assert_eq!(c.from_spec("").unwrap(), format!("from 't'@{id}"));
        assert_eq!(
            Committish::parse("").unwrap_err().to_string(),
            "empty table and branch"
        );
        assert_eq!(
            Committish::parse("t'@b").unwrap_err().to_string(),
            "table and branch names may not contain single quote characters"
        );
        let c = Committish::parse("@b").unwrap();
        assert_eq!(c.from_spec("").unwrap_err().to_string(), "no table");
        assert!(Committish::default().is_zero());
        assert!(!c.is_zero());
    }
}

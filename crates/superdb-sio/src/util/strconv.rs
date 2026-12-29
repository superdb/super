//! The parsing of numbers and booleans for the readers, by the standard
//! library with the error messages of Go's `strconv`.

use std::num::{IntErrorKind, ParseIntError};
use std::str::FromStr;

use super::go_quote;
use crate::Error;

fn syntax_error(func: &str, s: &[u8]) -> Error {
    Error::new(format!(
        "strconv.{func}: parsing {}: invalid syntax",
        go_quote(s)
    ))
}

fn range_error(func: &str, s: &[u8]) -> Error {
    Error::new(format!(
        "strconv.{func}: parsing {}: value out of range",
        go_quote(s)
    ))
}

/// Go's `strconv.ParseBool`.
pub fn parse_bool(b: &[u8]) -> Result<bool, Error> {
    bool_value(b).ok_or_else(|| syntax_error("ParseBool", b))
}

/// Go's `strconv.ParseBool` without its error, which quotes the whole
/// input and so is costly for a long one.
pub fn bool_value(b: &[u8]) -> Option<bool> {
    match b {
        b"1" | b"t" | b"T" | b"TRUE" | b"true" | b"True" => Some(true),
        b"0" | b"f" | b"F" | b"FALSE" | b"false" | b"False" => Some(false),
        _ => None,
    }
}

fn parse_integer<T>(func: &str, b: &[u8]) -> Result<T, Error>
where
    T: FromStr<Err = ParseIntError>,
{
    let s = std::str::from_utf8(b).map_err(|_| syntax_error(func, b))?;
    s.parse().map_err(|e: ParseIntError| match e.kind() {
        IntErrorKind::PosOverflow | IntErrorKind::NegOverflow => range_error(func, b),
        _ => syntax_error(func, b),
    })
}

/// Parses an unsigned decimal integer, which can't have a sign.
pub fn parse_uint<T>(b: &[u8]) -> Result<T, Error>
where
    T: FromStr<Err = ParseIntError>,
{
    const FUNC: &str = "ParseUint";
    if b.starts_with(b"+") {
        return Err(syntax_error(FUNC, b));
    }
    parse_integer(FUNC, b)
}

/// Parses a decimal integer with an optional sign.
pub fn parse_int(b: &[u8]) -> Result<i64, Error> {
    parse_integer("ParseInt", b)
}

/// Parses a float, with an error if it's out of range.
pub fn parse_float64(b: &[u8]) -> Result<f64, Error> {
    const FUNC: &str = "ParseFloat";
    match parse_float(b) {
        Some(v) if overflowed(v, b) => Err(range_error(FUNC, b)),
        Some(v) => Ok(v),
        None => Err(syntax_error(FUNC, b)),
    }
}

/// [`parse_float64`] without its error, which quotes the whole input and
/// so is costly for a long one.
pub fn float64_value(b: &[u8]) -> Option<f64> {
    parse_float(b).filter(|&v| !overflowed(v, b))
}

fn parse_float(b: &[u8]) -> Option<f64> {
    std::str::from_utf8(b).ok()?.parse().ok()
}

/// Whether `v`, parsed from `b`, is an infinity because `b` is out of range
/// rather than because it spells one.
fn overflowed(v: f64, b: &[u8]) -> bool {
    v.is_infinite() && b.iter().any(u8::is_ascii_digit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string<T: ToString>(r: Result<T, Error>) -> String {
        r.map_or_else(|e| e.to_string(), |v| v.to_string())
    }

    fn range(func: &str, s: &str) -> String {
        format!("strconv.{func}: parsing {s:?}: value out of range")
    }

    fn syntax(func: &str, s: &str) -> String {
        format!("strconv.{func}: parsing {s:?}: invalid syntax")
    }

    #[test]
    fn integers() {
        let uint16 = |s: &str| string(parse_uint::<u16>(s.as_bytes()));
        let uint64 = |s: &str| string(parse_uint::<u64>(s.as_bytes()));
        let int = |s: &str| string(parse_int(s.as_bytes()));
        assert_eq!(uint16("65535"), "65535");
        for s in ["65536", "70000x"] {
            assert_eq!(uint16(s), range("ParseUint", s));
        }
        for s in ["", "12x", "+1", "-1", "1_0"] {
            assert_eq!(uint16(s), syntax("ParseUint", s));
        }
        assert_eq!(uint64("18446744073709551615"), "18446744073709551615");
        let s = "18446744073709551616";
        assert_eq!(uint64(s), range("ParseUint", s));
        assert_eq!(int("+1"), "1");
        assert_eq!(int("-9223372036854775808"), "-9223372036854775808");
        for s in ["9223372036854775808", "-9223372036854775809"] {
            assert_eq!(int(s), range("ParseInt", s));
        }
        for s in ["", "+", "+x", "1.0"] {
            assert_eq!(int(s), syntax("ParseInt", s));
        }
        assert_eq!(
            string(parse_int(b"\xff")),
            r#"strconv.ParseInt: parsing "\xff": invalid syntax"#
        );
    }

    #[test]
    fn floats() {
        let float = |s: &str| {
            let r = parse_float64(s.as_bytes());
            assert_eq!(r.is_ok(), float64_value(s.as_bytes()).is_some(), "{s}");
            string(r)
        };
        for (s, want) in [
            ("1.", "1"),
            ("+.5", "0.5"),
            ("-1E3", "-1000"),
            ("1e-400", "0"),
            ("inf", "inf"),
            ("-Infinity", "-inf"),
            ("nan", "NaN"),
            ("-nan", "NaN"),
        ] {
            assert_eq!(float(s), want, "{s}");
        }
        for s in ["1e400", "-1e400"] {
            assert_eq!(float(s), range("ParseFloat", s));
        }
        for s in ["", ".", "1e", "1 ", "0x1p3", "1_0"] {
            assert_eq!(float(s), syntax("ParseFloat", s));
        }
    }
}

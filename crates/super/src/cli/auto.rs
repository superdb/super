//! Byte-size flags (Go's `cli/auto` over `github.com/alecthomas/units`).

use std::cell::Cell;
use std::rc::Rc;

use crate::goflag::Value;

/// A byte-size flag value (Go's `auto.Bytes`).  Until it's set, its text
/// is "auto(<default>)".
pub struct Bytes {
    def_str: String,
    bytes: Rc<Cell<i64>>,
}

impl Bytes {
    /// Go's `auto.NewBytes`: a value of `def` bytes shown as automatic.
    pub fn new_auto(def: u64) -> (Bytes, Rc<Cell<i64>>) {
        let cell = Rc::new(Cell::new(def as i64));
        (
            Bytes {
                def_str: format!("auto({})", base2_string(def as i64)),
                bytes: cell.clone(),
            },
            cell,
        )
    }

    /// The zero value of Go's `auto.Bytes`, shown as "0B".
    pub fn zero() -> (Bytes, Rc<Cell<i64>>) {
        let cell = Rc::new(Cell::new(0));
        (
            Bytes {
                def_str: String::new(),
                bytes: cell.clone(),
            },
            cell,
        )
    }
}

impl Value for Bytes {
    fn set(&mut self, s: &str) -> Result<(), String> {
        self.def_str.clear();
        self.bytes.set(0);
        let n = parse_strict_bytes(s)?;
        self.bytes.set(n);
        Ok(())
    }

    fn string(&self) -> String {
        if !self.def_str.is_empty() {
            return self.def_str.clone();
        }
        base2_string(self.bytes.get())
    }
}

const SI_UNITS: [&str; 7] = ["", "K", "M", "G", "T", "P", "E"];

/// Go's `units.Base2Bytes.String` (`units.ToString(n, 1024, "iB", "B")`),
/// e.g. "1GiB", "1MiB512KiB", "0B".
pub fn base2_string(n: i64) -> String {
    to_string(n, 1024, "iB", "B")
}

/// Go's `units.ToString`.
fn to_string(mut n: i64, scale: i64, suffix: &str, base_suffix: &str) -> String {
    let mn = SI_UNITS.len();
    let mut out = vec![String::new(); mn];
    for (i, m) in SI_UNITS.iter().enumerate() {
        if n % scale != 0 || i == 0 && n == 0 {
            let s = if i == 0 { base_suffix } else { suffix };
            out[mn - 1 - i] = format!("{}{}{}", n % scale, m, s);
        }
        n /= scale;
        if n == 0 {
            break;
        }
    }
    out.concat()
}

/// Go's `units.ParseStrictBytes`: base-2 units ("KiB", "MiB", ..., and
/// "B"), else metric ones ("kB" or "KB", "MB", ...).
pub fn parse_strict_bytes(s: &str) -> Result<i64, String> {
    parse_unit(s, &base2_unit).or_else(|_| parse_unit(s, &metric_unit))
}

/// Go's `MakeUnitMap("iB", "B", 1024)`.
fn base2_unit(u: &str) -> Option<f64> {
    let k = 1024f64;
    Some(match u {
        "B" => 1.0,
        "KiB" => k,
        "MiB" => k * k,
        "GiB" => k * k * k,
        "TiB" => k.powi(4),
        "PiB" => k.powi(5),
        "EiB" => k.powi(6),
        _ => return None,
    })
}

/// Go's `MakeUnitMap("B", "B", 1000)`.
fn metric_unit(u: &str) -> Option<f64> {
    let k = 1000f64;
    Some(match u {
        "B" => 1.0,
        "kB" | "KB" => k,
        "MB" => k * k,
        "GB" => k * k * k,
        "TB" => k.powi(4),
        "PB" => k.powi(5),
        "EB" => k.powi(6),
        _ => return None,
    })
}

/// Go's `units.leadingInt`.
fn leading_int(s: &str) -> Result<(i64, &str), ()> {
    let b = s.as_bytes();
    let mut x: i64 = 0;
    let mut i = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        if x >= (i64::MAX - 10) / 10 {
            return Err(());
        }
        x = x * 10 + (b[i] - b'0') as i64;
        i += 1;
    }
    Ok((x, &s[i..]))
}

/// Go's `units.ParseUnit`: `[-+]?([0-9]*(\.[0-9]*)?[a-z]+)+`.
fn parse_unit(orig: &str, unit_map: &dyn Fn(&str) -> Option<f64>) -> Result<i64, String> {
    let invalid = || format!("units: invalid {orig}");
    let mut s = orig;
    let mut f = 0f64;
    let mut neg = false;
    if let Some(c) = s.as_bytes().first()
        && (*c == b'-' || *c == b'+')
    {
        neg = *c == b'-';
        s = &s[1..];
    }
    if s == "0" {
        return Ok(0);
    }
    if s.is_empty() {
        return Err(invalid());
    }
    while !s.is_empty() {
        let c = s.as_bytes()[0];
        if !(c == b'.' || c.is_ascii_digit()) {
            return Err(invalid());
        }
        let pl = s.len();
        let (x, rest) = leading_int(s).map_err(|_| invalid())?;
        s = rest;
        let mut g = x as f64;
        let pre = pl != s.len();
        let mut post = false;
        if let Some(rest) = s.strip_prefix('.') {
            s = rest;
            let pl = s.len();
            let (x, rest) = leading_int(s).map_err(|_| invalid())?;
            s = rest;
            let mut scale = 1.0;
            for _ in 0..(pl - s.len()) {
                scale *= 10.0;
            }
            g += x as f64 / scale;
            post = pl != s.len();
        }
        if !pre && !post {
            return Err(invalid());
        }
        let i = s
            .bytes()
            .position(|c| c == b'.' || c.is_ascii_digit())
            .unwrap_or(s.len());
        let u = &s[..i];
        s = &s[i..];
        let Some(unit) = unit_map(u) else {
            return Err(format!("units: unknown unit {u} in {orig}"));
        };
        f += g * unit;
    }
    if neg {
        f = -f;
    }
    if f < -(2f64.powi(63)) || f > (2f64.powi(63) - 1.0) {
        return Err("units: overflow parsing unit".into());
    }
    Ok(f as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings() {
        assert_eq!(base2_string(0), "0B");
        assert_eq!(base2_string(1 << 30), "1GiB");
        assert_eq!(base2_string((1 << 20) + 512 * 1024), "1MiB512KiB");
        assert_eq!(base2_string(1), "1B");
    }

    #[test]
    fn parses() {
        assert_eq!(parse_strict_bytes("1B"), Ok(1));
        assert_eq!(parse_strict_bytes("1MiB"), Ok(1 << 20));
        assert_eq!(parse_strict_bytes("1MB"), Ok(1_000_000));
        assert_eq!(parse_strict_bytes("1.5KiB"), Ok(1536));
        assert_eq!(parse_strict_bytes("0"), Ok(0));
        assert_eq!(parse_strict_bytes("1kB"), Ok(1000));
        assert_eq!(
            parse_strict_bytes("10"),
            Err("units: unknown unit  in 10".into())
        );
        assert_eq!(parse_strict_bytes("x"), Err("units: invalid x".into()));
    }
}

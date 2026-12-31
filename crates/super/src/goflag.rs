//! A port of the parts of Go's `flag` package that `super` uses, so that
//! flags parse, fail and print their defaults exactly as Go's do.
//!
//! Go's rules, which differ from most Rust flag parsers:
//!
//! * A flag is `-name` or `--name` (one or two dashes mean the same).
//! * A flag's value is `-name=value` or `-name value`, except that a
//!   boolean flag takes a value only as `-name=value`.
//! * Parsing stops at the first argument that isn't a flag (`-` alone
//!   isn't one) or just after `--`.
//! * Flags are single words: `-abc` is the flag `abc`, never `-a -b -c`.
//!
//! Each flag has a [`Value`], which parses the flag's text.  The command
//! that defines a flag keeps a handle to the value's storage (an
//! `Rc<Cell<..>>` or `Rc<RefCell<..>>`), so it can read the flag after
//! [`FlagSet::parse`].

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

/// The value of a flag (Go's `flag.Value`).
pub trait Value {
    /// Parses `s` into the value.  The error is the text after Go's
    /// "invalid value ... for flag -name: ".
    fn set(&mut self, s: &str) -> Result<(), String>;
    /// The value as text.  Its text when the flag is defined is the
    /// flag's default in help output (Go's `DefValue`).
    fn string(&self) -> String;
    /// Whether the flag is boolean, so needs no value (Go's
    /// `boolFlag.IsBoolFlag`).
    fn is_bool(&self) -> bool {
        false
    }
}

/// A defined flag (Go's `flag.Flag`).
pub struct Flag {
    pub name: String,
    pub usage: String,
    /// The value's text when the flag was defined.
    pub def_value: String,
    value: Box<dyn Value>,
}

/// A set of flags (Go's `flag.FlagSet` with `ContinueOnError`).
#[derive(Default)]
pub struct FlagSet {
    flags: Vec<Flag>,
    index: HashMap<String, usize>,
    args: Vec<String>,
}

impl FlagSet {
    /// Returns an empty flag set.
    pub fn new() -> FlagSet {
        FlagSet::default()
    }

    /// Defines a flag with value `value` (Go's `FlagSet.Var`).  Like Go,
    /// it panics if the flag is already defined: that is a bug in the
    /// command, not a user error.
    pub fn var(&mut self, value: Box<dyn Value>, name: &str, usage: &str) {
        if self.index.contains_key(name) {
            panic!("flag redefined: {name}");
        }
        self.index.insert(name.to_string(), self.flags.len());
        self.flags.push(Flag {
            name: name.to_string(),
            usage: usage.to_string(),
            def_value: value.string(),
            value,
        });
    }

    /// Defines a boolean flag (Go's `BoolVar`) and returns its storage.
    pub fn bool_var(&mut self, name: &str, def: bool, usage: &str) -> Rc<Cell<bool>> {
        let cell = Rc::new(Cell::new(def));
        self.var(Box::new(BoolValue(cell.clone())), name, usage);
        cell
    }

    /// Defines a boolean flag stored in an existing cell (Go's `BoolVar`
    /// on a variable another flag also sets, as with `-h` and `-help`).
    pub fn bool_var_in(&mut self, cell: &Rc<Cell<bool>>, name: &str, def: bool, usage: &str) {
        cell.set(def);
        self.var(Box::new(BoolValue(cell.clone())), name, usage);
    }

    /// Defines an integer flag (Go's `IntVar`, 64-bit).
    pub fn int_var(&mut self, name: &str, def: i64, usage: &str) -> Rc<Cell<i64>> {
        let cell = Rc::new(Cell::new(def));
        self.var(Box::new(IntValue(cell.clone())), name, usage);
        cell
    }

    /// Defines an unsigned integer flag (Go's `Uint64Var`).
    pub fn uint64_var(&mut self, name: &str, def: u64, usage: &str) -> Rc<Cell<u64>> {
        let cell = Rc::new(Cell::new(def));
        self.var(Box::new(Uint64Value(cell.clone())), name, usage);
        cell
    }

    /// Defines a string flag (Go's `StringVar`).
    pub fn string_var(&mut self, name: &str, def: &str, usage: &str) -> Rc<RefCell<String>> {
        let cell = Rc::new(RefCell::new(def.to_string()));
        self.var(Box::new(StringValue(cell.clone())), name, usage);
        cell
    }

    /// Defines a flag whose text is handed to `f` each time it appears
    /// (Go's `FlagSet.Func`).  Its default is shown as empty.
    pub fn func(
        &mut self,
        name: &str,
        usage: &str,
        f: impl FnMut(&str) -> Result<(), String> + 'static,
    ) {
        self.var(Box::new(FuncValue(Box::new(f))), name, usage);
    }

    /// The flags in the order they were defined.
    pub fn flags(&self) -> &[Flag] {
        &self.flags
    }

    /// The arguments left after parsing (Go's `Args`).
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// Parses `args`, which hold no program name (Go's `Parse`).  The
    /// error is Go's message.
    pub fn parse(&mut self, args: &[String]) -> Result<(), String> {
        self.args = args.to_vec();
        while self.parse_one()? {}
        Ok(())
    }

    /// Go's `parseOne`: parses one flag, returning whether there was one.
    fn parse_one(&mut self) -> Result<bool, String> {
        let Some(s) = self.args.first().cloned() else {
            return Ok(false);
        };
        let b = s.as_bytes();
        if b.len() < 2 || b[0] != b'-' {
            return Ok(false);
        }
        let mut num_minuses = 1;
        if b[1] == b'-' {
            num_minuses += 1;
            if b.len() == 2 {
                // "--" terminates the flags.
                self.args.remove(0);
                return Ok(false);
            }
        }
        let mut name = &s[num_minuses..];
        if name.is_empty() || name.starts_with('-') || name.starts_with('=') {
            return Err(format!("bad flag syntax: {s}"));
        }
        self.args.remove(0);
        // An equals sign can't be first (checked above).
        let mut value = None;
        if let Some(i) = name.find('=') {
            value = Some(name[i + 1..].to_string());
            name = &name[..i];
        }
        let Some(&idx) = self.index.get(name) else {
            // Go returns ErrHelp for an undefined -h or -help, but super
            // always defines both.
            return Err(format!("flag provided but not defined: -{name}"));
        };
        let flag = &mut self.flags[idx];
        if flag.value.is_bool() {
            match value {
                Some(v) => flag
                    .value
                    .set(&v)
                    .map_err(|e| format!("invalid boolean value {} for -{name}: {e}", quote(&v)))?,
                None => flag
                    .value
                    .set("true")
                    .map_err(|e| format!("invalid boolean flag {name}: {e}"))?,
            }
        } else {
            // It must have a value, which might be the next argument.
            let v = match value {
                Some(v) => v,
                None if !self.args.is_empty() => self.args.remove(0),
                None => return Err(format!("flag needs an argument: -{name}")),
            };
            let flag = &mut self.flags[idx];
            flag.value
                .set(&v)
                .map_err(|e| format!("invalid value {} for flag -{name}: {e}", quote(&v)))?;
        }
        Ok(true)
    }
}

/// Go's `%q` for a string: a double-quoted Go string literal.
pub fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x0b' => out.push_str("\\v"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Go's `errParse`, the error of a value that doesn't parse.
pub const ERR_PARSE: &str = "parse error";
/// Go's `errRange`, the error of a number out of range.
pub const ERR_RANGE: &str = "value out of range";

/// Go's `strconv.ParseBool`.
pub fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// Go's `strconv.ParseInt(s, 0, 64)`, with the error mapped as the flag
/// package maps it (`numError`).
pub fn parse_int(s: &str) -> Result<i64, &'static str> {
    let (neg, digits) = match s.as_bytes().first() {
        Some(b'+') => (false, &s[1..]),
        Some(b'-') => (true, &s[1..]),
        _ => (false, s),
    };
    let u = parse_uint_base0(digits)?;
    if neg {
        if u > 1u64 << 63 {
            return Err(ERR_RANGE);
        }
        Ok((u as i64).wrapping_neg())
    } else {
        i64::try_from(u).map_err(|_| ERR_RANGE)
    }
}

/// Go's `strconv.ParseUint(s, 0, 64)`, with errors as for [`parse_int`].
pub fn parse_uint(s: &str) -> Result<u64, &'static str> {
    parse_uint_base0(s)
}

/// Go's `ParseUint` with base 0: a "0x", "0o" or "0b" prefix picks the
/// base, a leading "0" means octal, and underscores may separate digits.
fn parse_uint_base0(s0: &str) -> Result<u64, &'static str> {
    if s0.is_empty() {
        return Err(ERR_PARSE);
    }
    let b = s0.as_bytes();
    let (base, s) = if b[0] == b'0' {
        match b.get(1).map(|c| c | 0x20) {
            Some(b'b') if b.len() >= 3 => (2, &s0[2..]),
            Some(b'o') if b.len() >= 3 => (8, &s0[2..]),
            Some(b'x') if b.len() >= 3 => (16, &s0[2..]),
            _ => (8, &s0[1..]),
        }
    } else {
        (10, s0)
    };
    let mut n: u64 = 0;
    let mut underscores = false;
    for c in s.chars() {
        if c == '_' {
            underscores = true;
            continue;
        }
        let d = c.to_digit(base).ok_or(ERR_PARSE)?;
        n = n
            .checked_mul(base as u64)
            .and_then(|n| n.checked_add(d as u64))
            .ok_or(ERR_RANGE)?;
    }
    if underscores && !underscore_ok(s0) {
        return Err(ERR_PARSE);
    }
    Ok(n)
}

/// Go's `strconv.underscoreOK`: underscores may appear only between
/// digits or between a base prefix and a digit.
fn underscore_ok(s: &str) -> bool {
    // saw tracks the last character class: '^' start, '0' digit or
    // prefix, '_' underscore, '!' other.
    let b = s.as_bytes();
    let mut saw = b'^';
    let mut i = 0;
    if !b.is_empty() && (b[0] == b'-' || b[0] == b'+') {
        i = 1;
    }
    let mut hex = false;
    if b.len() - i >= 2 && b[i] == b'0' {
        let c = b[i + 1] | 0x20;
        if c == b'b' || c == b'o' || c == b'x' {
            hex = c == b'x';
            i += 2;
            saw = b'0';
        }
    }
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_digit() || hex && (c | 0x20).is_ascii_hexdigit() {
            saw = b'0';
        } else if c == b'_' {
            if saw != b'0' {
                return false;
            }
            saw = b'_';
        } else {
            if saw == b'_' {
                return false;
            }
            saw = b'!';
        }
        i += 1;
    }
    saw != b'_'
}

/// Go's `boolValue`.
pub struct BoolValue(pub Rc<Cell<bool>>);

impl Value for BoolValue {
    fn set(&mut self, s: &str) -> Result<(), String> {
        let b = parse_bool(s).ok_or(ERR_PARSE)?;
        self.0.set(b);
        Ok(())
    }
    fn string(&self) -> String {
        self.0.get().to_string()
    }
    fn is_bool(&self) -> bool {
        true
    }
}

/// Go's `intValue`.
pub struct IntValue(pub Rc<Cell<i64>>);

impl Value for IntValue {
    fn set(&mut self, s: &str) -> Result<(), String> {
        self.0.set(parse_int(s)?);
        Ok(())
    }
    fn string(&self) -> String {
        self.0.get().to_string()
    }
}

/// Go's `uint64Value`.
pub struct Uint64Value(pub Rc<Cell<u64>>);

impl Value for Uint64Value {
    fn set(&mut self, s: &str) -> Result<(), String> {
        self.0.set(parse_uint(s)?);
        Ok(())
    }
    fn string(&self) -> String {
        self.0.get().to_string()
    }
}

/// Go's `stringValue`.
pub struct StringValue(pub Rc<RefCell<String>>);

impl Value for StringValue {
    fn set(&mut self, s: &str) -> Result<(), String> {
        *self.0.borrow_mut() = s.to_string();
        Ok(())
    }
    fn string(&self) -> String {
        self.0.borrow().clone()
    }
}

/// A duration flag, e.g. `90s`, `1h30m` or `1day`.
pub struct DurationValue(pub Rc<Cell<Duration>>);

impl Value for DurationValue {
    fn set(&mut self, s: &str) -> Result<(), String> {
        self.0
            .set(humantime::parse_duration(s).map_err(|_| ERR_PARSE)?);
        Ok(())
    }
    fn string(&self) -> String {
        humantime::format_duration(self.0.get()).to_string()
    }
}

/// Go's `funcValue`.
pub struct FuncValue(pub SetFunc);

/// The function of a [`FuncValue`].
pub type SetFunc = Box<dyn FnMut(&str) -> Result<(), String>>;

impl Value for FuncValue {
    fn set(&mut self, s: &str) -> Result<(), String> {
        (self.0)(s)
    }
    fn string(&self) -> String {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_as_go() {
        let mut fs = FlagSet::new();
        let b = fs.bool_var("b", false, "");
        let i = fs.int_var("n", 2, "");
        let s = fs.string_var("s", "", "");
        fs.parse(&args(&["--b", "-n=0x10", "-s", "x", "rest", "-b"]))
            .unwrap();
        assert!(b.get());
        assert_eq!(i.get(), 16);
        assert_eq!(*s.borrow(), "x");
        assert_eq!(fs.args(), ["rest", "-b"]);
        fs.parse(&args(&["-b=false", "--", "-n"])).unwrap();
        assert!(!b.get());
        assert_eq!(fs.args(), ["-n"]);
        fs.parse(&args(&["-", "-b"])).unwrap();
        assert_eq!(fs.args(), ["-", "-b"]);
    }

    #[test]
    fn errors_as_go() {
        let mut fs = FlagSet::new();
        fs.bool_var("b", false, "");
        fs.int_var("n", 0, "");
        let e = |fs: &mut FlagSet, a: &[&str]| fs.parse(&args(a)).unwrap_err();
        assert_eq!(e(&mut fs, &["-x"]), "flag provided but not defined: -x");
        assert_eq!(e(&mut fs, &["-n"]), "flag needs an argument: -n");
        assert_eq!(
            e(&mut fs, &["-n", "z"]),
            "invalid value \"z\" for flag -n: parse error"
        );
        assert_eq!(
            e(&mut fs, &["-n", "99999999999999999999"]),
            "invalid value \"99999999999999999999\" for flag -n: value out of range"
        );
        assert_eq!(
            e(&mut fs, &["-b=yes"]),
            "invalid boolean value \"yes\" for -b: parse error"
        );
        assert_eq!(e(&mut fs, &["---b"]), "bad flag syntax: ---b");
        assert_eq!(e(&mut fs, &["-=b"]), "bad flag syntax: -=b");
    }

    #[test]
    fn ints_as_strconv() {
        assert_eq!(parse_int("017"), Ok(15));
        assert_eq!(parse_int("0o17"), Ok(15));
        assert_eq!(parse_int("0b101"), Ok(5));
        assert_eq!(parse_int("1_000"), Ok(1000));
        assert_eq!(parse_int("-9223372036854775808"), Ok(i64::MIN));
        assert_eq!(parse_int("0"), Ok(0));
        assert_eq!(parse_int("-0"), Ok(0));
        assert_eq!(parse_int("0x"), Err(ERR_PARSE));
        assert_eq!(parse_int("1__0"), Err(ERR_PARSE));
        assert_eq!(parse_int("_1"), Err(ERR_PARSE));
        assert_eq!(parse_int("08"), Err(ERR_PARSE));
        assert_eq!(parse_int(""), Err(ERR_PARSE));
        assert_eq!(parse_uint("-1"), Err(ERR_PARSE));
    }

    #[test]
    fn durations() {
        let d = Rc::new(Cell::new(Duration::from_secs(60)));
        let mut fs = FlagSet::new();
        fs.var(Box::new(DurationValue(d.clone())), "d", "");
        for (s, secs) in [("0", 0.0), ("1h2m3.5s", 3723.5), ("2d", 172_800.0)] {
            fs.parse(&args(&["-d", s])).unwrap();
            assert_eq!(d.get().as_secs_f64(), secs, "{s}");
        }
        for s in ["", "60", "-1m", "1e3s"] {
            assert!(fs.parse(&args(&["-d", s])).is_err(), "{s}");
        }
        d.set(Duration::from_secs(5400));
        assert_eq!(DurationValue(d).string(), "1h 30m");
    }
}

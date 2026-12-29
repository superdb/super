//! The flags of `super`'s commands.  The `go-flag` crate parses them, by
//! the rules of Go's `flag` package:
//!
//! * A flag is `-name` or `--name` (one or two dashes mean the same).
//! * A flag's value is `-name=value` or `-name value`, except that a
//!   boolean flag takes a value only as `-name=value`.
//! * Parsing stops at the first argument that isn't a flag (`-` alone
//!   isn't one) or just after `--`.
//! * Flags are single words: `-abc` is the flag `abc`, never `-a -b -c`.
//!
//! [`FlagSet`] adds what the crate lacks: each flag's usage and default,
//! for help output, and error messages that name the flag and its value.
//!
//! Each flag has a [`Value`], which parses the flag's text.  The command
//! that defines a flag keeps a handle to the value's storage (an
//! `Rc<Cell<..>>` or `Rc<RefCell<..>>`), so it can read the flag after
//! [`FlagSet::parse`].

use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::fmt::Display;
use std::rc::Rc;

use go_flag::{FlagError, FlagParseError, FlagSetter, FlagValue, FlagWarning};
use superdb_sio::go_quote;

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
    args: Vec<String>,
}

impl FlagSet {
    /// Returns an empty flag set.
    pub fn new() -> FlagSet {
        FlagSet::default()
    }

    /// Defines a flag with value `value` (Go's `FlagSet.Var`).
    pub fn var(&mut self, value: Box<dyn Value>, name: &str, usage: &str) {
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
        self.var(Box::new(CellValue(cell.clone())), name, usage);
        cell
    }

    /// Defines a boolean flag stored in an existing cell (Go's `BoolVar`
    /// on a variable another flag also sets, as with `-h` and `-help`).
    pub fn bool_var_in(&mut self, cell: &Rc<Cell<bool>>, name: &str, def: bool, usage: &str) {
        cell.set(def);
        self.var(Box::new(CellValue(cell.clone())), name, usage);
    }

    /// Defines an integer flag (Go's `IntVar`, 64-bit).
    pub fn int_var(&mut self, name: &str, def: i64, usage: &str) -> Rc<Cell<i64>> {
        let cell = Rc::new(Cell::new(def));
        self.var(Box::new(CellValue(cell.clone())), name, usage);
        cell
    }

    /// Defines an unsigned integer flag (Go's `Uint64Var`).
    pub fn uint64_var(&mut self, name: &str, def: u64, usage: &str) -> Rc<Cell<u64>> {
        let cell = Rc::new(Cell::new(def));
        self.var(Box::new(CellValue(cell.clone())), name, usage);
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
    /// error is Go's message.  Like Go, it panics if a flag is defined
    /// twice: that is a bug in the command, not a user error.
    pub fn parse(&mut self, args: &[String]) -> Result<(), String> {
        let error = RefCell::new(String::new());
        let mut setters: Vec<_> = self
            .flags
            .iter_mut()
            .map(|flag| Setter {
                name: &flag.name,
                value: flag.value.as_mut(),
                error: &error,
            })
            .collect();
        let mut fs = go_flag::FlagSet::new();
        for s in &mut setters {
            fs.add_flag(s.name, s);
        }
        self.args = fs.parse(args).map_err(|e| match e {
            FlagError::ParseError { .. } => error.take(),
            e => e.to_string(),
        })?;
        Ok(())
    }
}

/// Sets a flag's value for `go_flag`, whose errors have neither the
/// flag's name nor its text, so the message goes in `error`.
struct Setter<'a> {
    name: &'a str,
    value: &'a mut dyn Value,
    error: &'a RefCell<String>,
}

impl FlagSetter for Setter<'_> {
    fn is_bool_flag(&self) -> bool {
        self.value.is_bool()
    }

    fn set(
        &mut self,
        value: Option<&OsStr>,
        _: Option<&mut Vec<FlagWarning>>,
    ) -> Result<(), FlagParseError> {
        // Only a boolean flag can have no value.
        let s = value.map_or("true".into(), OsStr::to_string_lossy);
        self.value.set(&s).map_err(|e| {
            let (name, quoted) = (self.name, go_quote(s.as_bytes()));
            *self.error.borrow_mut() = if self.value.is_bool() {
                format!("invalid boolean value {quoted} for -{name}: {e}")
            } else {
                format!("invalid value {quoted} for flag -{name}: {e}")
            };
            FlagParseError::StringParseError
        })
    }
}

/// Go's `errParse`, the error of a value that doesn't parse.
const ERR_PARSE: &str = "parse error";

/// A boolean or integer value, parsed by `go_flag`.
struct CellValue<T>(Rc<Cell<T>>);

impl<T: FlagValue + Copy + Display> Value for CellValue<T> {
    fn set(&mut self, s: &str) -> Result<(), String> {
        self.0
            .set(T::parse(Some(s.as_ref()), None).map_err(|_| ERR_PARSE)?);
        Ok(())
    }
    fn string(&self) -> String {
        self.0.get().to_string()
    }
    fn is_bool(&self) -> bool {
        T::is_bool_flag()
    }
}

/// Go's `stringValue`.
struct StringValue(Rc<RefCell<String>>);

impl Value for StringValue {
    fn set(&mut self, s: &str) -> Result<(), String> {
        *self.0.borrow_mut() = s.to_string();
        Ok(())
    }
    fn string(&self) -> String {
        self.0.borrow().clone()
    }
}

/// Go's `durationValue`: a `time.Duration` in nanoseconds.
pub struct DurationValue(pub Rc<Cell<i64>>);

impl Value for DurationValue {
    fn set(&mut self, s: &str) -> Result<(), String> {
        // Go's flag.Duration hides ParseDuration's error.
        self.0
            .set(crate::gotime::parse_duration(s).map_err(|_| ERR_PARSE)?);
        Ok(())
    }
    fn string(&self) -> String {
        crate::gotime::format_duration(self.0.get())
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
            "invalid value \"99999999999999999999\" for flag -n: parse error"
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
        fn parse<T: FlagValue + Copy + Display + Default>(s: &str) -> Option<T> {
            let mut v = CellValue(Rc::new(Cell::new(T::default())));
            v.set(s).ok().map(|()| v.0.get())
        }
        assert_eq!(parse("017"), Some(15i64));
        assert_eq!(parse("0o17"), Some(15i64));
        assert_eq!(parse("0b101"), Some(5i64));
        assert_eq!(parse("1_000"), Some(1000i64));
        assert_eq!(parse("-9223372036854775808"), Some(i64::MIN));
        assert_eq!(parse("0"), Some(0i64));
        assert_eq!(parse("-0"), Some(0i64));
        for s in ["0x", "1__0", "_1", "08", ""] {
            assert_eq!(parse::<i64>(s), None, "{s}");
        }
        assert_eq!(parse::<u64>("-1"), None);
    }
}

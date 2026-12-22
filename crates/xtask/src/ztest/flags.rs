//! An SPQ test's `flags`, parsed as Go's `runInternal` parses them: with
//! Go's `flag` package rules, into the input flags (`cli/inputflags`) and
//! output flags (`cli/outputflags`), after `-f=sup -pretty=0`.

use superdb_sio::anyio::{ReaderOpts, WriterOpts};

/// The flags of an SPQ test.
#[derive(Debug)]
pub struct Flags {
    /// `-dynamic`.
    pub dynamic: bool,
    pub reader: ReaderOpts,
    pub writer: WriterOpts,
    /// The flags for `super compile` that change how it compiles the
    /// query (its static type checking reads the input).
    pub compile: Vec<String>,
}

/// The kinds of values flags take.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Bool,
    Int,
    Uint,
    String,
}

/// The flags `runInternal` defines, with their kinds.
const DEFINED: &[(&str, Kind)] = &[
    // inputflags
    ("csv.delim", Kind::String),
    ("dynamic", Kind::Bool),
    ("i", Kind::String),
    ("inputcap", Kind::Int),
    ("json.inputcapbytes", Kind::Int),
    ("json.maps", Kind::Bool),
    ("static", Kind::Bool),
    // outputflags
    ("color", Kind::Bool),
    ("framecap", Kind::Uint),
    ("noheader", Kind::Bool),
    ("pretty", Kind::Int),
    ("o", Kind::String),
    ("rows", Kind::Bool),
    ("split", Kind::String),
    ("splitsize", Kind::String),
    ("unbuffered", Kind::Bool),
    ("f", Kind::String),
    ("B", Kind::Bool),
    ("J", Kind::Bool),
    ("j", Kind::Bool),
    ("superfused", Kind::Bool),
    ("S", Kind::Bool),
    ("s", Kind::Bool),
];

/// Go's `strconv.ParseBool`.
fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// Parses `flags` (the test's `flags` field split at whitespace).  An
/// error is the query's error, as Go's (or, for a flag the port doesn't
/// support yet, says so).
pub fn parse(flags: &[&str]) -> Result<Flags, String> {
    let mut args: Vec<&str> = vec!["-f=sup", "-pretty=0"];
    args.extend_from_slice(flags);
    parse_args(&args).map(|(f, _)| f)
}

/// Parses `args` as `parse` does but without `parse`'s leading
/// `-f=sup -pretty=0`, so the output format defaults to BSUP, as for Go's
/// `super` writing to a file or pipe.  Also returns the arguments after
/// the flags.
pub fn parse_args<'a>(args: &[&'a str]) -> Result<(Flags, Vec<&'a str>), String> {
    let mut f = Flags {
        dynamic: false,
        reader: ReaderOpts {
            // Go's runInternal leaves the format empty, and the compiler
            // puts the format of "stdio:stdin" ("auto") in the DAG.
            format: String::new(),
            // As the super command reads BSUP.
            concurrent_readers: superdb_sio::anyio::default_concurrent_readers(),
            ..ReaderOpts::default()
        },
        writer: WriterOpts::default(),
        compile: Vec::new(),
    };
    let mut is_format_set = false;
    let (mut static_, mut json_pretty, mut json_shortcut, mut sup_pretty, mut sup_shortcut) =
        (false, false, false, false, false);
    let mut pretty: i64 = 2;
    let mut output_file = String::new();
    let mut i = 0;
    let mut rest = Vec::new();
    while i < args.len() {
        let arg = args[i];
        i += 1;
        if arg.len() < 2 || !arg.starts_with('-') {
            // Go's flag package stops at the first argument that isn't a
            // flag.
            rest = args[i - 1..].to_vec();
            break;
        }
        let mut name = &arg[1..];
        if let Some(rest_name) = name.strip_prefix('-') {
            if rest_name.is_empty() {
                // "--" ends the flags.
                rest = args[i..].to_vec();
                break;
            }
            name = rest_name;
        }
        if name.is_empty() || name.starts_with('-') || name.starts_with('=') {
            return Err(format!("bad flag syntax: {arg}"));
        }
        let (name, value) = match name.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (name, None),
        };
        let Some(&(_, kind)) = DEFINED.iter().find(|(n, _)| *n == name) else {
            return Err(format!("flag provided but not defined: -{name}"));
        };
        let value: String = match (kind, value) {
            (Kind::Bool, None) => "true".into(),
            (Kind::Bool, Some(v)) => match parse_bool(v) {
                Some(b) => b.to_string(),
                None => {
                    return Err(format!(
                        "invalid boolean value {v:?} for -{name}: parse error"
                    ));
                }
            },
            (_, Some(v)) => v.into(),
            (_, None) => {
                let Some(v) = args.get(i) else {
                    return Err(format!("flag needs an argument: -{name}"));
                };
                i += 1;
                (*v).into()
            }
        };
        let b = || value == "true";
        let int = || -> Result<i64, String> {
            value
                .parse::<i64>()
                .map_err(|_| format!("invalid value {value:?} for flag -{name}: parse error"))
        };
        match name {
            "csv.delim" => {
                if value.len() != 1 {
                    return Err(format!(
                        "invalid value {value:?} for flag -csv.delim: CSV field delimiter must be exactly one character"
                    ));
                }
                f.reader.csv.delim = char::from(value.as_bytes()[0]);
                f.compile.extend(["-csv.delim".into(), value.clone()]);
            }
            "dynamic" => f.dynamic = b(),
            "i" => {
                f.reader.format = value.clone();
                f.compile.extend(["-i".into(), value.clone()]);
            }
            "inputcap" => f.reader.input_cap = int()?.max(0) as usize,
            "json.inputcapbytes" => {
                f.reader.json.input_cap_bytes = int()?.max(0) as usize;
                f.compile
                    .extend(["-json.inputcapbytes".into(), value.clone()]);
            }
            "json.maps" => {
                f.reader.json.maps = b();
                f.compile.push(format!("-json.maps={value}"));
            }
            "static" => static_ = b(),
            "color" | "unbuffered" | "B" => {}
            "framecap" => {
                f.writer.bsup_frame_cap = value.parse().map_err(|_| {
                    format!("invalid value {value:?} for flag -framecap: parse error")
                })?
            }
            "noheader" => f.writer.csv.no_header = b(),
            "pretty" => pretty = int()?,
            "rows" => f.writer.bsup_rows = b(),
            // runInternal writes to a buffer, so -o only picks the
            // format (below) and -split does nothing.
            "o" => output_file = value.clone(),
            "split" => {}
            // Go checks that the value is a byte size, which isn't ported.
            "splitsize" => {
                return Err(format!(
                    "not yet supported by the Rust runtime: flag -{name}"
                ));
            }
            "f" => {
                f.writer.format = value.clone();
                is_format_set = true;
            }
            "J" => json_pretty = b(),
            "j" => json_shortcut = b(),
            "superfused" => f.writer.sup.superfused = b(),
            "S" => sup_pretty = b(),
            "s" => sup_shortcut = b(),
            _ => unreachable!("flag {name} is defined"),
        }
    }
    // inputflags.Init.
    if f.dynamic && static_ {
        return Err("-static and -dynamic flags cannot both be enabled".into());
    }
    // outputflags.Init.  (A negative -pretty is Go's zero: no newlines
    // are added.)
    let pretty = pretty.max(0) as usize;
    f.writer.json.pretty = pretty;
    f.writer.sup.pretty = pretty;
    if json_shortcut || json_pretty {
        if is_format_set || sup_shortcut || sup_pretty {
            return Err("cannot use -j or -J with -f, -s, or -S".into());
        }
        f.writer.format = "json".into();
        if !json_pretty {
            f.writer.json.pretty = 0;
        }
    } else if sup_shortcut || sup_pretty {
        if is_format_set {
            return Err("cannot use -s or -S with -f".into());
        }
        f.writer.format = "sup".into();
        if !sup_pretty {
            f.writer.sup.pretty = 0;
        }
    } else if !is_format_set {
        let format = superdb_sio::anyio::format_from_extension(&output_file);
        if !format.is_empty() {
            f.writer.format = format.into();
        }
        if output_file.ends_with(".jsonl") || output_file.ends_with(".ndjson") {
            f.writer.json.pretty = 0;
        }
    }
    if f.dynamic {
        f.compile.push("-dynamic".into());
    }
    Ok((f, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        let f = parse(&["-f", "csv", "-noheader"]).unwrap();
        assert_eq!(f.writer.format, "csv");
        assert!(f.writer.csv.no_header);
        let f = parse(&["-i", "json", "-f", "json", "-pretty", "4"]).unwrap();
        assert_eq!(f.reader.format, "json");
        assert_eq!(f.writer.json.pretty, 4);
        assert_eq!(f.compile, ["-i", "json"]);
        let f = parse(&["-pretty=2"]).unwrap();
        assert_eq!(f.writer.format, "sup");
        assert_eq!(f.writer.sup.pretty, 2);
    }

    #[test]
    fn errors() {
        assert_eq!(
            parse(&["-j"]).unwrap_err(),
            "cannot use -j or -J with -f, -s, or -S"
        );
        assert_eq!(
            parse(&["-nope"]).unwrap_err(),
            "flag provided but not defined: -nope"
        );
        assert_eq!(parse(&["-f"]).unwrap_err(), "flag needs an argument: -f");
        assert!(parse(&["-dynamic", "-static"]).is_err());
    }

    #[test]
    fn stops_at_non_flag() {
        let f = parse(&["x", "-f", "csv"]).unwrap();
        assert_eq!(f.writer.format, "sup");
        let (f, rest) = parse_args(&["-i", "csv", "a.csv", "-f", "json"]).unwrap();
        assert_eq!(f.writer.format, "bsup");
        assert_eq!(rest, ["a.csv", "-f", "json"]);
        let (_, rest) = parse_args(&["-s", "--", "-"]).unwrap();
        assert_eq!(rest, ["-"]);
    }

    #[test]
    fn output_file_sets_format() {
        let (f, _) = parse_args(&["-o", "out.csv"]).unwrap();
        assert_eq!(f.writer.format, "csv");
        let (f, _) = parse_args(&["-pretty", "4", "-o", "x.jsonl"]).unwrap();
        assert_eq!(
            (f.writer.format.as_str(), f.writer.json.pretty),
            ("json", 0)
        );
        let (f, _) = parse_args(&["-f", "sup", "-o", "out.csv"]).unwrap();
        assert_eq!(f.writer.format, "sup");
    }
}

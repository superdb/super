//! The super flags of a book example (Go's `mdtest/spqflags`), which the
//! book's playground runs with.

use superdb_sio::anyio::WriterOpts;

/// The kinds of flags: a name, the default (or "" for off), and the
/// flags of the kind.
const KINDS: &[(&str, &str, &[&str])] = &[
    ("type checking", "-static", &["-static", "-dynamic"]),
    (
        "output format",
        "-s",
        &["-s", "-S", "-j", "-J", "-f=csv", "-f=line", "-f=tsv"],
    ),
    ("super values", "", &["-superfused"]),
];

/// What the flags set.
pub struct Flags {
    pub static_: bool,
    pub dynamic: bool,
    pub writer: WriterOpts,
}

/// Go's `spqflags.Args`: the flags plus the defaults they don't
/// override, checked as Go checks them.
fn args(flags: &[&str]) -> Result<Vec<String>, String> {
    let mut given = vec![""; KINDS.len()];
    for &f in flags {
        let Some(k) = KINDS.iter().position(|(_, _, fs)| fs.contains(&f)) else {
            return Err(format!(
                "unsupported flag {f:?} (supported flags are {})",
                supported()
            ));
        };
        if f == KINDS[k].1 {
            return Err(format!("flag {f:?} is the default and should be omitted"));
        }
        if !given[k].is_empty() {
            return Err(format!(
                "flags {:?} and {f:?} cannot both be given (each sets the {})",
                given[k], KINDS[k].0
            ));
        }
        given[k] = f;
    }
    Ok(given
        .iter()
        .zip(KINDS)
        .map(|(&g, k)| if g.is_empty() { k.1 } else { g })
        .filter(|f| !f.is_empty())
        .map(str::to_string)
        .collect())
}

fn supported() -> String {
    KINDS
        .iter()
        .flat_map(|(_, def, fs)| fs.iter().filter(move |f| *f != def))
        .copied()
        .collect::<Vec<_>>()
        .join(", ")
}

/// Parses the flags of a book example, separated by spaces, into the
/// options the super command would run with.
pub fn parse(s: &str) -> Result<Flags, String> {
    let words: Vec<&str> = s.split_whitespace().collect();
    let mut f = Flags {
        static_: false,
        dynamic: false,
        writer: WriterOpts::default(),
    };
    for a in args(&words)? {
        match a.as_str() {
            "-static" => f.static_ = true,
            "-dynamic" => f.dynamic = true,
            "-s" => {
                f.writer.format = "sup".into();
                f.writer.sup.pretty = 0;
            }
            "-S" => f.writer.format = "sup".into(),
            "-j" => {
                f.writer.format = "json".into();
                f.writer.json.pretty = 0;
            }
            "-J" => {
                f.writer.format = "json".into();
                f.writer.json.pretty = 2;
            }
            "-superfused" => f.writer.sup.superfused = true,
            other => match other.strip_prefix("-f=") {
                Some(format) => f.writer.format = format.into(),
                None => unreachable!("args checks the flags"),
            },
        }
    }
    Ok(f)
}

#[cfg(test)]
mod tests {
    #[test]
    fn args() {
        assert_eq!(super::args(&[]).unwrap(), ["-static", "-s"]);
        assert_eq!(
            super::args(&["-superfused", "-j"]).unwrap(),
            ["-static", "-j", "-superfused"]
        );
        assert_eq!(
            super::args(&["-s"]).unwrap_err(),
            r#"flag "-s" is the default and should be omitted"#
        );
        assert_eq!(
            super::args(&["-j", "-J"]).unwrap_err(),
            r#"flags "-j" and "-J" cannot both be given (each sets the output format)"#
        );
        assert!(
            super::args(&["-x"])
                .unwrap_err()
                .starts_with(r#"unsupported flag "-x""#)
        );
    }
}

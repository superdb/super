//! Pruning never changes a query's results: a filter pushed into a scan
//! of a BSUP file, which skips frames by their zone maps (the meta
//! filter) and by their strings (the search filter), gives what the same
//! filter gives over the file read in full.  `head` before the filter
//! (a `search`, which holds comparisons as well as keyword and regexp
//! searches) keeps it out of the scan, so that query reads every frame.
//! Each query runs with `-dynamic` and without.
//!
//! The values are random records whose fields mix types: those zone maps
//! bound, those they don't (bools, nulls, type values, `super(all)`
//! values such as `7::any`), named types, enums, errors, unions, maps,
//! NaN, networks, bytes, strings longer than the 32 bytes a bound keeps,
//! and strings with case variants outside ASCII (the long s, the Kelvin
//! sign).  `super` writes a column frame for each batch of 100 values it
//! reads, and each block of 100 records draws from a few values, so the
//! frames' bounds are narrow enough to prune on.  A file is several such
//! files concatenated, so it has several super frames of several column
//! frames, whose values must come back in the order of the file.  The
//! filters are random comparisons, `in` (with container literals, which
//! it's true of as well as of their elements), `like`, keyword and regexp
//! searches, and their `and`s and `or`s.  With `$SUPER_TEST_SCALE=full`,
//! many more cases run.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

/// A small deterministic random number generator (splitmix64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
        xs[self.below(xs.len())]
    }
}

/// Values of every kind a field may hold, as SUP.  The named types are
/// declared in the input's first line.
const VALUES: &[&str] = &[
    "0",
    "1",
    "2",
    "5",
    "7",
    "-3",
    "2.5",
    "1e3",
    "NaN",
    "-Inf",
    "3::uint8",
    "9::uint64",
    "true",
    "false",
    "null",
    "<int64>",
    "<string>",
    "5::foo",
    "\"st\"::bar",
    "7::any",
    "\"st\"::any",
    "true::any",
    "\"red\"::enum(red,green)",
    "\"green\"::enum(red,green)",
    "error(7)",
    "error(\"st\")",
    "1::(int64|string)",
    "\"st\"::(int64|string)",
    "map{\"k\":1}",
    "\"st\"",
    "\"ST\"",
    "\"\u{17f}t\"",
    "\"x\u{17f}ty\"",
    "\"\u{212a}ey\"",
    "\"key\"",
    "\"ab\"",
    "\"abc\"",
    "\"z\"",
    "\"\"",
    LONG_A,
    LONG_B,
    "0x7374",
    "0x01",
    "10.0.0.1",
    "::1",
    "10.0.0.0/8",
    "192.168.1.0/24",
    "1h",
    "2020-01-01T00:00:00Z",
    "[1,2]",
    "{a:1}",
    "set[1,2]",
];

/// Strings longer than a bound keeps (32 bytes), alike in those bytes.
const LONG_A: &str = "\"abcdefghijklmnopqrstuvwxyz0123456789-long-A\"";
const LONG_B: &str = "\"abcdefghijklmnopqrstuvwxyz0123456789-long-B\"";

/// The literals the filters compare with.
const LITERALS: &[&str] = &[
    "0",
    "1",
    "2",
    "5",
    "7",
    "-3",
    "2.5",
    "1000.",
    "NaN",
    "true",
    "false",
    "null",
    "<int64>",
    "\"st\"",
    "\"ab\"",
    "\"key\"",
    "\"red\"",
    "\"\u{17f}t\"",
    LONG_A,
    LONG_B,
    "\"abcdefghijklmnopqrstuvwxyz0123456789-long-C\"",
    "0x7374",
    "10.0.0.1",
    "192.168.1.0/24",
    "1h",
    "2020-01-01T00:00:00Z",
];

/// Values a frame's bounds may leave out, or that only some searches
/// match: a block often has one.
const HIDDEN: &[&str] = &[
    "true",
    "false",
    "null",
    "<int64>",
    "7::any",
    "\"st\"::any",
    "true::any",
    "2.5::any",
    "\"\u{17f}t\"",
    "\"x\u{17f}ty\"",
    "\"\u{212a}ey\"",
    "[1,2]",
    "{a:1}",
    "set[1,2]",
];

/// The container literals of `in`, which is true of a value equal to its
/// container as well as of one equal to an element.
const CONTAINERS: &[&str] = &["[1,2]", "{a:1}", "set[1,2]", "[7]", "{a:7,b:\"st\"}"];

/// The literal that a comparison might find `value` (SUP) with, if any:
/// the value without its `::` cast, if that's a primitive.
fn literal_of(value: &'static str) -> Option<&'static str> {
    let v = match value.rfind("::") {
        // Not the "::" of an IPv6 address.
        Some(k) if k > 0 && !value.starts_with("::") => &value[..k],
        _ => value,
    };
    let complex = v.starts_with(['[', '{', 'm', 's', 'e', '<']) && !v.starts_with("<int64>");
    (!complex).then_some(v)
}

const FIELDS: &[&str] = &["x", "y", "r.z"];

/// The search terms of keyword and regexp searches.
const TERMS: &[&str] = &["st", "ST", "key", "KEY", "ab", "ey", "\u{17f}t", "zz", "t"];

/// A random record of `x`, `y` and `r.z`, each sometimes missing, whose
/// values are from `values`.
fn record(rng: &mut Rng, values: &[&str]) -> String {
    let mut fields = Vec::new();
    for f in ["x", "y"] {
        if rng.below(6) != 0 {
            fields.push(format!("{f}:{}", rng.pick(values)));
        }
    }
    if rng.below(3) != 0 {
        fields.push(format!("r:{{z:{}}}", rng.pick(values)));
    }
    format!("{{{}}}", fields.join(","))
}

/// A random block of up to 100 records (at most a frame's worth, and
/// often a few) whose values are from a few of [`VALUES`], often with one
/// of [`HIDDEN`].  The values are added to `used`.
fn block(rng: &mut Rng, used: &mut Vec<&'static str>) -> String {
    let n = rng.below(3) + 1;
    let mut values: Vec<&str> = (0..n).map(|_| rng.pick(VALUES)).collect();
    if rng.below(2) == 0 {
        values.push(rng.pick(HIDDEN));
    }
    used.extend(&values);
    let mut out = String::new();
    let len = match rng.below(3) {
        0 => rng.below(5) + 1,
        1 => rng.below(100) + 1,
        _ => 100,
    };
    for _ in 0..len {
        out += &record(rng, &values);
        out += "\n";
    }
    out
}

/// A random literal: one of [`LITERALS`], or one that finds a value in
/// `used`, the values in the file.
fn literal(rng: &mut Rng, used: &[&'static str]) -> &'static str {
    if rng.below(2) == 0
        && let Some(lit) = literal_of(used[rng.below(used.len())])
    {
        return lit;
    }
    rng.pick(LITERALS)
}

/// A random filter of at most `depth` levels of `and` and `or`, whose
/// literals often find values in `used`.
fn filter(rng: &mut Rng, depth: usize, used: &[&'static str]) -> String {
    if depth > 0 && rng.below(3) == 0 {
        let op = if rng.below(2) == 0 { "and" } else { "or" };
        return format!(
            "({} {op} {})",
            filter(rng, depth - 1, used),
            filter(rng, depth - 1, used)
        );
    }
    let field = rng.pick(FIELDS);
    match rng.below(11) {
        0..=4 => {
            let op = rng.pick(&["==", "<", "<=", ">", ">="]);
            let lit = literal(rng, used);
            if rng.below(4) == 0 {
                format!("{lit} {op} {field}")
            } else {
                format!("{field} {op} {lit}")
            }
        }
        5 | 6 => {
            if rng.below(2) == 0 {
                // Often a container in the file.
                let used: Vec<&str> = used
                    .iter()
                    .copied()
                    .filter(|v| CONTAINERS.contains(v))
                    .collect();
                let c = match used.len() {
                    0 => rng.pick(CONTAINERS),
                    n => used[rng.below(n)],
                };
                return format!("{field} in {c}");
            }
            let n = rng.below(3) + 1;
            let lits: Vec<&str> = (0..n).map(|_| literal(rng, used)).collect();
            format!("{field} in [{}]", lits.join(","))
        }
        7 => {
            let prefix = rng.pick(&["st", "ab", "abcdefghijklmnopqrstuvwxyz0123456789-long", "z"]);
            format!("{field} like '{prefix}%'")
        }
        8 => format!("\"{}\"", rng.pick(TERMS)),
        9 => format!("/{}/", rng.pick(TERMS)),
        _ => format!("/(?i){}/", rng.pick(TERMS)),
    }
}

fn run(bin: &Path, dir: &Path, args: &[&str]) -> String {
    let out = Command::new(bin)
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .stdin(Stdio::null())
        .output()
        .expect("run super");
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

/// `out` with the location of a compile error left out, which `head`
/// moves.  (A query that doesn't compile reads nothing.)
fn normalize(out: &str) -> &str {
    match out.find(" at line ") {
        Some(k) if !out[..k].contains('\n') => &out[..k],
        _ => out,
    }
}

#[test]
fn pruning_matches_full_scan() {
    let rust = Path::new(env!("CARGO_BIN_EXE_super"));
    let (files, filters) = superdb_testutil::scaled((10, 60), (100, 200));
    let mut rng = Rng(0x5eed_0fa1_1f12);
    let mut failures = Vec::new();
    for case in 0..files {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // Parts written separately and concatenated, so the file has a
        // super frame for each, of a column frame for each block.
        let parts = rng.below(5) + 1;
        let mut all = Vec::new();
        let mut inputs = Vec::new();
        let mut used = Vec::new();
        for part in 0..parts {
            let mut input = String::from("type foo=int64 type bar=string\n");
            for _ in 0..rng.below(4) + 1 {
                input += &block(&mut rng, &mut used);
            }
            let src = format!("part{part}.sup");
            fs::write(dir.join(&src), &input).unwrap();
            let out = format!("part{part}.bsup");
            let msg = run(rust, dir, &["-o", &out, "-c", &format!("from {src}")]);
            assert!(msg.is_empty(), "case {case}: writing {src}: {msg}");
            all.extend(fs::read(dir.join(&out)).unwrap());
            inputs.push(input);
        }
        fs::write(dir.join("all.bsup"), all).unwrap();
        for _ in 0..filters {
            let f = filter(&mut rng, 2, &used);
            let pruned = format!("from all.bsup | search {f}");
            let full = format!("from all.bsup | head 1000000 | search {f}");
            for flags in [&["-dynamic", "-s"][..], &["-s"]] {
                let mut a = flags.to_vec();
                a.extend(["-c", pruned.as_str()]);
                let got = run(rust, dir, &a);
                let mut a = flags.to_vec();
                a.extend(["-c", full.as_str()]);
                let want = run(rust, dir, &a);
                if normalize(&got) != normalize(&want) {
                    let input = inputs.join("---\n");
                    let input = &input[..input.len().min(4000)];
                    failures.push(format!(
                        "case {case} {flags:?}: {pruned}\n  pruned: {got:.2000?}\n  full:   {want:.2000?}\n  input (start):\n{input}"
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} failures; the first:\n{}",
        failures.len(),
        failures.first().unwrap()
    );
}

/// The cases of the bugs this test was written for, each a file and the
/// filters whose results pruning once changed: bounds that leave out
/// bools and values of `super(all)`, `in` with a container literal equal
/// to a value, a keyword search's case variants, and the super frames of
/// concatenated files.  The files are written by
/// Rust's `super`, and by Go's too if `$SUPER` is set (its bounds are
/// written the same way).
#[test]
fn pruning_cases() {
    let rust = Path::new(env!("CARGO_BIN_EXE_super"));
    let go = std::env::var_os("SUPER").map(std::path::PathBuf::from);
    let cases: &[(&[&str], &[&str])] = &[
        (
            &["{x:true}\n{x:5}\n"],
            &["x == true", "x in [true,7]", "x <= true", "x >= false"],
        ),
        (&["{x:7::any}\n{x:1}\n"], &["x == 7", "x > 5", "x in [7,9]"]),
        (
            &["{x:\"zz\"::any}\n{x:1}\n"],
            &["x == 'zz'", "x like 'z%'", "x > 'a'"],
        ),
        (&["{x:{y:7}::any}\n{x:{y:1}}\n"], &["x.y == 7", "x.y > 5"]),
        (&["{s:\"\u{17f}t\"}\n"], &["\"st\"", "\"ST\"", "/(?i)st/"]),
        (&["{s:\"\u{212a}ey\"}\n"], &["\"key\"", "/(?i)k/"]),
        (&["{x:1}\n", "{x:2}\n", "{x:3}\n"], &["x > 0", "x >= 2"]),
        (&["{x:{a:1}}\n"], &["x in {a:1}"]),
        (&["{x:5}\n{x:[1,2]}\n"], &["x in [1,2]", "x in [5]"]),
        (&["{x:5}\n{x:set[1,2]}\n"], &["x in set[1,2]"]),
    ];
    let mut writers = vec![rust.to_path_buf()];
    writers.extend(go);
    let mut failures = Vec::new();
    for writer in &writers {
        for (files, filters) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let mut all = Vec::new();
            for (k, text) in files.iter().enumerate() {
                fs::write(dir.join(format!("{k}.sup")), text).unwrap();
                let out = format!("{k}.bsup");
                let msg = run(writer, dir, &["-o", &out, "-c", &format!("from {k}.sup")]);
                assert!(msg.is_empty(), "writing {text:?}: {msg}");
                all.extend(fs::read(dir.join(&out)).unwrap());
            }
            fs::write(dir.join("all.bsup"), all).unwrap();
            for f in *filters {
                let q = |head: &str| format!("from all.bsup | {head}search {f}");
                let got = run(rust, dir, &["-dynamic", "-s", "-c", &q("")]);
                let want = run(rust, dir, &["-dynamic", "-s", "-c", &q("head 1000 | ")]);
                if got != want || got.is_empty() {
                    failures.push(format!(
                        "{} {files:?} search {f}: pruned {got:?}, full {want:?}",
                        writer.display()
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

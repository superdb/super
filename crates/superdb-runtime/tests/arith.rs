//! Arithmetic (`+ - * / %` and unary minus), coalesce (`??`) and
//! conditional (`?:` and CASE) expressions on the Rust runtime, checked
//! against Go's `super` on random pairs of values.
//!
//! Each input row is a record `{a:...,b:...}` (sometimes without `a` or
//! `b`).  The values are numbers of every numeric type, at and near the
//! limits of their types, NaN, ±Inf and -0., strings, times, durations,
//! nulls, errors, options, unions, named types and a few containers.
//! Inputs have hundreds of rows, so each column mixes many types and
//! spans several batches.  The queries apply the operators to two
//! columns (flat vectors), to a column and a literal (const vectors), and
//! to the columns after a filter (views).  Dict vectors don't come from
//! the SUP reader, so the unit tests in `src/expr/arith.rs` check that
//! dict operands give the same results as flat ones.
//!
//! Every query is compiled by Go (`super compile`, as the ztest runner
//! does), run by Go on the same input, and run on the Rust runtime.
//! Differences that are Go bugs, logged in port/DIVERGENCES.md, are
//! accounted for by [`as_rust_fixes`], and inputs on which Go panics are
//! checked on their own in [`go_bugs_fixed`].
//!
//! These tests need Go's `super`: set SUPER to its path.  Without it,
//! they pass without checking anything.  SUPER_TEST_SCALE=full checks
//! more random inputs.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_vector::{to_values, unlabel};

fn go_super() -> Option<PathBuf> {
    std::env::var_os("SUPER")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Runs `super` with `args` and `input` on standard input.  Returns its
/// standard output or, if it fails, its standard error in `Err`.
fn run_go(sup: &Path, args: &[&str], input: &str) -> Result<String, String> {
    let mut child = Command::new(sup)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("running super");
    let mut stdin = child.stdin.take().unwrap();
    let input = input.as_bytes().to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim_end().to_string());
    }
    Ok(String::from_utf8(out.stdout).unwrap())
}

/// Go's DAG for `query` on standard input.
fn compile(sup: &Path, query: &str) -> Result<dag::Main, String> {
    let args = [
        "compile",
        "-dag",
        "-O",
        "-P",
        "1",
        "-f",
        "bsup",
        query,
        "stdio:stdin",
    ];
    let out = Command::new(sup)
        .args(args)
        .output()
        .expect("running super");
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim_end().to_string());
    }
    Ok(dag::Main::from_bsup(&out.stdout).expect("reading DAG"))
}

/// Runs `main` on `input` and returns its output as SUP lines.
fn run(main: &dag::Main, input: &str) -> Result<Vec<String>, String> {
    let mut env = Environment::new();
    env.add_source("stdio:stdin", input.as_bytes().to_vec());
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let mut q = Query::new(&rctx, Arc::new(env), main).map_err(|e| e.to_string())?;
    let mut f = superdb::sup::Formatter::new();
    let mut out = Vec::new();
    while let Some(vec) = q.pull(false).map_err(|e| e.to_string())? {
        if let (Some(vec), _) = unlabel(&vec) {
            for v in to_values(vec).map_err(|e| e.to_string())? {
                out.extend(f.format(&v).lines().map(String::from));
            }
        }
    }
    Ok(out)
}

/// Values of every numeric type at and near its limits, special floats,
/// and values of other types.  Unsigned values too large for the signed
/// type of their width are in [`BIG_UNSIGNED`], since Go panics on some
/// operations on them.
const ATOMS: &[&str] = &[
    "0",
    "1",
    "-1",
    "2",
    "7",
    "-7",
    "3037000500",
    "9223372036854775807",
    "-9223372036854775808",
    "0::int8",
    "3::int8",
    "-1::int8",
    "127::int8",
    "-128::int8",
    "2::int16",
    "32767::int16",
    "-32768::int16",
    "5::int32",
    "2147483647::int32",
    "-2147483648::int32",
    "0::uint8",
    "1::uint8",
    "127::uint8",
    "7::uint16",
    "32767::uint16",
    "9::uint32",
    "2147483647::uint32",
    "0::uint64",
    "3::uint64",
    "9223372036854775807::uint64",
    "0.",
    "-0.",
    "1.5",
    "-2.5",
    "NaN",
    "+Inf",
    "-Inf",
    "1e308",
    "5e-324",
    "9.223372036854776e18",
    "3.5::float32",
    "0.1::float32",
    "-0.::float32",
    "NaN::float32",
    "+Inf::float32",
    "3.4028235e+38::float32",
    "2.5::float16",
    "-0.::float16",
    "65504.::float16",
    "\"\"",
    "\"a\"",
    "\"12\"",
    "0x01",
    "true",
    "false",
    "1.2.3.4",
    "2020-01-01T00:00:00Z",
    "1970-01-01T00:00:00Z",
    "1677-09-21T00:12:43.145224192Z",
    "2262-04-11T23:47:16.854775807Z",
    "1s",
    "-1s",
    "0s",
    "1ns",
    "1h30m",
    "2562047h47m16.854775807s",
    "null",
    "null::(int64|null)",
    "1::(int64|null)",
    "1::(int64|string)",
    "\"a\"::(int64|string)",
    "2::(int8|int64)",
    "1.5::(float64|string)",
    "1::myint",
    "2.5::myflt",
    "3::myu8",
    "[1,2]::myarr",
    "error(\"x\")",
    "error(1)",
    "some(1)::option(int64)",
    "none::option(int64)",
    "some(2.5)::option(float64)",
    "[1]",
    "{a:1}",
    "<int64>",
];

/// Unsigned values too large for the signed type of their width, which Go
/// can't cast to a signed type when an operation promotes them to one.
const BIG_UNSIGNED: &[&str] = &[
    "128::uint8",
    "255::uint8",
    "65535::uint16",
    "4294967295::uint32",
    "9223372036854775808::uint64",
    "18446744073709551615",
];

/// The declarations of the named types of [`ATOMS`], which go before the
/// rows of an input.
const PRELUDE: &str = "type myint=int64\ntype myflt=float64\ntype myu8=uint8\ntype myarr=[int64]\n";

/// A deterministic pseudo-random sequence.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a>(&mut self, atoms: &[&'a str]) -> &'a str {
        atoms[self.below(atoms.len())]
    }
}

/// Whether SUP reads `row`.
fn parses(row: &str) -> bool {
    let text = format!("{PRELUDE}{row}");
    let sctx = superdb::Context::new();
    let mut r = superdb::sup::Reader::new(&sctx, text.as_bytes());
    matches!(r.read(), Ok(Some(_)))
}

/// The row of `a` and `b`, either of which may be left out.
fn row(r: &mut Rng, a: &str, b: &str) -> String {
    match r.below(30) {
        0 => format!("{{a:{a}}}"),
        1 => format!("{{b:{b}}}"),
        _ => format!("{{a:{a},b:{b}}}"),
    }
}

/// `n` input rows of pairs of random atoms.
fn rows(seed: u64, n: usize) -> Vec<String> {
    let mut r = Rng(seed);
    let mut out = Vec::new();
    while out.len() < n {
        let a = r.pick(ATOMS);
        let b = match r.below(6) {
            0 => a,
            _ => r.pick(ATOMS),
        };
        let row = row(&mut r, a, b);
        assert!(parses(&row), "{row}");
        out.push(row);
    }
    out
}

/// The queries, each of which puts its results in a record.  Go makes
/// the quotients of a vector of narrow integers, durations or times
/// int64s when one of them divides by zero ("arith: a division by zero
/// changes the type of the vector's other quotients" in
/// port/DIVERGENCES.md), so division and modulo by a column skip zero
/// divisors, and dividing by a zero literal divides every slot by zero.
const QUERIES: &[&str] = &[
    "values {add:a+b,sub:a-b,mul:a*b}",
    "where b != 0 | values {div:a/b,mod:a%b}",
    "values {d0:a/0,m0:a%0,d1:a/0.,m1:a%0::uint8,d2:a/0s}",
    "values {c1:a+1,c2:1-a,c3:a*2.5,c4:2::uint8*a,c5:a-2020-01-01T00:00:00Z,c6:a+1h,c7:-1::int8*a,c8:a/3,c9:a%3::uint16,c10:a*0.5::float32}",
    "values {n:-a,nb:-b}",
    "values {c:a??b,d:b??a,e:a??1}",
    "values {t:a==b ? a : b,u:a<b ? \"lt\" : \"ge\",v:case when a==b then 1 when a<b then 2 else 3 end}",
    "values {p:a ? b : \"no\",q:b ? 1 : a,r:case a when 1 then \"one\" when b then \"b\" end}",
    // Views of the columns.
    "where a != b | values {add:a+b,sub:a-b,mul:a*b,n:-a,c:a??b,t:a>b ? a-b : b-a}",
];

/// Go's output as Rust gives it, with the Go bugs that show in single
/// operations fixed (see port/DIVERGENCES.md): an integer out of the range
/// of its narrow type (e.g., `128::int8`) wraps around, as an int64 does.
fn as_rust_fixes(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        // An integer starts after a character that can't be part of a
        // token.
        let starts = i == 0 || matches!(bytes[i - 1], b'{' | b'[' | b':' | b',' | b'(' | b' ');
        if starts && (bytes[i].is_ascii_digit() || bytes[i] == b'-') {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let num = &line[i..j];
            let rest = &line[j..];
            let mut wrapped = false;
            for (typ, wrap) in [
                ("::int8", (|v: i128| v as i8 as i128) as fn(i128) -> i128),
                ("::int16", |v| v as i16 as i128),
                ("::int32", |v| v as i32 as i128),
                ("::uint8", |v| v as u8 as i128),
                ("::uint16", |v| v as u16 as i128),
                ("::uint32", |v| v as u32 as i128),
            ] {
                let ends = rest
                    .strip_prefix(typ)
                    .is_some_and(|r| !r.starts_with(|c: char| c.is_ascii_alphanumeric()));
                if ends && let Ok(v) = num.parse::<i128>() {
                    out.push_str(&format!("{}{typ}", wrap(v)));
                    wrapped = true;
                    i = j + typ.len();
                    break;
                }
            }
            if !wrapped {
                out.push_str(num);
                i = j;
            }
            continue;
        }
        let c = line[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// Rust's output as Go formats it: Go's SUP formats -0. as 0. ("SUP
/// formats -0.0 as `0.`" in port/DIVERGENCES.md), and on arm64 it formats
/// 2^63 as 9223372036854775807.
fn as_go_formats(line: &str) -> String {
    let mut s = line.to_string();
    if cfg!(target_arch = "aarch64") {
        s = s
            .replace("9.223372036854776e+18", "9223372036854775807.")
            .replace("9.223372e+18::float32", "9223372036854775807.::float32");
    }
    for (from, to) in [
        ("-0.}", "0.}"),
        ("-0.,", "0.,"),
        ("-0.]", "0.]"),
        ("-0.|", "0.|"),
        ("-0.:", "0.:"),
        ("-0.)", "0.)"),
    ] {
        s = s.replace(from, to);
    }
    s
}

/// Checks each of `queries` on `input` against Go.  Each Go failure
/// (e.g., a panic) is a difference to explain, as are differences in the
/// output.
fn check(sup: &Path, queries: &[&str], input: &[String]) -> Vec<String> {
    let text = format!("{PRELUDE}{}", input.join("\n"));
    let mut failures = Vec::new();
    for query in queries {
        let main = match compile(sup, query) {
            Ok(m) => m,
            Err(e) => {
                failures.push(format!("Go fails to compile {query}: {e}"));
                continue;
            }
        };
        let got = match run(&main, &text) {
            Ok(got) => got,
            Err(e) => {
                failures.push(format!("{query}: Rust fails: {e}"));
                continue;
            }
        };
        let got: Vec<String> = got.iter().map(|l| as_go_formats(l)).collect();
        let want = match run_go(sup, &["-s", "-c", query, "-"], &text) {
            Ok(out) => out.lines().map(as_rust_fixes).collect::<Vec<_>>(),
            Err(e) => {
                // Find the rows that make Go fail, one at a time.
                let bad = input.iter().find(|row| {
                    let text = format!("{PRELUDE}{row}");
                    run_go(sup, &["-s", "-c", query, "-"], &text).is_err()
                });
                failures.push(format!(
                    "{query}: Go fails ({}) on row {bad:?}",
                    e.lines().next().unwrap_or("")
                ));
                continue;
            }
        };
        if got.len() != want.len() {
            failures.push(format!("{query}: {} lines, want {}", got.len(), want.len()));
            continue;
        }
        let by_row = query.starts_with("values");
        for (i, (g, w)) in got.iter().zip(&want).enumerate() {
            if g != w {
                let row = if by_row { input[i].as_str() } else { "" };
                failures.push(format!("{query}\nrow:  {row}\nwant: {w}\ngot:  {g}"));
            }
        }
    }
    failures
}

fn assert_none(failures: Vec<String>) {
    assert!(
        failures.is_empty(),
        "{} differences:\n\n{}",
        failures.len(),
        failures[..failures.len().min(40)].join("\n\n")
    );
}

/// Every atom against every atom, in one input of several batches.
#[test]
fn atom_pairs() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let mut input = Vec::new();
    for a in ATOMS {
        for b in ATOMS {
            input.push(format!("{{a:{a},b:{b}}}"));
        }
    }
    assert_none(check(&sup, QUERIES, &input));
}

/// Random pairs, with rows missing a column.
#[test]
fn random_pairs() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let threads: Vec<_> = superdb_testutil::scaled(1..4, 1..7)
        .map(|seed| {
            let sup = sup.clone();
            std::thread::spawn(move || check(&sup, QUERIES, &rows(seed, 400)))
        })
        .collect();
    assert_none(
        threads
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect(),
    );
}

/// The unsigned values too large for a signed type, against the values
/// with which Go doesn't panic: unsigned integers, floats and values that
/// aren't numbers.  (The others are in [`go_bugs_fixed`].)
#[test]
fn big_unsigned() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let others: Vec<&str> = ATOMS
        .iter()
        .copied()
        .filter(|a| {
            a.contains("::uint")
                || a.contains("::float")
                || a.contains('.')
                || a.contains("Inf")
                || a.contains("NaN")
                || !a.starts_with(|c: char| c.is_ascii_digit() || c == '-')
        })
        // Times, durations, signed unions and the named int64 are
        // signed, as are unions with an int64 member.
        .filter(|a| {
            !a.contains("int64") && !a.contains("myint") && !a.contains('T') && !a.ends_with('s')
        })
        .filter(|a| *a != "1h30m" && !a.starts_with("<"))
        .collect();
    let mut input = Vec::new();
    for a in BIG_UNSIGNED {
        for b in others.iter().chain(BIG_UNSIGNED) {
            input.push(format!("{{a:{a},b:{b}}}"));
            input.push(format!("{{a:{b},b:{a}}}"));
        }
    }
    let queries = [
        "values {add:a+b,sub:a-b,mul:a*b}",
        "where b != 0 | values {div:a/b,mod:a%b}",
        "values {c:a??b,t:a>b ? a : b}",
    ];
    assert_none(check(&sup, &queries, &input));
}

/// The Go bugs this port fixes that make Go panic or depend on other
/// rows, which [`QUERIES`] avoid: the queries, their inputs, and Rust's
/// outputs (see port/DIVERGENCES.md, "arith").
#[test]
fn go_bugs_fixed() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let cases: &[(&str, &str, &[&str], bool)] = &[
        // An unsigned operand too large for the promoted type gives an
        // exact result if it fits that type, and otherwise the operand's
        // cast error.  (Go panics.)
        (
            "values a+b",
            "{a:255::uint8,b:1::int8}\n{a:255::uint8,b:-128::int8}\n{a:1::uint8,b:1::int8}\n{a:18446744073709551615,b:-1}",
            &[
                "error({message:\"cannot cast to int8\",on:255::uint8})",
                "127::int8",
                "2::int8",
                "error({message:\"cannot cast to int64\",on:18446744073709551615::uint64})",
            ],
            true,
        ),
        (
            "values a%b, b/a",
            "{a:18446744073709551615,b:-10}\n{a:18446744073709551615,b:0}",
            &["5", "0", "error(\"divide by zero\")", "0"],
            true,
        ),
        // With a duration, it's always the cast error.
        (
            "values b*a",
            "{a:18446744073709551615,b:2s}",
            &["error({message:\"cannot cast to duration\",on:18446744073709551615::uint64})"],
            true,
        ),
        (
            "values -a",
            "{a:200::uint8}\n{a:3::uint8}\n{a:9223372036854775808::uint64}",
            &[
                "error({message:\"cannot cast to int8\",on:200::uint8})",
                "-3::int8",
                "error({message:\"cannot cast to int64\",on:9223372036854775808::uint64})",
            ],
            true,
        ),
        // A division by zero leaves the other quotients' type as it is.
        // (Go makes them int64 or uint64.)
        (
            "values a/b, a%b",
            "{a:7::int8,b:2::int8}\n{a:7::int8,b:0::int8}\n{a:7::uint16,b:2::uint16}\n{a:7::uint16,b:0::uint16}\n{a:1m,b:2s}\n{a:1m,b:0s}",
            &[
                "3::int8",
                "1::int8",
                "error(\"divide by zero\")",
                "error(\"divide by zero\")",
                "3::uint16",
                "1::uint16",
                "error(\"divide by zero\")",
                "error(\"divide by zero\")",
                "30ns",
                "0s",
                "error(\"divide by zero\")",
                "error(\"divide by zero\")",
            ],
            false,
        ),
        // A narrow integer result wraps around, and a float32 or float16
        // result is rounded to its type.
        (
            "values a+b, (c+d)-e == 0::float32, c+d == e, (f*g)-0.2998047::float16 == 0::float16",
            "{a:127::int8,b:1::int8,c:0.1::float32,d:0.2::float32,e:0.3::float32,f:0.1::float16,g:3::float16}",
            &["-128::int8", "true", "true", "true"],
            false,
        ),
    ];
    for &(query, input, want, panics) in cases {
        let input = format!("{PRELUDE}{input}");
        let go = run_go(&sup, &["-s", "-c", query, "-"], &input);
        if panics {
            assert!(
                go.is_err(),
                "Go no longer fails on {query}; check port/DIVERGENCES.md"
            );
        } else {
            let go = go.unwrap();
            assert_ne!(
                go.lines().collect::<Vec<_>>(),
                want,
                "Go now agrees on {query}; check port/DIVERGENCES.md"
            );
        }
        let main = compile(&sup, query).unwrap();
        let got = run(&main, &input).unwrap();
        assert_eq!(got, want, "{query}");
    }
}

/// Code paths that the random pairs rarely reach: `??` on named unions
/// (Go's `evalNamedUnion`), unions holding named unions and options, and
/// conditionals whose predicates are named unions of bool and null or
/// unions with values that aren't bool.
#[test]
fn rare_paths() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let input: Vec<String> = [
        "type nu=int64|null",
        "type nb=bool|null",
        "type no=option(int64)",
        "{a:1::nu,p:true::nb}",
        "{a:null::nu,p:null::nb}",
        "{a:some(2)::no,p:false::nb}",
        "{a:none::no,p:true}",
        "{a:null,p:false}",
        "{a:\"x\"::(string|nu),p:true::(bool|string)}",
        "{a:none::option(string),p:\"s\"::(bool|string)}",
        "{a:3::nu,p:false::nb}",
        "{a:null::nu,p:true::nb}",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let queries = [
        "values {x:a ?? 9}",
        "values {x:p ? a : 0}",
        "values {x:a ?? \"d\",y:p ? 1 : 2,z:(p ? a : 1) ?? 7}",
        "where p ?? true | values {x:a ?? p}",
    ];
    // The type declarations make lines of their own in the output, so
    // the outputs are compared whole.
    let text = input.join("\n");
    for query in queries {
        let want = run_go(&sup, &["-s", "-c", query, "-"], &format!("{PRELUDE}{text}")).unwrap();
        let main = compile(&sup, query).unwrap();
        let got = run(&main, &format!("{PRELUDE}{text}")).unwrap();
        assert_eq!(got.join("\n"), want.trim_end(), "{query}");
    }
}

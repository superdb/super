//! Comparisons, `in`, `is null`, indexing, slicing, field access and
//! array, set and map expressions on the Rust runtime, checked against
//! Go's `super` on random pairs of values of every type.
//!
//! Each input row is a record `{a:...,b:...}` (sometimes without `b`, or
//! with `b` an option).  The values include NaN, -0., ±Inf, integers at
//! the limits of their types, every primitive type, named types, errors,
//! enums, unions and nested records, arrays, sets and maps.  Each query
//! puts its results in a record, so errors, missing values and the types
//! of the results are all compared, as Go formats them.
//!
//! Every query is compiled by Go (`super compile`, as the ztest runner
//! does), run by Go on the same input, and run on the Rust runtime.
//! Differences that are Go bugs, logged in port/DIVERGENCES.md, are
//! listed in [`expected_difference`].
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

/// Primitive values and small containers, including values that compare
/// equal across types (1, 1::uint8, 1.), NaN, -0. and 0., ±Inf, the
/// limits of the integer types, and nulls of several types.
const ATOMS: &[&str] = &[
    "0",
    "1",
    "-1",
    "2",
    "1::uint8",
    "255::uint8",
    "-128::int8",
    "127::int8",
    "1::int16",
    "-1::int32",
    "65535::uint16",
    "4294967295::uint32",
    "18446744073709551615",
    "9223372036854775808",
    "9223372036854775807",
    "-9223372036854775808",
    "0.",
    "-0.",
    "1.",
    "1.5",
    "-1.5",
    "NaN",
    "+Inf",
    "-Inf",
    "1e300",
    "9.223372036854776e18",
    "1.8446744073709552e19",
    "3.5::float32",
    "NaN::float32",
    "-0.::float32",
    "+Inf::float32",
    "1.::float32",
    "2.5::float16",
    "-0.::float16",
    "\"\"",
    "\"a\"",
    "\"b\"",
    "\"ab\"",
    "\"x\"",
    "\"é\"",
    "\"héllo\"",
    "0x",
    "0x00",
    "0x0102",
    "0xff",
    "true",
    "false",
    "null",
    "null::(int64|null)",
    "null::(string|null)",
    "1.2.3.4",
    "10.0.0.1",
    "::1",
    "ffff::",
    "10.0.0.0/8",
    "10.0.0.0/16",
    "::/0",
    "1s",
    "-1s",
    "0s",
    "1ns",
    "2020-01-01T00:00:00Z",
    "1970-01-01T00:00:00Z",
    "00000000-0000-0000-0000-000000000001",
    "00000000-0000-0000-0000-000000000002",
    "<int64>",
    "<string>",
    "<{a:int64}>",
    "<{a:int64,b:string}>",
    "<[string]>",
    "<set[{a:int64}]>",
    "<int64|string>",
    "<{a:int64}|{b:string}>",
    "1::(int64|string)",
    "\"a\"::(int64|string)",
    "\"a\"::(string|int64)",
    "2::(int8|int64)",
    "1.::(float64|string)",
    "\"a\"::enum(a,b)",
    "\"b\"::enum(a,b)",
    "\"a\"::enum(b,a)",
    "1::myint",
    "\"a\"::mystr",
    "{a:1}::myrec",
    "[1,2]::myarr",
    "{a:1::myint}",
    "error(\"x\")",
    "error(1)",
    "error({a:1})",
    "{}",
    "[]::[int64]",
    "[]::[string]",
    "set[]::set[int64]",
    // Sets and maps whose stored order (by encoding) isn't their order
    // by value.
    "set[-1.,2.]",
    "set[0.,3.]",
    "set[-1,2]",
    "set[1,\"a\"]",
    "set[\"a\",2]",
    "set[-0.,1.]",
    "map{-1.:1,2.:2}",
    "map{0.:1,3.:2}",
    "map{-1:1,2:2}",
    "map{}::map{string:int64}",
];

/// The declarations of the named types of [`ATOMS`], which go before the
/// rows of an input.
const PRELUDE: &str =
    "type myint=int64\ntype mystr=string\ntype myrec={a:int64}\ntype myarr=[int64]\n";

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
}

/// A random value nested at most `depth` deep.
fn value(r: &mut Rng, depth: u32) -> String {
    if depth == 0 || r.below(3) == 0 {
        return ATOMS[r.below(ATOMS.len())].to_string();
    }
    let d = depth - 1;
    match r.below(10) {
        0 => format!("{{a:{}}}", value(r, d)),
        1 => format!("{{a:{},b:{}}}", value(r, d), value(r, d)),
        2 => format!("{{b:{}}}", value(r, d)),
        3 => format!("[{}]", value(r, d)),
        4 => format!("[{},{}]", value(r, d), value(r, d)),
        5 => format!("set[{},{}]", value(r, d), value(r, d)),
        6 => format!("map{{{}:{}}}", key(r, d), value(r, d)),
        7 => format!(
            "map{{{}:{},{}:{}}}",
            key(r, d),
            value(r, d),
            key(r, d),
            value(r, d)
        ),
        8 => format!("error({})", value(r, d)),
        // Values that often compare equal: a container of an atom and
        // the same container with that atom's equal of another type.
        _ => {
            let (x, y) = [
                ("1", "1::uint8"),
                ("1.", "1"),
                ("-0.", "0"),
                ("\"a\"", "\"a\""),
            ][r.below(4)];
            [
                format!("[{x},2]"),
                format!("{{a:{y},b:2}}"),
                format!("set[{y}]"),
            ][r.below(3)]
            .clone()
        }
    }
}

/// A random value for a map key, which has no error in it, since Go
/// panics on a lookup in a map with error keys (see go_bugs_fixed).
fn key(r: &mut Rng, depth: u32) -> String {
    loop {
        let k = value(r, depth);
        if !k.contains("error(") {
            return k;
        }
    }
}

/// Whether SUP reads `row`.  Some values don't parse where SUP (Go's and
/// Rust's alike) takes their colons for a map's (e.g., an IPv6 address or
/// a time as a map key) or in other maps with entries of different types
/// (e.g., `map{1:1::uint8,1.5:1::uint8}`), and those rows are left out.
fn parses(row: &str) -> bool {
    let text = format!("{PRELUDE}{row}");
    let sctx = superdb::Context::new();
    let mut r = superdb::sup::Reader::new(&sctx, text.as_bytes());
    matches!(r.read(), Ok(Some(_)))
}

/// `n` input rows of pairs of random values, often of related types.
fn rows(seed: u64, n: usize) -> Vec<String> {
    let mut r = Rng(seed);
    let mut out = Vec::new();
    while out.len() < n {
        let a = value(&mut r, 3);
        let b = match r.below(4) {
            0 => a.clone(),
            _ => value(&mut r, 3),
        };
        let row = match r.below(20) {
            0 => format!("{{a:{a}}}"),
            1 => format!("{{a:{a},b?:none::int64}}"),
            2 => format!("{{a:{a},b?:1}}"),
            3 => format!("{{a?:1,b:{b}}}"),
            _ => format!("{{a:{a},b:{b}}}"),
        };
        if parses(&row) {
            out.push(row);
        }
    }
    out
}

/// The queries, each of which puts its results in a record.
const QUERIES: &[&str] = &[
    "values {eq:a==b,ne:a!=b,lt:a<b,le:a<=b,gt:a>b,ge:a>=b}",
    "values {in:a in b,rin:b in a,self:a in a}",
    "values {an:a is null,bn:b is null}",
    "values {i:b[a],j:a[0],k:a[1],l:a[-1],m:a[2],n:a[\"a\"],o:a[\"b\"],p:a[-3]}",
    "values {i:a[1::uint8],j:a[b],k:a[a],l:b[0],m:b[\"b\"]}",
    "values {s:a[1:],t:a[:-1],u:a[-2:],v:a[0:1],x:a[-9:-5],y:a[2:1],z:a[-1:9]}",
    // Go panics on a slice that starts past the end of an array, set or
    // bytes (see go_bugs_fixed), so these run only where it can't.
    "where len(a) >= 5 | values {v:a[1:2],w:a[5:9],x:a[3:]}",
    "values {d:a.a,e:a.b,f:a?.a,g:b?.b}",
    "values {arr:[a,b],st:set[a,b],mp:map{a:b},mp2:map{b:a,a:b}}",
    // Go panics on a spread of a value of a named type (see
    // go_bugs_fixed).
    "where typeof(under(a)) == typeof(a) and typeof(under(b)) == typeof(b) | values {arr2:[...a,b],st2:set[...b,a],arr3:[...a,...b]}",
    "where a==b | values this",
    "where a<b | values this",
    "where a in b | values this",
];

/// Go bugs that make Go's output differ from Rust's, which are logged in
/// port/DIVERGENCES.md: whether `got` (Rust) and `want` (Go) differ only
/// as one of them explains.
fn expected_difference(_query: &str, _want: &str, _got: &str) -> bool {
    false
}

/// Rust's output as Go formats it (see port/DIVERGENCES.md): Go's SUP
/// formats -0. as 0., and on arm64 it formats 2^63 as
/// 9223372036854775807. ("SUP float formatting at the int64 limits").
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

/// Checks each of [`QUERIES`] on `input` against Go.  Each Go failure
/// (e.g., a panic) is a difference to explain, as are differences in
/// the output.
fn check(sup: &Path, input: &[String]) -> Vec<String> {
    let text = format!("{PRELUDE}{}", input.join("\n"));
    let mut failures = Vec::new();
    for query in QUERIES {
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
        // Go doesn't declare all of the types that are only in type values
        // (port/DIVERGENCES.md, "SUP: types only in type values").
        let is_row = |l: &&str| !l.starts_with("type ");
        let got: Vec<String> = got
            .iter()
            .map(String::as_str)
            .filter(is_row)
            .map(as_go_formats)
            .collect();
        let want = match run_go(sup, &["-s", "-c", query, "-"], &text) {
            Ok(out) => {
                let rows = out.lines().filter(is_row);
                rows.map(String::from).collect::<Vec<_>>()
            }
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
        // The where queries keep rows, so their output lines don't line
        // up with the input; the values queries make a line per row.
        let by_row = query.starts_with("values");
        for (i, (g, w)) in got.iter().zip(&want).enumerate() {
            if g != w && !expected_difference(query, w, g) {
                let row = if by_row { input[i].as_str() } else { "" };
                failures.push(format!("{query}\nrow:  {row}\nwant: {w}\ngot:  {g}"));
            }
        }
    }
    failures
}

fn check_seeds(seeds: std::ops::Range<u64>, n: usize) {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let threads: Vec<_> = seeds
        .map(|seed| {
            let sup = sup.clone();
            std::thread::spawn(move || check(&sup, &rows(seed, n)))
        })
        .collect();
    let failures: Vec<String> = threads
        .into_iter()
        .flat_map(|t| t.join().unwrap())
        .collect();
    assert!(
        failures.is_empty(),
        "{} differences:\n\n{}",
        failures.len(),
        failures[..failures.len().min(40)].join("\n\n")
    );
}

/// Every atom against every atom.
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
    let failures = check(&sup, &input);
    assert!(
        failures.is_empty(),
        "{} differences:\n\n{}",
        failures.len(),
        failures[..failures.len().min(40)].join("\n\n")
    );
}

/// Random nested values.
#[test]
fn random_values() {
    check_seeds(superdb_testutil::scaled(1..4, 1..9), 300);
}

/// The Go bugs this port fixes, which [`QUERIES`] avoid: the queries,
/// their inputs, and Rust's outputs, where Go panics (see
/// port/DIVERGENCES.md, "slice: a start past the end panics", "array and
/// set expressions: spreading a value of a named type panics" and "index
/// and dot: a lookup in a map with error keys panics").
#[test]
fn go_bugs_fixed() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let cases = [
        (
            "values a[1:2], a[5:9], a[3:]",
            "{a:[1,2]}\n{a:[]::[int64]}\n{a:0x01}\n{a:\"ab\"}",
            vec![
                "[2]",
                "[]::[int64]",
                "[]::[int64]",
                "[]::[int64]",
                "[]::[int64]",
                "[]::[int64]",
                "0x",
                "0x",
                "0x",
                "\"b\"",
                "\"\"",
                "\"\"",
            ],
        ),
        (
            "values [...a,0], set[...a], [...a,...a]",
            "{a:[1,2]::myarr}\n{a:set[3]::myset}",
            vec![
                "[1,2,0]",
                "set[1,2]",
                "[1,2,1,2]",
                "[3,0]",
                "set[3]",
                "[3,3]",
            ],
        ),
        (
            "values a[1], a[\"x\"], a.x, a[error(1)]",
            "{a:map{error(1):2}}\n{a:map{error(1):2,1:3}}",
            // A key that isn't in a map with keys that aren't strings
            // is none, which values drops.
            vec!["error(1)", "3", "error(1)"],
        ),
    ];
    for (query, input, want) in cases {
        let input = format!("type myarr=[int64]\ntype myset=set[int64]\n{input}");
        assert!(
            run_go(&sup, &["-s", "-c", query, "-"], &input).is_err(),
            "Go no longer fails on {query}; check port/DIVERGENCES.md"
        );
        let main = compile(&sup, query).unwrap();
        let got = run(&main, &input).unwrap();
        assert_eq!(got, want, "{query}");
    }
}

/// A string cast to net is masked, so it compares equal to the masked
/// net, where Go compares its unmasked address (see port/DIVERGENCES.md,
/// "cast: a string cast to net keeps its unmasked address").
#[test]
fn string_to_net_masks() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let query = "values s::net, s::net == 10.0.0.0/8, s::net > 10.0.0.0/8, s::net < 10.0.0.0/16, compare(s::net, 10.0.0.0/8)";
    let input = "{s:\"10.1.2.3/8\"}";
    let go = run_go(&sup, &["-s", "-c", query, "-"], input).unwrap();
    assert_eq!(
        go, "10.0.0.0/8\nfalse\ntrue\ntrue\n0\n",
        "Go's output changed; check port/DIVERGENCES.md"
    );
    let main = compile(&sup, query).unwrap();
    let got = run(&main, input).unwrap();
    assert_eq!(got, ["10.0.0.0/8", "true", "false", "true", "0"]);
}

/// Code paths that the random values rarely reach, each with an input of
/// its own, checked against Go and against the result Go gives.
#[test]
fn rare_paths() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let cmp = "values {eq:a==b,ne:a!=b,lt:a<b,le:a<=b,gt:a>b,ge:a>=b}";
    let cases = [
        // A uint64 above the maximum int64 inside a container can't be
        // cast to the comparison type ([int64]), so compare_complex
        // compares it as it was (order_mixed).
        (
            cmp,
            "{a:[9223372036854775808],b:[9223372036854775807]}",
            "{eq:false,ne:true,lt:false,le:false,gt:true,ge:true}",
        ),
        (
            cmp,
            "{a:{x:9223372036854775808},b:{x:-1}}",
            "{eq:false,ne:true,lt:false,le:false,gt:true,ge:true}",
        ),
        // A map key of a super type leaves the comparison type unknown,
        // so the lookup defuses the keys and compares again
        // (Coerced::Defused).
        (
            "values upcast(map{{a:\"a\"}:1},<map{{a:any}:int64}>)[{a:\"a\"}]",
            "null",
            "1",
        ),
    ];
    for (query, input, want) in cases {
        let go = run_go(&sup, &["-s", "-c", query, "-"], input).unwrap();
        assert_eq!(go.trim_end(), want, "Go: {query} on {input}");
        let main = compile(&sup, query).unwrap();
        let got = run(&main, input).unwrap();
        assert_eq!(got, vec![want], "{query} on {input}");
    }
}

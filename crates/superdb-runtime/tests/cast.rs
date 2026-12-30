//! Casts and type expressions on the Rust runtime, checked against Go's
//! `super` on random values of every type cast to every type.
//!
//! Each input row is a record `{a:...,b:...,n:...}`: `a` is the value to
//! cast, `b` a type value and `n` a type name, for casts whose type
//! varies by row.  The values include the limits of every number type,
//! NaN, -0. and ±Inf, strings that do and don't parse as each type,
//! named types, errors, enums, unions, options and nested records,
//! arrays, sets and maps.  The rows mix values of all types, so every
//! batch (of 100 values) has many types in each column, and each check
//! runs on several batches.
//!
//! Each query puts its results in a record, so errors, missing values
//! and the types of the results are all compared, as Go formats them.
//! Every query is compiled by Go (`super compile`, as the ztest runner
//! does), run by Go on the same input, and run on the Rust runtime.
//! Differences that are Go bugs, logged in port/DIVERGENCES.md, are
//! listed in [`expected_difference`].
//!
//! Casts to timestamps, upcast, downcast and defuse have tests of their
//! own, which leave out the rows where Go fails; the Go bugs they leave out are
//! checked by [`go_bugs_fixed`].
//!
//! These tests need Go's `super`: set SUPER to its path.  Without it,
//! they pass without checking anything.  For a deeper search, set
//! CAST_SEEDS to the number of seeds [`random_values`] checks (2 by
//! default, 4 with SUPER_TEST_SCALE=full) and CAST_FIRST to the first;
//! set CAST_DUMP to a directory to write each input and the full list of
//! differences there.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::expr::cast::dateparse::{Parsed, parse_any};
use superdb_runtime::vio::Puller;
use superdb_vector::{to_values, unlabel};

fn go_super() -> Option<PathBuf> {
    std::env::var_os("SUPER")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Whether Go's `super` (SUPER) is an arm64 executable (ELF or 64-bit
/// Mach-O), where Go's float conversions differ from amd64's.  Go's
/// platform, not this test's, decides Go's output.
fn go_arm64() -> bool {
    static ARM64: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ARM64.get_or_init(|| {
        let Some(path) = go_super() else {
            return false;
        };
        let mut head = [0u8; 20];
        let ok = std::fs::File::open(&path)
            .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut head))
            .is_ok();
        ok && match head[..4] {
            // ELF: e_machine is EM_AARCH64.
            [0x7f, b'E', b'L', b'F'] => u16::from_le_bytes([head[18], head[19]]) == 0xb7,
            // Mach-O: cputype is CPU_TYPE_ARM64.
            [0xcf, 0xfa, 0xed, 0xfe] => {
                u32::from_le_bytes([head[4], head[5], head[6], head[7]]) == 0x0100_000c
            }
            _ => false,
        }
    })
}

/// Runs `super` with `args` and `input` on standard input.  Returns its
/// standard output or, if it fails, its standard error in `Err`.
fn run_go(sup: &Path, args: &[&str], input: &str) -> Result<String, String> {
    let mut child = Command::new(sup)
        .args(args)
        // Go takes the names of the local time zone in a time as its offset.
        .env("TZ", "UTC")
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

/// Values to cast: every primitive type at and around its limits, and
/// strings that do and don't parse as each type.
const ATOMS: &[&str] = &[
    // Integers at the limits of their types.
    "0",
    "1",
    "-1",
    "127",
    "128",
    "-129",
    "255",
    "256",
    "32767",
    "65535",
    "65536",
    "2147483647",
    "-2147483649",
    "4294967296",
    "9223372036854775807",
    "-9223372036854775808",
    "18446744073709551615",
    "9223372036854775808",
    "-128::int8",
    "127::int8",
    "255::uint8",
    "-32768::int16",
    "65535::uint16",
    "-2147483648::int32",
    "4294967295::uint32",
    "1::myint",
    // Floats, including NaN, -0., ±Inf and values past the integers.
    "0.",
    "-0.",
    "1.",
    "1.5",
    "-1.5",
    "-0.5",
    "255.9",
    "NaN",
    "+Inf",
    "-Inf",
    "1e300",
    "1e-300",
    "9.223372036854776e18",
    "-9.223372036854776e18",
    "1.8446744073709552e19",
    "1e10",
    "1.5e9",
    "3.5::float32",
    "NaN::float32",
    "-0.::float32",
    "+Inf::float32",
    "65504.::float16",
    "2.5::float16",
    "-0.::float16",
    // Strings that parse as numbers, Booleans, times, durations, IPs,
    // nets, UUIDs and types, and strings that don't.
    "\"\"",
    "\" \"",
    "\"a\"",
    "\"x\"",
    "\"0\"",
    "\"1\"",
    "\"-1\"",
    "\"+1\"",
    "\" 1\"",
    "\"1 \"",
    "\"1.5\"",
    "\"-0\"",
    "\"-0.0\"",
    "\"1e3\"",
    "\"1E3\"",
    "\"0x10\"",
    "\"0b1\"",
    "\"1_000\"",
    "\"127\"",
    "\"128\"",
    "\"255\"",
    "\"256\"",
    "\"65536\"",
    "\"9223372036854775807\"",
    "\"9223372036854775808\"",
    "\"18446744073709551615\"",
    "\"18446744073709551616\"",
    "\"-9223372036854775809\"",
    "\"1e400\"",
    "\"NaN\"",
    "\"nan\"",
    "\"Inf\"",
    "\"+Inf\"",
    "\"-inf\"",
    "\"infinity\"",
    "\"true\"",
    "\"false\"",
    "\"TRUE\"",
    "\"T\"",
    "\"f\"",
    "\"yes\"",
    "\"1s\"",
    "\"-1.5h\"",
    "\"1h30m\"",
    "\"1d\"",
    "\"2y\"",
    "\"1ms2us\"",
    "\"1.5\"",
    "\"2020-01-01\"",
    "\"2020-01-01T00:00:00Z\"",
    "\"2020-01-01T01:02:03.123456789+01:00\"",
    // Times in other layouts.
    "\"2020-13-01\"",
    "\"2006/01/02\"",
    "\"01/02/2006\"",
    "\"2006-01-02T15:04:05.999Z\"",
    "\"2017-07-19 03:21:51+00:00\"",
    "\"1136214245\"",
    "\"2020-01-01 10:00:00\"",
    "\"1577836800\"",
    "\"1.2.3.4\"",
    "\"::1\"",
    "\"::ffff:1.2.3.4\"",
    "\"1.2.3\"",
    "\"256.1.1.1\"",
    "\"10.0.0.0/8\"",
    "\"::/0\"",
    "\"1.2.3.4/33\"",
    "\"00000000-0000-0000-0000-000000000001\"",
    "\"0000000000000000000000000000000a\"",
    "\"not-a-uuid\"",
    "\"int64\"",
    "\"<int64>\"",
    "\"{a:int64}\"",
    "\"[string]\"",
    "\"null\"",
    "\"a\"::mystr",
    "\"é\"",
    "\"\\u00e9\"",
    // Bytes.
    "0x",
    "0x00",
    "0x31",
    "0x0102",
    "0xff",
    "0x00000000000000000000000000000001",
    "0x01020304",
    // Booleans and nulls.
    "true",
    "false",
    "null",
    "null::(int64|null)",
    // IPs and nets.
    "1.2.3.4",
    "10.0.0.1",
    "::1",
    "::ffff:1.2.3.4",
    "ffff::",
    "10.0.0.0/8",
    "::/0",
    "192.168.1.0/24",
    // Durations and times.
    "1s",
    "-1s",
    "0s",
    "1ns",
    "1h30m",
    "106751d23h47m16.854775807s",
    "2020-01-01T00:00:00Z",
    "1970-01-01T00:00:00Z",
    "1677-09-21T00:12:43.145224192Z",
    "1969-12-31T23:59:59.999999999Z",
    "2262-04-11T23:47:16.854775807Z",
    // UUIDs and types.
    "00000000-0000-0000-0000-000000000001",
    "<int64>",
    "<string>",
    "<{a:int64}>",
    "<[string]>",
    "<int64|string>",
    // Unions, enums, options and errors.
    "1::(int64|string)",
    "\"1\"::(int64|string)",
    "\"a\"::(int64|string)",
    "1.5::(float64|string)",
    "\"a\"::enum(a,b)",
    "\"b\"::enum(a,b)",
    "\"c\"::enum(c)",
    "super(1::(int64|string),<int64>)",
    "super(\"a\"::(int64|string),<string>)",
    "super({a:1}::({a:int64}|{a:string}),<{a:int64}>)",
    "some(1)",
    "some(\"1\")",
    "none::int64",
    "[some(1),none::int64]",
    "error(\"x\")",
    "error(1)",
    "error({a:1})",
    // Records, arrays, sets and maps.
    "{}",
    "{a:1}",
    "{a:\"1\"}",
    "{a:\"x\"}",
    "{a:1,b:\"2\"}",
    "{b:1,a:2}",
    "{a:1,b:2,c:3}",
    "{a:{b:1}}",
    "{a:{b:\"1\"}}",
    "{a:[1,2]}",
    "{a:null}",
    "{a?:none::int64}",
    "{a?:1}",
    "{a:1,b?:none::string}",
    "{a:1::(int64|string)}",
    "{a:1}::myrec",
    "[1,2]",
    "[\"1\",\"2\"]",
    "[\"1\",\"x\"]",
    "[1,\"a\"]",
    "[null,1]",
    "[1.5,-0.]",
    "[[1],[2]]",
    "[{a:1},{a:\"2\"}]",
    "[1,2]::myarr",
    "set[1,2]",
    "set[\"1\",\"2\"]",
    "set[\"2\",\"1\",\"01\"]",
    "set[1.,1.5]",
    "map{\"a\":1}",
    "map{\"a\":\"1\",\"b\":\"x\"}",
    "map{1:\"a\",2:\"b\"}",
    "map{\"1\":1,\"01\":2}",
    "map{\"a\":{b:1}}",
];

/// Empty containers, which are values to cast only at the top level of a
/// row's `a`.  Go formats an empty container at the top level without its
/// type (see [`expected_difference`]), so in a container cast to a set of
/// strings, the elements would sort differently in Go and Rust.
const EMPTIES: &[&str] = &[
    "[]::[int64]",
    "set[]::set[string]",
    "map{}::map{string:int64}",
];

/// The declarations of the named types of [`ATOMS`] and [`TYPES`], which
/// go before the rows of an input.
const PRELUDE: &str = "type myint=int64\ntype mystr=string\ntype myrec={a:int64}\n\
                       type myarr=[int64]\ntype port=uint16\ntype myip=ip\n";

/// The declarations of the named types in [`TYPES`] for the queries.
const TYPEDEFS: &str = "type myint=int64 type mystr=string type myrec={a:int64} \
                        type myarr=[int64] type port=uint16 type myip=ip ";

/// The types cast to: every primitive type but timestamp (see
/// [`timestamps`]) and complex types of every
/// kind, named types among them.
const TYPES: &[&str] = &[
    "int8",
    "int16",
    "int32",
    "int64",
    "uint8",
    "uint16",
    "uint32",
    "uint64",
    "float16",
    "float32",
    "float64",
    "bool",
    "bytes",
    "string",
    "ip",
    "net",
    "duration",
    "type",
    "null",
    "uuid",
    // Reserved types, which casts refuse.
    "time",
    "date",
    "int128",
    "timestamp(3)",
    "decimal(10,2)",
    "myint",
    "port",
    "myip",
    "mystr",
    "myrec",
    "myarr",
    "{a:int64}",
    "{a:string}",
    "{a:int64,b:string}",
    "{b:string,a:int64}",
    "{a:int64,b?:string}",
    "{a?:float64}",
    "{a:{b:int64}}",
    "{a:[string]}",
    "{}",
    "[int64]",
    "[string]",
    "[float64]",
    "[[int64]]",
    "[{a:string}]",
    "[int64|string]",
    "set[int64]",
    "set[string]",
    "set[float32]",
    "map{string:int64}",
    "map{string:string}",
    "map{int64:string}",
    "map{string:{b:int64}}",
    "int64|string",
    "string|int64",
    "int64|null",
    "int8|uint8",
    "{a:int64}|[int64]",
    "enum(a,b)",
    "enum(x)",
    "error(string)",
    "error(int64)",
    "option(int64)",
    "option(string)",
    "super(int64|string)",
    "super(all)",
    "all",
];

/// The type names cast to by name, including names that are new, names
/// of primitive types (which can't be names) and names that aren't
/// valid.
const NAMES: &[&str] = &[
    "myint", "mystr", "newname", "port", "int64", "string", "a-b", "", "x y", "1abc",
];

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
    if depth == 0 || r.below(3) > 0 {
        return ATOMS[r.below(ATOMS.len())].to_string();
    }
    let d = depth - 1;
    match r.below(10) {
        0 => format!("{{a:{}}}", value(r, d)),
        1 => format!("{{a:{},b:{}}}", value(r, d), value(r, d)),
        2 => format!("{{b:{},a:{}}}", value(r, d), value(r, d)),
        3 => format!("[{}]", value(r, d)),
        4 => format!("[{},{}]", value(r, d), value(r, d)),
        5 => format!("set[{},{}]", value(r, d), value(r, d)),
        6 => format!("map{{{}:{}}}", value(r, d), value(r, d)),
        7 => format!("error({})", value(r, d)),
        8 => format!("{{a?:{}}}", value(r, d)),
        _ => format!("{{a:{},b:{},c:{}}}", value(r, d), value(r, d), value(r, d)),
    }
}

/// Whether SUP reads `row`.  Some random values don't parse (e.g., an
/// IPv6 address as a map key, where SUP takes its colons for the map's),
/// and those rows are left out.
fn parses(row: &str) -> bool {
    let text = format!("{PRELUDE}{row}");
    let sctx = superdb::Context::new();
    let mut r = superdb::sup::Reader::new(&sctx, text.as_bytes());
    matches!(r.read(), Ok(Some(_)))
}

/// SUP for a string holding `s`.
fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `n` input rows of random values with random types and type names to
/// cast them to.
fn rows(seed: u64, n: usize) -> Vec<String> {
    let mut r = Rng(seed);
    let mut out = Vec::new();
    while out.len() < n {
        let a = match r.below(20) {
            0 => EMPTIES[r.below(EMPTIES.len())].to_string(),
            _ => value(&mut r, 2),
        };
        let b = TYPES[r.below(TYPES.len())];
        let n = quote(NAMES[r.below(NAMES.len())]);
        let row = match r.below(12) {
            0 => format!("{{b:<{b}>,n:{n}}}"),
            1 => format!("{{a?:none::int64,b:<{b}>,n:{n}}}"),
            _ => format!("{{a:{a},b:<{b}>,n:{n}}}"),
        };
        if parses(&row) {
            out.push(row);
        }
    }
    out
}

/// The queries, each of which puts its results in a record: casts of `a`
/// to each of [`TYPES`] (in groups, with literal types, which rungen
/// compiles to a cast of its own), casts to the type value and type name
/// of each row, and the type functions on the values and the results.
fn queries() -> Vec<String> {
    let mut out = Vec::new();
    for group in TYPES.chunks(8) {
        let fields: Vec<String> = group
            .iter()
            .enumerate()
            .map(|(i, t)| format!("t{i}:a::{}", paren(t)))
            .collect();
        out.push(format!("values {{{}}}", fields.join(",")));
    }
    out.extend(
        [
            "values {c:cast(a,b)}",
            "values {c:cast(a,n)}",
            // Constants cast to types that vary, and values picked by a
            // filter.
            "values {c:cast(\"1\",b),d:cast(-1.5,b),e:cast(n,b),f:cast([1,\"2\"],b),g:cast(a,\"myint\")}",
            "where is(a,<string>) or is(a,<float64>) or is(a,<[string]>) | values {c:cast(a,b),d:a::int64,e:a::{a:string}}",
            "select CAST(a AS int64) AS c, CAST(a AS string) AS d, CAST(a AS duration) AS e",
            "values {c:cast(cast(a,b),<string>),d:cast(cast(a,<string>),b)}",
            "values {c:a::bytes::string,e:a::duration::string}",
            "values {t:typeof(a),k:kind(a),n:nameof(a),u:typename(n),x:under(a),y:typeof(under(a))}",
            "values {s:supertypeof(a),k:kind(b),n:nameof(b),x:under(b)}",
            "values {i:is(a,b),j:is(a,<int64>),k:is(a,<{a:int64}>),h:has(a,\"a\"),e:has_error(a),f:is_error(a)}",
            "values {x:a.(int64),y:a.(string),z:a.(int64|string),w:a.(myrec),v:a.([int64])}",
            "values {g:superdefuse(a)}",
        ]
        .into_iter()
        .map(String::from),
    );
    out
}

/// `t` in parentheses if it's a union type, as `a::` needs.
fn paren(t: &str) -> String {
    if t.contains('|') && !t.starts_with("super(") {
        format!("({t})")
    } else {
        t.to_string()
    }
}

/// The fields of a record formatted as SUP on one line, as pairs of the
/// field's name (with `?` if it's optional) and its value, or the whole
/// line as one unnamed field if it isn't a record.
fn fields(line: &str) -> Vec<(String, String)> {
    let Some(body) = line.strip_prefix('{').and_then(|l| l.strip_suffix('}')) else {
        return vec![(String::new(), line.to_string())];
    };
    let mut out = Vec::new();
    let (mut depth, mut in_string, mut escaped, mut start) = (0i32, false, false, 0);
    let bytes = body.as_bytes();
    for (i, &c) in bytes.iter().enumerate() {
        if in_string {
            match c {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            b'"' => in_string = true,
            b'{' | b'[' | b'(' => depth += 1,
            b'}' | b']' | b')' => depth -= 1,
            b',' if depth == 0 => {
                out.push(&body[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&body[start..]);
    out.into_iter()
        .map(|f| match f.split_once(':') {
            Some((name, val)) => (name.to_string(), val.to_string()),
            None => (String::new(), f.to_string()),
        })
        .collect()
}

/// Go bugs that make Go's output differ from Rust's, which are logged in
/// port/DIVERGENCES.md: whether a field `got` (Rust), as `name:value`,
/// and `want` (Go) differ only as they explain.
///
/// - "cast: a type name may not be empty": Rust's cast to the name ""
///   is an error.
/// - "cast: out-of-range numbers are errors": where Rust has a cast error,
///   Go may have the platform's conversion of an out-of-range float (one
///   of [`SATURATED`]).  Each Rust cast error must line up with one such
///   value of Go's; everything else must match (see [`holes_match`]).
/// - "SUP: an empty container at the top level loses its type": Go's
///   casts to string format an empty container without its type.
/// - "SUP formats -0.0 as `0.`", in a value cast to bytes.
/// - "SUP: union elements in a container of a known type": in a value
///   of a named type, Go leaves out the decorators of union values,
///   which Rust writes, so values of named types are compared without
///   their decorators.
/// - "cast: best fit in a union": where Go has an error casting a value
///   to a union type, Rust may have a value (see [`union_fits_match`]),
///   which [`union_best_fit`] checks.
fn expected_difference(want: &str, got: &str) -> bool {
    if got.ends_with(":error(\"empty type name\")") {
        return true;
    }
    if want.contains('|') && union_fits_match(got, want) {
        return true;
    }
    let got = without_empty_decorators(got, false);
    let got = bytes_as_go_formats(&got);
    if got == want {
        return true;
    }
    // A set of strings in which Rust writes -0. where Go writes 0. sorts
    // by the lengths of its elements as Rust writes them.
    if got.contains("0.") && sorted_set(&got) == sorted_set(want) {
        return true;
    }
    if got.contains("]::") || got.contains("}::") {
        let (g, w) = (without_decorators(&got), without_decorators(want));
        if g == w && g != got {
            return true;
        }
    }
    // Values cast to strings hold their errors, quoted.
    let (got, want) = (got.replace("\\\"", "\""), want.replace("\\\"", "\""));
    if !got.contains(CAST_ERROR) {
        return false;
    }
    // A container with an error may have lost its type's decorator (e.g.,
    // a named type) to the error that's in Rust's.
    let (g, w) = (
        without_final_decorator(&got),
        without_final_decorator(&want),
    );
    match (set_elements(&g), set_elements(&w)) {
        (Some((gn, ge)), Some((wn, we))) => gn == wn && set_holes_match(ge, we),
        _ => holes_match(&g, &w),
    }
}

/// A field `name:set[...]` with the elements of its set sorted as
/// strings, since the elements of sets that differ in some elements can
/// sort differently.
fn sorted_set(field: &str) -> String {
    match set_elements(field) {
        Some((name, mut elems)) => {
            elems.sort();
            format!("{name}:set[{}]", elems.join(","))
        }
        None => field.to_string(),
    }
}

/// The name and the elements of a field `name:set[...]`, or of a set cast
/// to a string, `name:"set[...]"` (with its quotes unescaped), whose
/// name is then given with a quote, `name"`.
fn set_elements(field: &str) -> Option<(String, Vec<String>)> {
    let (name, val) = field.split_once(':')?;
    let (name, val) = match val.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        Some(v) => (format!("{name}\""), v),
        None => (name.to_string(), val),
    };
    let body = val.strip_prefix("set[")?.strip_suffix(']')?;
    let elems = fields(&format!("{{{body}}}"))
        .into_iter()
        .map(|(n, v)| if n.is_empty() { v } else { format!("{n}:{v}") })
        .collect();
    Some((name, elems))
}

/// Whether the elements of a set, Rust's `got`, match Go's `want`, in
/// any order: after taking out equal
/// pairs, each element of `got` must match one of `want` by
/// [`holes_match`], and each of `want` must be matched.  Go's
/// saturated values may be equal where Rust's errors aren't, so Go's
/// set may have fewer elements.
fn set_holes_match(mut got: Vec<String>, mut want: Vec<String>) -> bool {
    got.retain(|g| match want.iter().position(|w| w == g) {
        Some(i) => {
            want.remove(i);
            false
        }
        None => true,
    });
    let mut matched = vec![false; want.len()];
    for g in &got {
        let Some(i) = want.iter().position(|w| holes_match(g, w)) else {
            return false;
        };
        matched[i] = true;
    }
    matched.into_iter().all(|m| m)
}

/// Whether Rust's output `got` matches Go's `want` value by value: each
/// cast error in `got` (see [`cast_error_len`]) must line up with the
/// same error or with one of [`SATURATED`] in `want` (see
/// [`saturated_len`]), and everything else must be the same, except
/// that a field holding a cast error may be optional in one and not the
/// other.
fn holes_match(got: &str, want: &str) -> bool {
    let (mut g, mut w) = (got, want);
    loop {
        if let Some(n) = cast_error_len(g) {
            let m = if w.starts_with(&g[..n]) {
                n
            } else if let Some(m) = saturated_len(w) {
                m
            } else {
                return false;
            };
            (g, w) = (&g[n..], &w[m..]);
            continue;
        }
        // An optional field holding a cast error.
        if g.starts_with("?:") && w.starts_with(':') && cast_error_len(&g[2..]).is_some() {
            g = &g[1..];
            continue;
        }
        if g.starts_with(':') && w.starts_with("?:") && cast_error_len(&g[1..]).is_some() {
            w = &w[1..];
            continue;
        }
        match (g.chars().next(), w.chars().next()) {
            (None, None) => return true,
            (Some(a), Some(b)) if a == b => {
                (g, w) = (&g[a.len_utf8()..], &w[b.len_utf8()..]);
            }
            _ => return false,
        }
    }
}

/// Whether Rust's output field `got` matches Go's `want` value by value,
/// except that where `want` has an error casting a value to a union
/// type, `got` may have any value that isn't an error.  At least one such
/// error must be in `want`.  The type of a container holding such values
/// differs, so decorators may be left out of the comparison, and a value
/// cast to a string is compared as the value.
fn union_fits_match(got: &str, want: &str) -> bool {
    /// The field `f` with the string that's its value, if it is one,
    /// replaced by the string's contents, without decorators.
    fn unquoted(f: &str) -> String {
        match f.split_once(":\"") {
            Some((name, rest)) if rest.ends_with('"') && !name.contains('"') => {
                let inner = rest[..rest.len() - 1].replace("\\\"", "\"");
                without_decorators(&format!("{name}:{inner}"))
            }
            _ => without_decorators(f),
        }
    }
    fn walk(mut g: &str, mut w: &str) -> bool {
        let mut fits = 0;
        loop {
            if let Some(n) = union_cast_error_len(w)
                && !g.starts_with(&w[..n])
            {
                if g.starts_with(CAST_ERROR) || g.starts_with("error(") {
                    return false;
                }
                (g, w) = (&g[value_len(g)..], &w[n..]);
                fits += 1;
                continue;
            }
            match (g.chars().next(), w.chars().next()) {
                (None, None) => return fits > 0,
                (Some(a), Some(b)) if a == b => {
                    (g, w) = (&g[a.len_utf8()..], &w[b.len_utf8()..]);
                }
                _ => return false,
            }
        }
    }
    walk(got, want)
        || walk(
            &without_final_decorator(got),
            &without_final_decorator(want),
        )
        || walk(&unquoted(got), &unquoted(want))
}

/// The length of the error casting a value to a union type at the start
/// of `s`, if there's one.
fn union_cast_error_len(s: &str) -> Option<usize> {
    let rest = s.strip_prefix(CAST_ERROR)?;
    let end = rest.find('"')?;
    if !rest[..end].contains('|') {
        return None;
    }
    Some("error".len() + group_len(&s["error".len()..]))
}

/// The length of the value, with any decorators, at the start of `s`,
/// which ends at a `,` or a closing bracket outside its groups and
/// strings (or at the end of `s`).
fn value_len(s: &str) -> usize {
    let (mut depth, mut in_string, mut escaped) = (0, false, false);
    for (i, c) in s.char_indices() {
        if in_string {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '(' | '[' | '{' => depth += 1,
            ',' | ')' | ']' | '}' if depth == 0 => return i,
            ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
    }
    s.len()
}

/// The start of Rust's cast errors.
const CAST_ERROR: &str = "error({message:\"cannot cast to ";

/// The length of the cast error at the start of `s`, in any errors,
/// options and quotes, which in Go's output can be around a saturated
/// value instead.
fn cast_error_len(s: &str) -> Option<usize> {
    if s.starts_with(CAST_ERROR) {
        return Some("error".len() + group_len(&s["error".len()..]));
    }
    wrapped_len(s, cast_error_len)
}

/// The length of a value at the start of `s` in an error, an option or
/// quotes, whose inside has the length `inner_len` gives.
fn wrapped_len(s: &str, inner_len: fn(&str) -> Option<usize>) -> Option<usize> {
    [("error(", ")"), ("some(", ")"), ("\"", "\"")]
        .into_iter()
        .find_map(|(open, close)| {
            let inner = s.strip_prefix(open)?;
            let n = inner_len(inner)?;
            inner[n..]
                .starts_with(close)
                .then_some(open.len() + n + close.len())
        })
}

/// The length of the time at the start of `s`, as a timestamp or its int64, if
/// it's what Go wraps a time in year 0 to, which it gives for a string without
/// a year (e.g., "1.5").
fn year_zero_len(s: &str) -> Option<usize> {
    const START: i64 = (-62_167_219_200_i128 * 1_000_000_000) as i64;
    const END: i64 = START + 366 * 86_400_000_000_000;
    let n = s
        .find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '.' | ':'))
        .unwrap_or(s.len());
    let n = s[..n].find("::").unwrap_or(n);
    let ns = match superdb::sup::parse_primitive("timestamp", &s[..n]) {
        Ok(superdb::Value::Timestamp(ns)) => ns,
        _ => s[..n].parse().ok()?,
    };
    (START..END).contains(&ns).then_some(n)
}

/// The length of the value of Go's at the start of `s` that can stand for
/// a Rust cast error: one of [`SATURATED`] or a time in [`year_zero_len`] as a
/// whole token, with any type decorator, in any errors, options and quotes.
fn saturated_len(s: &str) -> Option<usize> {
    if let Some(n) = wrapped_len(s, saturated_len) {
        return Some(n);
    }
    // The longest first, as 0 is a prefix of 0s.
    let mut values = SATURATED.to_vec();
    values.sort_by_key(|v| std::cmp::Reverse(v.len()));
    let after = values
        .iter()
        .find_map(|v| {
            s.strip_prefix(v)
                .filter(|a| !a.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '.'))
        })
        .or_else(|| Some(&s[year_zero_len(s)?..]))?;
    // Skip the decorators, each a primitive or named type, a union in
    // parentheses or a record (e.g., a named type in a union).
    let mut after = after;
    while let Some(t) = after.strip_prefix("::") {
        after = if t.starts_with(['(', '{']) {
            &t[group_len(t)..]
        } else {
            t.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_')
        };
    }
    Some(s.len() - after.len())
}

/// `s` with each decorator, `::` and a type, removed outside strings.
fn without_decorators(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("::") {
        out.push_str(&rest[..i]);
        rest = &rest[i + 2..];
        if in_string(&out) {
            out.push_str("::");
            continue;
        }
        // A type is a group, a quoted name, or a name or keyword that
        // may be followed by a group (e.g., enum(a,b) or set[int64]).
        if rest.starts_with(['(', '{', '[']) {
            rest = &rest[group_len(rest)..];
            continue;
        }
        if let Some(q) = rest.strip_prefix('"') {
            rest = &q[q.find('"').map_or(q.len(), |i| i + 1)..];
            continue;
        }
        rest = rest.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_');
        if rest.starts_with(['(', '[', '{']) {
            rest = &rest[group_len(rest)..];
        }
    }
    out.push_str(rest);
    out
}

/// The values Go's conversions of out-of-range floats give on amd64 and
/// arm64: the limits of int64 and uint64 (and 2^63 as a smaller unsigned
/// integer, which Go formats without truncating it), the int64 limits as
/// durations and times, and on arm64, NaN as 0, 0s and the Unix epoch.
const SATURATED: &[&str] = &[
    "-9223372036854775808",
    "9223372036854775807",
    "9223372036854775808",
    "18446744073709551615",
    "0",
    "0s",
    "1970-01-01T00:00:00Z",
    "-292y171d23h47m16.854775808s",
    "292y171d23h47m16.854775807s",
    "1677-09-21T00:12:43.145224192Z",
    "2262-04-11T23:47:16.854775807Z",
];

/// The length of the parenthesized group at the start of `s`, skipping
/// strings.
fn group_len(s: &str) -> usize {
    let (mut depth, mut in_string, mut escaped) = (0, false, false);
    for (i, c) in s.char_indices() {
        if in_string {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
    }
    s.len()
}

/// `field` without a decorator after its value, if its value is a
/// container.
fn without_final_decorator(field: &str) -> String {
    let (mut depth, mut in_string, mut escaped) = (0, false, false);
    let mut end = None;
    for (i, c) in field.char_indices() {
        if in_string {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth -= 1;
                if depth == 0 && matches!(c, ']' | '}') && field[i + 1..].starts_with("::") {
                    end = Some(i + 1);
                    break;
                }
            }
            _ => {}
        }
    }
    match end {
        Some(i) => field[..i].to_string(),
        None => field.to_string(),
    }
}

/// `s` with the decorators of empty containers in strings removed, as
/// Go's casts to string format them.
fn without_empty_decorators(s: &str, everywhere: bool) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("::") {
        let (head, tail) = rest.split_at(i);
        out.push_str(head);
        let empty = ["[]", "set[]", "map{}"].iter().any(|e| head.ends_with(e));
        if empty && (everywhere || in_string(&out)) {
            rest = &tail[2..];
            // The decorator is a type that ends at the end of the string
            // or at a delimiter outside brackets.
            let mut depth = 0;
            let end = rest
                .char_indices()
                .find(|&(_, c)| match c {
                    '[' | '{' | '(' => {
                        depth += 1;
                        false
                    }
                    ']' | '}' | ')' if depth > 0 => {
                        depth -= 1;
                        false
                    }
                    '"' | '\\' | ',' | ']' | '}' | ')' => depth == 0,
                    _ => false,
                })
                .map_or(rest.len(), |(i, _)| i);
            rest = &rest[end..];
        } else {
            out.push_str("::");
            rest = &tail[2..];
        }
    }
    out.push_str(rest);
    out
}

/// Whether the end of `s` is inside a string.
fn in_string(s: &str) -> bool {
    let (mut inside, mut escaped) = (false, false);
    for c in s.chars() {
        match c {
            _ if escaped => escaped = false,
            '\\' if inside => escaped = true,
            '"' => inside = !inside,
            _ => {}
        }
    }
    inside
}

/// A field whose value is bytes with -0. and empty containers in its text formatted as Go formats it.
fn bytes_as_go_formats(field: &str) -> String {
    let Some((name, hex)) = field.split_once(":0x") else {
        return field.to_string();
    };
    let s = field;
    let Some(bytes) = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()
    else {
        return s.to_string();
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return s.to_string();
    };
    let text = without_empty_decorators(&as_go_formats(&text), true);
    let mut out = format!("{name}:0x");
    for b in text.bytes() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Rust's output as Go formats it (see port/DIVERGENCES.md): Go's SUP
/// formats -0. as 0., and on arm64 it formats 2^63 as
/// 9223372036854775807. ("SUP float formatting at the int64 limits").
fn as_go_formats(line: &str) -> String {
    let mut s = line.to_string();
    if go_arm64() {
        s = arm64_formats(&s, "9.223372036854776e+18", "9223372036854775807.");
        s = arm64_formats(&s, "9.223372e+18::float32", "9223372036854775807.::float32");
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

/// `s` with each `from`, a float as Rust's SUP formats it, replaced by
/// `to`, as Go's SUP formats it on arm64: outside strings, and in strings
/// that hold SUP (a container cast to a string), but not where the
/// float is a whole string.  Go's cast of a float to a string doesn't use
/// its SUP formatter and gives the same string as Rust's.
fn arm64_formats(s: &str, from: &str, to: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find(from) {
        out.push_str(&rest[..i]);
        rest = &rest[i + from.len()..];
        // The float, with any sign, is the whole string.
        let whole_string = in_string(&out)
            && out.trim_end_matches('-').ends_with('"')
            && rest.starts_with(['"', '\\']);
        out.push_str(if whole_string { from } else { to });
    }
    out.push_str(rest);
    out
}

/// Checks each query on `input` against Go.  Each Go failure (e.g., a
/// panic) is a difference to explain, as are differences in the output.
fn check(sup: &Path, queries: &[String], input: &[String]) -> Vec<String> {
    let pairs: Vec<(String, String)> = queries.iter().map(|q| (q.clone(), q.clone())).collect();
    check_pairs(sup, &pairs, input)
}

/// Like [`check`] but for pairs of queries: the first runs on the Rust
/// runtime and the second, which gives the output expected of the first,
/// on Go's.
fn check_pairs(sup: &Path, queries: &[(String, String)], input: &[String]) -> Vec<String> {
    let text = format!("{PRELUDE}{}", input.join("\n"));
    if let Some(dir) = std::env::var_os("CAST_DUMP") {
        let path = Path::new(&dir).join(format!("input-{}.sup", input.len()));
        std::fs::write(path, &text).unwrap();
    }
    let mut failures = Vec::new();
    for (query, go_query) in queries {
        let with_typedefs = |q: &String| {
            if q.starts_with("type ") {
                q.clone()
            } else {
                format!("{TYPEDEFS}{q}")
            }
        };
        let (query, go_query) = (&with_typedefs(query), &with_typedefs(go_query));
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
        let got: Vec<String> = got
            .iter()
            .filter(|l| !l.starts_with("type "))
            .map(|l| as_go_formats(l))
            .collect();
        let want = match run_go(sup, &["-s", "-c", go_query, "-"], &text) {
            Ok(out) => out
                .lines()
                .filter(|l| !l.starts_with("type "))
                .map(String::from)
                .collect::<Vec<_>>(),
            Err(e) => {
                // Find the rows that make Go fail, one at a time.
                let bad = input.iter().find(|row| {
                    let text = format!("{PRELUDE}{row}");
                    run_go(sup, &["-s", "-c", go_query, "-"], &text).is_err()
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
        // A where query drops rows, so its output lines don't line up
        // with the input; the others make a line per row.
        let by_row = !query.contains("where ");
        for (i, (g, w)) in got.iter().zip(&want).enumerate() {
            if g == w {
                continue;
            }
            let row = if by_row { input[i].as_str() } else { "" };
            // Compare field by field, so that an expected difference in
            // one field doesn't hide a difference in another.
            let (gf, wf) = (fields(g), fields(w));
            if gf.len() != wf.len() {
                failures.push(format!("{query}\nrow:  {row}\nwant: {w}\ngot:  {g}"));
                continue;
            }
            for ((gn, gv), (wn, wv)) in gf.iter().zip(&wf) {
                let (g, w) = (format!("{gn}:{gv}"), format!("{wn}:{wv}"));
                if g != w && !expected_difference(&w, &g) {
                    failures.push(format!(
                        "{query}\nrow:  {row}\nwant: {wn}:{wv}\ngot:  {gn}:{gv}"
                    ));
                }
            }
        }
    }
    failures
}

fn report(failures: Vec<String>) {
    if let Some(dir) = std::env::var_os("CAST_DUMP") {
        let path = Path::new(&dir).join(format!("failures-{}.txt", failures.len()));
        std::fs::write(path, failures.join("\n\n")).unwrap();
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n\n{}",
        failures.len(),
        failures[..failures.len().min(40)].join("\n\n")
    );
}

/// Every atom cast to every type, as literal casts, in one input of many
/// batches.
#[test]
fn atoms_to_types() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let input: Vec<String> = ATOMS
        .iter()
        .chain(EMPTIES)
        .map(|a| format!("{{a:{a},b:<int64>,n:\"myint\"}}"))
        .filter(|row| parses(row))
        .collect();
    let queries = queries();
    report(check(&sup, &queries[..TYPES.len().div_ceil(8)], &input));
}

/// Every atom cast to every type, as casts to a type value and a type
/// name that vary by row.
#[test]
fn atoms_to_type_values() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let mut input = Vec::new();
    for (i, a) in ATOMS.iter().chain(EMPTIES).enumerate() {
        for (j, t) in TYPES.iter().enumerate() {
            let n = quote(NAMES[(i + j) % NAMES.len()]);
            let row = format!("{{a:{a},b:<{t}>,n:{n}}}");
            if parses(&row) {
                input.push(row);
            }
        }
    }
    let queries = vec!["values {c:cast(a,b)}".to_string()];
    report(check(&sup, &queries, &input));
}

/// Defuse, on random values with no named records or arrays, on which Go
/// panics (port/DIVERGENCES.md, "functions: panics on arguments of named
/// types").
#[test]
fn random_defuse() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let input: Vec<String> = rows(9, 600)
        .into_iter()
        .filter(|row| !row.contains("::myrec") && !row.contains("::myarr"))
        .collect();
    let queries = vec!["values {f:defuse(a),t:typeof(defuse(a))}".to_string()];
    report(check(&sup, &queries, &input));
}

/// Upcast, on random values and types, without the rows where Go
/// recurses until its stack overflows: values of named types upcast to
/// option types, when they're in views (port/DIVERGENCES.md, "upcast: a
/// view of named values to an option type recurses forever").
#[test]
fn random_upcast() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let input: Vec<String> = rows(12, 600)
        .into_iter()
        .filter(|row| {
            let (a, b) = row.split_once(",b:<").unwrap_or((row, ""));
            !(b.starts_with("option(") && (a.contains("::my") || a.contains("::port")))
        })
        .collect();
    let queries = vec!["values {u:upcast(a,b),t:typeof(upcast(a,b))}".to_string()];
    report(check(&sup, &queries, &input));
}

/// Downcast, on random values and types, row by row.  Go panics on a
/// map type and puts an error inside an option (port/DIVERGENCES.md,
/// "downcast: downcasts to map types panic" and "functions: wrong
/// results"), so those rows are left out.  And Go gives a result per
/// element of an array or set where every element fails (same entry),
/// which also panics in a batch with other results, so rows run one at
/// a time and those that give Go several results are left out.
#[test]
fn random_downcast() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let query = format!("{TYPEDEFS}values {{d:downcast(a,b),t:typeof(downcast(a,b))}}");
    let main = compile(&sup, &query).unwrap();
    let mut failures = Vec::new();
    for row in rows(10, 300) {
        let (a, b) = row.split_once(",b:<").unwrap_or((&row, ""));
        if b.contains("map{") || (a.contains("?:") && b.contains("?:")) {
            continue;
        }
        let text = format!("{PRELUDE}{row}");
        let want = run_go(&sup, &["-s", "-c", &query, "-"], &text)
            .unwrap_or_else(|e| panic!("Go fails ({e}) on {row}"));
        let want: Vec<&str> = want.lines().filter(|l| !l.starts_with("type ")).collect();
        if want.len() > 1 && (b.starts_with('[') || b.starts_with("set[")) {
            continue;
        }
        let got = run(&main, &text).unwrap_or_else(|e| vec![e]);
        let got: Vec<String> = got
            .iter()
            .filter(|l| !l.starts_with("type "))
            .map(|l| as_go_formats(l))
            .collect();
        if got != want {
            failures.push(format!("row:  {row}\nwant: {want:?}\ngot:  {got:?}"));
        }
    }
    report(failures);
}

/// Times after month-first dates, with AM and PM, for [`timestamps`].
/// (Not in [`ATOMS`], from which [`rows`] draws random values.)
const TIMES: &[&str] = &[
    "\"May 8, 2009 5:57:51 PM\"",
    "\"5/26/2020 3:27pm\"",
    "\"May 8 2009 5:57:51PM\"",
    "\"May 8, 2009, 3:27 pm\"",
    "\"May 8 09 9:5:7\"",
    "\"June 1, 2025 12:05 AM\"",
    "\"oct 7, 1970 12:05AM\"",
    "\"5/26/20 12:05am\"",
    "\"5/26/20 12:05 am\"",
    "\"5/26/20 13:00 PM\"",
    "\"5/26/20 13:00 AM\"",
    "\"5/26/20 13:00am\"",
    "\"5/26/20 0:05 PM\"",
    "\"5/26/20 0:00 AM\"",
    "\"5/26/2020 5:57:51.123 PM\"",
    "\"5/26/2020 5:57:51.1234567891 pm\"",
    "\"05/26/2020 15:27:01\"",
    "\"May 8, 2009 24:00\"",
    "\"5/26/20 23:60\"",
    "\"Feb 30, 2020 1:00 PM\"",
    "\"Mon Jan 2 15:04:05 2006\"",
    "\"Mon Jan  2 15:04:05 MST 2006\"",
    "\"Mon Jan 02 15:04:05 -0700 2006\"",
    "\"Mon, 02 Jan 2006 15:04:05 MST\"",
    "\"Mon, 02 Jan 2006 15:04:05 -0700\"",
    "\"Monday, 02-Jan-06 15:04:05 MST\"",
    "\"Fri Jul 03 2015 18:04:07 GMT+0100 (GMT Daylight Time)\"",
    "\"Mon Aug 10 15:44:11 UTC+0100 2015\"",
    "\"May 8 17:57:51 2009\"",
    "\"Sept. 1, 2025\"",
    "\"September 17th, 2012 at 5:00pm UTC-05\"",
    "\"12 February 2006\"",
    "\"3.31.2014\"",
    "\"2018.09.30\"",
    "\"2014.05\"",
    "\"2014:07:10 06:55:38.156283\"",
    "\"2014年04月08日\"",
    "\"2013-Feb-03\"",
    "\"29-Jun-2016\"",
    "\"06/May/2008:08:11:17 -0700\"",
    "\"171113 14:14:20\"",
    "\"2014-05-11 08:20:13,787\"",
    "\"2015-02-08 03:02:00.001 +0300 MSK m=+0.000000001\"",
    "\"2006-01-02T15:04:05Z07:00\"",
    "\"2006-01\"",
    "\"192.168.1.1\"",
    "\"word1\"",
];

/// A random date string of the month-first layouts (`Jan 2, 2006 15:04 PM`,
/// `1/2/2006 3:04pm` and their variants), with fields and suffixes sometimes
/// out of range or malformed, so the comparison with Go covers failures too.
fn month_first_time(r: &mut Rng) -> String {
    const MONTHS: &[&str] = &["Jan", "may", "OCT", "Feb", "June", "September", "Sept"];
    const SUFFIXES: &[&str] = &[
        "", "", "", " PM", " AM", "PM", "AM", " pm", " am", "pm", "am", " P", " Pm", "Am", "  PM",
        " PM ", " UTC", " +0100", "x",
    ];
    let mut pick = |n: &[i64]| n[r.below(n.len())];
    let day = pick(&[0, 1, 2, 9, 12, 28, 29, 30, 31, 32]);
    let month = pick(&[0, 1, 2, 5, 9, 10, 12, 13]);
    let year = match r.below(3) {
        0 => format!("{:02}", r.below(100)),
        _ => format!("{}", 1960 + r.below(80)),
    };
    let date = match r.below(4) {
        0 => format!("{month}/{day}/{year}"),
        1 => format!("{month:02}/{day:02}/{year}"),
        2 => format!("{} {day}, {year}", MONTHS[r.below(MONTHS.len())]),
        _ => format!("{} {day} {year}", MONTHS[r.below(MONTHS.len())]),
    };
    if r.below(5) == 0 {
        return date;
    }
    let hour = [0, 1, 5, 9, 11, 12, 13, 23, 24][r.below(9)];
    let hour = if r.below(2) == 0 {
        format!("{hour}")
    } else {
        format!("{hour:02}")
    };
    let min = [0, 5, 30, 59, 60][r.below(5)];
    let mut time = if r.below(3) == 0 {
        format!("{hour}:{min}")
    } else {
        format!("{hour}:{min:02}")
    };
    if r.below(2) == 0 {
        time += &format!(":{:02}", [0, 7, 59, 60][r.below(4)]);
        if r.below(3) == 0 {
            time += [".5", ".123", ".1234567891"][r.below(3)];
        }
    }
    let sep = if date.contains(',') && r.below(3) == 0 {
        ", "
    } else {
        " "
    };
    format!("{date}{sep}{time}{}", SUFFIXES[r.below(SUFFIXES.len())])
}

/// One of [`TIMES`] with a few characters removed, repeated or, if they're
/// digits, changed.
fn changed_time(r: &mut Rng) -> String {
    let s = TIMES[r.below(TIMES.len())].trim_matches('"');
    let mut s: Vec<char> = s.chars().collect();
    for _ in 0..1 + r.below(3) {
        let i = r.below(s.len());
        match r.below(4) {
            0 if s.len() > 1 => {
                s.remove(i);
            }
            1 => s.insert(i, s[i]),
            _ if s[i].is_ascii_digit() => s[i] = char::from(b'0' + r.below(10) as u8),
            _ => {}
        }
    }
    s.into_iter().collect()
}

/// Casts random month-first date strings with times
/// ([`month_first_time`]), and [`TIMES`] with random changes, to timestamps, as
/// Go does.
#[test]
fn random_times() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let query = "values a::timestamp".to_string();
    let mut r = Rng(0x5eed_da7e);
    let mut input: Vec<String> = (0..superdb_testutil::scaled(2000, 10000))
        .map(|i| match i % 2 {
            0 => month_first_time(&mut r),
            _ => changed_time(&mut r),
        })
        // Go wraps these.
        .filter(|s| parse_any(s.as_bytes()) != Parsed::Overflow)
        .map(|s| format!("{{a:{}}}", quote(&s)))
        .collect();
    // go_bugs_fixed checks these.
    input.retain(|row| !(row.contains(" 12:") && row.contains('.') && row.ends_with("AM\"}")));
    report(check(&sup, &[query], &input));
}

/// Casts to timestamps, of every atom and of random values.
#[test]
fn timestamps() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let query = format!(
        "{TYPEDEFS}values {{t:a::timestamp,u:a::string::timestamp,v:cast(a,<timestamp>),w:a::timestamp::int64,x:a::timestamp::string,y:a::{{a:timestamp}}}}"
    );
    let input: Vec<String> = ATOMS
        .iter()
        .chain(EMPTIES)
        .chain(TIMES)
        .map(|a| format!("{{a:{a}}}"))
        .chain(rows(11, 400))
        .filter(|row| parses(row))
        .collect();
    report(check(&sup, &[query], &input));
}

/// Random nested values, types and names, in every query.
#[test]
fn random_values() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let queries = Arc::new(queries());
    // CAST_SEEDS=n checks n seeds instead of 2 (4 at full scale), for a
    // deeper search.
    let seeds: u64 =
        std::env::var("CAST_SEEDS").map_or(superdb_testutil::scaled(2, 4), |n| n.parse().unwrap());
    let first: u64 = std::env::var("CAST_FIRST").map_or(1, |n| n.parse().unwrap());
    let threads: Vec<_> = (first..first + seeds)
        .map(|seed| {
            let sup = sup.clone();
            let queries = queries.clone();
            std::thread::spawn(move || check(&sup, &queries, &rows(seed, 400)))
        })
        .collect();
    report(
        threads
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect(),
    );
}

/// The union types [`union_best_fit`] casts to.  `iu` is a named union
/// (`int64|string`), so a member may be a union.
const UNIONS: &[&str] = &[
    "int64|ip",
    "int8|uint8",
    "int64|string",
    "float64|string",
    "int64|float64",
    "bool|ip",
    "duration|ip",
    "net|int64",
    "uuid|int64",
    "port|myip",
    "int64|ip|null",
    "{a:int64}|string",
    "[int64]|ip",
    "iu|ip",
    // Several members that fit most numbers.
    "int32|string",
    "uint8|int16|string",
    "int8|uint8|float64|string",
    "duration|float64|bool",
    "int64|duration|bool",
    // Error members, which a cast never fits.
    "int64|ip|error({message:string,on:string})",
    "int64|error(string)",
    "ip|error(int64)",
];

/// The union types with a timestamp member that [`union_best_fit`] casts
/// to, on the same rows and on a few strings that aren't times but look a
/// little like them.
const TIME_UNIONS: &[&str] = &["timestamp|ip", "timestamp|int64", "timestamp|bool|net"];

/// The integer types, in type order.
const INTS: &[&str] = &[
    "uint8", "uint16", "uint32", "uint64", "int8", "int16", "int32", "int64",
];

/// The query Go runs to give what a cast of `a` to the union `u`, one of
/// [`UNIONS`], is expected to give (port/DIVERGENCES.md, "cast: best fit
/// in a union"): Go's cast, unless that is Go's error casting to the
/// union, in which case the value cast to the one member its cast to
/// succeeds for.  Of several, it's the first integer member for an integer,
/// or else the float member; for a float, it's the float member, or else the
/// first integer member equal to it; and if there are none, it's that error.
/// (No union here has two float members, which `union_best_fit_random` in
/// `cast/tests.rs` checks.)
fn best_fit_oracle(u: &str) -> String {
    let cast = format!("a::({u})");
    let mut members: Vec<&str> = u.split('|').collect();
    // Type order, for the integers.
    members.sort_by_key(|m| INTS.iter().position(|t| t == m));
    let floats = ["float16", "float32", "float64"];
    let kind_in = |types: &[&str]| {
        let types: Vec<String> = types.iter().map(|t| format!("<{t}>")).collect();
        format!("typeof(under(a)) in [{}]", types.join(","))
    };
    // Whether Go's cast to a member succeeds.  Go converts NaN and floats
    // just out of the range of a 64-bit type with the platform's conversion
    // ("cast: out-of-range numbers are errors"), which isn't a fit.
    let fit = |m: &str| {
        let end = match m {
            "duration" | "timestamp" => "9223372036854775808.",
            "uint64" => "18446744073709551616.",
            m if INTS.contains(&m) => "9223372036854775808.",
            _ => return format!("not has_error(a::{m})"),
        };
        format!(
            "(case when {} then under(a) < {end} and not has_error(a::{m}) \
             else not has_error(a::{m}) end)",
            kind_in(&floats)
        )
    };
    let fits: Vec<String> = members
        .iter()
        .map(|m| format!("(case when {} then 1 else 0 end)", fit(m)))
        .collect();
    let picks: Vec<String> = members
        .iter()
        .map(|m| format!("when {} then (a::{m})::({u})", fit(m)))
        .collect();
    let first = |own: &[&str]| -> String {
        members
            .iter()
            .filter(|m| own.contains(m))
            .map(|m| format!("when {} then (a::{m})::({u}) ", fit(m)))
            .collect()
    };
    let equal_ints: String = members
        .iter()
        .filter(|m| INTS.contains(m))
        .map(|m| {
            let fit = fit(m);
            format!("when {fit} and (a::{m})::float64 == under(a)::float64 then (a::{m})::({u}) ")
        })
        .collect();
    let pick = |firsts: String| match firsts.as_str() {
        "" => cast.clone(),
        _ => format!("(case {firsts}else {cast} end)"),
    };
    let several = format!(
        "case when {} then {} when {} then {} else {cast} end",
        kind_in(INTS),
        pick(first(INTS) + &first(&floats)),
        kind_in(&floats),
        pick(first(&floats) + &equal_ints),
    );
    format!(
        "case when is_error(a) then {cast} \
         when is_error({cast}) and under({cast}).message like 'cannot cast to %|%' \
         then (case when {} == 1 then (case {} end) else ({several}) end) else {cast} end",
        fits.join(" + "),
        picks.join(" ")
    )
}

/// Casts to union types, where Rust picks the member a value fits and Go
/// has an error, checked against Go's casts to each member, on atoms and
/// random values of mixed types in several batches.
#[test]
fn union_best_fit() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let typedefs = "type iu=int64|string ";
    let fields = |unions: &[&str], f: &dyn Fn(&str) -> String| {
        let fields: Vec<String> = unions
            .iter()
            .enumerate()
            .map(|(i, u)| format!("u{i}:{}", f(u)))
            .collect();
        format!("{TYPEDEFS}{typedefs}values {{{}}}", fields.join(","))
    };
    let pair = |unions: &[&str]| {
        (
            fields(unions, &|u| format!("a::({u})")),
            fields(unions, &best_fit_oracle),
        )
    };
    let mut input: Vec<String> = ATOMS
        .iter()
        .chain(EMPTIES)
        .map(|a| format!("{{a:{a},b:<int64>,n:\"myint\"}}"))
        .filter(|row| parses(row))
        .collect();
    input.extend(rows(7, 400));
    let mut failures = check_pairs(&sup, &[pair(UNIONS)], &input);
    for (i, s) in ["word1", "a1", "x1y", "10 apples"].iter().enumerate() {
        input.insert(i * 50, format!("{{a:{}}}", quote(s)));
    }
    failures.extend(check_pairs(&sup, &[pair(TIME_UNIONS)], &input));
    report(failures);
}

/// Casts to ref types, alone and inside records, arrays and unions.
#[test]
fn ref_casts() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let r = "ref(01a28436-7d1d-74f9-bc57-a9bad9142fbd,int64)";
    let queries: Vec<String> = [
        "values {v:a::R}",
        "values {v:[a,a]::[R]}",
        "values {v:{r:a}::{r:R}}",
        "values {v:{r:a}::{r:R}, t:typeof({r:a}::{r:R})}",
        "values {v:a::(R|null)}",
        "values {v:a::(R|string)}",
        "values {v:[a]::[R|null]}",
        "values {v:[a]::[R|string]}",
        "values {v:{r:a}::{r:R|null}}",
        "values {v:cast(a, <R|string>)}",
        "values {v:cast(a, <[R]>)}",
        "values {v:null::R}",
        "values {v:null::[R]}",
        "values {v:a::R::int64}",
        "values {v:typeof(a::R)}",
        "values {v:typeof([a]::[R|null])}",
    ]
    .iter()
    .map(|q| q.replace('R', r))
    .collect();
    let input: Vec<String> = ["1", "-7", "\"5\"", "\"x\"", "null", "1.5", "[1]"]
        .iter()
        .map(|a| format!("{{a:{a}}}"))
        .collect();
    report(check(&sup, &queries, &input));
}

/// The Go bugs this port fixes that the tests above leave out or can't
/// tell from the platform's conversions: each query, its input and
/// [`expected_difference`] lines each Rust cast error up with one of Go's
/// saturated values and accepts nothing else.
#[test]
fn expected_differences() {
    let e = |on: &str| format!("error({{message:\\\"cannot cast to int64\\\",on:{on}}})");
    let err = |on: &str| format!("error({{message:\"cannot cast to int64\",on:{on}}})");
    let ok = [
        // An error where Go saturates, alone and in containers.
        (
            format!("a:{}", err("1e30")),
            "a:9223372036854775807".to_string(),
        ),
        (
            format!("a:[{},0,{}]", err("1e30"), err("NaN")),
            "a:[9223372036854775807,0,0]".to_string(),
        ),
        (
            format!("a:\"[{},1]\"", e("-1e30")),
            "a:\"[-9223372036854775808,1]\"".to_string(),
        ),
        (
            format!("a?:{}", err("1e30")),
            "a:9223372036854775807".to_string(),
        ),
        // An error where Go has the same error.
        (
            format!("a:[{},{}]", err("NaN"), err("\"x\"")),
            format!("a:[-9223372036854775808,{}]", err("\"x\"")),
        ),
        // A set in a string, in another order.
        (
            format!("a:\"set[{},{}]\"", e("\\\"x\\\""), e("NaN")),
            format!("a:\"set[-9223372036854775808,{}]\"", e("\\\"x\\\"")),
        ),
        // Go's set has one value for two errors.
        (
            format!("a:set[1,{},{}]", err("1e30"), err("2e30")),
            "a:set[1,9223372036854775807]".to_string(),
        ),
    ];
    for (got, want) in ok {
        assert!(expected_difference(&want, &got), "{got} vs {want}");
    }
    let bad = [
        // Rust's 0 where Go has an error.
        (
            format!("a:[{},0]", err("1e30")),
            format!("a:[9223372036854775807,{}]", err("NaN")),
        ),
        // Swapped limits.
        (
            format!(
                "a:[{},-9223372036854775808,9223372036854775807]",
                err("1e30")
            ),
            "a:[0,9223372036854775807,-9223372036854775808]".to_string(),
        ),
        // A saturated value of Go's where Rust has no error.
        (format!("a:[{},1]", err("1e30")), "a:[0,0]".to_string()),
        // An error of Rust's where Go has a value that isn't saturated.
        (format!("a:[{}]", err("1e30")), "a:[1]".to_string()),
        (
            format!("a:set[1,{}]", err("1e30")),
            "a:set[2,9223372036854775807]".to_string(),
        ),
    ];
    for (got, want) in bad {
        assert!(!expected_difference(&want, &got), "{got} vs {want}");
    }
    // "cast: best fit in a union": a value where Go has an error casting
    // to a union, alone, in a container and in a string.
    let uerr = |on: &str| format!("error({{message:\"cannot cast to int64|ip\",on:{on}}})");
    let ok = [
        (
            "u:5::(int64|ip)".to_string(),
            format!("u:{}", uerr("\"5\"")),
        ),
        (
            "u:[5,1.2.3.4]::[int64|ip]".to_string(),
            format!("u:[{},{}]", uerr("\"5\""), uerr("\"1.2.3.4\"")),
        ),
        (
            format!(
                "u:[5,{}]::[int64|ip|error({{message:string,on:string}})]",
                uerr("\"x\"")
            ),
            format!("u:[{},{}]", uerr("\"5\""), uerr("\"x\"")),
        ),
        (
            "u:\"[5]::[int64|ip]\"".to_string(),
            format!("u:\"[{}]\"", uerr("\"5\"").replace('"', "\\\"")),
        ),
    ];
    for (got, want) in ok {
        assert!(expected_difference(&want, &got), "{got} vs {want}");
    }
    let bad = [
        // An error of another kind, or a cast error to a type that isn't
        // a union.
        ("u:5".to_string(), format!("u:{}", err("\"5\""))),
        ("u:error(\"x\")".to_string(), format!("u:{}", uerr("\"5\""))),
        // A different value elsewhere.
        ("u:[5,6]".to_string(), format!("u:[{},7]", uerr("\"5\""))),
        // Rust's error where Go has a value.
        (format!("u:{}", uerr("\"5\"")), "u:5".to_string()),
    ];
    for (got, want) in bad {
        assert!(!expected_difference(&want, &got), "{got} vs {want}");
    }
}

/// Rust's output, which differs from Go's (see port/DIVERGENCES.md).
#[test]
fn go_bugs_fixed() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let err = |t: &str, on: &str| format!("error({{message:\"cannot cast to {t}\",on:{on}}})");
    let cases = [
        // "cast: out-of-range numbers are errors": Go wraps dates
        // outside the range of a timestamp and converts NaN and floats
        // out of range with the platform's conversion.
        (
            "values a::timestamp",
            "{a:\"0001-01-01\"}\n{a:\"9999-12-31\"}",
            vec![err("timestamp", "\"0001-01-01\""), err("timestamp", "\"9999-12-31\"")],
        ),
        (
            "values a::int64, a::uint64, a::duration",
            "{a:NaN}",
            vec![err("int64", "NaN"), err("uint64", "NaN"), err("duration", "NaN")],
        ),
        // "cast: a type name may not be empty".
        (
            "values cast(a, \"\")",
            "{a:1}",
            vec!["error(\"empty type name\")".to_string()],
        ),
        // "cast: a net keeps the address bits outside its prefix".
        (
            "values a::net, a::net::string, a::net == 10.0.0.0/8",
            "{a:\"10.1.2.3/8\"}",
            vec!["10.0.0.0/8".to_string(), "\"10.0.0.0/8\"".to_string(), "true".to_string()],
        ),
        // "upcast: a view of named values to an option type recurses
        // forever".
        (
            "values upcast(a,b)",
            "{a:\"a\"::mystr,b:<enum(x)>}\n{a:\"a\"::mystr,b:<option(int64)>}\n{a:\"a\"::mystr,b:<option(mystr)>}",
            vec![
                "error({message:\"upcast: value not a subtype of enum(x)\",on:\"a\"::mystr})".to_string(),
                "error({message:\"upcast: value not a subtype of option(int64)\",on:\"a\"::mystr})".to_string(),
                "some(\"a\"::mystr)".to_string(),
            ],
        ),
        // "functions: wrong results": an error inside an option.
        (
            "values downcast(this, <{a?:float64}>)",
            "{a?:\"x\"}",
            vec!["error({message:\"downcast: type mismatch to float64\",on:\"x\"})".to_string()],
        ),
        // The same entry: with a union in the option, Go panics ("invalid
        // union tag").
        (
            "values downcast(this,<{a?:int64|bytes}>)",
            "{a?:\"z\"}",
            vec!["error({message:\"downcast: invalid subtype int64|bytes\",on:\"z\"})".to_string()],
        ),
        // "cast: 12 AM with fractional seconds is noon".
        (
            "values a::timestamp",
            "{a:\"5/8/2009 12:30:07.5 AM\"}\n{a:\"May 8, 2009 12:30:07.123AM\"}",
            vec![
                "2009-05-08T00:30:07.5Z".to_string(),
                "2009-05-08T00:30:07.123Z".to_string(),
            ],
        ),
        // "cast: best fit in a union".
        (
            "values a::(int64|ip)",
            "{a:\"5\"}\n{a:\"192.168.1.1\"}\n{a:\"x\"}\n{a:5}",
            vec![
                "5::(int64|ip)".to_string(),
                "192.168.1.1::(int64|ip)".to_string(),
                err("int64|ip", "\"x\""),
                "5::(int64|ip)".to_string(),
            ],
        ),
        (
            "values a::(int8|uint8), a::(ip|string), a::(bool|ip)",
            "{a:200}",
            vec![
                "200::uint8::(uint8|int8)".to_string(),
                "\"200\"::(string|ip)".to_string(),
                "true::(bool|ip)".to_string(),
            ],
        ),
        (
            "values a::(int32|string), a::(int8|uint8)",
            "{a:1}\n{a:true}",
            vec![
                "1::int32::(int32|string)".to_string(),
                "1::uint8::(uint8|int8)".to_string(),
                err("int32|string", "true"),
                err("uint8|int8", "true"),
            ],
        ),
        (
            "values a::(int64|float64)",
            "{a:\"5\"}\n{a:\"5.5\"}",
            vec![
                err("int64|float64", "\"5\""),
                "5.5::(int64|float64)".to_string(),
            ],
        ),
        // "upcast: a union in an array to an array of a super type panics".
        (
            "values upcast(this,<[super(all)]>)",
            "[\"a\"::(int64|string)]",
            vec!["[\"a\"]".to_string()],
        ),
        // The same entry: a result per element, which panics in a batch
        // with another result.
        (
            "values {d:downcast(a,b),t:typeof(downcast(a,b))}",
            "{a:[1.5::(float64|string),[1,\"a\"]],b:<[[int64]]>}\n{a:[[1],[2]],b:<[string]>}",
            vec![
                "{d:error({message:\"downcast: type mismatch to [int64]\",on:1.5}),t:<error({message:string,on:float64})>}".to_string(),
                "{d:error({message:\"downcast: type mismatch to string\",on:[1]}),t:<error({message:string,on:[int64]})>}".to_string(),
            ],
        ),
    ];
    for (query, input, want) in cases {
        let input = &format!("type mystr=string\n{input}");
        let go = run_go(&sup, &["-s", "-c", query, "-"], input);
        assert!(
            go.as_ref()
                .map_or(true, |out| out.lines().collect::<Vec<_>>() != want),
            "Go now gives Rust's output for {query}; check port/DIVERGENCES.md"
        );
        let main = compile(&sup, query).unwrap();
        let got: Vec<String> = run(&main, input)
            .unwrap()
            .into_iter()
            .filter(|l| !l.starts_with("type "))
            .collect();
        assert_eq!(got, want, "{query}");
    }
}

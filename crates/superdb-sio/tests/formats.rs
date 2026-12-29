//! The Zeek, CSV, TSV, line and SUP readers and writers, and format
//! detection, against Go's.
//!
//! Writers: random values of every type (as SUP text) are written by Go
//! (`super -i sup -f <format>`) and by `anyio::new_writer`, and the output
//! (or the error) must match byte for byte.
//!
//! Readers: Go's output of each format is read back by Go (`super -i
//! <format> -f bsup -rows`) and by `anyio::new_reader`, and so are
//! malformed inputs (truncations and byte mutations of that output, and
//! hand-written cases: bad escapes, ragged CSV rows, bad Zeek headers).
//! The values (as the Debug text of `superdb::Value`s, defused) or the
//! error must match.
//!
//! Detection: every ztest input in `ztests/` and every input above is
//! read with format detection by both, which must agree.
//!
//! It runs `$SUPER` (the pinned Go `super`) on the workspace's
//! `ztests/`.  Without `SUPER` it reports that it skipped and
//! passes.  A mismatch that's a known divergence (port/DIVERGENCES.md) is
//! counted by category and doesn't fail the test; any other mismatch
//! does.
//!
//! With SUPER_TEST_SCALE=quick, there are fewer random values to write (see
//! `writer_cases`), and detection reads about a fifth of the ztest inputs, at
//! least one from each directory.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use superdb::{Context, Value};
use superdb_sio::anyio::{self, Input, ReaderOpts, WriterOpts};

macro_rules! report {
    ($($arg:tt)*) => {
        { let _ = writeln!(std::io::stderr(), $($arg)*); }
    };
}

const THREADS: usize = 8;

struct Env {
    sup: PathBuf,
    src: PathBuf,
}

fn env(test: &str) -> Option<Env> {
    let Some(sup) = std::env::var_os("SUPER") else {
        report!("SKIPPED formats::{test}: SUPER is not set");
        return None;
    };
    let src = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../ztests"));
    assert!(
        src.join("runtime/ztests").is_dir(),
        "{} doesn't hold the ztests",
        src.display()
    );
    Some(Env {
        sup: sup.into(),
        src,
    })
}

/// The result of running Go: its output and, if it failed, its error.
struct GoOutput {
    stdout: Vec<u8>,
    err: Option<String>,
}

fn run_go(sup: &Path, args: &[&str], stdin: &[u8]) -> GoOutput {
    let mut child = Command::new(sup)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("running $SUPER");
    let mut w = child.stdin.take().unwrap();
    let input = stdin.to_vec();
    let feeder = std::thread::spawn(move || {
        let _ = w.write_all(&input);
    });
    let out = child.wait_with_output().unwrap();
    feeder.join().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    GoOutput {
        stdout: out.stdout,
        err: (!out.status.success()).then(|| stderr.trim_end_matches('\n').to_string()),
    }
}

/// Runs `f` on each item on `THREADS` threads.
fn parallel<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let results = Mutex::new((0..items.len()).map(|_| None).collect::<Vec<Option<R>>>());
    let next = Mutex::new(0);
    std::thread::scope(|s| {
        for _ in 0..THREADS {
            std::thread::Builder::new()
                .stack_size(64 << 20)
                .spawn_scoped(s, || {
                    loop {
                        let i = {
                            let mut next = next.lock().unwrap();
                            *next += 1;
                            *next - 1
                        };
                        let Some(item) = items.get(i) else { break };
                        let r = f(item);
                        results.lock().unwrap()[i] = Some(r);
                    }
                })
                .unwrap();
        }
    });
    results
        .into_inner()
        .unwrap()
        .into_iter()
        .map(Option::unwrap)
        .collect()
}

/// A small deterministic PRNG (xorshift64*), so failures reproduce.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    fn chance(&mut self, pct: usize) -> bool {
        self.below(100) < pct
    }
}

/// Characters strings are made of, chosen to exercise each format's
/// escaping.
const CHARS: &[&str] = &[
    "a", "b", "z", "0", " ", "\t", ",", "\\", "\"", "-", "'", ";", "#", "\n", "\r", "é", "😁",
    "\u{1}", "\u{7f}", "\u{85}", "\u{a0}", "\u{ad}", "\u{200b}", "\u{2028}", "\u{fffd}", "x", "(",
    ")", "[", "]", "|", ":", "{", "}",
];

/// A SUP string literal.
fn sup_string(s: &str) -> String {
    superdb::sup::quoted_string(s)
}

fn random_string(rng: &mut Rng) -> String {
    match rng.below(12) {
        0 => String::new(),
        1 => "-".into(),
        2 => "(empty)".into(),
        3 => "true".into(),
        4 => "1.5".into(),
        _ => (0..rng.below(8) + 1).map(|_| *rng.pick(CHARS)).collect(),
    }
}

/// The primitive types (and their SUP literals) the generator makes.
fn random_primitive(rng: &mut Rng, zeek_only: bool) -> (String, String) {
    let n = if zeek_only { 16 } else { 22 };
    let (typ, lit): (&str, String) = match rng.below(n) {
        0 => (
            "int64",
            rng.pick(&[
                "0",
                "-1",
                "1",
                "9223372036854775807",
                "-9223372036854775808",
                "42",
            ])
            .to_string(),
        ),
        1 => (
            "uint64",
            format!(
                "{}::uint64",
                rng.pick(&["0", "1", "18446744073709551615", "77"])
            ),
        ),
        2 => ("int8", format!("{}::int8", rng.pick(&["-128", "127", "0"]))),
        3 => (
            "uint16",
            format!("{}::uint16", rng.pick(&["0", "65535", "80"])),
        ),
        4 => (
            "int32",
            format!("{}::int32", rng.pick(&["-5", "2147483647"])),
        ),
        5 => (
            "float64",
            rng.pick(&[
                "1.5",
                "0.",
                "-0.",
                "1e+100",
                "1e-07",
                "NaN",
                "+Inf",
                "-Inf",
                "0.1",
                "123456789.123",
                "-2.5e-300",
            ])
            .to_string(),
        ),
        6 => (
            "float32",
            format!("{}::float32", rng.pick(&["1.5", "0.1", "3.4e+38", "-0."])),
        ),
        7 => ("bool", rng.pick(&["true", "false"]).to_string()),
        8 | 9 => ("string", sup_string(&random_string(rng))),
        10 => (
            "ip",
            rng.pick(&[
                "10.0.0.1",
                "::1",
                "fe80::1",
                "::ffff:1.2.3.4",
                "0.0.0.0",
                "2001:db8::68",
            ])
            .to_string(),
        ),
        11 => (
            "net",
            rng.pick(&["10.0.0.0/8", "0.0.0.0/0", "2001:db8::/32", "1.2.3.4/32"])
                .to_string(),
        ),
        12 => (
            "duration",
            rng.pick(&[
                "1s",
                "0s",
                "-1ns",
                "1.5ms",
                "106751d23h47m16.854775807s",
                "1h2m3.000004s",
            ])
            .to_string(),
        ),
        13 => (
            "time",
            rng.pick(&[
                "2020-01-01T00:00:00Z",
                "2015-03-05T14:25:14.419939Z",
                "2015-03-05T14:25:14.4199391Z",
                "1924-10-29T09:34:45.580061Z",
                "1970-01-01T00:00:00.000000001Z",
                "1969-12-31T23:59:59.999999999Z",
            ])
            .to_string(),
        ),
        14 => (
            "port",
            format!("{}::port=uint16", rng.pick(&["80", "0", "65535"])),
        ),
        15 => (
            "zenum",
            format!("{}::zenum=string", sup_string(&random_string(rng))),
        ),
        16 => (
            "bytes",
            rng.pick(&["0x", "0x0102ff", "0x68656c6c6f"]).to_string(),
        ),
        17 => (
            "type",
            rng.pick(&["<int64>", "<{a:string}>", "<[ip]>"]).to_string(),
        ),
        18 => ("null", "null".to_string()),
        19 => ("uuid", "8b8b8b8b-1111-2222-3333-444455556666".to_string()),
        20 => ("float16", "1.5::float16".to_string()),
        _ => ("error", "error(\"x\")".to_string()),
    };
    (typ.to_string(), lit)
}

/// A random SUP value: a primitive, a nullable one, a container of them,
/// or (if `depth` allows) a record.
fn random_value(rng: &mut Rng, zeek_only: bool, depth: usize) -> String {
    let (typ, lit) = random_primitive(rng, zeek_only);
    let named = typ == "port" || typ == "zenum";
    let typ = match typ.as_str() {
        "port" => "port".to_string(),
        "zenum" => "zenum".to_string(),
        "time" => "time".to_string(),
        t => t.to_string(),
    };
    match rng.below(if depth > 0 { 9 } else { 7 }) {
        0 if typ != "null" => format!("null::({typ}|null)"),
        1 if typ != "null" && !named => format!("{lit}::({typ}|null)"),
        2 => {
            let elems: Vec<String> = (0..rng.below(4))
                .map(|_| {
                    if rng.chance(15) {
                        format!("null::({typ}|null)")
                    } else {
                        random_primitive_of(rng, &typ, zeek_only).unwrap_or(lit.clone())
                    }
                })
                .collect();
            if elems.is_empty() {
                format!("[]::[{typ}]")
            } else {
                format!("[{}]", elems.join(","))
            }
        }
        3 => {
            let elems: Vec<String> = (0..rng.below(4))
                .map(|_| random_primitive_of(rng, &typ, zeek_only).unwrap_or(lit.clone()))
                .collect();
            if elems.is_empty() {
                format!("|[]|::|[{typ}]|")
            } else {
                format!("|[{}]|", elems.join(","))
            }
        }
        7 | 8 => random_record(rng, zeek_only, depth - 1),
        _ => lit,
    }
}

/// Another literal of primitive type `typ`, if the generator has one.
fn random_primitive_of(rng: &mut Rng, typ: &str, zeek_only: bool) -> Option<String> {
    for _ in 0..50 {
        let (t, lit) = random_primitive(rng, zeek_only);
        if t == typ {
            return Some(lit);
        }
    }
    None
}

const NAMES: &[&str] = &["a", "b", "c", "id", "x.y", "_path", "ts", "e"];

fn random_record(rng: &mut Rng, zeek_only: bool, depth: usize) -> String {
    let mut names: Vec<&str> = Vec::new();
    for _ in 0..rng.below(4) + 1 {
        let n = *rng.pick(NAMES);
        if !names.contains(&n) {
            names.push(n);
        }
    }
    let fields: Vec<String> = names
        .iter()
        .map(|n| {
            let v = if *n == "_path" && rng.chance(80) {
                sup_string(rng.pick(&["conn", "dns", "", "a b", "x\ty"]))
            } else {
                random_value(rng, zeek_only, depth)
            };
            format!("{}:{v}", superdb::sup::quoted_name(n))
        })
        .collect();
    format!("{{{}}}", fields.join(","))
}

/// The writer test cases: SUP text of a few values each, 300 random ones
/// (1,500 with SUPER_TEST_SCALE=full, 100 with quick) and a few hand-written ones.
fn writer_cases() -> Vec<(String, String)> {
    let mut rng = Rng(0x5eed_1234_abcd_0001);
    let mut out = Vec::new();
    for i in 0..superdb_testutil::scaled3(100, 300, 1500) {
        let zeek_only = i % 3 != 0;
        let n = rng.below(4) + 1;
        let mut text = String::new();
        let mut prev = String::new();
        for _ in 0..n {
            // Repeat the record type sometimes, so headers aren't always
            // rewritten.
            let rec = if !prev.is_empty() && rng.chance(30) {
                prev.clone()
            } else {
                random_record(&mut rng, zeek_only, 2)
            };
            text.push_str(&rec);
            text.push('\n');
            prev = rec;
        }
        if i % 50 == 0 {
            // Values that aren't records.
            text.push_str(&random_value(&mut rng, false, 1));
            text.push('\n');
        }
        out.push((format!("gen#{i}"), text));
    }
    // Flattening that gives two columns the same name.
    for (i, text) in [
        "{\"a.b\":1,a:{b:2}}\n",
        "{a:{b:2},\"a.b\":1}\n",
        "{x:1}\n{\"a.b\":1,a:{b:2}}\n",
    ]
    .into_iter()
    .enumerate()
    {
        out.push((format!("dup#{i}"), text.to_string()));
    }
    out
}

/// Reads SUP `text` into values in `sctx`.
fn read_sup(sctx: &Context, text: &str) -> Result<Vec<Value>, String> {
    let mut r = superdb::sup::Reader::new(sctx, text.as_bytes());
    let mut out = Vec::new();
    loop {
        match r.read() {
            Ok(Some(v)) => out.push(v),
            Ok(None) => return Ok(out),
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// Writes `vals` with Rust's writer for `opts`: the output and error.
fn rust_write(sctx: &Context, vals: &[Value], opts: &WriterOpts) -> (Vec<u8>, Option<String>) {
    let mut out = Vec::new();
    let mut err = None;
    {
        let mut w = anyio::new_writer(sctx, &mut out, opts).unwrap();
        for v in vals {
            if let Err(e) = w.write(v) {
                err = Some(e.to_string());
                break;
            }
        }
        if let Err(e) = w.close() {
            err.get_or_insert(e.to_string());
        }
    }
    (out, err)
}

fn writer_opts(format: &str) -> WriterOpts {
    let mut opts = WriterOpts {
        format: format.into(),
        ..WriterOpts::default()
    };
    opts.sup.pretty = 0;
    opts.json.pretty = 0;
    opts
}

/// Returns `s` with each float -0 written as Go writes it: `-0.` as `0.`
/// in SUP, and a CSV, TSV or Zeek field of `-0` as `0`.
fn drop_negative_zero(s: &str) -> String {
    let s = s.replace("-0.", "0.");
    let mut out = String::new();
    for (i, line) in s.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let fields: Vec<&str> = line
            .split([',', '\t'])
            .map(|f| if f == "-0" { "0" } else { f })
            .collect();
        // Rejoin with the separators of the original line.
        let mut seps = line.chars().filter(|c| *c == ',' || *c == '\t');
        for (j, f) in fields.iter().enumerate() {
            if j > 0 {
                out.push(seps.next().unwrap());
            }
            out.push_str(f);
        }
    }
    out
}

/// Returns `s` with the decorator dropped from each CSV or TSV field that is
/// an empty array, set or map, as Go's `sup.FormatValue` drops it at the top
/// level (port/DIVERGENCES.md, "an empty container at the top level loses
/// its type").
fn drop_empty_decorators(s: &str) -> String {
    let mut out = String::new();
    for (i, line) in s.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let mut start = 0;
        for (j, c) in line.char_indices().chain([(line.len(), '\n')]) {
            if c == ',' || c == '\t' || c == '\n' {
                let f = &line[start..j];
                let f = ["[]::", "set[]::", "|{}|::", "map{}::"]
                    .iter()
                    .find(|p| f.starts_with(**p))
                    .map_or(f, |p| &p[..p.len() - 2]);
                out.push_str(f);
                if c != '\n' {
                    out.push(c);
                }
                start = j + 1;
            }
        }
    }
    out
}

/// Classifies a writer mismatch that's a known divergence, checking
/// that the outputs differ as the divergence says they do.
fn known_write_mismatch(
    format: &str,
    text: &str,
    go: &GoOutput,
    rust: &[u8],
    rust_err: Option<&str>,
) -> Option<&'static str> {
    let goerr = go.err.as_deref().unwrap_or("");
    if go.err.is_none() && rust_err.is_none() {
        let rust = String::from_utf8_lossy(rust);
        let go = String::from_utf8_lossy(&go.stdout);
        let csv = matches!(format, "csv" | "tsv");
        if text.contains("-0") && go == drop_negative_zero(&rust) {
            return Some("Go formats -0.0 as 0 (SUP formats -0.0 as `0.`)");
        }
        if csv && go == drop_empty_decorators(&rust) {
            return Some("Go drops the type of a top-level empty container");
        }
        if csv && text.contains("-0") && go == drop_empty_decorators(&drop_negative_zero(&rust)) {
            return Some("Go formats -0.0 as 0 and drops empty containers' types");
        }
        if format == "zeek" && go == go_zeek_escapes(&rust) {
            return Some("Go escapes code points, not UTF-8 bytes (zeek writer)");
        }
        return None;
    }
    let rust_err = rust_err.unwrap_or("");
    if matches!(format, "csv" | "tsv" | "zeek")
        && rust_err.starts_with("duplicate field: ")
        && goerr.starts_with(&format!("panic: {rust_err}\n"))
    {
        return Some("Go panics on a duplicate flattened field");
    }
    let cannot = ": type cannot be represented in zeek format";
    if format == "zeek"
        && goerr.starts_with("type &{")
        && goerr.ends_with(cannot)
        && rust_err.starts_with("type ")
        && rust_err.ends_with(cannot)
    {
        return Some("Go formats a type as its Go struct (zeek writer)");
    }
    None
}

/// Rewrites the Zeek output `s` with each character Rust escapes as the
/// `\xhh` of its UTF-8 bytes escaped as Go's zeek writer escapes it, as
/// the hex digits of its code point in pairs.
fn go_zeek_escapes(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |i: usize| -> Option<u8> {
        let h = b.get(i..i + 4)?;
        if &h[..2] != b"\\x" {
            return None;
        }
        u8::from_str_radix(std::str::from_utf8(&h[2..]).ok()?, 16).ok()
    };
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && b.get(i + 1) == Some(&b'\\') {
            out.push_str("\\\\");
            i += 2;
            continue;
        }
        if let Some(lead) = hex(i)
            && lead >= 0xc0
        {
            let n = lead.leading_ones() as usize;
            let bytes: Option<Vec<u8>> = (0..n).map(|k| hex(i + 4 * k)).collect();
            if let Some(c) = bytes
                .and_then(|v| String::from_utf8(v).ok())
                .and_then(|s| s.chars().next())
            {
                let mut code = format!("{:x}", c as u32);
                if code.len() % 2 == 1 {
                    code.insert(0, '0');
                }
                for k in (0..code.len()).step_by(2) {
                    out.push_str("\\x");
                    out.push_str(&code[k..k + 2]);
                }
                i += 4 * n;
                continue;
            }
        }
        let c = s[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

#[derive(Default)]
struct Tally {
    ok: usize,
    known: BTreeMap<&'static str, usize>,
    failures: Vec<String>,
}

impl Tally {
    fn add(&mut self, r: Result<(), (Option<&'static str>, String)>) {
        match r {
            Ok(()) => self.ok += 1,
            Err((Some(k), _)) => *self.known.entry(k).or_default() += 1,
            Err((None, msg)) => self.failures.push(msg),
        }
    }

    fn finish(self, what: &str) {
        report!("formats::{what}: {} match", self.ok);
        for (k, n) in &self.known {
            report!("  known divergence ({n}): {k}");
        }
        let limit = std::env::var("FORMATS_SHOW")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(20);
        for f in self.failures.iter().take(limit) {
            report!("MISMATCH {f}");
        }
        assert!(
            self.failures.is_empty(),
            "{}: {} unexplained mismatches",
            what,
            self.failures.len()
        );
    }
}

const WRITE_FORMATS: &[&str] = &["zeek", "csv", "tsv", "line", "sup", "json"];

#[test]
fn writers_match_go() {
    let Some(env) = env("writers_match_go") else {
        return;
    };
    let cases = writer_cases();
    let mut items = Vec::new();
    for (name, text) in &cases {
        for f in WRITE_FORMATS {
            items.push((name.clone(), text.clone(), *f));
        }
    }
    let results = parallel(&items, |(name, text, format)| {
        let go = run_go(
            &env.sup,
            &["-i", "sup", "-f", format, "-pretty", "0", "-"],
            text.as_bytes(),
        );
        if go
            .err
            .as_deref()
            .is_some_and(|e| e.starts_with("stdio:stdin:"))
        {
            // The generator made SUP that Go doesn't read: skip it.
            return Ok(());
        }
        let sctx = Context::new();
        let vals = match read_sup(&sctx, text) {
            Ok(vals) => vals,
            Err(e) => {
                return Err((
                    None,
                    format!("{name} -f {format}: superdb can't read SUP Go reads: {e}\n{text}"),
                ));
            }
        };
        let (out, err) = rust_write(&sctx, &vals, &writer_opts(format));
        let same = match (&go.err, &err) {
            (None, None) => go.stdout == out,
            (Some(g), Some(r)) => g == r,
            _ => false,
        };
        if same {
            return Ok(());
        }
        let known = known_write_mismatch(format, text, &go, &out, err.as_deref());
        Err((
            known,
            format!(
                "{name} -f {format}\ninput:\n{text}go err: {:?}\nrust err: {err:?}\ngo:\n{}\nrust:\n{}",
                go.err,
                String::from_utf8_lossy(&go.stdout),
                String::from_utf8_lossy(&out)
            ),
        ))
    });
    let mut tally = Tally::default();
    results.into_iter().for_each(|r| tally.add(r));
    tally.finish("writers_match_go");
}

/// A reader test case: a name, the format to read it as, and its bytes.
#[derive(Clone)]
struct ReadCase {
    name: String,
    format: String,
    flags: Vec<String>,
    data: Vec<u8>,
}

/// Hand-written malformed and edge-case inputs.
fn handwritten_cases() -> Vec<ReadCase> {
    let zeek_hdr = "#separator \\x09\n#set_separator\t,\n#empty_field\t(empty)\n#unset_field\t-\n";
    let mut out = Vec::new();
    let mut add = |format: &str, name: &str, data: String| {
        out.push(ReadCase {
            name: format!("hand:{name}"),
            format: format.into(),
            flags: Vec::new(),
            data: data.into_bytes(),
        });
    };
    let z = |rest: &str| format!("{zeek_hdr}{rest}");
    add("zeek", "no header", "1\t2\n".into());
    add("zeek", "fields only", z("#fields\ta\tb\n1\t2\n"));
    add("zeek", "types only", z("#types\tint\tint\n1\t2\n"));
    add("zeek", "mismatched", z("#fields\ta\tb\n#types\tint\n1\n"));
    add(
        "zeek",
        "unknown type",
        z("#fields\ta\n#types\ttable[int]\n1\n"),
    );
    add("zeek", "bad set", z("#fields\ta\n#types\tset[foo]\n1\n"));
    add("zeek", "too many", z("#fields\ta\n#types\tint\n1\t2\n"));
    add("zeek", "too few", z("#fields\ta\tb\n#types\tint\tint\n1\n"));
    add("zeek", "bad int", z("#fields\ta\n#types\tint\nx\n"));
    add(
        "zeek",
        "int overflow",
        z("#fields\ta\n#types\tint\n9223372036854775808\n"),
    );
    add("zeek", "bad count", z("#fields\ta\n#types\tcount\n-1\n"));
    add("zeek", "bad port", z("#fields\ta\n#types\tport\n65536\n"));
    add("zeek", "bad bool", z("#fields\ta\n#types\tbool\nyes\n"));
    add(
        "zeek",
        "bad double",
        z("#fields\ta\n#types\tdouble\n1.2.3\n"),
    );
    add("zeek", "bad time", z("#fields\ta\n#types\ttime\n12:00\n"));
    add(
        "zeek",
        "sci time",
        z("#fields\ta\tb\n#types\ttime\tinterval\n1e9\t-1.5e-3\n"),
    );
    add("zeek", "bad addr", z("#fields\ta\n#types\taddr\n1.2.3\n"));
    add(
        "zeek",
        "bad addr2",
        z("#fields\ta\n#types\taddr\n1::2::3\n"),
    );
    add(
        "zeek",
        "bad subnet",
        z("#fields\ta\n#types\tsubnet\n10.0.0.0/33\n"),
    );
    add(
        "zeek",
        "bad subnet2",
        z("#fields\ta\n#types\tsubnet\n10.0.0.0\n"),
    );
    add(
        "zeek",
        "bad escapes",
        z("#fields\ta\n#types\tstring\na\\x4\\q\\x\\\\b\n"),
    );
    add(
        "zeek",
        "invalid utf8",
        "#fields\ta\n#types\tstring\na\u{fffd}b\\xffc\n".into(),
    );
    add("zeek", "bad empty_field", z("#empty_field\tnone\n"));
    add("zeek", "bad unset_field", z("#unset_field\tnil\n"));
    add("zeek", "bad separator", "#separator\n".into());
    add("zeek", "bad close", z("#close\ta\tb\n"));
    add(
        "zeek",
        "dup fields",
        z("#fields\ta\ta\n#types\tint\tint\n1\t2\n"),
    );
    add(
        "zeek",
        "nested",
        z("#fields\ta.b\tc\ta.d\n#types\tint\tint\tint\n1\t2\t3\n"),
    );
    add(
        "zeek",
        "path change",
        z("#path\tx\n#fields\ta\n#types\tint\n1\n#path\ty\n2\n"),
    );
    add(
        "zeek",
        "path later",
        z("#fields\ta\n#types\tint\n1\n#path\ty\n2\n"),
    );
    add(
        "zeek",
        "zeek-cut",
        z("#fields\ta\t\tb\n#types\tint\t\tint\n1\t\t2\n"),
    );
    add("zeek", "crlf", z("#fields\ta\r\n#types\tint\r\n1\r\n"));
    add(
        "zeek",
        "unknown directive",
        z("#foo\tbar\n#fields\ta\n#types\tint\n1\n"),
    );
    add(
        "zeek",
        "empty containers",
        z("#fields\ta\tb\n#types\tset[int]\tvector[string]\n(empty)\t-\n"),
    );
    add(
        "zeek",
        "set dups",
        z("#fields\ta\n#types\tset[string]\nb,a,b,-,\n"),
    );
    add("csv", "empty", String::new());
    add("csv", "header only", "a,b\n".into());
    add("csv", "ragged long", "a,b\n1,2,3\n".into());
    add("csv", "ragged short", "a,b\n1\n4,5\n".into());
    add("csv", "dup header", "a,a\n1,2\n".into());
    add("csv", "empty header", ",b\n1,2\n".into());
    add("csv", "partial quote", "a,b\n\"x,y\" z,1\n".into());
    add("csv", "partial quote eof", "a,b\n1,\"x,y\" z".into());
    add("csv", "cr in quotes", "a\n\"a\"\r,b\n".into());
    add("csv", "unterminated", "a,b\n\"x\n".into());
    add("csv", "bare quote", "a,b\nx\"y,1\n".into());
    add("csv", "doubled quotes", "a,b\n\"x\"\"y\",1\n".into());
    add("csv", "spaces", "a,b\n  1 , true \n".into());
    add(
        "csv",
        "values",
        "a,b,c,d\ninf,0x1p3,1_0,True\nnan,-0,T,1e400\n".into(),
    );
    add("csv", "crlf", "a,b\r\n1,2\r\n".into());
    add("csv", "blank lines", "a,b\n\n1,2\n\n".into());
    add("csv", "invalid utf8 header", "a\u{fffd},b\n1,2\n".into());
    add("csv", "multiline", "a,b\n\"x\ny\",2\n".into());
    add("tsv", "basic", "a\tb\n1\tx y\n".into());
    add("tsv", "ragged", "a\tb\n1\n".into());
    add("line", "basic", "a\n\nb\r\nc".into());
    add("sup", "basic", "{a:1}\n2\n".into());
    add("sup", "bad", "{a:\n".into());
    out
}

/// Go's output of `text` in `format`, when Go writes it.
fn go_written(env: &Env, text: &str, format: &str) -> Option<Vec<u8>> {
    let go = run_go(
        &env.sup,
        &["-i", "sup", "-f", format, "-pretty", "0", "-"],
        text.as_bytes(),
    );
    go.err.is_none().then_some(go.stdout)
}

/// The reader cases: Go's output of the writer cases in each format, with
/// truncations and mutations of some, and the handwritten cases.
fn reader_cases(env: &Env) -> Vec<ReadCase> {
    let cases = writer_cases();
    let items: Vec<(String, String, &str)> = cases
        .iter()
        .step_by(3)
        .flat_map(|(n, t)| {
            ["zeek", "csv", "tsv", "line", "sup"]
                .into_iter()
                .map(move |f| (n.clone(), t.clone(), f))
        })
        .collect();
    let written = parallel(&items, |(name, text, format)| {
        go_written(env, text, format).map(|data| ReadCase {
            name: name.clone(),
            format: format.to_string(),
            flags: Vec::new(),
            data,
        })
    });
    let mut rng = Rng(0xfeed_beef_0000_0042);
    let mut out = handwritten_cases();
    for (i, c) in written.into_iter().flatten().enumerate() {
        if i % 4 == 0 && !c.data.is_empty() {
            // Truncations.
            for _ in 0..3 {
                let n = rng.below(c.data.len());
                out.push(ReadCase {
                    name: format!("{}:trunc{n}", c.name),
                    data: c.data[..n].to_vec(),
                    ..c.clone()
                });
            }
            // Mutations.
            for _ in 0..3 {
                let mut data = c.data.clone();
                let k = rng.below(data.len());
                data[k] = *rng.pick(b"\t,\"\\-\n\r#x0. ");
                out.push(ReadCase {
                    name: format!("{}:mut{k}", c.name),
                    data,
                    ..c.clone()
                });
            }
        }
        out.push(c);
    }
    out
}

fn decode_bsup(b: &[u8]) -> Result<Vec<Value>, String> {
    let sctx = Context::new();
    let mut r = superdb::bsup::Reader::with_context(b, sctx.clone());
    let mut vals = Vec::new();
    loop {
        match r.next_value() {
            Ok(Some(v)) => vals.push(v.defuse(&sctx).map_err(|e| e.to_string())?),
            Ok(None) => return Ok(vals),
            Err(e) => return Err(format!("superdb can't decode Go's BSUP: {e}")),
        }
    }
}

/// Reads `data` as `format` with Rust: the values (defused) and error.
fn rust_read(format: &str, data: &[u8]) -> (Vec<Value>, Option<String>) {
    // Go reads its standard input, which can't seek.
    rust_read_input(
        format,
        Input::from_reader(std::io::Cursor::new(data.to_vec())),
    )
}

/// A reader that returns at most `n` bytes from each read.
struct Chunked {
    data: std::io::Cursor<Vec<u8>>,
    n: usize,
}

impl std::io::Read for Chunked {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let n = b.len().min(self.n);
        self.data.read(&mut b[..n])
    }
}

fn rust_read_input(format: &str, input: Input) -> (Vec<Value>, Option<String>) {
    let sctx = Context::new();
    let opts = ReaderOpts {
        format: format.into(),
        ..ReaderOpts::default()
    };
    let input = match anyio::gunzip(input) {
        Ok(i) => i,
        Err(e) => return (Vec::new(), Some(e.to_string())),
    };
    let mut r = match anyio::new_reader(&sctx, input, &opts) {
        Ok(r) => r,
        Err(e) => return (Vec::new(), Some(e.to_string())),
    };
    let mut vals = Vec::new();
    loop {
        match r.read() {
            Ok(Some(v)) => vals.push(v.defuse(&sctx).unwrap()),
            Ok(None) => return (vals, None),
            Err(e) => return (vals, Some(e.to_string())),
        }
    }
}

/// What a reader read from an input: its values (each formatted with
/// `{:?}`) and the error that ended it, if any.
#[derive(Debug, PartialEq)]
struct ReadResult {
    vals: Vec<String>,
    err: Option<String>,
}

/// What Go reads from `data` as `case` says to read it, or an error if
/// Go's output can't be decoded.
fn go_read(env: &Env, case: &ReadCase, data: &[u8]) -> Result<ReadResult, String> {
    let mut args = vec!["-i", case.format.as_str(), "-f", "bsup", "-rows"];
    args.extend(case.flags.iter().map(String::as_str));
    args.push("-");
    let go = run_go(&env.sup, &args, data);
    if go.err.is_some() {
        // Go writes nothing but an error when an input fails.
        return Ok(ReadResult {
            vals: Vec::new(),
            err: go.err,
        });
    }
    let vals = decode_bsup(&go.stdout)?;
    Ok(ReadResult {
        vals: vals.iter().map(|v| format!("{v:?}")).collect(),
        err: None,
    })
}

/// What Rust reads from `data` as `case` says to read it, as Go reports
/// it: an error drops the values before it, and top-level none values,
/// which Go's runtime (not its readers) drops, are dropped.
fn rust_read_case(case: &ReadCase, data: &[u8]) -> ReadResult {
    let (vals, err) = rust_read(&case.format, data);
    match err {
        Some(e) => ReadResult {
            vals: Vec::new(),
            err: Some(format!("stdio:stdin: {e}")),
        },
        None => ReadResult {
            vals: vals
                .iter()
                .filter(|v| !is_none(v))
                .map(|v| format!("{v:?}"))
                .collect(),
            err: None,
        },
    }
}

/// Whether Rust's error is for a dot in a global type's name.
fn refused_dotted_name(err: &str) -> bool {
    err.contains("declare a scope") || err.contains("no such scope prefix")
}

/// Classifies a reader mismatch that's a known divergence.  Each known
/// Go bug that changes what's read is checked by rewriting the input so
/// that one reader, on the rewritten input, reads exactly what the other
/// read from the original.
fn known_read_mismatch(
    env: &Env,
    case: &ReadCase,
    go: &Result<ReadResult, String>,
    rust: &ReadResult,
) -> Option<&'static str> {
    let d = &case.data;
    let refused = rust.err.as_deref().is_some_and(refused_dotted_name);
    if refused || d.starts_with(b"scope ") {
        return Some("Named types in scopes (new in Rust)");
    }
    if let (Ok(go), Some(r)) = (go, &rust.err)
        && let Some(g) = &go.err
        && cut_metadata_detail(g) == cut_metadata_detail(r)
        && g != r
    {
        return Some("Go's error for Arrow IPC metadata that isn't a message is a Go panic's");
    }
    // Go read `rewrite(d)` as Rust read `d`.
    let go_reads_as_rust = |rewrite: Vec<u8>| -> bool {
        rewrite != *d && go_read(env, case, &rewrite).as_ref() == Ok(rust)
    };
    // Rust reads `rewrite(d)` as Go read `d`.
    let rust_reads_as_go = |rewrite: Vec<u8>| -> bool {
        rewrite != *d && Ok(&rust_read_case(case, &rewrite)) == go.as_ref()
    };
    if let Ok(go) = go
        && matches!(case.format.as_str(), "sup" | "auto")
        && let (Some(g), Some(r)) = (&go.err, &rust.err)
    {
        // port/DIVERGENCES.md, "SUP decorators without types".  With
        // -i auto, the SUP error is one line of the detection error.
        let sup_line = |e: &str| -> String {
            match e.find("\tsup: ") {
                Some(i) => e[i..].lines().next().unwrap().to_string(),
                None => e.to_string(),
            }
        };
        let (gs, rs) = (sup_line(g), sup_line(r));
        let rest_same = g.replace(&gs, "") == r.replace(&rs, "");
        if rest_same && rs.ends_with("incomplete type decorator at EOF") {
            return Some("SUP decorator cut off at EOF (existing entry)");
        }
        let no_type = d.windows(3).any(|w| {
            &w[..2] == b"::" && !w[2].is_ascii_alphanumeric() && !b"([{<|\"'".contains(&w[2])
        });
        if rest_same && no_type && rs.ends_with("syntax error") {
            return Some("SUP decorator without a type (existing entry)");
        }
    }
    if matches!(case.format.as_str(), "zeek" | "auto") {
        // Go's \x escape with one bad hex digit, which Go decodes with
        // 0xff for the bad digit.
        if rust_reads_as_go(rewrite_bad_hex_escapes(d)) {
            return Some("Go decodes a \\x escape with one bad hex digit (zeek reader)");
        }
        // Rust's errors for bad addresses and subnets don't give Go's reason.
        if let Ok(ReadResult { err: Some(g), .. }) = go
            && let Some(r) = &rust.err
            && ((g.contains(": ParseAddr(") && r.contains(": invalid IP address "))
                || (g.contains(": netip.ParsePrefix(") && r.contains(": invalid network ")))
        {
            return Some("errors for bad addresses and subnets (zeek reader)");
        }
        // Go escapes a U+FFFD in an otherwise invalid string as the hex
        // of its bytes, since utf8.DecodeRune returns RuneError for it.
        if let Ok(go) = go
            && d.windows(3).any(|w| w == "\u{fffd}".as_bytes())
        {
            let escaped: Vec<String> = rust
                .vals
                .iter()
                .map(|v| v.replace('\u{fffd}', r"\\xef\\xbf\\xbd"))
                .collect();
            if go.err == rust.err && go.vals == escaped {
                return Some("Go escapes U+FFFD in an invalid string (zeek reader)");
            }
        }
    }
    if matches!(case.format.as_str(), "csv" | "tsv" | "auto") {
        // Go reads a quoted field at the end of an input without a final
        // newline as if it weren't quoted.
        if !d.ends_with(b"\n") && go_reads_as_rust([d.as_slice(), b"\n"].concat()) {
            return Some("Go doesn't quote a quoted field at the end of the input (csv)");
        }
        // Go ends the line at a \r at the end of a quoted field before a
        // delimiter.
        for &delim in b",\t" {
            if rust_reads_as_go(rewrite_cr_before_delim(d, delim)) {
                return Some("Go moves a \\r before a delimiter after a quoted field (csv)");
            }
        }
    }
    // Go keeps the bytes of invalid UTF-8, which Rust replaces with
    // U+FFFD.
    if std::str::from_utf8(d).is_err()
        && go_reads_as_rust(String::from_utf8_lossy(d).into_owned().into_bytes())
    {
        return Some("invalid UTF-8 in a string (Go keeps the bytes)");
    }
    None
}

/// Rewrites each Zeek `\x` escape with exactly one bad hex digit as the
/// escape of the byte Go decodes it as (Go's `Unhex` gives 0xff for a bad
/// digit, and its `parseZeekEscape` computes `v1<<4 | v2` in a byte).
/// `e` without the detail of an Arrow IPC "invalid message metadata"
/// error (port/DIVERGENCES.md).
fn cut_metadata_detail(e: &str) -> String {
    const KEY: &str = "arrow/ipc: invalid message metadata: ";
    e.lines()
        .map(|l| match l.find(KEY) {
            Some(i) => &l[..i + KEY.len()],
            None => l,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn rewrite_bad_hex_escapes(d: &[u8]) -> Vec<u8> {
    let unhex = |c: u8| (c as char).to_digit(16).map_or(0xff, |v| v as u8);
    let mut out = Vec::with_capacity(d.len());
    let mut i = 0;
    while i < d.len() {
        if d[i] == b'\\' && d.get(i + 1) == Some(&b'x') && i + 3 < d.len() {
            let (a, b) = (d[i + 2], d[i + 3]);
            if a.is_ascii_hexdigit() != b.is_ascii_hexdigit() {
                let v = (unhex(a) << 4) | unhex(b);
                out.extend(format!("\\x{v:02x}").bytes());
                i += 4;
                continue;
            }
        }
        out.push(d[i]);
        i += 1;
    }
    out
}

/// Rewrites a `\r` at the end of a quoted field, inside or after its
/// closing quote, that comes before `delim`, as the line ending Go's
/// preprocessor makes it.
fn rewrite_cr_before_delim(d: &[u8], delim: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(d.len());
    let mut i = 0;
    while i < d.len() {
        let rest = &d[i..];
        if rest.len() >= 3 && rest[2] == delim && (&rest[..2] == b"\"\r" || &rest[..2] == b"\r\"") {
            out.extend(b"\"\r\n");
            i += 3;
            continue;
        }
        out.push(d[i]);
        i += 1;
    }
    out
}

/// Whether `v` is a none, possibly in a union.  (Go keeps a none of a
/// named type.)
fn is_none(v: &Value) -> bool {
    match v {
        Value::None => true,
        Value::Union(_, v) => is_none(v),
        _ => false,
    }
}

fn compare_read(env: &Env, case: &ReadCase) -> Result<(), (Option<&'static str>, String)> {
    let go = go_read(env, case, &case.data);
    let rust = rust_read_case(case, &case.data);
    if go.as_ref() == Ok(&rust) {
        return Ok(());
    }
    let show = format!(
        "{} -i {}\ninput: {:?}\ngo: {:?}\nrust: {:?}",
        case.name,
        case.format,
        String::from_utf8_lossy(&case.data),
        go,
        rust
    );
    Err((known_read_mismatch(env, case, &go, &rust), show))
}

#[test]
fn readers_match_go() {
    let Some(env) = env("readers_match_go") else {
        return;
    };
    let cases = reader_cases(&env);
    let results = parallel(&cases, |c| compare_read(&env, c));
    let mut tally = Tally::default();
    results.into_iter().for_each(|r| tally.add(r));
    tally.finish("readers_match_go");
}

/// No ztest inputs on Windows, where xtask (the ztest reader) isn't built
/// (see Cargo.toml).
#[cfg(not(unix))]
fn ztest_inputs(_src: &Path) -> Vec<ReadCase> {
    Vec::new()
}

/// Every ztest input (with the format of its test's `-i` flag, if any).
#[cfg(unix)]
fn ztest_inputs(src: &Path) -> Vec<ReadCase> {
    let mut out = Vec::new();
    for rel in xtask::runner::find_ztest_files(src).unwrap() {
        let path = src.join(&rel);
        let Ok(tests) = xtask::ztest::from_yaml_file(&path) else {
            continue;
        };
        let dir = path.parent().unwrap();
        for (k, z) in tests.iter().enumerate() {
            let name = format!("{rel}#{k}");
            if let Some(input) = &z.input {
                out.push(ReadCase {
                    name: name.clone(),
                    format: "auto".into(),
                    flags: Vec::new(),
                    data: input.clone(),
                });
            }
            for f in z.inputs.iter().flatten() {
                if let Ok(xtask::ztest::Expected::Data(data)) = f.load(dir) {
                    out.push(ReadCase {
                        name: format!("{name}:{}", f.name),
                        format: "auto".into(),
                        flags: Vec::new(),
                        data,
                    });
                }
            }
        }
    }
    out
}

/// Inputs that more than one format might read.
fn ambiguous_cases() -> Vec<ReadCase> {
    let cases: &[(&str, &[u8])] = &[
        ("empty", b""),
        ("newline", b"\n"),
        ("blank lines", b"\n\n\n"),
        ("comment only", b"#foo\n"),
        ("hash json", b"#\n{\"a\":1}\n"),
        ("number", b"1"),
        ("numbers", b"1\n2\n"),
        ("csv one line", b"a,b"),
        ("csv two lines", b"a,b\n1,2"),
        ("csv and sup", b"a,b\n"),
        ("tsv", b"a\tb\n1\t2\n"),
        ("csv and tsv", b"a,b\tc\n1,2\t3\n"),
        ("sup record", b"{a:1}"),
        ("json and sup", b"{\"a\":1}"),
        ("json array", b"[1,2]"),
        ("sup set", b"|[1,2]|"),
        ("bare word", b"hello"),
        ("bare words", b"hello world\n"),
        ("bom json", b"\xef\xbb\xbf{\"a\":1}"),
        ("bom csv", b"\xef\xbb\xbfa,b\n1,2\n"),
        ("short", b"ab"),
        ("SUPR text", b"SUPR is not a frame header, really\n"),
        ("PAR1 text", b"PAR1,b\n1,2\n"),
        ("arrows-like", b"\x08\x00\x00\x00abcdefgh"),
        ("continuation", b"\xff\xff\xff\xff\x10\x00\x00\x00"),
        ("binary", b"\x00\x01\x02\x03\x04"),
        ("invalid utf8", b"a,b\n\xff,1\n"),
        ("zeek", b"#separator \\x09\n#fields\ta\n#types\tint\n1\n"),
        ("zeek bad", b"#separator \\x09\n1\n"),
        ("csv quote", b"a,\"b\nc\"\n1,2\n"),
        ("line of quotes", b"\"\"\"\n"),
        ("wide csv", &[]),
    ];
    let mut out: Vec<ReadCase> = cases
        .iter()
        .map(|(n, d)| ReadCase {
            name: format!("ambiguous:{n}"),
            format: "auto".into(),
            flags: Vec::new(),
            data: d.to_vec(),
        })
        .collect();
    out.retain(|c| c.name != "ambiguous:wide csv");
    out
}

#[test]
fn detection_matches_go() {
    let Some(env) = env("detection_matches_go") else {
        return;
    };
    let mut cases = ztest_inputs(&env.src);
    superdb_testutil::sample(&mut cases, 5, |c| c.name.clone());
    cases.extend(ambiguous_cases());
    cases.extend(reader_cases(&env).into_iter().map(|c| ReadCase {
        format: "auto".into(),
        ..c
    }));
    let results = parallel(&cases, |c| compare_read(&env, c));
    let mut tally = Tally::default();
    results.into_iter().for_each(|r| tally.add(r));
    tally.finish("detection_matches_go");
}

/// A CSV file whose first line is longer than Go's 4096-byte detection
/// buffer is detected (Go fails; port/DIVERGENCES.md).
#[test]
fn detects_wide_csv() {
    let hdr: Vec<String> = (0..1000).map(|i| format!("c{i}")).collect();
    let vals: Vec<String> = (0..1000).map(|i| i.to_string()).collect();
    let data = format!("{}\n{}\n", hdr.join(","), vals.join(","));
    let (vals, err) = rust_read("auto", data.as_bytes());
    assert_eq!(err, None);
    assert_eq!(vals.len(), 1);
}

/// The rewrites the known-divergence checks use.
#[test]
fn divergence_rewrites() {
    assert_eq!(go_zeek_escapes(r"x\xe2\x80\x8by"), r"x\x20\x0by");
    assert_eq!(go_zeek_escapes(r"\\xe2\x41\xff"), r"\\xe2\x41\xff");
    assert_eq!(
        rewrite_bad_hex_escapes(br"a\xg4b\x4gc\x41"),
        br"a\xf4b\xffc\x41"
    );
    assert_eq!(
        rewrite_cr_before_delim(b"a\n\"x\"\r,y\n\"z\r\",w", b','),
        b"a\n\"x\"\r\ny\n\"z\"\r\nw"
    );
}

/// Every format reads the same values and error whether its input
/// arrives a byte at a time, a few bytes at a time, or whole.  (The SUP
/// lexer once failed with "unexpected EOF" after the last value if the
/// final read came up short of a lookahead.)
#[test]
fn reads_dont_depend_on_read_sizes() {
    let mut cases = handwritten_cases();
    cases.extend(ambiguous_cases());
    for (name, text) in writer_cases().into_iter().step_by(5) {
        cases.push(ReadCase {
            name,
            format: "sup".into(),
            flags: Vec::new(),
            data: text.into_bytes(),
        });
    }
    let src = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../ztests"));
    if src.join("sio/zeekio").is_dir() {
        cases.extend(ztest_inputs(&src));
    }
    let gz = |b: &[u8]| {
        let mut w = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        w.write_all(b).unwrap();
        w.finish().unwrap()
    };
    for (format, data) in [
        ("sup", &b"{a:1}"[..]),
        ("sup", b"{a:1}\n{b:2}"),
        ("auto", b"{a:1}"),
    ] {
        cases.push(ReadCase {
            name: format!("gzip {data:?}"),
            format: format.into(),
            flags: Vec::new(),
            data: gz(data),
        });
    }
    let mut items = Vec::new();
    for c in cases {
        for format in [c.format.clone(), "auto".to_string()] {
            for n in [1, 7] {
                items.push((c.name.clone(), format.clone(), c.data.clone(), n));
            }
        }
    }
    items.sort_by(|a, b| (&a.1, &a.2, a.3).cmp(&(&b.1, &b.2, b.3)));
    items.dedup_by(|a, b| a.1 == b.1 && a.2 == b.2 && a.3 == b.3);
    let results = parallel(&items, |(name, format, data, n)| {
        let whole = rust_read_input(format, Input::from_bytes(data.clone()));
        let chunked = rust_read_input(
            format,
            Input::from_reader(Chunked {
                data: std::io::Cursor::new(data.clone()),
                n: *n,
            }),
        );
        let show = |r: &(Vec<Value>, Option<String>)| format!("{:?} {:?}", r.0, r.1);
        if show(&whole) == show(&chunked) {
            Ok(())
        } else {
            Err((
                None,
                format!(
                    "{name} -i {format} in {n}-byte reads\ninput: {:?}\nwhole: {}\nchunked: {}",
                    String::from_utf8_lossy(data),
                    show(&whole),
                    show(&chunked)
                ),
            ))
        }
    });
    let mut tally = Tally::default();
    results.into_iter().for_each(|r| tally.add(r));
    tally.finish("reads_dont_depend_on_read_sizes");
}

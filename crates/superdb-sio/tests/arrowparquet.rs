//! The Parquet and Arrow IPC stream (`arrows`) readers and writers against
//! Go's, on random data of every type they map.
//!
//! Each case is a few records of one random type, as SUP text.  Go writes
//! them (`super -i sup -f <format>`) and so does `anyio::new_writer`; the
//! errors must match.  When both write, each implementation reads both
//! files (`super -i <format> -f bsup -rows`, `anyio::new_reader`) and all
//! four reads must give the same values: Go reading Rust's file checks
//! Rust's writer, Rust reading Go's file checks Rust's reader.  Arrow IPC
//! files are also compared byte for byte; see port/DIVERGENCES.md for why
//! they differ.
//!
//! It runs `$SUPER` (the pinned Go `super`).  Without `SUPER` it reports
//! that it skipped and passes.  A mismatch that's a known divergence (a Go
//! bug Rust fixes, in port/DIVERGENCES.md) is counted by category and
//! doesn't fail the test; any other mismatch does.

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

/// A random type: its SUP type and a function that makes a SUP literal of
/// it.
struct Ty {
    sup: String,
    lit: Gen,
}

type Gen = Box<dyn Fn(&mut Rng) -> String + Send + Sync>;

/// Go's named Arrow types, declared at the top of every case.
const DECLS: &str = "type arrow_date32=timestamp
type arrow_date64=timestamp
type arrow_timestamp_s=timestamp
type arrow_timestamp_ms=timestamp
type arrow_timestamp_us=timestamp
type arrow_time32_s=timestamp
type arrow_time32_ms=timestamp
type arrow_time64_us=timestamp
type arrow_time64_ns=timestamp
type arrow_duration_ms=duration
type arrow_month_interval=int32
type arrow_day_time_interval={days:int32,milliseconds:uint32}
type arrow_month_day_nano_interval={month:int32,day:int32,nanoseconds:int64}
type arrow_decimal128={high:int64,low:uint64}
type arrow_decimal256=[uint64]
type arrow_fixed_size_binary_3=bytes
type arrow_fixed_size_list_2=[int64]
type arrow_large_string=string
type arrow_large_binary=bytes
type arrow_large_list=[int64]
";

/// A primitive type whose literals are `items`, each cast to `typ`.
fn prim(typ: &'static str, items: &'static [&'static str]) -> Ty {
    Ty {
        sup: typ.to_string(),
        lit: Box::new(move |rng| format!("{}::{typ}", rng.pick(items))),
    }
}

/// The primitive types, Go's named Arrow types among them: a name (for
/// the known-divergence checks) and the type.
fn primitive(rng: &mut Rng) -> (&'static str, Ty) {
    const TIMES: &[&str] = &[
        "2020-01-01T00:00:00Z",
        "2015-03-05T14:25:14.419939Z",
        "1924-10-29T09:34:45.580061Z",
        "1970-01-01T00:00:00.000000001Z",
        "1969-12-31T23:59:59.999999999Z",
    ];
    const DURS: &[&str] = &["1s", "0s", "-1ns", "1.5ms", "-3h2m"];
    let ty = |typ: &'static str, f: fn(&mut Rng) -> String| Ty {
        sup: typ.to_string(),
        lit: Box::new(move |rng| format!("{}::{typ}", f(rng))),
    };
    let (name, t) = match rng.below(44) {
        0 => ("int8", prim("int8", &["-128", "127", "0"])),
        1 => ("int16", prim("int16", &["-32768", "7"])),
        2 => ("int32", prim("int32", &["-5", "2147483647"])),
        3 => (
            "int64",
            prim(
                "int64",
                &["0", "-9223372036854775808", "9223372036854775807"],
            ),
        ),
        4 => ("uint8", prim("uint8", &["0", "255"])),
        5 => ("uint16", prim("uint16", &["0", "65535"])),
        6 => ("uint32", prim("uint32", &["0", "4294967295"])),
        7 => ("uint64", prim("uint64", &["0", "18446744073709551615"])),
        8 => ("float16", prim("float16", &["1.5", "-0.", "65504."])),
        9 => (
            "float32",
            prim("float32", &["1.5", "0.1", "3.4e+38", "NaN"]),
        ),
        10 => (
            "float64",
            prim("float64", &["1.5", "-0.", "1e+100", "+Inf", "-2.5e-300"]),
        ),
        11 => ("bool", prim("bool", &["true", "false"])),
        12 | 13 => (
            "string",
            prim(
                "string",
                &["\"\"", "\"a\"", "\"é😁\"", "\"x\\ny\"", "\"\\\"\""],
            ),
        ),
        14 => ("bytes", prim("bytes", &["0x", "0x0102ff", "0x68656c6c6f"])),
        15 => ("time", prim("timestamp", TIMES)),
        16 => ("duration", prim("duration", DURS)),
        17 => ("ip", prim("ip", &["10.0.0.1", "fe80::1", "2001:db8::68"])),
        18 => ("net", prim("net", &["10.0.0.0/8", "2001:db8::/32"])),
        19 => ("type", prim("type", &["<int64>", "<{a:string}>", "<[ip]>"])),
        20 => (
            "error",
            prim("error(string)", &["error(\"x\")", "error(\"\")"]),
        ),
        21 => ("enum", prim("enum(a,b)", &["\"a\"", "\"b\""])),
        22 => (
            "uuid",
            prim(
                "uuid",
                &[
                    "8b8b8b8b-1111-2222-3333-444455556666",
                    "00000000-0000-0000-0000-000000000000",
                ],
            ),
        ),
        23 => ("null", prim("null", &["null"])),
        24 => ("arrow_date32", prim("arrow_date32", TIMES)),
        25 => ("arrow_date64", prim("arrow_date64", TIMES)),
        26 => ("arrow_timestamp_s", prim("arrow_timestamp_s", TIMES)),
        27 => ("arrow_timestamp_ms", prim("arrow_timestamp_ms", TIMES)),
        28 => ("arrow_timestamp_us", prim("arrow_timestamp_us", TIMES)),
        29 => ("arrow_time32_s", prim("arrow_time32_s", TIMES)),
        30 => ("arrow_time32_ms", prim("arrow_time32_ms", TIMES)),
        31 => ("arrow_time64_us", prim("arrow_time64_us", TIMES)),
        32 => ("arrow_time64_ns", prim("arrow_time64_ns", TIMES)),
        33 => ("arrow_duration_ms", prim("arrow_duration_ms", DURS)),
        34 => (
            "arrow_month_interval",
            prim("arrow_month_interval", &["0", "-7", "12"]),
        ),
        35 => (
            "arrow_day_time_interval",
            ty("arrow_day_time_interval", |rng| {
                format!(
                    "{{days:{}::int32,milliseconds:{}::uint32}}",
                    rng.pick(&["0", "-3", "100"]),
                    rng.pick(&["0", "1", "2", "1000", "2147483647"]),
                )
            }),
        ),
        36 => (
            "arrow_month_day_nano_interval",
            ty("arrow_month_day_nano_interval", |rng| {
                format!(
                    "{{month:{}::int32,day:{}::int32,nanoseconds:{}}}",
                    rng.pick(&["0", "-3"]),
                    rng.pick(&["1", "31"]),
                    rng.pick(&["0", "-1", "86400000000000"]),
                )
            }),
        ),
        37 => (
            "arrow_decimal128",
            ty("arrow_decimal128", |rng| {
                format!(
                    "{{high:{},low:{}::uint64}}",
                    rng.pick(&["0", "-1", "5"]),
                    rng.pick(&["0", "12345", "18446744073709551615"]),
                )
            }),
        ),
        38 => (
            "arrow_decimal256",
            ty("arrow_decimal256", |rng| {
                let w: Vec<String> = (0..4)
                    .map(|_| format!("{}::uint64", rng.pick(&["0", "1", "18446744073709551615"])))
                    .collect();
                format!("[{}]", w.join(","))
            }),
        ),
        39 => (
            "arrow_fixed_size_binary_3",
            prim("arrow_fixed_size_binary_3", &["0x000000", "0x0102ff"]),
        ),
        40 => (
            "arrow_fixed_size_list_2",
            ty("arrow_fixed_size_list_2", |rng| {
                format!(
                    "[{},{}]",
                    rng.pick(&["1", "-2", "3"]),
                    rng.pick(&["4", "0"])
                )
            }),
        ),
        41 => (
            "arrow_large_string",
            prim("arrow_large_string", &["\"\"", "\"big\""]),
        ),
        42 => (
            "arrow_large_binary",
            prim("arrow_large_binary", &["0x", "0xbeef"]),
        ),
        _ => (
            "arrow_large_list",
            ty("arrow_large_list", |rng| {
                let n = rng.below(3);
                let e: Vec<&str> = (0..n).map(|_| *rng.pick(&["1", "2"])).collect();
                if e.is_empty() {
                    "[]::[int64]".to_string()
                } else {
                    format!("[{}]", e.join(","))
                }
            }),
        ),
    };
    (name, t)
}

/// A random type built from primitives: the names of the primitives and
/// containers in it, and the type.
fn random_type(rng: &mut Rng, depth: usize) -> (Vec<&'static str>, Ty) {
    let (name, t) = primitive(rng);
    let Ty { sup, lit } = t;
    match rng.below(if depth > 0 { 10 } else { 7 }) {
        // A nullable value, null now and then.
        0 | 1 if name != "null" => {
            let u = format!("({sup}|null)");
            let u2 = u.clone();
            let lit: Gen = Box::new(move |rng: &mut Rng| {
                if rng.chance(30) {
                    format!("null::{u2}")
                } else {
                    format!("{}::{u2}", lit(rng))
                }
            });
            (vec![name, "nullable"], Ty { sup: u, lit })
        }
        2 => {
            let a = format!("[{sup}]");
            let a2 = a.clone();
            let lit: Gen = Box::new(move |rng: &mut Rng| {
                let e: Vec<String> = (0..rng.below(3)).map(|_| lit(rng)).collect();
                format!("[{}]::{a2}", e.join(","))
            });
            (vec![name, "array"], Ty { sup: a, lit })
        }
        3 => {
            let a = format!("set[{sup}]");
            let a2 = a.clone();
            let lit: Gen = Box::new(move |rng: &mut Rng| {
                let e: Vec<String> = (0..rng.below(3)).map(|_| lit(rng)).collect();
                format!("set[{}]::{a2}", e.join(","))
            });
            (vec![name, "set"], Ty { sup: a, lit })
        }
        4 => {
            let m = format!("map{{string:{sup}}}");
            let m2 = m.clone();
            let lit: Gen = Box::new(move |rng: &mut Rng| {
                let e: Vec<String> = (0..rng.below(3))
                    .map(|_| format!("{}:{}", rng.pick(&["\"a\"", "\"b\"", "\"\""]), lit(rng)))
                    .collect();
                format!("map{{{}}}::{m2}", e.join(","))
            });
            (vec![name, "map"], Ty { sup: m, lit })
        }
        5 => {
            let lit: Gen = Box::new(|rng: &mut Rng| {
                let v = rng.pick(&["1", "-2", "\"s\"", "\"\""]);
                format!("{v}::(int64|string)")
            });
            (
                vec!["union"],
                Ty {
                    sup: "(int64|string)".into(),
                    lit,
                },
            )
        }
        7..=9 => random_record(rng, depth - 1),
        _ => (vec![name], Ty { sup, lit }),
    }
}

fn random_record(rng: &mut Rng, depth: usize) -> (Vec<&'static str>, Ty) {
    const NAMES: &[&str] = &["a", "b", "c", "x.y", "ts"];
    let mut fields: Vec<(&str, Ty)> = Vec::new();
    let mut names = vec!["record"];
    for _ in 0..rng.below(4) + 1 {
        let n = *rng.pick(NAMES);
        if fields.iter().any(|(f, _)| *f == n) {
            continue;
        }
        let (ns, t) = random_type(rng, depth);
        names.extend(ns);
        fields.push((n, t));
    }
    let sup = format!(
        "{{{}}}",
        fields
            .iter()
            .map(|(n, t)| format!("{}:{}", superdb::sup::quoted_name(n), t.sup))
            .collect::<Vec<_>>()
            .join(",")
    );
    let lit: Gen = Box::new(move |rng: &mut Rng| {
        let fs: Vec<String> = fields
            .iter()
            .map(|(n, t)| format!("{}:{}", superdb::sup::quoted_name(n), (t.lit)(rng)))
            .collect();
        format!("{{{}}}", fs.join(","))
    });
    (names, Ty { sup, lit })
}

struct Case {
    name: String,
    /// The primitive and container types in the case.
    types: Vec<&'static str>,
    sup: String,
}

/// 250 random cases (1,500 with SUPER_TEST_SCALE=full), each up to 2,500
/// records of one type (so batches of 1,024 split them) and, now and
/// then, a second type.
fn cases() -> Vec<Case> {
    let mut rng = Rng(0x5eed_a770_9a4e_0001);
    let mut out = Vec::new();
    for i in 0..superdb_testutil::scaled(250, 1500) {
        let (types, t) = random_record(&mut rng, 2);
        let n = match rng.below(10) {
            0 => 2500,
            1 => 1030,
            _ => rng.below(5) + 1,
        };
        let mut text = DECLS.to_string();
        for _ in 0..n {
            text.push_str(&(t.lit)(&mut rng));
            text.push('\n');
        }
        if rng.chance(5) {
            text.push_str("{other:1}\n");
        }
        if rng.chance(3) {
            text.push_str("1\n");
        }
        out.push(Case {
            name: format!("gen#{i}"),
            types,
            sup: text,
        });
    }
    out
}

fn run_go(sup: &Path, args: &[&str], stdin: &[u8]) -> (Vec<u8>, Option<String>) {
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
    let err = (!out.status.success()).then(|| stderr.trim_end_matches('\n').to_string());
    (out.stdout, err)
}

fn parallel<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let results = Mutex::new((0..items.len()).map(|_| None).collect::<Vec<Option<R>>>());
    let next = Mutex::new(0);
    std::thread::scope(|s| {
        for _ in 0..THREADS {
            s.spawn(|| {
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
            });
        }
    });
    results
        .into_inner()
        .unwrap()
        .into_iter()
        .map(Option::unwrap)
        .collect()
}

/// Values as text: the Debug form of each defused value.
type Read = Result<Vec<String>, String>;

fn rust_write(text: &str, format: &str) -> Result<Vec<u8>, String> {
    let sctx = Context::new();
    let mut r = superdb::sup::Reader::new(&sctx, text.as_bytes());
    let mut out = Vec::new();
    let opts = WriterOpts {
        format: format.into(),
        ..WriterOpts::default()
    };
    let mut w = anyio::new_writer(&sctx, &mut out, &opts).map_err(|e| e.to_string())?;
    while let Some(v) = r.read().map_err(|e| e.to_string())? {
        w.write(&v).map_err(|e| e.to_string())?;
    }
    w.close().map_err(|e| e.to_string())?;
    drop(w);
    Ok(out)
}

fn rust_read(path: &Path, format: &str) -> Read {
    let sctx = Context::new();
    let opts = ReaderOpts {
        format: format.into(),
        ..ReaderOpts::default()
    };
    let f = std::fs::File::open(path).unwrap();
    let mut r =
        anyio::new_reader(&sctx, Input::from_seekable(f), &opts).map_err(|e| e.to_string())?;
    let mut vals = Vec::new();
    while let Some(v) = r.read().map_err(|e| e.to_string())? {
        vals.push(debug(&sctx, v));
    }
    Ok(vals)
}

fn go_read(sup: &Path, path: &Path, format: &str) -> Read {
    let p = path.to_str().unwrap();
    let (out, err) = run_go(sup, &["-i", format, "-f", "bsup", "-rows", p], b"");
    if let Some(e) = err {
        return Err(e);
    }
    let sctx = Context::new();
    let mut r = superdb::bsup::Reader::with_context(&out[..], sctx.clone());
    let mut vals = Vec::new();
    while let Some(v) = r
        .next_value()
        .map_err(|e| format!("decoding Go's BSUP: {e}"))?
    {
        vals.push(debug(&sctx, v));
    }
    Ok(vals)
}

fn debug(sctx: &Context, v: Value) -> String {
    format!("{:?}", v.defuse(sctx).unwrap())
}

/// Go prefixes the SUP error of a bad input with "stdio:stdin: ", as
/// Rust doesn't; the rest of a write error is compared.
fn write_error(e: &str) -> &str {
    e.strip_prefix("stdio:stdin: ").unwrap_or(e)
}

#[derive(Default)]
struct Tally {
    cases: usize,
    known: BTreeMap<&'static str, usize>,
    failures: Vec<String>,
    identical_ipc: usize,
    ipc: usize,
}

/// A mismatch that's a Go bug Rust fixes (port/DIVERGENCES.md).
fn known(case: &Case, format: &str, go_err: Option<&str>) -> Option<&'static str> {
    let has = |t: &str| case.types.contains(&t);
    if go_err.is_some_and(|e| e.contains("panic:")) {
        if has("arrow_decimal128") || has("arrow_decimal256") {
            return Some("Go panics writing an Arrow decimal of precision 0 to Parquet");
        }
        if has("union") && has("nullable") {
            return Some("Go panics reading a nullable Arrow union");
        }
        if format == "parquet" && has("arrow_fixed_size_binary_3") {
            return Some("Go panics reading an empty fixed-size binary array from Parquet");
        }
        return None;
    }
    if format == "arrows" && has("arrow_fixed_size_list_2") {
        return Some("Go's Arrow reader repeats a fixed-size list's first values");
    }
    if has("arrow_day_time_interval") {
        return Some("Go writes day-time interval milliseconds as varints");
    }
    None
}

fn check(sup: &Path, dir: &Path, case: &Case, format: &str, tally: &Mutex<Tally>) {
    let fail = |known: Option<&'static str>, what: String| {
        let mut t = tally.lock().unwrap();
        match known {
            Some(k) => *t.known.entry(k).or_default() += 1,
            None => t.failures.push(format!(
                "{} -f {format}: {what}\ninput:\n{}",
                case.name,
                cut(&case.sup)
            )),
        }
    };
    let (gout, gerr) = run_go(sup, &["-i", "sup", "-f", format, "-"], case.sup.as_bytes());
    let rout = rust_write(&case.sup, format);
    let (g, r) = match (gerr, rout) {
        (Some(g), Err(r)) => {
            if write_error(&g) != r {
                fail(
                    known(case, format, Some(&g)),
                    format!("write errors differ\n go: {g}\nrust: {r}"),
                );
            }
            return;
        }
        (Some(g), Ok(_)) => {
            fail(
                known(case, format, Some(&g)),
                format!("Go fails to write ({g}), Rust writes"),
            );
            return;
        }
        (None, Err(r)) => {
            fail(None, format!("Rust fails to write ({r}), Go writes"));
            return;
        }
        (None, Ok(r)) => (gout, r),
    };
    if format == "arrows" {
        let mut t = tally.lock().unwrap();
        t.ipc += 1;
        t.identical_ipc += usize::from(g == r);
    }
    let gp = dir.join(format!("{}-go.{format}", case.name));
    let rp = dir.join(format!("{}-rust.{format}", case.name));
    std::fs::write(&gp, &g).unwrap();
    std::fs::write(&rp, &r).unwrap();
    let go_go = go_read(sup, &gp, format);
    let go_rust = go_read(sup, &rp, format);
    let rust_go = rust_read(&gp, format);
    let rust_rust = rust_read(&rp, format);
    let go_err = [&go_go, &go_rust]
        .iter()
        .find_map(|r| r.as_ref().err().cloned());
    // A known Go bug, if what Go got wrong is all that differs: Go's
    // writer bugs leave both readers agreeing on Rust's file, and its
    // reader bugs leave Rust's reader agreeing on both files.
    let k = known(case, format, go_err.as_deref()).filter(|k| match *k {
        "Go writes day-time interval milliseconds as varints" => {
            let all = [&go_go, &go_rust, &rust_go, &rust_rust].map(mask_milliseconds);
            all.iter().all(|r| *r == all[0])
        }
        "Go's Arrow reader repeats a fixed-size list's first values"
        | "Go panics reading a nullable Arrow union"
        | "Go panics reading an empty fixed-size binary array from Parquet" => {
            // Masked, in case Go's day-time interval bug is there too.
            rust_go.is_ok() && mask_milliseconds(&rust_go) == mask_milliseconds(&rust_rust)
        }
        _ => true,
    });
    for (what, r) in [
        ("Go reading Rust's file", &go_rust),
        ("Rust reading Go's file", &rust_go),
        ("Rust reading Rust's file", &rust_rust),
    ] {
        if *r != go_go {
            fail(
                k,
                format!(
                    "{what} differs from Go reading Go's file\n{}",
                    diff(&go_go, r)
                ),
            );
            break;
        }
    }
    let _ = std::fs::remove_file(gp);
    let _ = std::fs::remove_file(rp);
}

/// `r` with the milliseconds of day-time intervals masked, as Go's
/// round trip of them is wrong.
fn mask_milliseconds(r: &Read) -> Read {
    const KEY: &str = "(\"milliseconds\", Uint32(";
    let mask = |s: &String| -> String {
        let mut out = String::with_capacity(s.len());
        let mut rest = s.as_str();
        while let Some(i) = rest.find(KEY) {
            out.push_str(&rest[..i + KEY.len()]);
            rest = &rest[i + KEY.len()..];
            let end = rest.find(')').unwrap_or(rest.len());
            out.push('_');
            rest = &rest[end..];
        }
        out.push_str(rest);
        out
    };
    r.as_ref()
        .map(|vals| vals.iter().map(mask).collect())
        .map_err(Clone::clone)
}

fn diff(go: &Read, other: &Read) -> String {
    match (go, other) {
        (Ok(g), Ok(o)) => {
            let i = g
                .iter()
                .zip(o)
                .position(|(a, b)| a != b)
                .unwrap_or(g.len().min(o.len()));
            format!(
                "  go #{i} ({} values): {}\nother #{i} ({} values): {}",
                g.len(),
                g.get(i).map_or("<none>", |s| s.as_str()),
                o.len(),
                o.get(i).map_or("<none>", |s| s.as_str())
            )
        }
        _ => format!(
            "  go: {:?}\nother: {:?}",
            go.as_ref().err(),
            other.as_ref().err()
        ),
    }
}

fn cut(s: &str) -> String {
    let s: String = s
        .lines()
        .filter(|l| !l.starts_with("type "))
        .take(3)
        .collect::<Vec<_>>()
        .join("\n");
    if s.len() > 2000 {
        s[..2000].to_string()
    } else {
        s
    }
}

#[test]
fn arrow_parquet_match_go() {
    let Some(sup) = std::env::var_os("SUPER").map(PathBuf::from) else {
        report!("SKIPPED arrowparquet::arrow_parquet_match_go: SUPER is not set");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let cases = cases();
    let work: Vec<(&Case, &str)> = cases
        .iter()
        .flat_map(|c| [(c, "parquet"), (c, "arrows")])
        .collect();
    let tally = Mutex::new(Tally::default());
    parallel(&work, |(case, format)| {
        check(&sup, dir.path(), case, format, &tally);
        tally.lock().unwrap().cases += 1;
    });
    let t = tally.into_inner().unwrap();
    report!(
        "arrowparquet: {} case-formats, {} known mismatches {:?}, {}/{} Arrow IPC outputs byte-identical",
        t.cases,
        t.known.values().sum::<usize>(),
        t.known,
        t.identical_ipc,
        t.ipc
    );
    if !t.failures.is_empty() {
        for f in t.failures.iter().take(30) {
            report!("{f}\n");
        }
        panic!("{} mismatches", t.failures.len());
    }
}

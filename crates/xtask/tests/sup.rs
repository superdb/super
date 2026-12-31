//! The SUP reader and formatter of `superdb::sup` against Go's, on a
//! corpus.
//!
//! Each input is read by Go as `super -i sup -s -` and by Rust with
//! [`sup::Reader`].  When Go fails, Rust must fail with the same message.
//! When Go succeeds, Rust must too, its values must equal those Go writes
//! with `-f bsup -rows` (read back with [`bsup::Reader`]), and
//! [`sup::Formatter`] must format them byte for byte as Go's `-s` output
//! and its pretty printed output (`-f sup -pretty N`, for each N in
//! [`PRETTY`]).
//!
//! The inputs are every input and output of the ztests in `ztests/`
//! (whatever their format, so the errors get exercised too), or a sample of
//! them with SUPER_TEST_SCALE=quick, the `.sup` files in `ztests/`, and the
//! cases in `tests/data/sup-cases.txt`.
//!
//! It runs `$SUPER` (the pinned Go `super`) on the workspace's copy of
//! Go's tests (`ztests/`).  Without `SUPER` it
//! reports that it skipped and passes.  Known mismatches, each a Go bug
//! recorded in port/DIVERGENCES.md, are listed in [`EXPECTED`] and are
//! counted, not failed; any other mismatch fails the test.

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use superdb::{Context, Type, Value, bsup, sup};

/// Writes to stderr past the test harness's capture, so it's seen even
/// when the test passes.
macro_rules! report {
    ($($arg:tt)*) => {
        { let _ = writeln!(std::io::stderr(), $($arg)*); }
    };
}

const THREADS: usize = 6;

/// The tab sizes of the pretty printed SUP compared, for each input Go
/// reads, after the line-oriented SUP of `-s`.
const PRETTY: [usize; 2] = [4, 1];

/// How long a Go run may take before it's killed and retried.
const TIMEOUT: Duration = Duration::from_secs(30);

/// How long a Go run on an input Go is known to hang on may take.
const KNOWN_HANG_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a Go run that exceeded [`TIMEOUT`] may take when it's run
/// again before it's counted as hung.  Runs take well under a second, but
/// `cargo test` runs other tests alongside this one's parallel runs, and a
/// loaded machine can stretch a run past [`TIMEOUT`].
const RETRY_TIMEOUT: Duration = Duration::from_secs(120);

/// The total time all retries may take, so that several real hangs don't
/// each add [`RETRY_TIMEOUT`]: once it's spent, a run that exceeds
/// [`TIMEOUT`] counts as hung.
const RETRY_BUDGET: Duration = Duration::from_secs(300);

/// Held for reading by each run and for writing by a retry, so a retry
/// runs with none of this test's other Go runs (other tests' processes
/// still run).
static GATE: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// What's left of [`RETRY_BUDGET`].
static BUDGET: Mutex<Duration> = Mutex::new(RETRY_BUDGET);

/// Cases where Go is wrong, by the name of the case in
/// `tests/data/sup-cases.txt` and the DIVERGENCES.md entry that explains
/// it.  Each must mismatch, so a fixed Go bug shows up here.
const INT_RANGE: &str = "SUP integers out of the range of their types";
const DECORATOR: &str = "SUP decorators without types";
const SUBTYPE: &str = "SUP super values whose subtypes don't fit them";
const WRAP: &str = "SUP durations and times wrap on overflow";
const INT64_LIMIT: &str = "SUP float formatting at the int64 limits";

/// The case Go gets wrong only on arm64, where its conversion of an
/// out-of-range float to int64 saturates.
const ARM64_EXPECTED: (&str, &str) = ("float 2^63", INT64_LIMIT);

const EXPECTED: &[(&str, &str)] = &[
    ("truncated decorator [1]::[int64", DECORATOR),
    ("truncated decorator 1::option(int64", DECORATOR),
    ("truncated decorator {a:1}::{a:int64", DECORATOR),
    ("truncated decorator \"a\"::enum(a,b", DECORATOR),
    ("truncated decorator 1::[", DECORATOR),
    ("truncated decorator 1::{", DECORATOR),
    ("truncated decorator 1::enum(a", DECORATOR),
    ("truncated decorator 1::(int64|string", DECORATOR),
    ("truncated decorator 1::(int64", DECORATOR),
    ("truncated decorator 1::set[int64", DECORATOR),
    ("truncated decorator 1::map{int64:string", DECORATOR),
    ("truncated decorator 1::super(int64", DECORATOR),
    ("truncated decorator 1::error(int64", DECORATOR),
    ("truncated decorator {a:1}::{a", DECORATOR),
    ("truncated decorator {a:1}::{a:", DECORATOR),
    ("decorators without types: {a:\"x\"::}", DECORATOR),
    ("decorators without types: [\"x\"::,1]", DECORATOR),
    (
        "super values and their subtypes: super(1::(int64|string),<string>)",
        SUBTYPE,
    ),
    (
        "super values and their subtypes: super(\"a\"::(int64|string),<int64>)",
        SUBTYPE,
    ),
    (
        "super values and their subtypes: super({a:1,b:2},<{a:int64}>)",
        SUBTYPE,
    ),
    (
        "super values and their subtypes: super({a:1},<{a:int64,b:int64}>)",
        SUBTYPE,
    ),
    (
        "super values and their subtypes: super(super(1,<int64>),<string>)",
        SUBTYPE,
    ),
    ("primitives: 200::int8", INT_RANGE),
    ("numeric edges: 256::uint8", INT_RANGE),
    ("numeric edges: -129::int8", INT_RANGE),
    ("integers out of range: 128::int8", INT_RANGE),
    ("integers out of range: -129::int8", INT_RANGE),
    ("integers out of range: 32768::int16", INT_RANGE),
    ("integers out of range: -32769::int16", INT_RANGE),
    ("integers out of range: 2147483648::int32", INT_RANGE),
    ("integers out of range: -2147483649::int32", INT_RANGE),
    ("integers out of range: 256::uint8", INT_RANGE),
    ("integers out of range: 65536::uint16", INT_RANGE),
    ("integers out of range: 4294967296::uint32", INT_RANGE),
    ("durations: 293y", WRAP),
    ("durations out of range: 2562048h", WRAP),
    ("durations out of range: -2562048h", WRAP),
    ("durations out of range: 292y171d23h47m16.854775808s", WRAP),
    ("durations out of range: -292y171d23h47m16.854775809s", WRAP),
    ("durations out of range: 9223372036854775807ns1ns", WRAP),
    ("durations out of range: 2562048h::duration", WRAP),
    ("times: 0001-01-01T00:00:00Z", WRAP),
    ("times out of range: 1600-01-01T00:00:00Z", WRAP),
    ("times out of range: 1677-09-21T00:12:43.145224191Z", WRAP),
    (
        "long primitive",
        "SUP lexer fails on primitives longer than 64KB",
    ),
    ("lone surrogate", "SUP string escapes of UTF-16 surrogates"),
    (
        "lone surrogate before text",
        "SUP string escapes of UTF-16 surrogates",
    ),
    (
        "text before lone surrogate",
        "SUP string escapes of UTF-16 surrogates",
    ),
    (
        "surrogate pair after text",
        "SUP string escapes of UTF-16 surrogates",
    ),
    (
        "type redefined in a block",
        "SUP type redefined in one block hangs",
    ),
    ("nil error", "SUP analyzer panics on incomplete input"),
    (
        "defuse depends on the batch",
        "SUP output defuses batches of values",
    ),
    (
        "defuse depends on the elements",
        "SUP output defuses batches of values",
    ),
    ("defuse a map", "Defusing a map loses its entries"),
    (
        "defuse a super value in a super value",
        "Defusing a super value whose subtype is a super type",
    ),
    ("two minus signs", "SUP durations with two minus signs"),
    (
        "sup/ztests/type-value-decls.yaml#0:input",
        "SUP: types only in type values aren't always declared",
    ),
    (
        "sup/ztests/type-value-decls.yaml#0:output",
        "SUP: types only in type values aren't always declared",
    ),
    (
        "array of named union in a named record",
        "SUP union elements in a container of a known type",
    ),
];

struct Env {
    sup: PathBuf,
    src: PathBuf,
}

fn env(test: &str) -> Option<Env> {
    let Some(sup) = std::env::var_os("SUPER") else {
        report!("SKIPPED sup::{test}: SUPER is not set");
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

/// Whether the executable at `path` (ELF or 64-bit Mach-O) is for arm64.
fn is_arm64(path: &Path) -> bool {
    let mut head = [0u8; 20];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .unwrap_or_else(|e| panic!("SUPER: {}: {e}", path.display()));
    match head[..4] {
        // ELF: e_machine is EM_AARCH64.
        [0x7f, b'E', b'L', b'F'] => u16::from_le_bytes([head[18], head[19]]) == 0xb7,
        // Mach-O: cputype is CPU_TYPE_ARM64.
        [0xcf, 0xfa, 0xed, 0xfe] => {
            u32::from_le_bytes([head[4], head[5], head[6], head[7]]) == 0x0100_000c
        }
        _ => panic!("SUPER: {}: not an ELF or Mach-O executable", path.display()),
    }
}

struct Output {
    stdout: Vec<u8>,
    stderr: String,
    ok: bool,
    hung: bool,
}

/// Runs `sup` with `args` on `stdin`, killing it after [`TIMEOUT`] and
/// then, while [`RETRY_BUDGET`] lasts, running it again with none of this
/// test's other runs (see [`GATE`]), killing it after [`RETRY_TIMEOUT`] or
/// when the budget runs out.
fn run(sup: &Path, args: &[&str], stdin: &[u8]) -> Output {
    let out = {
        let _run = GATE.read().unwrap_or_else(|e| e.into_inner());
        run_for(sup, args, stdin, TIMEOUT)
    };
    if !out.hung {
        return out;
    }
    let _alone = GATE.write().unwrap_or_else(|e| e.into_inner());
    let mut budget = BUDGET.lock().unwrap_or_else(|e| e.into_inner());
    let timeout = RETRY_TIMEOUT.min(*budget);
    if timeout.is_zero() {
        return out;
    }
    let start = Instant::now();
    let out = run_for(sup, args, stdin, timeout);
    *budget = budget.saturating_sub(start.elapsed());
    out
}

/// Runs `sup` with `args` on `stdin`, killing it after `timeout`.
fn run_for(sup: &Path, args: &[&str], stdin: &[u8], timeout: Duration) -> Output {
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
    let mut out = child.stdout.take().unwrap();
    let stdout = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.read_to_end(&mut b);
        b
    });
    let mut err = child.stderr.take().unwrap();
    let stderr = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err.read_to_end(&mut b);
        b
    });
    let start = Instant::now();
    let mut hung = false;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            hung = true;
            break child.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    feeder.join().unwrap();
    Output {
        stdout: stdout.join().unwrap(),
        stderr: String::from_utf8_lossy(&stderr.join().unwrap()).into_owned(),
        ok: status.success() && !hung,
        hung,
    }
}

/// Runs `f` on each item in parallel, on threads with large stacks for
/// deeply nested values.
fn parallel<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let results = Mutex::new((0..items.len()).map(|_| None).collect::<Vec<Option<R>>>());
    let next = Mutex::new(0);
    std::thread::scope(|s| {
        for _ in 0..THREADS {
            std::thread::Builder::new()
                .stack_size(256 << 20)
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

struct Input {
    name: String,
    data: Vec<u8>,
}

/// Every input and output of the ztests in `src`.
fn ztest_inputs(src: &Path) -> Vec<Input> {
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
                out.push(Input {
                    name: format!("{name}:input"),
                    data: input.clone(),
                });
            }
            if !z.output.is_empty() {
                out.push(Input {
                    name: format!("{name}:output"),
                    data: z.output.clone(),
                });
            }
            let files = z.inputs.iter().flatten().chain(z.outputs.iter().flatten());
            for f in files {
                if let Ok(xtask::ztest::Expected::Data(data)) = f.load(dir) {
                    out.push(Input {
                        name: format!("{name}:{}", f.name),
                        data,
                    });
                }
            }
        }
    }
    out
}

/// The `.sup` files in `src`.
fn sup_files(src: &Path) -> Vec<Input> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let ft = entry.file_type().unwrap();
            if ft.is_dir() {
                if !name.to_string_lossy().starts_with('.') {
                    walk(&entry.path(), out);
                }
            } else if name.to_string_lossy().ends_with(".sup") {
                out.push(entry.path());
            }
        }
    }
    let mut paths = Vec::new();
    walk(src, &mut paths);
    paths.sort();
    paths
        .into_iter()
        .map(|p| Input {
            name: p.strip_prefix(src).unwrap().display().to_string(),
            data: std::fs::read(&p).unwrap(),
        })
        .collect()
}

/// Parses `tests/data/sup-cases.txt`: each case starts with a line
/// `=== <name>`, and its input is the lines up to the next case, with
/// `\n`, `\\` and `\xHH` unescaped in lines that start with `\ `.
/// Lines starting with `#` before the first case are comments.  A case
/// named `gen:<what>` is generated by [`generated`].
fn file_cases(path: &Path) -> Vec<Input> {
    let text = std::fs::read_to_string(path).unwrap();
    let mut out: Vec<Input> = Vec::new();
    // The name of the current case if each of its lines is an input.
    let mut each: Option<&str> = None;
    for line in text.lines() {
        if let Some(name) = line.strip_prefix("=== ") {
            each = name.strip_prefix("each ");
            if each.is_none() {
                out.push(Input {
                    name: name.to_string(),
                    data: Vec::new(),
                });
            }
            continue;
        }
        if let Some(name) = each {
            out.push(Input {
                name: format!("{name}: {line}"),
                data: Vec::new(),
            });
        }
        let Some(cur) = out.last_mut() else { continue };
        if let Some(esc) = line.strip_prefix("\\ ") {
            cur.data.extend(unescape(esc));
        } else {
            cur.data.extend(line.as_bytes());
            cur.data.push(b'\n');
        }
    }
    out
}

fn unescape(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            match b[i + 1] {
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                    continue;
                }
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                    continue;
                }
                b'x' if i + 3 < b.len() => {
                    out.push(u8::from_str_radix(&s[i + 2..i + 4], 16).unwrap());
                    i += 4;
                    continue;
                }
                _ => {}
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

/// Generated cases: long tokens and deep nesting.
fn generated() -> Vec<Input> {
    let mut out = Vec::new();
    let mut add = |name: &str, data: String| {
        out.push(Input {
            name: name.to_string(),
            data: data.into_bytes(),
        })
    };
    add("long primitive", format!("0x{}\n", "ab".repeat(40000)));
    add("long string", format!("\"{}\"\n", "x".repeat(200000)));
    add("long identifier", format!("{{{}:1}}\n", "a".repeat(100000)));
    for depth in [100, 400, 2000, 9000] {
        add(
            &format!("arrays {depth} deep"),
            format!("{}1{}\n", "[".repeat(depth), "]".repeat(depth)),
        );
        add(
            &format!("records {depth} deep"),
            format!("{}1{}\n", "{a:".repeat(depth), "}".repeat(depth)),
        );
        add(
            &format!("array types {depth} deep"),
            format!("<{}int64{}>\n", "[".repeat(depth), "]".repeat(depth)),
        );
    }
    // Random floats (from a fixed LCG), for Go's shortest formatting.
    let mut x: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = || {
        x = x
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        x
    };
    let mut floats = String::new();
    for _ in 0..20000 {
        let f = f32::from_bits((next() >> 32) as u32);
        if f.is_finite() {
            floats.push_str(&format!("{f:e}::float32\n"));
        }
        let f = f64::from_bits(next());
        if f.is_finite() {
            floats.push_str(&format!("{f:e}\n"));
        }
        // Few-digit values, where ties are common.
        let f = (next() % 100_000) as f32 / 1024.0;
        floats.push_str(&format!("{f:e}::float32\n{f:e}::float16\n"));
    }
    add("random floats", floats);
    add(
        "many values",
        (0..20000)
            .map(|i| format!("{{a:{i},b:\"{i}\"}}\n"))
            .collect(),
    );
    out
}

/// Rust's reading of `data`: the values, or the error message.
fn rust_read(data: &[u8]) -> Result<Vec<Value>, String> {
    let sctx = Context::new();
    let mut r = sup::Reader::new(&sctx, data);
    let mut vals = Vec::new();
    loop {
        match r.read() {
            Ok(Some(v)) => vals.push(v),
            Ok(None) => return Ok(vals),
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// Rust's SUP text of `vals`, pretty printed with tabs of `pretty`
/// spaces if it isn't 0.
fn rust_format(vals: &[Value], pretty: usize) -> Vec<u8> {
    let mut f = sup::Formatter::with_pretty(pretty);
    let mut out = String::new();
    for v in vals {
        out.push_str(&go_text(&mut f, v));
        out.push('\n');
    }
    out.into_bytes()
}

/// Go's SUP text of `v`, as formatted by `f`, for the Go formatter bugs
/// that Rust fixes and whose Go output can be computed from Rust's (see
/// port/DIVERGENCES.md):
///
/// * Go doesn't decorate an empty container at the top level, as in
///   `[]::[int8]`, which it formats as `[]` (except for a map whose key or
///   value type is a union, which formatMap decorates).
/// * Go formats a float's -0 as `0.`.
fn go_text(f: &mut sup::Formatter, v: &Value) -> String {
    let unsigned;
    let v = if has_negative_zero(v) {
        unsigned = without_negative_zeros(v);
        &unsigned
    } else {
        v
    };
    let text = f.format(v);
    let union = |t: &Type| matches!(t.under(), Type::Union(_));
    let lost = match v {
        Value::Array(_, vals) | Value::Set(_, vals) => vals.is_empty(),
        Value::Map(k, t, entries) => entries.is_empty() && !union(k) && !union(t),
        _ => false,
    };
    if !lost {
        return text;
    }
    // The value follows any declarations.  Its type takes several lines if
    // it's pretty printed and has a record in it, as does an empty map.
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        for empty in ["[]", "set[]", "map{}", "map{\n}"] {
            let rest = text[start..].strip_prefix(empty);
            if rest.is_some_and(|s| s.starts_with("::")) {
                return text[..start + empty.len()].to_string();
            }
        }
        start += line.len();
    }
    text
}

fn is_negative_zero(v: &Value) -> bool {
    match v {
        Value::Float16(x) | Value::Float32(x) => *x == 0.0 && x.is_sign_negative(),
        Value::Float64(x) => *x == 0.0 && x.is_sign_negative(),
        _ => false,
    }
}

/// Whether `v` has a float -0 in it.
fn has_negative_zero(v: &Value) -> bool {
    match v {
        Value::Record(fields) => fields.iter().any(|(_, v)| has_negative_zero(v)),
        Value::Array(_, vals) | Value::Set(_, vals) => vals.iter().any(has_negative_zero),
        Value::Map(_, _, entries) => entries
            .iter()
            .any(|(k, v)| has_negative_zero(k) || has_negative_zero(v)),
        Value::Union(_, v)
        | Value::Error(v)
        | Value::Named(_, v)
        | Value::Ref(_, v)
        | Value::Option(_, Some(v))
        | Value::Super(_, v, _) => has_negative_zero(v),
        v => is_negative_zero(v),
    }
}

/// `v` with each float -0 in it replaced by 0.
fn without_negative_zeros(v: &Value) -> Value {
    let w = without_negative_zeros;
    let b = |v: &Value| Box::new(w(v));
    match v {
        Value::Float16(_) if is_negative_zero(v) => Value::Float16(0.0),
        Value::Float32(_) if is_negative_zero(v) => Value::Float32(0.0),
        Value::Float64(_) if is_negative_zero(v) => Value::Float64(0.0),
        Value::Record(fields) => {
            Value::Record(fields.iter().map(|(n, v)| (n.clone(), w(v))).collect())
        }
        Value::Array(t, vals) => Value::Array(t.clone(), vals.iter().map(w).collect()),
        Value::Set(t, vals) => Value::Set(t.clone(), vals.iter().map(w).collect()),
        Value::Map(k, t, entries) => Value::Map(
            k.clone(),
            t.clone(),
            entries.iter().map(|(k, v)| (w(k), w(v))).collect(),
        ),
        Value::Union(t, v) => Value::Union(t.clone(), b(v)),
        Value::Error(v) => Value::Error(b(v)),
        Value::Named(n, v) => Value::Named(n.clone(), b(v)),
        Value::Ref(r, v) => Value::Ref(r.clone(), b(v)),
        Value::Option(t, Some(v)) => Value::Option(t.clone(), Some(b(v))),
        Value::Super(t, v, s) => Value::Super(t.clone(), b(v), s.clone()),
        v => v.clone(),
    }
}

/// Go's error message, without the input's name.
fn go_error(stderr: &str) -> String {
    let s = stderr.trim_end_matches('\n');
    s.strip_prefix("stdio:stdin: ").unwrap_or(s).to_string()
}

enum Outcome {
    /// Go and Rust read it the same, and Rust formatted it as Go.
    Same {
        go_ok: bool,
    },
    /// Go hung on both runs.
    Hung,
    Mismatch(String),
}

/// Whether Go is known to hang on the input named `name`.
fn known_hang(name: &str) -> bool {
    EXPECTED
        .iter()
        .any(|(n, why)| *n == name && why.ends_with(" hangs"))
}

fn compare(env: &Env, input: &Input) -> Outcome {
    let args = ["-i", "sup", "-s", "-"];
    let text = if known_hang(&input.name) {
        // Not retried, which would hold off every other run, and given
        // less time: Go's runs take well under a second, so this still
        // sees a fix.
        run_for(&env.sup, &args, &input.data, KNOWN_HANG_TIMEOUT)
    } else {
        run(&env.sup, &args, &input.data)
    };
    // Go's anyio, not its SUP reader, skips a byte order mark.
    let data = input
        .data
        .strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(&input.data);
    let rust = rust_read(data);
    if text.hung {
        return match rust {
            Err(_) => Outcome::Hung,
            Ok(_) => Outcome::Mismatch("Go hung".into()),
        };
    }
    if !text.ok {
        let want = go_error(&text.stderr);
        return match rust {
            Err(got) if got == want => Outcome::Same { go_ok: false },
            Err(got) => Outcome::Mismatch(format!("error\n  go:   {want}\n  rust: {got}")),
            Ok(_) => Outcome::Mismatch(format!("Rust read it; Go failed: {want}")),
        };
    }
    // Go's runtime drops top-level nones, in unions too (but not values
    // of a named type whose underlying type is none).
    let vals = match rust {
        Ok(vals) => vals
            .into_iter()
            .filter(|v| {
                let mut v = v;
                while let Value::Union(_, x) = v {
                    v = x;
                }
                !matches!(v, Value::None)
            })
            .collect::<Vec<_>>(),
        Err(e) => return Outcome::Mismatch(format!("Go read it; Rust failed: {e}")),
    };
    // Row frames: Go's column frames lose a -0 that a 0 shares a dict
    // with (port/DIVERGENCES.md).
    let bin = run(
        &env.sup,
        &["-i", "sup", "-f", "bsup", "-rows", "-"],
        &input.data,
    );
    if !bin.ok {
        return Outcome::Mismatch(format!("Go -f bsup failed: {}", bin.stderr));
    }
    let mut r = bsup::Reader::new(bin.stdout.as_slice());
    let mut want = Vec::new();
    loop {
        match r.next_value() {
            Ok(Some(v)) => want.push(v),
            Ok(None) => break,
            Err(e) => return Outcome::Mismatch(format!("reading Go's BSUP: {e}")),
        }
    }
    if want.len() != vals.len() {
        return Outcome::Mismatch(format!(
            "Go read {} values, Rust {}",
            want.len(),
            vals.len()
        ));
    }
    for (k, (w, g)) in want.iter().zip(&vals).enumerate() {
        if !same_value(w, g) {
            return Outcome::Mismatch(format!(
                "value {k}\n  go:   {}\n  rust: {}",
                clip(&format!("{w:?}")),
                clip(&format!("{g:?}"))
            ));
        }
    }
    let got = rust_format(&vals, 0);
    if got != text.stdout {
        return Outcome::Mismatch(format!(
            "formatting\n{}",
            clip(&xtask::ztest::diff_err("output", &text.stdout, &got))
        ));
    }
    for pretty in PRETTY {
        let tab = pretty.to_string();
        let text = run(
            &env.sup,
            &["-i", "sup", "-f", "sup", "-pretty", &tab, "-"],
            &input.data,
        );
        if !text.ok {
            return Outcome::Mismatch(format!("Go -pretty {pretty} failed: {}", text.stderr));
        }
        let got = rust_format(&vals, pretty);
        if got != text.stdout {
            return Outcome::Mismatch(format!(
                "formatting with -pretty {pretty}\n{}",
                clip(&xtask::ztest::diff_err("output", &text.stdout, &got))
            ));
        }
    }
    Outcome::Same { go_ok: true }
}

/// Whether `a` and `b` are equal, with floats compared by their bits (so
/// a lost -0 sign counts), except that any two NaNs are the same.
fn same_value(a: &Value, b: &Value) -> bool {
    fn float(v: &Value) -> Option<u64> {
        match v {
            Value::Float16(x) | Value::Float32(x) => Some(f64::from(*x).to_bits()),
            Value::Float64(x) => Some(x.to_bits()),
            _ => None,
        }
    }
    fn nan(v: &Value) -> bool {
        match v {
            Value::Float16(x) | Value::Float32(x) => x.is_nan(),
            Value::Float64(x) => x.is_nan(),
            _ => false,
        }
    }
    // NaNs aren't equal to themselves, so compare the trees iteratively
    // here instead of with ==, which also recurses.
    let mut stack = vec![(a, b)];
    while let Some((a, b)) = stack.pop() {
        if nan(a) || nan(b) {
            if !(nan(a) && nan(b) && std::mem::discriminant(a) == std::mem::discriminant(b)) {
                return false;
            }
            continue;
        }
        if let (Some(x), Some(y)) = (float(a), float(b)) {
            if x != y || std::mem::discriminant(a) != std::mem::discriminant(b) {
                return false;
            }
            continue;
        }
        match (a, b) {
            (Value::Record(x), Value::Record(y)) => {
                if x.len() != y.len() || x.iter().zip(y.iter()).any(|((n, _), (m, _))| n != m) {
                    return false;
                }
                stack.extend(x.iter().zip(y.iter()).map(|((_, x), (_, y))| (x, y)));
            }
            (Value::Array(t, x), Value::Array(u, y)) | (Value::Set(t, x), Value::Set(u, y)) => {
                if t != u
                    || x.len() != y.len()
                    || std::mem::discriminant(a) != std::mem::discriminant(b)
                {
                    return false;
                }
                stack.extend(x.iter().zip(y.iter()));
            }
            (Value::Map(k, t, x), Value::Map(l, u, y)) => {
                if k != l || t != u || x.len() != y.len() {
                    return false;
                }
                for ((xk, xv), (yk, yv)) in x.iter().zip(y.iter()) {
                    stack.push((xk, yk));
                    stack.push((xv, yv));
                }
            }
            (Value::Union(t, x), Value::Union(u, y)) if t == u => stack.push((x, y)),
            (Value::Named(t, x), Value::Named(u, y)) if t == u => stack.push((x, y)),
            (Value::Ref(t, x), Value::Ref(u, y)) if t == u => stack.push((x, y)),
            (Value::Error(x), Value::Error(y)) => stack.push((x, y)),
            (Value::Option(t, x), Value::Option(u, y)) => match (x, y) {
                _ if t != u => return false,
                (Some(x), Some(y)) => stack.push((x, y)),
                (None, None) => {}
                _ => return false,
            },
            (Value::Super(t, x, s), Value::Super(u, y, r)) => {
                if t != u || s != r {
                    return false;
                }
                stack.push((x, y));
            }
            (
                Value::Record(_)
                | Value::Array(..)
                | Value::Set(..)
                | Value::Map(..)
                | Value::Union(..)
                | Value::Named(..)
                | Value::Ref(..)
                | Value::Error(_)
                | Value::Option(..)
                | Value::Super(..),
                _,
            ) => return false,
            // Leaves.
            _ => {
                if a != b {
                    return false;
                }
            }
        }
    }
    true
}

fn clip(s: &str) -> String {
    if s.len() <= 2000 {
        return s.to_string();
    }
    let mut end = 2000;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... ({} bytes)", &s[..end], s.len())
}

#[test]
fn sup_against_go() {
    let Some(env) = env("sup_against_go") else {
        return;
    };
    let mut inputs = ztest_inputs(&env.src);
    // A sample can leave out expected cases.
    let ztests: HashSet<String> = inputs.iter().map(|i| i.name.clone()).collect();
    superdb_testutil::sample(&mut inputs, 10, |i| i.name.clone());
    let nztest = inputs.len();
    inputs.extend(sup_files(&env.src));
    let nfiles = inputs.len() - nztest;
    let cases = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/sup-cases.txt");
    let mut extra = file_cases(&cases);
    extra.extend(generated());
    let nextra = extra.len();
    inputs.extend(extra);

    let mut expected_cases = EXPECTED.to_vec();
    if is_arm64(&env.sup) {
        expected_cases.push(ARM64_EXPECTED);
    }

    std::panic::set_hook(Box::new(|_| {}));
    // Go's anyio, not its SUP reader, decompresses gzip.
    let ngzip = inputs.len();
    inputs.retain(|i| !i.data.starts_with(b"\x1f\x8b"));
    let ngzip = ngzip - inputs.len();

    let outcomes = parallel(&inputs, |input| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| compare(&env, input)))
            .unwrap_or_else(|e| {
                let msg = e
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| e.downcast_ref::<String>().cloned())
                    .unwrap_or_default();
                Outcome::Mismatch(format!("panic: {msg}"))
            })
    });
    let _ = std::panic::take_hook();

    let mut same_ok = 0;
    let mut same_err = 0;
    let mut hung = Vec::new();
    let mut expected: BTreeMap<&str, usize> = BTreeMap::new();
    let mut failures = Vec::new();
    for (input, outcome) in inputs.iter().zip(&outcomes) {
        let known = expected_cases.iter().find(|(name, _)| *name == input.name);
        match (outcome, known) {
            (Outcome::Same { .. }, Some(_)) => {
                failures.push(format!("{}: expected a mismatch (Go fixed?)", input.name))
            }
            (Outcome::Same { go_ok: true }, None) => same_ok += 1,
            (Outcome::Same { go_ok: false }, None) => same_err += 1,
            (Outcome::Hung, None) => hung.push(input.name.clone()),
            (Outcome::Mismatch(_) | Outcome::Hung, Some((_, why))) => {
                *expected.entry(why).or_default() += 1
            }
            (Outcome::Mismatch(m), None)
                if input.data.windows(6).any(|w| w == b"scope ")
                    || m.contains("declare a scope")
                    || m.contains("no such scope prefix") =>
            {
                *expected.entry("Named types in scopes").or_default() += 1
            }
            (Outcome::Mismatch(m), None) => failures.push(format!("{}: {m}", input.name)),
        }
    }
    for name in expected_cases.iter().map(|(name, _)| name) {
        if !ztests.contains(*name) && !inputs.iter().any(|i| i.name == *name) {
            failures.push(format!("{name}: no such case"));
        }
    }
    report!(
        "sup: {} inputs ({nztest} ztest inputs and outputs, {nfiles} .sup files, {nextra} cases, \
         less {ngzip} gzipped): \
         {same_ok} read and formatted as Go, {same_err} rejected as Go, {} known Go bugs, \
         {} mismatches",
        inputs.len(),
        expected.values().sum::<usize>(),
        failures.len()
    );
    for (why, n) in &expected {
        report!("  {n} x {why}");
    }
    for name in &hung {
        report!("  Go hung (Rust failed): {name}");
    }
    for f in &failures {
        report!("MISMATCH {f}");
    }
    assert!(
        hung.is_empty() && failures.is_empty(),
        "{} mismatches, {} Go hangs",
        failures.len(),
        hung.len()
    );
}

//! The JSON reader and writer against Go's, on a corpus.
//!
//! Reader: each input is read with Go (`super -i json -f bsup -rows`) and
//! with [`Reader`], and the values (compared with their types, as the Debug
//! text of `superdb::Value`s) and the error message must match.  The inputs
//! are every ztest input in `ztests/` (whatever its format, so errors
//! get exercised too; a sample of them with SUPER_TEST_SCALE=quick), two `.json` files from Go's tree (in `ztests/` and
//! `book/`), the cases in
//! `tests/data/reader-cases.txt`, and generated cases (batch and buffer
//! boundaries, deep nesting, `-json.maps`).
//!
//! Writer: each input that Go reads is written by Go as BSUP and the values
//! are written with [`Writer`] and compared byte for byte with Go's `-j`,
//! `-J`, `-f json -pretty 4` and `-f json -pretty 1` output.  The inputs are
//! every ztest input (or the sample), the files in `crates/superdb/tests/data`, and
//! `tests/data/writer-*.sup`.
//!
//! It runs `$SUPER` (the pinned Go `super`) on the workspace's copy of
//! Go's tests (`ztests/`, `book/`).  Without `SUPER` it
//! reports that it skipped and passes.  Known mismatches (each recorded in
//! port/DIVERGENCES.md) are counted by category and don't fail the test;
//! any other mismatch does.  Where Rust fixes a Go reader bug that the
//! harness can model (error line numbers, values discarded with an error),
//! it computes Go's output from Rust's and expects exactly that.

// xtask (the ztest reader) is Unix-only; see Cargo.toml.
#![cfg(unix)]

use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use superdb::{Context, Value};
use superdb_sio::jsonio::{
    DEFAULT_BYTE_CAP, DEFAULT_INPUT_CAP, Reader, ReaderOpts, ValReader, Writer, WriterOpts,
};

/// Writes to stderr past the test harness's capture, so it's seen even
/// when the test passes.
macro_rules! report {
    ($($arg:tt)*) => {
        { let _ = writeln!(std::io::stderr(), $($arg)*); }
    };
}

const THREADS: usize = 4;

struct Env {
    sup: PathBuf,
    src: PathBuf,
}

fn env(test: &str) -> Option<Env> {
    let Some(sup) = std::env::var_os("SUPER") else {
        report!("SKIPPED interop::{test}: SUPER is not set");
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

struct Output {
    stdout: Vec<u8>,
    stderr: String,
    ok: bool,
}

fn run(sup: &Path, args: &[&str], stdin: &[u8]) -> Output {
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
    Output {
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        ok: out.status.success(),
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

/// An input of the corpus: its name, bytes, and the reader flags of the
/// test it came from.
#[derive(Clone)]
struct Input {
    name: String,
    data: Vec<u8>,
    flags: Vec<String>,
}

/// Every input of the ztests in `src`: the input of SPQ tests (with their
/// flags) and the input files of script tests.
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
                    name: name.clone(),
                    data: input.clone(),
                    flags: z.flags.split_whitespace().map(String::from).collect(),
                });
            }
            for f in z.inputs.iter().flatten() {
                if let Ok(xtask::ztest::Expected::Data(data)) = f.load(dir) {
                    out.push(Input {
                        name: format!("{name}:{}", f.name),
                        data,
                        flags: Vec::new(),
                    });
                }
            }
        }
    }
    out
}

/// Returns the flags among `flags` that the JSON reader takes.
fn reader_flags(flags: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = flags.iter();
    while let Some(f) = it.next() {
        match f.as_str() {
            "-json.maps" => out.push(f.clone()),
            "-json.inputcapbytes" | "-inputcap" => {
                out.push(f.clone());
                out.extend(it.next().cloned());
            }
            _ => {}
        }
    }
    out
}

/// Returns the flags among `flags` that select the input format.
fn input_flags(flags: &[String]) -> Vec<String> {
    let mut out = reader_flags(flags);
    let mut it = flags.iter();
    while let Some(f) = it.next() {
        if f == "-i" || f == "-csv.delim" {
            out.push(f.clone());
            out.extend(it.next().cloned());
        }
    }
    out
}

/// Parses `tests/data/reader-cases.txt` (see its header).
fn file_cases(path: &Path) -> Vec<Input> {
    let text = std::fs::read_to_string(path).unwrap();
    let mut out = Vec::new();
    let mut cur: Option<(String, Vec<String>)> = None;
    let flush = |cur: &mut Option<(String, Vec<String>)>, out: &mut Vec<Input>| {
        if let Some((name, lines)) = cur.take() {
            let mut flags = Vec::new();
            let mut data = Vec::new();
            for (i, line) in lines.iter().enumerate() {
                if i == 0
                    && let Some(f) = line.strip_prefix("#flags:")
                {
                    flags = f.split_whitespace().map(String::from).collect();
                    continue;
                }
                let (line, nl) = match line.strip_suffix("<nl>") {
                    Some(l) => (l, false),
                    None => (line.as_str(), true),
                };
                data.extend(unescape_bytes(line));
                if nl {
                    data.push(b'\n');
                }
            }
            out.push(Input {
                name: format!("reader-cases.txt: {name}"),
                data,
                flags,
            });
        }
    };
    for line in text.split('\n') {
        if let Some(name) = line.strip_prefix("#---") {
            flush(&mut cur, &mut out);
            cur = Some((name.trim().to_string(), Vec::new()));
        } else if let Some((_, lines)) = &mut cur {
            lines.push(line.to_string());
        }
    }
    // The file ends with a newline, which isn't a line of the last case.
    if let Some((_, lines)) = &mut cur
        && lines.last().is_some_and(String::is_empty)
    {
        lines.pop();
    }
    flush(&mut cur, &mut out);
    out
}

/// Replaces each `<0xHH>` in `s` with the byte HH.
fn unescape_bytes(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i..].starts_with(b"<0x") && b.len() >= i + 6 && b[i + 5] == b'>' {
            let hex = std::str::from_utf8(&b[i + 3..i + 5]).unwrap();
            out.push(u8::from_str_radix(hex, 16).unwrap());
            i += 6;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// Generated reader cases.
fn generated_cases() -> Vec<Input> {
    let mut out = Vec::new();
    let mut add = |name: &str, data: Vec<u8>, flags: &[&str]| {
        out.push(Input {
            name: format!("generated: {name}"),
            data,
            flags: flags.iter().map(|s| s.to_string()).collect(),
        })
    };
    let seq =
        |n: usize, suffix: &str| -> String { (1..=n).map(|i| format!("{i}{suffix}\n")).collect() };
    // Batches and errors: Go discards the values of an error's batch.
    add("10241 values", seq(10241, "").into_bytes(), &[]);
    add(
        "error in second batch",
        (seq(10241, "") + "{\n").into_bytes(),
        &[],
    );
    add(
        "dup in second batch",
        (seq(20000, "") + "{\"a\":1,\"a\":2}\n").into_bytes(),
        &[],
    );
    add(
        "inf in second batch after blank lines",
        (seq(10240, "") + "\n\n\n1e999\n").into_bytes(),
        &[],
    );
    add(
        "dup with inputcap 3",
        (seq(10, "") + "{\"a\":1,\"a\":2}\n").into_bytes(),
        &["-inputcap", "3"],
    );
    add(
        "error with inputcapbytes",
        (seq(100, "") + "[1,\n").into_bytes(),
        &["-json.inputcapbytes", "50"],
    );
    add(
        "inputcapbytes with big values",
        format!("\"{}\"\n1\n\"{}\"\n", "x".repeat(100), "y".repeat(10)).into_bytes(),
        &["-json.inputcapbytes", "16"],
    );
    // Numbers that straddle the 512 KiB buffer.
    add("ints across buffer", seq(120_000, "").into_bytes(), &[]);
    add("floats across buffer", seq(100_000, ".5").into_bytes(), &[]);
    add(
        "negative exponents across buffer",
        (1..=60_000)
            .map(|i| format!("-{i}e-3 "))
            .collect::<String>()
            .into_bytes(),
        &[],
    );
    // Values bigger than the buffer.
    let big = format!("\"{}\"\n", "z".repeat(600 * 1024));
    add("string bigger than buffer", big.clone().into_bytes(), &[]);
    add(
        "array bigger than buffer",
        format!("[{}1]\n2\n", "1,".repeat(300 * 1024)).into_bytes(),
        &[],
    );
    // sonic's string scan misreads a top-level string when the bytes of
    // it that are in the buffer (after the quote) are a multiple of 64:
    // it accepts an unterminated one and rejects a valid one that crosses
    // the 512 KiB read buffer.
    add(
        "sonic bug: unterminated string bigger than buffer",
        format!("1\n\"{}", "z".repeat(600 * 1024)).into_bytes(),
        &[],
    );
    let crossing = |pad: usize| {
        format!("\"{}\"\n\"{}tail\"\n1\n", "x".repeat(pad), "y".repeat(64)).into_bytes()
    };
    // The second string's quote and 64 y's end at byte 524288.
    add(
        "sonic bug: string crossing the read buffer",
        crossing(524_220),
        &[],
    );
    add(
        "string crossing the read buffer, one byte later",
        crossing(524_221),
        &[],
    );
    // Error line numbers: Go counts the newlines before a batch's first
    // value twice (except in the first batch).
    let dup = "{\"a\":1,\"a\":2}";
    for (name, data, flags) in [
        (
            "first value of second batch",
            format!("1\n\n\n{dup}\n"),
            &["-inputcap", "1"][..],
        ),
        (
            "second value of second batch",
            format!("1\n\n\n2\n\n{dup}\n"),
            &["-inputcap", "1"],
        ),
        (
            "second batch, no blank lines",
            format!("1\n2\n{dup}\n"),
            &["-inputcap", "1"],
        ),
        (
            "third batch",
            format!("1\n2\n\n3\n\n\n4\n5\n{dup}\n"),
            &["-inputcap", "2"],
        ),
        ("first batch", format!("\n\n\n{dup}\n"), &["-inputcap", "1"]),
        (
            "invalid value in second batch",
            "1\n\n\nx\n".to_string(),
            &["-inputcap", "1"],
        ),
        (
            "byte cap",
            format!("\"aaaa\"\n\n\n{dup}\n"),
            &["-json.inputcapbytes", "4"],
        ),
        (
            "bad escape",
            "1\n\n[1,\n\"\\x\"]\n".to_string(),
            &["-inputcap", "1"],
        ),
        (
            "spaces and tabs",
            format!("1\n \t\n\t{dup}\n"),
            &["-inputcap", "1"],
        ),
    ] {
        add(&format!("error line: {name}"), data.into_bytes(), flags);
    }
    // A batch whose first value's first non-whitespace byte isn't in the
    // read buffer when the batch starts: Go counts the blank lines before
    // it once.  With 524,283 x's, the string, its newline and two blank
    // lines end the 512 KiB buffer and the `{` is past it; with one x
    // fewer, the `{` is its last byte and Go counts them twice.
    let refill = |pad: usize| format!("\"{}\"\n\n\n{dup}\n", "x".repeat(pad)).into_bytes();
    for pad in [524_282, 524_283, 524_284] {
        add(
            &format!("error line: dup after a refill, {pad} x's"),
            refill(pad),
            &["-inputcap", "1"],
        );
    }
    // Nesting.
    let deep = |n: usize, inner: &str| "[".repeat(n) + inner + &"]".repeat(n) + "\n";
    add("depth 100", deep(100, "1").into_bytes(), &[]);
    add("depth 4095", deep(4095, "").into_bytes(), &[]);
    add("depth 4096", deep(4096, "").into_bytes(), &[]);
    add("depth 4097", deep(4097, "").into_bytes(), &[]);
    add("depth 4095 with comma", deep(4095, "1,2").into_bytes(), &[]);
    add("depth 4096 with comma", deep(4096, "1,2").into_bytes(), &[]);
    let deep_obj = |n: usize| "{\"a\":".repeat(n) + "1" + &"}".repeat(n) + "\n";
    add("object depth 2048", deep_obj(2048).into_bytes(), &[]);
    add("object depth 4095", deep_obj(4095).into_bytes(), &[]);
    add("object depth 4096", deep_obj(4096).into_bytes(), &[]);
    // Maps: the inputs of sio/jsonio/ztests/maps.yaml and variations.
    let lookup = |range: std::ops::Range<usize>| {
        let fields: Vec<String> = range.map(|i| format!("\"k{i}\":{{\"v\":{i}}}")).collect();
        format!(
            "{{\"lookup\":{{{}}},\"meta\":{{\"n\":64}}}}\n",
            fields.join(",")
        )
    };
    let one = lookup(0..64);
    let two = lookup(64..128) + &one;
    let many: String = (0..100)
        .map(|i| {
            format!(
                "{{\"id\":{i},\"stars\":{{\"a{i}\":1,\"b{i}\":\"x\",\"c{i}\":null}},\"langs\":{{\"go\":1}}}}\n"
            )
        })
        .collect();
    for (name, data) in [("one", &one), ("two", &two), ("many", &many)] {
        add(&format!("maps.yaml {name}"), data.clone().into_bytes(), &[]);
        add(
            &format!("maps.yaml {name} -json.maps"),
            data.clone().into_bytes(),
            &["-json.maps"],
        );
    }
    add(
        "maps across batches",
        many.clone().into_bytes(),
        &["-json.maps", "-inputcap", "7"],
    );
    add(
        "maps across byte batches",
        many.clone().into_bytes(),
        &["-json.maps", "-json.inputcapbytes", "1000"],
    );
    add(
        "maps 63 keys",
        lookup(0..63).repeat(2).into_bytes(),
        &["-json.maps"],
    );
    add(
        "maps 64 keys repeated",
        one.repeat(2).into_bytes(),
        &["-json.maps"],
    );
    // Key fraction boundary: 100 objects with 64 keys out of 640, each
    // key in 10 objects (a map), and one more key occurrence (not).
    let frac = |extra: bool| -> String {
        (0..100)
            .map(|i| {
                let mut keys: Vec<String> = (0..6)
                    .map(|j| format!("\"k{}\":{j}", (i + j * 11) % 64))
                    .collect();
                if i < 40 {
                    keys.push(format!("\"k{}\":\"s\"", (i + 66) % 64));
                }
                if extra && i == 99 {
                    keys.push("\"extra\":true".into());
                }
                let mut seen = HashSet::new();
                keys.retain(|k| seen.insert(k.split(':').next().unwrap().to_string()));
                format!("{{\"m\":{{{}}}}}\n", keys.join(","))
            })
            .collect()
    };
    add("maps fraction", frac(false).into_bytes(), &["-json.maps"]);
    add(
        "maps fraction extra",
        frac(true).into_bytes(),
        &["-json.maps"],
    );
    let nested: String = (0..10)
        .map(|i| {
            let inner: Vec<String> = (0..70)
                .map(|j| format!("\"x{}_{j}\":[{j},\"{j}\"]", i))
                .collect();
            format!(
                "[{{\"m\":{{{}}}}},{{\"m\":{{\"y{i}\":{{}}}}}},{{\"m\":{{}}}},[{{\"m\":null}}]]\n",
                inner.join(",")
            )
        })
        .collect();
    add(
        "maps nested in arrays",
        nested.into_bytes(),
        &["-json.maps"],
    );
    let map_of_maps: String = (0..3)
        .map(|i| {
            let outer: Vec<String> = (0..70)
                .map(|j| {
                    let inner: Vec<String> =
                        (0..70).map(|k| format!("\"i{i}_{j}_{k}\":{k}")).collect();
                    format!("\"o{i}_{j}\":{{{}}}", inner.join(","))
                })
                .collect();
            format!("{{{}}}\n", outer.join(","))
        })
        .collect();
    add(
        "maps of maps at the root",
        map_of_maps.into_bytes(),
        &["-json.maps"],
    );
    add(
        "maps dup key",
        (two.clone() + "{\"lookup\":{\"a\":1,\"a\":2}}\n").into_bytes(),
        &["-json.maps"],
    );
    add(
        "maps dup key in later batch",
        (two.clone() + "{\"lookup\":{\"a\":1,\"a\":2}}\n").into_bytes(),
        &["-json.maps", "-inputcap", "2"],
    );
    let mixed: String = (0..64)
        .map(|i| {
            let v = match i % 5 {
                0 => "1".to_string(),
                1 => "\"s\"".to_string(),
                2 => "[1,\"a\"]".to_string(),
                3 => "{\"z\":1}".to_string(),
                _ => "null".to_string(),
            };
            format!("{{\"m\":{{\"k{i}\":{v},\"j{i}\":1.5}}}}\n")
        })
        .collect();
    add("maps mixed values", mixed.into_bytes(), &["-json.maps"]);
    out
}

fn decode_bsup(b: &[u8]) -> Result<Vec<Value>, String> {
    let sctx = Context::new();
    let vals = decode_bsup_in(b, &sctx)?;
    vals.iter()
        .map(|v| v.defuse(&sctx).map_err(|e| e.to_string()))
        .collect()
}

/// Decodes BSUP `b` with its types in `sctx`.
fn decode_bsup_in(b: &[u8], sctx: &Context) -> Result<Vec<Value>, String> {
    let mut r = superdb::bsup::Reader::with_context(b, sctx.clone());
    let mut vals = Vec::new();
    loop {
        match r.next_value() {
            Ok(Some(v)) => vals.push(v),
            Ok(None) => return Ok(vals),
            Err(e) => return Err(format!("superdb can't decode Go's BSUP: {e}")),
        }
    }
}

fn debug_values(vals: &[Value]) -> Vec<String> {
    vals.iter().map(|v| format!("{v:?}")).collect()
}

/// The input cap and reader options that `input`'s flags select.
fn reader_opts(input: &Input) -> (usize, ReaderOpts) {
    let mut opts = ReaderOpts::default();
    let mut input_cap = 0;
    let flags = reader_flags(&input.flags);
    let mut it = flags.iter();
    while let Some(f) = it.next() {
        match f.as_str() {
            "-json.maps" => opts.maps = true,
            "-json.inputcapbytes" => opts.input_cap_bytes = it.next().unwrap().parse().unwrap(),
            "-inputcap" => input_cap = it.next().unwrap().parse().unwrap(),
            _ => {}
        }
    }
    (input_cap, opts)
}

fn rust_read(input: &Input) -> (Vec<Value>, Option<String>) {
    let (input_cap, opts) = reader_opts(input);
    let mut r = Reader::new(&input.data[..], input_cap, opts);
    let mut values = Vec::new();
    loop {
        match r.read() {
            Ok(Some(v)) => values.push(v),
            Ok(None) => return (values, None),
            Err(e) => return (values, Some(e.to_string())),
        }
    }
}

/// How Go's reader splits an input into values and batches, and where
/// its first error is, found without Rust's [`Reader`].
struct Split {
    /// For each batch (as Go's `readBatch` makes them), the index of its
    /// first value and how many newlines Go's `preorderErr` counts twice
    /// for it: the newlines before the first value when its first
    /// non-whitespace byte is already in the read buffer as the batch
    /// starts (Go's `lineNumber` counts them in the batch's start line).
    /// The last batch may be one an error ends before any value.
    batches: Vec<(usize, usize)>,
    /// The index of the first value that fails to parse, found by reading
    /// each value on its own.
    parse_error: Option<usize>,
    /// The number of values before the value reader's error, if it has
    /// one.
    reader_error: Option<usize>,
}

/// Splits `input` as Go's reader does (see [`Split`]).
fn split(input: &Input) -> Split {
    let (input_cap, opts) = reader_opts(input);
    let input_cap = if input_cap == 0 {
        DEFAULT_INPUT_CAP
    } else {
        input_cap
    };
    let byte_cap = match opts.input_cap_bytes {
        0 => DEFAULT_BYTE_CAP,
        n => n,
    };
    let mut r = ValReader::new(&input.data[..]);
    let mut out = Split {
        batches: Vec::new(),
        parse_error: None,
        reader_error: None,
    };
    let mut idx = 0;
    loop {
        let mut bytes = 0;
        let doubled = r.line_number() - r.position_line();
        for n in 0..input_cap {
            match r.next() {
                Ok(Some(b)) => {
                    if n == 0 {
                        out.batches.push((idx, doubled));
                    }
                    if out.parse_error.is_none() && fails_alone(b) {
                        out.parse_error = Some(idx);
                    }
                    idx += 1;
                    bytes += b.len();
                    if bytes >= byte_cap {
                        break;
                    }
                }
                Ok(None) => return out,
                Err(_) => {
                    if n == 0 {
                        out.batches.push((idx, 0));
                    }
                    out.reader_error = Some(idx);
                    return out;
                }
            }
        }
    }
}

/// Whether reading the value `b` (from [`ValReader`]) on its own fails.
fn fails_alone(b: &[u8]) -> bool {
    let mut r = Reader::new(b, 0, ReaderOpts::default());
    loop {
        match r.read() {
            Ok(Some(_)) => {}
            Ok(None) => return false,
            Err(_) => return true,
        }
    }
}

/// A Go reader bug that Rust fixes, so Go's output differs as computed by
/// `go_expected` (see port/DIVERGENCES.md).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum GoBug {
    /// Go discards the values of an error's batch that precede the error.
    DiscardedValues,
    /// Go counts the newlines before a batch's first value twice in the
    /// line number of an error found while parsing a value of the batch,
    /// when that value's first non-whitespace byte is in the read buffer as
    /// the batch starts.
    ErrorLine,
}

/// Go's output for `input` computed from Rust's (`n` values and `err`):
/// how many of the values Go returns, Go's error, and the Go bugs that make
/// them differ.  Fails if Rust's error isn't in the value [`split`] finds
/// it in, which Rust's values must all precede.
fn go_expected(
    input: &Input,
    n: usize,
    err: &Option<String>,
) -> Result<(usize, Option<String>, Vec<GoBug>), String> {
    let Some(err) = err else {
        return Ok((n, None, Vec::new()));
    };
    let split = split(input);
    // Errors the value reader finds (rather than the parser) have the right
    // line in Go.
    let from_parser = !err.ends_with(": invalid JSON value")
        && !err.ends_with(": value exceeded max buffer size");
    // The parser's first error comes first unless the value reader fails
    // before reaching its value.
    let want = match (split.parse_error, split.reader_error) {
        (Some(p), Some(r)) if r <= p => (false, r),
        (Some(p), _) => (true, p),
        (None, Some(r)) => (false, r),
        (None, None) => {
            return Err(format!(
                "  Rust's error {err:?} where the reference finds none"
            ));
        }
    };
    if (from_parser, n) != want {
        return Err(format!(
            "  Rust returned {n} values and {} error, where the reference finds a {} \
             error in value {}",
            if from_parser {
                "a parse"
            } else {
                "a value reader"
            },
            if want.0 { "parse" } else { "value reader" },
            want.1
        ));
    }
    let &(first, doubled) = split
        .batches
        .iter()
        .rev()
        .find(|(first, _)| *first <= n)
        .expect("a batch with the error");
    let mut bugs = Vec::new();
    if first < n {
        bugs.push(GoBug::DiscardedValues);
    }
    let mut go_err = err.clone();
    if from_parser && doubled > 0 {
        let rest = err.strip_prefix("line ").unwrap();
        let (line, msg) = rest.split_once(": ").unwrap();
        let line: usize = line.parse().unwrap();
        go_err = format!("line {}: {msg}", line + doubled);
        bugs.push(GoBug::ErrorLine);
    }
    Ok((first, Some(go_err), bugs))
}

/// Inputs with the same bytes and flags are read once.
fn dedup(inputs: Vec<Input>) -> Vec<Input> {
    let mut seen = HashSet::new();
    inputs
        .into_iter()
        .filter(|i| seen.insert((i.data.clone(), reader_flags(&i.flags))))
        .collect()
}

/// How a reader comparison came out.
enum ReadOutcome {
    /// The values and error match Go's, or differ from them only by the
    /// Go bugs listed; the string says how the values were compared, and
    /// the bool whether there was an error.
    Match(&'static str, bool, Vec<GoBug>),
    Mismatch(String),
}

/// Compares reading `input` with Go and Rust.
///
/// Go's error and values must be those `go_expected` computes from Rust's
/// (usually the same), with the values equal in one of these
/// representations of Go's:
///
/// * Go's BSUP (`-f bsup -rows`) decoded and defused by superdb.
/// * Go's SUP (`-s`), which Go's writer defuses, read back by Go as BSUP,
///   for when superdb can't decode Go's BSUP: Go writes strings and field
///   names of invalid UTF-8 into BSUP, which superdb rejects.  (Go's SUP
///   loses the sign of -0.0, so this misses some values that match.)
/// * When superdb can't decode either (e.g., values nested too deeply),
///   Go's `-j` output compared with the Rust writer's for the Rust values.
fn compare_read(env: &Env, input: &Input) -> ReadOutcome {
    let (rust_values, rust_error) = rust_read(input);
    let (keep, want_error, bugs) = match go_expected(input, rust_values.len(), &rust_error) {
        Ok(expected) => expected,
        Err(e) => return ReadOutcome::Mismatch(e),
    };
    let rust_values = &rust_values[..keep];
    let rust = debug_values(rust_values);
    let flags = reader_flags(&input.flags);
    let go_args = |out: &[&'static str]| {
        let mut args: Vec<&str> = vec!["-i", "json"];
        args.extend(flags.iter().map(String::as_str));
        args.extend(out);
        args.push("-");
        run(&env.sup, &args, &input.data)
    };
    let direct = go_args(&["-f", "bsup", "-rows"]);
    let go_error = (!direct.ok).then(|| {
        let msg = direct.stderr.trim_end();
        msg.strip_prefix("stdio:stdin: ").unwrap_or(msg).to_string()
    });
    if go_error != want_error {
        return ReadOutcome::Mismatch(format!(
            "  go error:   {go_error:?}\n  rust error: {rust_error:?} (Go's expected: {want_error:?})"
        ));
    }
    let is_err = go_error.is_some();
    let mut decoded = Vec::new();
    match decode_bsup(&direct.stdout) {
        Ok(v) if debug_values(&v) == rust => return ReadOutcome::Match("BSUP", is_err, bugs),
        Ok(v) => decoded.push(debug_values(&v)),
        Err(_) => {}
    }
    let sup = go_args(&["-s"]);
    let bsup = run(
        &env.sup,
        &["-i", "sup", "-f", "bsup", "-rows", "-"],
        &sup.stdout,
    );
    match decode_bsup(&bsup.stdout) {
        Ok(v) if bsup.ok && debug_values(&v) == rust => {
            return ReadOutcome::Match("SUP round trip", is_err, bugs);
        }
        Ok(v) if bsup.ok => decoded.push(debug_values(&v)),
        _ => {}
    }
    if decoded.is_empty() {
        let json = go_args(&["-j"]);
        let mut w = Writer::new(Vec::new(), WriterOpts::default());
        for v in rust_values {
            w.write(v).unwrap();
        }
        if json.stdout == w.into_inner() {
            return ReadOutcome::Match(
                "JSON text (superdb can't decode Go's values)",
                is_err,
                bugs,
            );
        }
        return ReadOutcome::Mismatch(
            "  superdb can't decode Go's values and the JSON text differs".into(),
        );
    }
    let go = &decoded[0];
    let i = (0..go.len().max(rust.len()))
        .find(|&i| go.get(i) != rust.get(i))
        .unwrap();
    let none = "<none>".to_string();
    ReadOutcome::Mismatch(format!(
        "  {} Go values, {} Rust values, first difference at value {i}:\n  go:   {}\n  rust: {}",
        go.len(),
        rust.len(),
        cut(go.get(i).unwrap_or(&none), 600),
        cut(rust.get(i).unwrap_or(&none), 600)
    ))
}

/// A mismatch whose cause is known and recorded in port/DIVERGENCES.md.
fn known_reader_mismatch(input: &Input) -> Option<&'static str> {
    for (name, why) in [
        (
            "sio/anyio/ztests/bom.yaml",
            "a byte order mark, which Go's anyio removes",
        ),
        (
            // The same input, read under this name if the ztest isn't in
            // the sample.
            "reader-cases.txt: bom",
            "a byte order mark, which Go's anyio removes",
        ),
        (
            "sio/anyio/ztests/ndjson-gz.yaml",
            "gzip, which Go's anyio decompresses",
        ),
        (
            "invalid utf8 keys collide",
            "invalid UTF-8 keys that collide as U+FFFD, an error in Rust",
        ),
        (
            "sonic bug:",
            "sonic misreads a top-level string with a multiple of 64 bytes in the buffer",
        ),
    ] {
        if input.name.contains(name) {
            return Some(why);
        }
    }
    None
}

#[test]
fn reader_matches_go() {
    let Some(env) = env("reader_matches_go") else {
        return;
    };
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let mut ztests = ztest_inputs(&env.src);
    superdb_testutil::sample(&mut ztests, 10, |i| i.name.clone());
    let mut files = Vec::new();
    for rel in [
        "book/src/tutorials/prs.json",
        "service/testdata/auth-public-jwks.json",
    ] {
        // The book is at the top of the workspace, beside ztests/.
        let path = match rel.strip_prefix("book/") {
            Some(_) => env.src.join("..").join(rel),
            None => env.src.join(rel),
        };
        if let Ok(data) = std::fs::read(path) {
            files.push(Input {
                name: rel.to_string(),
                data,
                flags: Vec::new(),
            });
        }
    }
    let cases = file_cases(&data_dir.join("reader-cases.txt"));
    let generated = generated_cases();
    let counts = format!(
        "{} ztest inputs, {} files, {} reader-cases.txt cases, {} generated",
        ztests.len(),
        files.len(),
        cases.len(),
        generated.len()
    );
    let inputs = dedup(
        ztests
            .into_iter()
            .chain(files)
            .chain(cases)
            .chain(generated)
            .collect(),
    );

    let results = parallel(&inputs, |input| compare_read(&env, input));

    let mut matched: BTreeMap<&str, usize> = BTreeMap::new();
    let mut with_errors = 0;
    let mut known: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut expected: BTreeMap<&Vec<GoBug>, usize> = BTreeMap::new();
    let mut failures = Vec::new();
    for (input, r) in inputs.iter().zip(&results) {
        match r {
            ReadOutcome::Match(how, is_err, bugs) => {
                *matched.entry(how).or_default() += 1;
                if *is_err {
                    with_errors += 1;
                }
                if !bugs.is_empty() {
                    *expected.entry(bugs).or_default() += 1;
                }
            }
            ReadOutcome::Mismatch(diff) => match known_reader_mismatch(input) {
                Some(why) => known.entry(why).or_default().push(&input.name),
                None => failures.push(format!("{}\n{diff}", input.name)),
            },
        }
    }
    report!(
        "reader_matches_go: {} inputs ({counts}; deduplicated), {} match Go \
         ({with_errors} of them with an error; {} of them only as expected from \
         Go bugs Rust fixes), {} known mismatches, {} unexplained",
        inputs.len(),
        matched.values().sum::<usize>(),
        expected.values().sum::<usize>(),
        known.values().map(Vec::len).sum::<usize>(),
        failures.len()
    );
    for (how, n) in &matched {
        report!("  matched by {how}: {n}");
    }
    for (bugs, n) in &expected {
        report!("  expected difference, {bugs:?}: {n}");
    }
    for (why, names) in &known {
        report!("  known: {why}: {}", names.len());
        for n in names {
            report!("    {n}");
        }
    }
    assert!(
        failures.is_empty(),
        "{} reader mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The JSON output modes compared: Go's flags and the Rust writer's
/// options.
const MODES: [(&[&str], usize); 4] = [
    (&["-j"], 0),
    (&["-J"], 2),
    (&["-f", "json", "-pretty", "4"], 4),
    (&["-f", "json", "-pretty", "1"], 1),
];

enum WriteOutcome {
    /// Go couldn't read the input.
    NotRead,
    /// superdb couldn't decode Go's BSUP.
    Undecodable(String),
    /// The output of each mode: whether it matched, and if not, Go's and
    /// Rust's.
    Compared(Vec<Option<(String, String)>>),
}

fn compare_write(env: &Env, input: &Input) -> WriteOutcome {
    let in_flags = input_flags(&input.flags);
    let in_flags: Vec<&str> = in_flags.iter().map(String::as_str).collect();
    let mut args = in_flags.clone();
    args.extend(["-f", "bsup", "-rows", "-"]);
    let out = run(&env.sup, &args, &input.data);
    if !out.ok {
        return WriteOutcome::NotRead;
    }
    // Go's writer sees defused values (Go's anyio puts a defuser in front
    // of it).
    let values = match decode_bsup(&out.stdout) {
        Ok(v) => v,
        Err(e) => return WriteOutcome::Undecodable(e),
    };
    let mut results = Vec::new();
    for (mode, pretty) in MODES {
        let mut args = in_flags.clone();
        args.extend(mode);
        args.push("-");
        let go = run(&env.sup, &args, &input.data);
        let go_text = if go.ok {
            String::from_utf8_lossy(&go.stdout).into_owned()
        } else {
            format!(
                "{}error: {}",
                String::from_utf8_lossy(&go.stdout),
                go.stderr.trim_end()
            )
        };
        let mut w = Writer::new(
            Vec::new(),
            WriterOpts {
                pretty,
                ..Default::default()
            },
        );
        let mut err = None;
        for v in &values {
            if let Err(e) = w.write(v) {
                err = Some(e.to_string());
                break;
            }
        }
        let mut rust_text = String::from_utf8_lossy(&w.into_inner()).into_owned();
        if let Some(e) = err {
            rust_text.push_str(&format!("error: {e}"));
        }
        if go.ok && go_text == rust_text {
            results.push(None);
        } else {
            results.push(Some((go_text, rust_text)));
        }
    }
    WriteOutcome::Compared(results)
}

#[test]
fn writer_matches_go() {
    let Some(env) = env("writer_matches_go") else {
        return;
    };
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let superdb_data = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../superdb/tests/data");
    let mut inputs = ztest_inputs(&env.src);
    superdb_testutil::sample(&mut inputs, 10, |i| i.name.clone());
    let nztests = inputs.len();
    let mut nfiles = 0;
    for dir in [&superdb_data, &data_dir] {
        let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                let name = p.file_name().unwrap().to_string_lossy();
                name.ends_with(".bsup")
                    || (name.ends_with(".sup") && !name.ends_with(".expected.sup"))
                    || name.starts_with("writer-")
            })
            .collect();
        paths.sort();
        for p in paths {
            nfiles += 1;
            inputs.push(Input {
                name: p.file_name().unwrap().to_string_lossy().into_owned(),
                data: std::fs::read(&p).unwrap(),
                flags: Vec::new(),
            });
        }
    }
    let inputs = dedup(inputs);

    let results = parallel(&inputs, |input| compare_write(&env, input));

    let mut not_read = 0;
    let mut undecodable = Vec::new();
    let mut compared = 0;
    let mut matched_inputs = 0;
    let mut mode_matches = [0; MODES.len()];
    let mut go_panics = 0;
    let mut failures = Vec::new();
    for (input, r) in inputs.iter().zip(&results) {
        match r {
            WriteOutcome::NotRead => not_read += 1,
            WriteOutcome::Undecodable(e) => undecodable.push(format!("{}: {e}", input.name)),
            WriteOutcome::Compared(modes) => {
                compared += 1;
                if modes.iter().all(Option::is_none) {
                    matched_inputs += 1;
                }
                // Go's mapKey panics on map keys of named primitive (but not
                // string), union or enum types (see port/DIVERGENCES.md).
                let go_panic =
                    |go: &str| go.contains("error: panic: ") && go.contains("jsonio.mapKey");
                if modes
                    .iter()
                    .any(|m| matches!(m, Some((go, _)) if go_panic(go)))
                {
                    go_panics += 1;
                }
                for (i, m) in modes.iter().enumerate() {
                    match m {
                        None => mode_matches[i] += 1,
                        Some((go, _)) if go_panic(go) => {}
                        Some((go, rust)) => failures.push(format!(
                            "{} ({})\n{}",
                            input.name,
                            MODES[i].0.join(" "),
                            first_diff(go, rust)
                        )),
                    }
                }
            }
        }
    }
    report!(
        "writer_matches_go: {} inputs ({nztests} ztest inputs, {nfiles} files; deduplicated), \
         {not_read} not readable by Go, {} not decodable by superdb, {compared} compared: \
         {matched_inputs} match in every mode, per mode {:?} of {compared}, \
         {go_panics} where Go panics on a named map key, {} mismatches",
        inputs.len(),
        undecodable.len(),
        mode_matches,
        failures.len()
    );
    for u in &undecodable {
        report!("  undecodable: {u}");
    }
    assert!(
        failures.is_empty(),
        "{} writer mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The first line where `go` and `rust` differ.
fn first_diff(go: &str, rust: &str) -> String {
    let (g, r): (Vec<&str>, Vec<&str>) = (go.lines().collect(), rust.lines().collect());
    for i in 0..g.len().max(r.len()) {
        let (a, b) = (
            g.get(i).copied().unwrap_or("<none>"),
            r.get(i).copied().unwrap_or("<none>"),
        );
        if a != b {
            return format!(
                "  line {}\n  go:   {}\n  rust: {}",
                i + 1,
                cut(a, 400),
                cut(b, 400)
            );
        }
    }
    "  (only a final newline differs)".into()
}

/// `s` cut to at most about `n` bytes.
fn cut(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let mut end = n;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

/// superdb reads the BSUP Go writes from values nested up to `MAX_DEPTH`
/// deep, in rows and in column frames, though the fused types in its
/// frame headers are nested about twice as deep, and superdb writes the
/// same values.
#[test]
fn deep_fused_types() {
    let Some(env) = env("deep_fused_types") else {
        return;
    };
    let nest = |leaf: &str, n: usize| "[".repeat(n) + leaf + &"]".repeat(n);
    let inputs = [
        vec![nest("1", 5000), nest("\"s\"", 5000)],
        vec![nest("1", superdb::MAX_DEPTH - 1), "2".to_string()],
    ];
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(move || {
            for lines in inputs {
                let sctx = Context::new();
                let vals: Vec<Value> = lines
                    .iter()
                    .map(|l| superdb::sup::parse_value(&sctx, l).unwrap())
                    .collect();
                let text = lines.join("\n") + "\n";
                let what = format!("{} values {} deep", lines.len(), lines[0].len() / 2);
                for rows in [true, false] {
                    let mut args = vec!["-i", "sup", "-f", "bsup"];
                    if rows {
                        args.push("-rows");
                    }
                    args.push("-");
                    let out = run(&env.sup, &args, text.as_bytes());
                    assert!(out.ok, "Go failed: {}", out.stderr);
                    let got = decode_bsup(&out.stdout)
                        .unwrap_or_else(|e| panic!("{what}, rows {rows}: {e}"));
                    let got: Vec<String> = got.iter().map(superdb::sup::format_value).collect();
                    assert!(got == lines, "{what}, rows {rows}: Go's values differ");
                    let opts = superdb::bsup::WriterOptions {
                        column_frames: !rows,
                        ..Default::default()
                    };
                    let mut w = superdb::bsup::Writer::with_options(Vec::new(), opts);
                    for v in &vals {
                        w.write_value(v).unwrap();
                    }
                    let b = w
                        .finish()
                        .unwrap_or_else(|e| panic!("{what}, rows {rows}: {e}"));
                    let got = decode_bsup(&b).unwrap();
                    let got: Vec<String> = got.iter().map(superdb::sup::format_value).collect();
                    assert!(got == lines, "{what}, rows {rows}: Rust's values differ");
                }
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

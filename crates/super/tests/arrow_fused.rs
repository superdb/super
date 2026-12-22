//! The Arrow IPC stream (`-f arrows`) and Parquet (`-f parquet`) writers
//! of the Rust `super` command against Go's, on fused and
//! super-structured values.
//!
//! `crates/superdb-sio/tests/arrowparquet.rs` covers the writers on
//! values of one type at a time.  This test covers what a query hands
//! them: random records of many shapes (unions, optional fields, nulls,
//! nested records and arrays of mixed types) through `fuse` (with and
//! without `-superfused`) or as they are.  Both binaries write each case
//! in each format; their errors must match, and a panic is a failure
//! whatever Go does.  When both write, each binary reads both files (as
//! BSUP, decoded and defused here) and all four reads must agree.
//!
//! It runs `$SUPER` (the pinned Go `super`).  Without `SUPER` it reports
//! that it skipped and passes.  `ARROW_FUSED_FILTER`, if set, keeps only
//! the case of that name, and `ARROW_FUSED_DUMP`, a directory, gets the
//! input of each case run.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use superdb::{Context, Type, Value};
use superdb_vector::types::{TypeView, view};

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

const NAMES: &[&str] = &["a", "b", "c", "x"];

/// A random SUP value.  Shallow values are scalars; deeper ones may be
/// records, arrays of mixed types, or values of explicit unions.
fn value(rng: &mut Rng, depth: usize) -> String {
    let n = if depth == 0 { 9 } else { 14 };
    match rng.below(n) {
        0 => rng.pick(&["1", "-5", "100", "0"]).to_string(),
        1 => rng.pick(&["\"s\"", "\"\"", "\"é\""]).to_string(),
        2 => rng.pick(&["true", "false"]).to_string(),
        3 => "null".to_string(),
        4 => rng.pick(&["1.5", "-0.", "1e+100"]).to_string(),
        5 => rng
            .pick(&["10.0.0.1", "2020-01-01T00:00:00Z", "1s", "0x0102"])
            .to_string(),
        6 => rng
            .pick(&["7::uint8", "3::int32", "2::float32"])
            .to_string(),
        // Values of explicit unions, nullable or not.
        7 => rng
            .pick(&[
                "1::(int64|string)",
                "\"u\"::(int64|string)",
                "null::(int64|null)",
                "2::(int64|null)",
                "null::(int64|string|null)",
                "true::(bool|string|null)",
            ])
            .to_string(),
        8 => rng
            .pick(&["null::(string|null)", "null::(float64|null)"])
            .to_string(),
        9 | 10 => record(rng, depth - 1),
        11 | 12 => {
            let e: Vec<String> = (0..rng.below(4)).map(|_| value(rng, depth - 1)).collect();
            if e.is_empty() {
                rng.pick(&["[]::[int64]", "[]::[string]"]).to_string()
            } else {
                format!("[{}]", e.join(","))
            }
        }
        _ => format!("set[{}]", value(rng, 0)),
    }
}

/// A random record: fields from a few names, now and then optional
/// (present or absent).
fn record(rng: &mut Rng, depth: usize) -> String {
    let mut fields: Vec<String> = Vec::new();
    let mut used = Vec::new();
    for _ in 0..rng.below(4) {
        let n = *rng.pick(NAMES);
        if used.contains(&n) {
            continue;
        }
        used.push(n);
        if rng.chance(12) {
            let v = if rng.chance(50) {
                rng.pick(&["none::int64", "none::string"]).to_string()
            } else {
                rng.pick(&["1", "\"o\"", "false"]).to_string()
            };
            fields.push(format!("{n}?:{v}"));
        } else {
            fields.push(format!("{n}:{}", value(rng, depth)));
        }
    }
    format!("{{{}}}", fields.join(","))
}

/// A random JSON value: objects and arrays of mixed types, which the
/// JSON reader makes fused vectors of.
fn json_value(rng: &mut Rng, depth: usize) -> String {
    let n = if depth == 0 { 6 } else { 9 };
    match rng.below(n) {
        0 => rng.pick(&["1", "-5", "100", "0"]).to_string(),
        1 => rng.pick(&["1.5", "-0.25", "1e+100"]).to_string(),
        2 => rng.pick(&["\"s\"", "\"\"", "\"é\""]).to_string(),
        3 => rng.pick(&["true", "false"]).to_string(),
        4 | 5 => "null".to_string(),
        6 | 7 => json_object(rng, depth - 1),
        _ => {
            let e: Vec<String> = (0..rng.below(4))
                .map(|_| json_value(rng, depth - 1))
                .collect();
            format!("[{}]", e.join(","))
        }
    }
}

fn json_object(rng: &mut Rng, depth: usize) -> String {
    let mut fields: Vec<String> = Vec::new();
    let mut used = Vec::new();
    for _ in 0..rng.below(4) {
        let n = *rng.pick(NAMES);
        if !used.contains(&n) {
            used.push(n);
            fields.push(format!("\"{n}\":{}", json_value(rng, depth)));
        }
    }
    format!("{{{}}}", fields.join(","))
}

/// Shapes in which field `n` is optional with values of two types and
/// absent, so `fuse` makes an option of a union inside a union
/// (`missing|option(int64|string)`): a union child that's a union in
/// Arrow.
fn optional_family(rng: &mut Rng) -> Vec<String> {
    const VALS: &[&str] = &["1", "\"o\"", "false", "1.5", "[1]", "{y:1}", "none::int64"];
    let n = *rng.pick(NAMES);
    let mut shapes = vec![
        format!("{{{n}?:{}}}", rng.pick(VALS)),
        format!("{{{n}?:{}}}", rng.pick(VALS)),
        "{}".to_string(),
    ];
    if rng.chance(50) {
        shapes.push(format!("{{{n}:{}}}", value(rng, 1)));
    }
    if rng.chance(50) {
        shapes.push(record(rng, 1));
    }
    shapes
}

struct Case {
    name: String,
    /// The flags before `-f`.
    flags: Vec<&'static str>,
    query: &'static str,
    input: String,
}

/// 200 random cases (1,500 with SUPER_TEST_SCALE=full).  Most have a
/// few records; some have enough that the writers split them into
/// several record batches.  A quarter are JSON (`-i json`), whose
/// reader gives fused vectors; some are shapes of an optional field.
fn cases() -> Vec<Case> {
    let mut rng = Rng(0x5eed_f05e_a770_0001);
    let mut out = Vec::new();
    for i in 0..superdb_testutil::scaled(200, 1500) {
        let n = match rng.below(12) {
            0 => 1100 + rng.below(1000),
            _ => rng.below(6) + 1,
        };
        // Records of a few shapes, repeated, so fusion has work to do.
        let json = rng.chance(25);
        let shapes: Vec<String> = if json {
            (0..rng.below(4) + 1)
                .map(|_| json_object(&mut rng, 2))
                .collect()
        } else if rng.chance(20) {
            optional_family(&mut rng)
        } else {
            (0..rng.below(4) + 1).map(|_| record(&mut rng, 2)).collect()
        };
        let mut input = String::new();
        for _ in 0..n {
            input.push_str(rng.pick(&shapes));
            input.push('\n');
        }
        let (mut flags, query) = match rng.below(10) {
            0..=5 => (vec![], "fuse"),
            6..=8 => (vec!["-superfused"], "fuse"),
            _ => (vec![], "pass"),
        };
        if json {
            flags.extend(["-i", "json"]);
        }
        out.push(Case {
            name: format!("fused#{i}"),
            flags,
            query,
            input,
        });
    }
    out
}

struct Run {
    stdout: Vec<u8>,
    stderr: String,
    ok: bool,
}

fn run(bin: &Path, args: &[&str], stdin: &[u8]) -> Run {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("running super");
    let mut w = child.stdin.take().unwrap();
    let input = stdin.to_vec();
    let feeder = std::thread::spawn(move || {
        let _ = w.write_all(&input);
    });
    let out = child.wait_with_output().unwrap();
    feeder.join().unwrap();
    Run {
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        ok: out.status.success(),
    }
}

/// The values a binary reads from a file, each as the Debug form of the
/// defused value, or its error.
type Read = Result<Vec<String>, String>;

fn read(bin: &Path, path: &Path, format: &str) -> Read {
    let r = run(
        bin,
        &["-i", format, "-f", "bsup", path.to_str().unwrap()],
        b"",
    );
    if !r.ok {
        return Err(r.stderr);
    }
    let sctx = Context::new();
    let mut rd = superdb::bsup::Reader::with_context(&r.stdout[..], sctx.clone());
    let mut vals = Vec::new();
    while let Some(v) = rd.next_value().map_err(|e| format!("decoding BSUP: {e}"))? {
        vals.push(debug(&sctx, v));
    }
    Ok(vals)
}

fn debug(sctx: &Context, v: Value) -> String {
    format!("{:?}", v.defuse(sctx).unwrap())
}

/// JSON lines as values, each record's null fields dropped: Arrow has no
/// missing, so a field JSON leaves out (missing, or none) reads back as
/// null.
fn json_values(out: &[u8]) -> Vec<serde_json::Value> {
    fn drop_nulls(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::Object(m) => {
                m.retain(|_, v| !v.is_null());
                m.values_mut().for_each(drop_nulls);
            }
            serde_json::Value::Array(a) => a.iter_mut().for_each(drop_nulls),
            _ => {}
        }
    }
    String::from_utf8_lossy(out)
        .lines()
        .map(|l| {
            let mut v = serde_json::from_str(l).unwrap_or(serde_json::Value::String(l.into()));
            drop_nulls(&mut v);
            v
        })
        .collect()
}

fn panicked(stderr: &str) -> bool {
    stderr.contains("panicked") || stderr.contains("panic:")
}

/// A mismatch that's a known Go bug (port/DIVERGENCES.md): Go's Arrow
/// writer takes a union of one type, options and nulls (`int64|option
/// (int64)`, `bool|option(string)|missing`) for a nullable field of the
/// one type, and writes each option's value as a value of that type:
/// garbage, or a panic.  In other unions with an option member
/// (`missing|option(int64)`, `bool|string|null|option(int64)`), it writes
/// an option's none as a zero, as it does the none of an option of a union
/// (`option(int64|{y:int64})`), a zero of the union's first child.
const OPTION_IN_UNION: &str = "Go writes an option in or of a union wrong";

/// A known Go bug (port/DIVERGENCES.md): Go's Arrow reader keeps one
/// mapping of union children to members per super type, so of two dense
/// unions of one super type with their children in different orders (Rust
/// writes `string|option(int64)` as [utf8, int64] beside an `int64|string`
/// of [int64, utf8]), one reads wrong.  Go's writer never orders them so.
const GO_READER_UNION_ORDER: &str = "Go's Arrow reader misreads unions of one type in two orders";

/// Whether the Arrow IPC stream `ipc` has two dense unions whose children
/// are of the same types in different orders (see
/// [`GO_READER_UNION_ORDER`]).
fn permuted_unions(ipc: &[u8]) -> bool {
    use arrow_schema::DataType as D;
    fn unions(dt: &D, out: &mut Vec<Vec<String>>) {
        match dt {
            D::Union(fs, _) => {
                out.push(fs.iter().map(|(_, f)| f.data_type().to_string()).collect());
                fs.iter().for_each(|(_, f)| unions(f.data_type(), out));
            }
            D::Struct(fs) => fs.iter().for_each(|f| unions(f.data_type(), out)),
            D::List(e) | D::LargeList(e) | D::FixedSizeList(e, _) | D::Map(e, _) => {
                unions(e.data_type(), out)
            }
            _ => {}
        }
    }
    let Ok(r) = arrow_ipc::reader::StreamReader::try_new(std::io::Cursor::new(ipc), None) else {
        return false;
    };
    let mut all = Vec::new();
    for f in r.schema().fields() {
        unions(f.data_type(), &mut all);
    }
    all.iter().any(|a| {
        all.iter().any(|b| {
            let (mut sa, mut sb) = (a.clone(), b.clone());
            sa.sort();
            sb.sort();
            a != b && sa == sb
        })
    })
}

/// A known Go bug (port/DIVERGENCES.md): Go's Arrow reader panics on a
/// nullable union field (`x?:(int64|string)`) and on a union child that's
/// itself a union (`missing|option(int64|string)`).
const GO_READER_PANICS: &str = "Go's Arrow reader panics on a nullable or nested union";

/// Whether the values Go's query gives have a union of the kind
/// [`OPTION_IN_UNION`] is about.
fn has_option_in_union(go: &Path, case: &Case) -> bool {
    let mut args = case.flags.clone();
    args.extend(["-f", "bsup", "-c", case.query, "-"]);
    let r = run(go, &args, case.input.as_bytes());
    let sctx = Context::new();
    let mut rd = superdb::bsup::Reader::with_context(&r.stdout[..], sctx.clone());
    let mut found = false;
    while let Ok(Some(v)) = rd.next_value() {
        found |= option_in_union(&v.typ(&sctx));
    }
    found
}

fn option_in_union(t: &Type) -> bool {
    match view(t) {
        TypeView::Union(members) => {
            members.iter().any(Type::is_option_type) || members.iter().any(option_in_union)
        }
        TypeView::Record(fields) => fields.iter().any(|f| option_in_union(&f.ty)),
        TypeView::Option(t) => matches!(view(t.under()), TypeView::Union(_)) || option_in_union(t),
        TypeView::Array(t) | TypeView::Set(t) | TypeView::Named(_, t) => option_in_union(t),
        TypeView::Map(k, v) => option_in_union(k) || option_in_union(v),
        _ => false,
    }
}

/// The outcome of a case-format: `None` if it passes, else the known Go
/// bug it is or what's wrong.
enum Outcome {
    Pass,
    Known(&'static str),
    Fail(String),
}

fn check(go: &Path, rust: &Path, dir: &Path, case: &Case, format: &str) -> Outcome {
    let mut args = case.flags.clone();
    args.extend(["-f", format, "-c", case.query, "-"]);
    let g = run(go, &args, case.input.as_bytes());
    let r = run(rust, &args, case.input.as_bytes());
    if panicked(&r.stderr) {
        return Outcome::Fail(format!("Rust panics writing:\n{}", r.stderr));
    }
    // With the Go bug, only Rust's own consistency is checked: each
    // file reads the same in both readers (Go's file as Go wrote it).
    let known = || has_option_in_union(go, case);
    // Excused, Rust's read of its own file must still be the query's
    // values, so an excuse can't hide a Rust bug.
    let rust_ok = || -> Result<(), String> {
        if !r.ok {
            // Rust writes a union, which Parquet can't hold, where Go
            // writes garbage (port/DIVERGENCES.md).
            if format == "parquet" && r.stderr.contains("support for DENSE_UNION") {
                return Ok(());
            }
            return Err(format!("Rust fails to write: {}", r.stderr));
        }
        let rp = dir.join(format!("{}-rust-want.{format}", case.name));
        std::fs::write(&rp, &r.stdout).unwrap();
        let got = run(rust, &["-i", format, "-j", rp.to_str().unwrap()], b"");
        let _ = std::fs::remove_file(&rp);
        let mut args = case.flags.clone();
        args.extend(["-j", "-c", case.query, "-"]);
        let want = run(rust, &args, case.input.as_bytes());
        if got.ok && want.ok && json_values(&got.stdout) == json_values(&want.stdout) {
            return Ok(());
        }
        let (g, w) = (
            String::from_utf8_lossy(&got.stdout),
            String::from_utf8_lossy(&want.stdout),
        );
        let i = g
            .lines()
            .zip(w.lines())
            .position(|(a, b)| a != b)
            .unwrap_or(0);
        Err(format!(
            "Rust's read of its own file isn't the query's values (record {i})\n  got:  {}\n  want: {}\n{}",
            g.lines().nth(i).unwrap_or(""),
            w.lines().nth(i).unwrap_or(""),
            got.stderr
        ))
    };
    let gp = dir.join(format!("{}-go.{format}", case.name));
    let rp = dir.join(format!("{}-rust.{format}", case.name));
    let mismatch = match (g.ok, r.ok) {
        (false, false) => (g.stderr != r.stderr)
            .then(|| format!("write errors differ\n  go: {}rust: {}", g.stderr, r.stderr)),
        (false, true) => Some(format!("Go fails to write ({}), Rust writes", g.stderr)),
        (true, false) => Some(format!("Rust fails to write ({}), Go writes", r.stderr)),
        (true, true) => None,
    };
    if g.ok {
        std::fs::write(&gp, &g.stdout).unwrap();
    }
    if r.ok {
        std::fs::write(&rp, &r.stdout).unwrap();
    }
    let reads = |p: &Path| (read(go, p, format), read(rust, p, format));
    let go_file = g.ok.then(|| reads(&gp));
    let rust_file = r.ok.then(|| reads(&rp));
    let _ = std::fs::remove_file(&gp);
    let _ = std::fs::remove_file(&rp);
    for (what, rr) in [
        ("Rust reading Go's file", go_file.as_ref().map(|(_, r)| r)),
        (
            "Rust reading Rust's file",
            rust_file.as_ref().map(|(_, r)| r),
        ),
    ] {
        if let Some(Err(e)) = rr
            && panicked(e)
        {
            return Outcome::Fail(format!("{what} panics:\n{e}"));
        }
    }
    let excused = |k: &'static str| match rust_ok() {
        Ok(()) => Outcome::Known(k),
        Err(e) => Outcome::Fail(format!("{k}, but {e}")),
    };
    // Go's reader may panic too (see GO_READER_PANICS).
    let consistent = |f: &Option<(Read, Read)>| {
        f.as_ref()
            .is_none_or(|(g, r)| g == r || (r.is_ok() && g.as_ref().is_err_and(|e| panicked(e))))
    };
    if let Some(m) = mismatch {
        if known() && consistent(&go_file) && consistent(&rust_file) {
            return excused(OPTION_IN_UNION);
        }
        return Outcome::Fail(m);
    }
    let (Some((go_go, rust_go)), Some((go_rust, rust_rust))) = (go_file, rust_file) else {
        return Outcome::Pass;
    };
    let go_panics = |r: &Read| r.as_ref().is_err_and(|e| panicked(e));
    if go_panics(&go_go) || go_panics(&go_rust) {
        // Go's reader panics on a nullable union field and on a union
        // child that's a union; Rust's reads must agree (unless Go's
        // writer is wrong too).
        if rust_rust.is_ok() && (rust_go == rust_rust || known()) {
            return excused(GO_READER_PANICS);
        }
        return Outcome::Fail(format!(
            "Go's reader panics, and Rust's reads differ\n{}",
            diff(&rust_go, &rust_rust)
        ));
    }
    for (what, read) in [
        ("Go reading Rust's file", &go_rust),
        ("Rust reading Go's file", &rust_go),
        ("Rust reading Rust's file", &rust_rust),
    ] {
        if *read != go_go {
            if known() && go_rust == rust_rust && go_go == rust_go {
                return excused(OPTION_IN_UNION);
            }
            if go_go == rust_go && rust_rust.is_ok() && permuted_unions(&r.stdout) {
                return excused(GO_READER_UNION_ORDER);
            }
            return Outcome::Fail(format!(
                "{what} differs from Go reading Go's file\n{}",
                diff(&go_go, read)
            ));
        }
    }
    Outcome::Pass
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

fn parallel<T: Sync>(items: &[T], f: impl Fn(&T) + Sync) {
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
                    f(item);
                }
            });
        }
    });
}

fn shorten(input: &str) -> String {
    let lines: Vec<&str> = input.lines().collect();
    let mut s = lines.iter().take(6).copied().collect::<Vec<_>>().join("\n");
    if lines.len() > 6 {
        s.push_str(&format!("\n... ({} records)", lines.len()));
    }
    s
}

#[test]
fn arrow_parquet_fused_match_go() {
    let Some(go) = std::env::var_os("SUPER").map(PathBuf::from) else {
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED arrow_fused::arrow_parquet_fused_match_go: SUPER is not set"
        );
        return;
    };
    let rust = PathBuf::from(env!("CARGO_BIN_EXE_super"));
    let filter = std::env::var("ARROW_FUSED_FILTER").unwrap_or_default();
    let dir = tempfile::tempdir().unwrap();
    let cases: Vec<Case> = cases()
        .into_iter()
        .filter(|c| filter.is_empty() || c.name == filter)
        .collect();
    if let Some(dump) = std::env::var_os("ARROW_FUSED_DUMP") {
        // The cases' inputs, for reproducing a failure by hand.
        for c in &cases {
            std::fs::write(Path::new(&dump).join(format!("{}.sup", c.name)), &c.input).unwrap();
        }
    }
    let work: Vec<(&Case, &str)> = cases
        .iter()
        .flat_map(|c| [(c, "arrows"), (c, "parquet")])
        .collect();
    let failures = Mutex::new(Vec::new());
    let known = Mutex::new(std::collections::BTreeMap::<&str, usize>::new());
    parallel(&work, |(case, format)| {
        match check(&go, &rust, dir.path(), case, format) {
            Outcome::Pass => {}
            Outcome::Known(k) => *known.lock().unwrap().entry(k).or_default() += 1,
            Outcome::Fail(f) => failures.lock().unwrap().push(format!(
                "{} {} -f {format} -c {}: {f}\ninput:\n{}",
                case.name,
                case.flags.join(" "),
                case.query,
                shorten(&case.input)
            )),
        }
    });
    let failures = failures.into_inner().unwrap();
    let known = known.into_inner().unwrap();
    let _ = writeln!(
        std::io::stderr(),
        "arrow_fused: {} case-formats, {} known Go bugs {:?}, {} mismatches",
        work.len(),
        known.values().sum::<usize>(),
        known,
        failures.len()
    );
    if !failures.is_empty() {
        for f in failures.iter().take(20) {
            let _ = writeln!(std::io::stderr(), "{f}\n");
        }
        panic!("{} mismatches", failures.len());
    }
}

/// Fused values Rust writes as Arrow and reads back, each line the input
/// and the values read (SUP), with no Go needed.  The first two are the
/// repros that panicked Rust's writer; the reads are Go's reads of Go's
/// files except where Go's writer is wrong (port/DIVERGENCES.md).
#[test]
fn fused_arrows_round_trip() {
    let rust = PathBuf::from(env!("CARGO_BIN_EXE_super"));
    let cases: &[(&str, &str)] = &[
        // A union member that's a record, with nulls under a field that
        // isn't nullable.
        (
            "{}\n{\"x\":false}\n{\"x\":{\"y\":\"s\"}}\n",
            "{x:null::(bool|null|{y:string})}\n{x:false::(bool|null|{y:string})}\n{x:{y:\"s\"}::(bool|null|{y:string})}\n",
        ),
        // Union members null and missing share an Arrow child.
        (
            "{}\n{\"x\":null}\n{\"x\":100}\n{\"x\":true}\n",
            "{x:null::(int64|bool|null)}\n{x:null::(int64|bool|null)}\n{x:100::(int64|bool|null)}\n{x:true::(int64|bool|null)}\n",
        ),
        // The same inside a list: Rust's reader decoded no such struct.
        (
            "{a:[{},{x:false},{x:{y:\"s\"}}]}\n",
            "{a:[{x:null::(bool|null|{y:string})},{x:false::(bool|null|{y:string})},{x:{y:\"s\"}::(bool|null|{y:string})}]}\n",
        ),
        // A union member that's a record with a union field: decoded with
        // the union nullable, read with the stream's own types.  (A guard: main
        // reads it too; it fails if the stream's types aren't restored.)
        (
            "{x:{y:1}}\n{x:{y:\"s\"}}\n{x:false}\n",
            "{x:{y:1::(int64|string)}::(bool|{y:int64|string})}\n{x:{y:\"s\"::(int64|string)}::(bool|{y:int64|string})}\n{x:false::(bool|{y:int64|string})}\n",
        ),
        // An option's none in a union with no other member but missing
        // is a null of the union's Null child (Go writes a zero).
        (
            "{x?:2}\n{x?:none::int64}\n{}\n",
            "{x:2::(int64|null)}\n{x:null::(int64|null)}\n{x:null::(int64|null)}\n",
        ),
        (
            "{x?:\"a\"}\n{x?:none::string}\n{}\n",
            "{x:\"a\"::(string|null)}\n{x:null::(string|null)}\n{x:null::(string|null)}\n",
        ),
        // An option of a union: its none is a null of the outer union's
        // Null child too (its own array is a union, with no nulls of its
        // own).
        (
            "{x?:1}\n{x?:\"s\"}\n{x?:none::int64}\n{}\n",
            "{x:1::(int64|string|null)}\n{x:\"s\"::(int64|string|null)}\n{x:null::(int64|string|null)}\n{x:null::(int64|string|null)}\n",
        ),
        // An option of a type of the same Arrow type as the union's other
        // member: still a nullable list.
        (
            "{x:set[1]}\n{x?:[2]}\n{x?:none::[int64]}\n",
            "{x:[1]::(null|[int64])}\n{x:[2]::(null|[int64])}\n{x:null::(null|[int64])}\n",
        ),
        // An option of the type of a nullable union (Go writes garbage).
        (
            "{x:1}\n{x?:2}\n{x?:none::int64}\n",
            "{x:1::(int64|null)}\n{x:2::(int64|null)}\n{x:null::(int64|null)}\n",
        ),
        // An option of another type (Go writes garbage or panics): the
        // union gets a Null child for the option's nones.
        (
            "{x:true}\n{x?:\"s\"}\n{x?:none::string}\n",
            "{x:true::(bool|string|null)}\n{x:\"s\"::(bool|string|null)}\n{x:null::(bool|string|null)}\n",
        ),
        // An option of a union: a union child that's a union (Go's reader
        // panics).
        (
            "{a?:1}\n{a?:\"s\"}\n{}\n",
            "{a:1::(int64|string|null)}\n{a:\"s\"::(int64|string|null)}\n{a:null::(int64|string|null)}\n",
        ),
        // A named union sometimes absent: a nullable union field, whose
        // nulls are values of an added Null child (not the first child's
        // zero).
        (
            "type u=int64|string\n{x:\"a\"::u}\n{}\n",
            "{x:\"a\"::(int64|string|null)}\n{x:null::(int64|string|null)}\n",
        ),
    ];
    let mut failures = Vec::new();
    for (input, want) in cases {
        let w = run(
            &rust,
            &["-f", "arrows", "-c", "fuse", "-"],
            input.as_bytes(),
        );
        let r = run(&rust, &["-s", "-i", "arrows", "-"], &w.stdout);
        let got = String::from_utf8_lossy(&r.stdout);
        if !w.ok || !r.ok || got != *want {
            failures.push(format!(
                "input:\n{input}write: {}read: {}got:\n{got}want:\n{want}",
                w.stderr, r.stderr
            ));
        }
    }
    // Several record batches of a union of a record: their arrays are
    // concatenated.
    let input = "{}\n{\"x\":false}\n{\"x\":{\"y\":\"s\"}}\n".repeat(700);
    let w = run(
        &rust,
        &["-f", "arrows", "-c", "fuse", "-"],
        input.as_bytes(),
    );
    let r = run(
        &rust,
        &["-s", "-i", "arrows", "-c", "count()", "-"],
        &w.stdout,
    );
    if !w.ok || String::from_utf8_lossy(&r.stdout) != "2100\n" {
        failures.push(format!("multi-batch: {}{}", w.stderr, r.stderr));
    }
    // fuse after reading a fused union with a set member: the set's
    // elements upcast from a union of one vector, which merging left a
    // Dynamic (Go's MergeSameTypesInDynamic does too, and Go panics).
    let w = run(
        &rust,
        &["-f", "arrows", "-c", "fuse", "-"],
        b"{a:null::([int64]|int64|null)}\n{b?:false,a:set[\"\xc3\xa9\",error({m:1})]}\n",
    );
    let r = run(&rust, &["-s", "-i", "arrows", "-c", "fuse", "-"], &w.stdout);
    let want = "{b:null::(bool|null),a:null::(int64|null|[int64|string])}\n{b:false::(bool|null),a:[\"\u{e9}\",\"error({m:1})\"]::[int64|string]::(int64|null|[int64|string])}\n";
    if !w.ok || !r.ok || String::from_utf8_lossy(&r.stdout) != want {
        failures.push(format!(
            "fuse after read: {}{}got:\n{}",
            w.stderr,
            r.stderr,
            String::from_utf8_lossy(&r.stdout)
        ));
    }
    // Written as is and read back.
    let plain: &[(&str, &str, &str)] = &[
        // A map's key field stays non-nullable when its type is a union
        // (the reader relaxes unions' nullability).
        (
            "union map key",
            "{a:map{1::(int64|string):2}}\n",
            "{a:map{1:2}::map{int64|string:int64}}\n",
        ),
        // Arrow union children of one type (or one child) make that type,
        // not a union of one type (which Go reads, and super can't).
        (
            "union of one type",
            "type num=int64\n{d:[1::(num|int64)]::([num|int64]|[int64])}\n",
            "{d:[1]}\n",
        ),
        (
            "union of one Arrow type",
            "{b:10.0.0.0/8::(net|error(string))}\n",
            "{b:\"10.0.0.0/8\"}\n",
        ),
        // An option's nulls in a union with no Null child of its own: one
        // is added (readers read a null in another child as its zero).
        (
            "added Null child",
            "{x:2025-01-01T00:00:00Z::(timestamp|option(timestamp|null))}\n{x:some(null::(timestamp|null))::(timestamp|option(timestamp|null))}\n{x:none::(timestamp|null)::(timestamp|option(timestamp|null))}\n",
            "{x:2025-01-01T00:00:00Z::(timestamp|null)}\n{x:null::(timestamp|null)}\n{x:null::(timestamp|null)}\n",
        ),
        // An option of a union: its none is a value of the union's Null
        // child, added if it has none (Go writes a zero of its first
        // child, as Rust did: 0, "" or 1970-01-01).
        (
            "option of a union",
            "{b?:1::(int64|string)}\n{b?:none::(int64|string)}\n",
            "{b:1::(int64|string|null)}\n{b:null::(int64|string|null)}\n",
        ),
        (
            "option of a union with null",
            "{b?:1::(int64|string|null)}\n{b?:none::(int64|string|null)}\n{b?:null::(int64|string|null)}\n",
            "{b:1::(int64|string|null)}\n{b:null::(int64|string|null)}\n{b:null::(int64|string|null)}\n",
        ),
        (
            "option of a union of timestamp",
            "{b?:\"s\"::(timestamp|string)}\n{b?:none::(timestamp|string)}\n",
            "{b:\"s\"::(timestamp|string|null)}\n{b:null::(timestamp|string|null)}\n",
        ),
        // A nullable union of a union (one member plus null, missing or an
        // option of it): its nulls are values of an added Null child too.
        (
            "null of a union",
            "type u=int64|string\n{x:1::u::(u|null)}\n{x:null::(u|null)}\n",
            "{x:1::(int64|string|null)}\n{x:null::(int64|string|null)}\n",
        ),
        (
            "missing of a union in a record",
            "type u=int64|string\n{r:{x:missing::(u|missing)}}\n",
            "{r:{x:null::(int64|string|null)}}\n",
        ),
        (
            "null of a union in a list",
            "type u=int64|string\n{a:[1::u::(u|null),null::(u|null)]}\n",
            "{a:[1,null]::[int64|string|null]}\n",
        ),
        (
            "null of a union in a set",
            "type u=int64|string\n{a:set[1::u::(u|null),null::(u|null)]}\n",
            "{a:[null,1]::[int64|string|null]}\n",
        ),
        (
            "null of a union in a map",
            "type u=int64|string\n{a:map{1:\"x\"::u::(u|null),2:null::(u|null)}}\n",
            "{a:map{1:\"x\",2:null}::map{int64:int64|string|null}}\n",
        ),
        (
            "none of a union beside it",
            "type u=bool|set[int64]\n{x:true::u::(u|option(u))}\n{x:none::u::(u|option(u))}\n",
            "{x:true::(bool|null|[int64])}\n{x:null::(bool|null|[int64])}\n",
        ),
        (
            "missing of a union of bytes",
            "type u=bytes|ip\n{x:0x01::u::(u|missing)}\n{x:missing::(u|missing)}\n",
            "{x:0x01::(bytes|string|null)}\n{x:null::(bytes|string|null)}\n",
        ),
    ];
    let wide = |n: usize, opt: &str| {
        let u: Vec<String> = (0..n).map(|i| format!("{{f{i}:int64}}")).collect();
        let u = u.join("|");
        format!(
            "{{x{opt}:{{f0:1}}::({u})}}\n{{x{opt}:{{f{}:2}}::({u})}}\n",
            n - 1
        )
    };
    // A union of 128 Arrow children (the most type IDs), and an option of
    // a union of 127, which gets a 128th, its Null child.
    let wide_cases = [
        ("union of 128 children".to_string(), wide(128, ""), 2),
        ("option of a union of 127".to_string(), wide(127, "?"), 2),
    ];
    for (name, input, n) in &wide_cases {
        let w = run(&rust, &["-f", "arrows", "-"], input.as_bytes());
        let r = run(
            &rust,
            &["-s", "-i", "arrows", "-c", "count()", "-"],
            &w.stdout,
        );
        if !w.ok || !r.ok || String::from_utf8_lossy(&r.stdout) != format!("{n}\n") {
            failures.push(format!("{name}: {}{}", w.stderr, r.stderr));
        }
    }
    // One more is an error.
    let w = run(&rust, &["-f", "arrows", "-"], wide(129, "").as_bytes());
    if w.ok
        || !w
            .stderr
            .contains("arrowio: unsupported type: union with more than 128 Arrow types")
    {
        failures.push(format!("union of 129 children: {}", w.stderr));
    }
    // An option of a union in a list.
    let w = run(
        &rust,
        &["-f", "arrows", "-c", "values {a:[b]}", "-"],
        b"{b?:1::(int64|string)}\n{b?:none::(int64|string)}\n",
    );
    let r = run(&rust, &["-s", "-i", "arrows", "-"], &w.stdout);
    let want = "{a:[1]::[int64|string|null]}\n{a:[null]::[int64|string|null]}\n";
    if !w.ok || !r.ok || String::from_utf8_lossy(&r.stdout) != want {
        failures.push(format!(
            "option of a union in a list: {}{}got:\n{}",
            w.stderr,
            r.stderr,
            String::from_utf8_lossy(&r.stdout)
        ));
    }
    for (name, input, want) in plain {
        let w = run(&rust, &["-f", "arrows", "-"], input.as_bytes());
        let r = run(&rust, &["-s", "-i", "arrows", "-"], &w.stdout);
        let got = String::from_utf8_lossy(&r.stdout);
        if !w.ok || !r.ok || got != *want {
            failures.push(format!(
                "{name}: {}{}got:\n{got}want:\n{want}",
                w.stderr, r.stderr
            ));
        }
    }
    // A map key that can be null is an error, not a panic or a file
    // arrow-rs can't read, for Arrow and Parquet (Arrow map keys can't be
    // null; Go panics or writes it).  Parquet's errors are Go's.
    let keys = [
        (
            "{a:map{1:1,null:2}}\n",
            "map key int64|null",
            "not implemented: support for DENSE_UNION",
        ),
        (
            "{a:map{null:2}}\n",
            "map key null",
            "nulltype arrow field must be nullable",
        ),
        (
            "{a:[1,map{null:2}]}\n",
            "map key null",
            "not implemented: support for DENSE_UNION",
        ),
        (
            "{a:map{2:1,null:2,\"a\":3}}\n",
            "map key int64|string|null",
            "not implemented: support for DENSE_UNION",
        ),
    ];
    for (input, arrows, parquet) in keys {
        for f in ["arrows", "parquet"] {
            let w = run(&rust, &["-f", f, "-c", "fuse", "-"], input.as_bytes());
            let want = if f == "arrows" {
                format!("arrowio: unsupported type: {arrows} (an Arrow map key can't be null)")
            } else {
                format!("parquetio: unsupported type: {parquet}")
            };
            if w.ok || !w.stderr.contains(&want) || w.stderr.contains("panic") {
                failures.push(format!("nullable map key {input}, {f}: {}", w.stderr));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

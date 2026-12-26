//! Compile-time evaluation and scripts of multiple statements, Rust's
//! `super` against Go's: constant expressions, casts, type declarations
//! and type queries, operator arguments, f-strings in `from`, and
//! scripts, each compiled (`super compile -C -dag`) and run (`super -s
//! -c`) by both, with the same standard output, standard error and exit
//! status, errors included, with no input, with standard input (typed
//! into memory with `-static`), and with a database attached.
//!
//! The queries are hand-written cases and random ones from fixed seeds
//! (40 of each kind, 400 with SUPER_TEST_SCALE=full, 15 with quick).
//! The Go binary is `$SUPER`; without it the test reports that it skipped
//! and passes.
//! `CONST_EVAL_VERBOSE`, if set, prints every query compared.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Queries that are always compared.
const CASES: &[&str] = &[
    "const x = 1 + 2 values x",
    "const x = 1.5 * 2.0 values x",
    "const x = (0.0/0.0)==(0.0/0.0) values x",
    "const x = -(-9223372036854775807-1) values x",
    "const x = lower('ΑΣ') values x",
    "const x = upper('ß') values x",
    "const x = cast(1.0, <string>) values x",
    "const x = cast(null, <string>) values x",
    "const x = 0x0102::string values x",
    "const x = {a:missing} values x",
    "const x = [1,'a'] values x, typeof(x)",
    "const x = |[2,1,2]| values x",
    "const m = map{'x':1,'y':'s'} values m, typeof(m)",
    "const c = upcast({a:1}, <any>) values c, typeof(c)",
    "const s = some(1) const n = none::int64 values s, n, unwrap(s)",
    "const x = error('boom') values x, is_error(x)",
    "const x = 1 / 0 values x",
    "const x = '1' + 1 values x",
    "const x = 1 == 'a' values x",
    "const x = (values 1, 2) values x",
    "const x = [values 1, 2] values x",
    "const x = (values 1 | pass) values x",
    "const x = (values y + 1) const y = 2 values x",
    "fn f(a): a * 2 const x = f(21) values x",
    "fn u(s): upper(s) const foo = u('bar') values foo",
    "type port = uint16 const p = 2::port values p, typeof(p)",
    "type T = (values <int64>) values <T>, 1::T",
    "type T = (values 1) values <T>",
    "type T = (values <int64>, <string>) values <T>",
    "type T = (values 1 | where false) values <T>",
    "type T = (values typeof({a:1,b:'x'})) values {a:2,b:'y'}::T",
    "type T = (values error('x')) values <T>",
    "type T = (values null::net) values <T>",
    "type T = (values 1::(int64|string)) values <T>",
    "type T = (values <int64>::(type|string)) values <T>",
    "let q = materialized (values <int64>) type T = (values q) values 1::T | typeof(this)",
    "values 1, 2, 3 | head 1 + 1",
    "values 1, 2, 3 | tail len('ab')",
    "values 1, 2, 3 | head -1",
    "values 1, 2, 3 | head 'a'",
    "from f\"{1 + 1}.sup\"",
    "from f\"{'a'}{'b'}.sup\"",
    "const TABLE = 3.14 from f\"{TABLE}\"",
    // F-strings that call functions: constant ones are evaluated, and
    // ones on each value become a robot scan.
    "from f'{lower(\"A\")}.sup'",
    "from f'{upper(\"a\")::string}.sup'",
    "values 'a' | from f'{lower(this)}.sup'",
    "from f'{this::string}'",
    "values 1 | from f'{this::string}.sup'",
    "values f'{lower(this)}'",
    "values 'A' | values f'{lower(this)}'",
    "values 'A' | values f'{lower(this)}-{upper(this)}'",
    "values 1; values 2",
    "const x = 1 values x; values x + 1 | values this * 10; select x + 2 as y",
    "type port = uint16; const y = 2; values 1::port, y; values y",
    "values 1; values nosuch(); values 3",
    "values 1; create table t (a int)",
    "const x = 1/0 values x; values 2",
    "values 1; const x = 2 values x",
    "values 1 | head 0; values 2",
    "const y = (values -9223372036854775808) values y",
    "const y = [(values -9223372036854775808, [1,2])] values y",
    "values 1; const y = (values -9223372036854775808) values y",
    // Reading data: standard input (typed into memory with -static) and
    // the attached database's table t.
    "from \"-\" | values a; values 2",
    "from \"-\" | values a; from \"-\" | count()",
    "type T = (from \"-\" | head 1 | values typeof(this)) values <T>",
    "type T = (from \"-\" | head 1 | values typeof(this)) from \"-\" | values cast(this, <T>)",
    "type T = (from \"-\" | fuse(this)) values <T>; from \"-\" | values a",
    "type T = (from t | head 1 | values typeof(this)) values <T>",
    "type T = (from t | fuse(this)) values <T>; from t | values x",
];

/// Queries on which Rust differs from Go because of a Go bug that
/// port/DIVERGENCES.md lists, by its section title, and what Rust must
/// do instead.
const GO_BUGS: &[(&str, &str, Fixed)] = &[
    (
        "type T = (values {x:1} | values a) values <T>",
        "semantic: compile-time evaluation reports the runtime's error where Go's panics (Go bug)",
        Fixed::Differs,
    ),
    (
        "type T = (values upcast(<int64>, <any>)) values <T>",
        "semantic: a type query yielding a type value of type any fails (Go bug)",
        Fixed::Succeeds,
    ),
];

/// What Rust does with a query of [`GO_BUGS`].
enum Fixed {
    /// It exits 0 where Go fails.
    Succeeds,
    /// Its output, errors or status differ from Go's, without a panic.
    Differs,
}

#[test]
fn const_eval_matches_go() {
    let Some(go) = std::env::var_os("SUPER") else {
        eprintln!("SKIPPED const_eval::const_eval_matches_go: SUPER is not set");
        return;
    };
    let rust = Path::new(env!("CARGO_BIN_EXE_super"));
    let go = Path::new(&go);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("2.sup"), "{a:1}\n").unwrap();
    let (go_home, rust_home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    make_db(go, go_home.path());
    make_db(rust, rust_home.path());
    let mut queries: Vec<String> = CASES.iter().map(|s| s.to_string()).collect();
    queries.extend(GO_BUGS.iter().map(|(q, ..)| q.to_string()));
    let n = superdb_testutil::scaled3(15, 40, 400);
    for seed in 0..n {
        queries.push(random_query(&mut Rng::new(seed)));
    }
    let verbose = std::env::var_os("CONST_EVAL_VERBOSE").is_some();
    let mut mismatches = Vec::new();
    let (mut same, mut go_panics) = (0, 0);
    for q in &queries {
        if verbose {
            eprintln!("{q:?}");
        }
        for mode in MODES {
            // A statement that changes the database would make the next
            // binary's run differ.
            if mode.db && q.contains("create table") {
                continue;
            }
            let args = mode.args;
            let g = run(go, dir.path(), go_home.path(), mode, q);
            if String::from_utf8_lossy(&g.stderr).starts_with("panic:") {
                // Go bugs: port/DIVERGENCES.md lists the ones the
                // corpus tests pin; Rust mustn't panic.
                go_panics += 1;
                let r = run(rust, dir.path(), rust_home.path(), mode, q);
                if String::from_utf8_lossy(&r.stderr).contains("panicked") {
                    mismatches.push(format!("{args:?} {q:?}: Rust panics too"));
                }
                continue;
            }
            let r = run(rust, dir.path(), rust_home.path(), mode, q);
            let (gs, rs) = (summary(&g), summary(&r));
            if let Some((_, why, fixed)) = GO_BUGS.iter().find(|(b, ..)| b == q) {
                let ok = match fixed {
                    Fixed::Succeeds => gs.0 != Some(0) && rs.0 == Some(0),
                    Fixed::Differs => gs != rs && !rs.2.contains("panicked"),
                };
                if !ok {
                    mismatches.push(format!(
                        "{args:?} {q:?}: pinned as {why:?}, but\n  go:   {gs:?}\n  rust: {rs:?}"
                    ));
                }
                continue;
            }
            if gs == rs {
                same += 1;
            } else {
                mismatches.push(format!("{args:?} {q:?}:\n  go:   {gs:?}\n  rust: {rs:?}"));
            }
        }
    }
    eprintln!(
        "const_eval: {} queries: {same} same, {go_panics} Go panics, \
         {} mismatches",
        queries.len(),
        mismatches.len()
    );
    assert!(same > 0);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// A way of compiling or running a query: the arguments before it, the
/// standard input, and whether a database is attached.
struct Mode {
    args: &'static [&'static str],
    stdin: Option<&'static [u8]>,
    db: bool,
}

/// What every query's mode reads on standard input, when it reads any.
const STDIN: &[u8] = b"{a:1}\n{a:2}\n";

const MODES: &[Mode] = &[
    Mode {
        args: &["compile", "-C", "-dag"],
        stdin: None,
        db: false,
    },
    Mode {
        args: &["-s", "-c"],
        stdin: None,
        db: false,
    },
    Mode {
        args: &["-s", "-c"],
        stdin: Some(STDIN),
        db: false,
    },
    // -static types standard input by reading it into memory, which
    // compile-time evaluation and each statement of a script then read.
    Mode {
        args: &["-s", "-static", "-i", "sup", "-c"],
        stdin: Some(STDIN),
        db: false,
    },
    Mode {
        args: &["compile", "-C", "-dag", "-static", "-i", "sup"],
        stdin: Some(STDIN),
        db: false,
    },
    Mode {
        args: &["db", "-s", "-c"],
        stdin: None,
        db: true,
    },
    Mode {
        args: &["db", "compile", "-C", "-dag"],
        stdin: None,
        db: true,
    },
];

/// Runs `bin` in `mode` with `query` in `dir`, whose `home` holds the
/// attached database.
fn run(bin: &Path, dir: &Path, home: &Path, mode: &Mode, query: &str) -> Output {
    let mut cmd = Command::new(bin);
    cmd.args(mode.args)
        .arg(query)
        .current_dir(dir)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("SUPER_HEAD_DIR", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // A query that doesn't read its input may exit before it's written.
    let _ = stdin.write_all(mode.stdin.unwrap_or_default());
    drop(stdin);
    child.wait_with_output().unwrap()
}

/// Makes a database in `home` with table t holding `{x:1}` and `{x:2}`,
/// attached for the commands run there, with Go's `super`.
fn make_db(go: &Path, home: &Path) {
    let sh = |args: &[&str], stdin: &[u8]| {
        let mut child = Command::new(go)
            .args(args)
            .current_dir(home)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("SUPER_HEAD_DIR", home)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        assert!(child.wait().unwrap().success(), "super {args:?}");
    };
    sh(&["db", "init", "-q", "lake"], b"");
    sh(&["db", "attach", "-q", "lake"], b"");
    sh(&["db", "create", "-q", "t"], b"");
    sh(&["db", "load", "-q", "-use", "t", "-"], b"{x:1}\n{x:2}\n");
}

/// The exit status, standard output and standard error of `out`, with
/// the times of a script's status records (`start`, `end`) dropped.
fn summary(out: &Output) -> (Option<i32>, String, String) {
    (
        out.status.code(),
        mask_table_id(&drop_times(&String::from_utf8_lossy(&out.stdout))),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `s` without the table IDs in a DAG's text, which the databases of Go and
/// Rust don't share.
fn mask_table_id(s: &str) -> String {
    let mut parts = s.split("  table ");
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        out.push_str("  table <id>");
        out.push_str(part.trim_start_matches(|c: char| c.is_ascii_hexdigit() || c == '-'));
    }
    out
}

fn drop_times(s: &str) -> String {
    let mut out = String::new();
    for line in s.lines() {
        let mut line = line.to_string();
        for key in [",start:", ",end:"] {
            if let Some(k) = line.find(key) {
                let rest = &line[k + key.len()..];
                let end = rest.find(',').unwrap_or(rest.len());
                line = format!("{}{}", &line[..k], &rest[end..]);
            }
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x5eed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
        xs[self.below(xs.len())]
    }
}

/// The literals of random expressions.  -0.0, NaN, infinities and huge
/// floats are left out: Go formats -0.0 as `0.` and casts out-of-range
/// floats with the platform's conversion, both differences that
/// port/DIVERGENCES.md lists ("SUP formats -0.0 as `0.`", "cast:
/// out-of-range numbers are errors").
const LITERALS: &[&str] = &[
    "0",
    "1",
    "-1",
    "42",
    "9223372036854775807",
    "-9223372036854775808",
    "1.5",
    "0.0",
    "0.1",
    "'a'",
    "'Hello'",
    "''",
    "'ΑΣ'",
    "' x '",
    "'123'",
    "'1.5'",
    "'true'",
    "'10.0.0.1'",
    "'2024-01-01T00:00:00Z'",
    "'1h'",
    "true",
    "false",
    "null",
    "1::int8",
    "200::uint8",
    "1::uint64",
    "1.5::float32",
    "10.0.0.1",
    "10.0.0.0/8",
    "2024-01-01T00:00:00Z",
    "1h30m",
    "0x0102",
    "<int64>",
    "<string>",
    "<{a:int64}>",
    "error('x')",
    "[1,2]",
    "{a:1}",
];

const TYPES: &[&str] = &[
    "int8",
    "int16",
    "int64",
    "uint8",
    "uint64",
    "float32",
    "float64",
    "string",
    "bool",
    "bytes",
    "ip",
    "net",
    "time",
    "duration",
    "type",
    "{a:int64}",
    "[int64]",
    "|[string]|",
    "int64|string",
    "option(int64)",
];

const BINARY: &[&str] = &[
    "+", "-", "*", "/", "%", "==", "!=", "<", "<=", ">", ">=", "and", "or", "??",
];

const FUNCS1: &[&str] = &[
    "len",
    "lower",
    "upper",
    "trim",
    "typeof",
    "abs",
    "ceil",
    "floor",
    "round",
    "is_error",
    "has_error",
    "kind",
    "quiet",
    "sqrt",
    "string",
    "unwrap",
    "some",
];

const FUNCS2: &[&str] = &["concat", "coalesce", "split", "join", "levenshtein"];

fn expr(r: &mut Rng, depth: usize) -> String {
    if depth == 0 || r.below(4) == 0 {
        return r.pick(LITERALS).to_string();
    }
    let d = depth - 1;
    match r.below(16) {
        0 | 1 => format!("({} {} {})", expr(r, d), r.pick(BINARY), expr(r, d)),
        2 => format!("-{}", expr(r, d)),
        3 => format!("!{}", expr(r, d)),
        4 => format!("{}::{}", expr(r, d), r.pick(TYPES)),
        5 => format!("cast({}, <{}>)", expr(r, d), r.pick(TYPES)),
        6 => format!("{}({})", r.pick(FUNCS1), expr(r, d)),
        7 => format!("{}({}, {})", r.pick(FUNCS2), expr(r, d), expr(r, d)),
        8 => format!("{{a:{},b:{}}}", expr(r, d), expr(r, d)),
        9 => format!("[{}, {}]", expr(r, d), expr(r, d)),
        10 => format!("|[{}, {}]|", expr(r, d), expr(r, d)),
        11 => format!("map{{{}:{}}}", expr(r, d), expr(r, d)),
        12 => format!("({} ? {} : {})", expr(r, d), expr(r, d), expr(r, d)),
        13 => match r.below(4) {
            0 => format!("(values {})", expr(r, d)),
            1 => format!("[values {}, {}]", expr(r, d), expr(r, d)),
            2 => format!("(values {}, {})", expr(r, d), expr(r, d)),
            _ => format!("(values {} | head 1)", expr(r, d)),
        },
        14 => format!("f\"{{{}}}-{{{}}}\"", expr(r, d), expr(r, d)),
        _ => match r.below(3) {
            0 => format!("[{}, {}][{}]", expr(r, d), expr(r, d), expr(r, d)),
            1 => format!("{{a:{}}}.a", expr(r, d)),
            _ => format!("{{a:{}}}[{}]", expr(r, d), expr(r, d)),
        },
    }
}

fn random_query(r: &mut Rng) -> String {
    let e = expr(r, 3);
    match r.below(12) {
        0..=2 => format!("const x = {e} values x"),
        3 => format!("values {e}"),
        4 => format!("type T = (values typeof({e})) values <T>"),
        5 => format!("type T = (values {e}) values <T>"),
        6 => format!("values 1, 2, 3 | head {e}"),
        7 => format!("from f\"{{{e}}}.sup\""),
        8 => format!("const x = {e} values x; values typeof(x)"),
        9 => format!("values {e}; const y = {} values y", expr(r, 2)),
        10 => format!(
            "type T = (from \"-\" | values typeof({e}) | head 1) values <T>; from \"-\" | values a"
        ),
        _ => format!("type T = (from t | values typeof({e}) | head 1) values <T>"),
    }
}

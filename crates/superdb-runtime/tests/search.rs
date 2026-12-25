//! Search and pattern matching on the Rust runtime, checked against Go's
//! `super` on random nested values: `search` with keyword, quoted, glob,
//! regexp, number, IP, net, time and duration terms; `grep`; `~` and
//! `like`, which compile to regexp and string matches; and match
//! expressions with the type assertions of their cases.
//!
//! The values mix strings with Unicode case variants (the long s, ß and
//! ẞ, dotted and dotless i, sigmas), strings that look like numbers, IPs
//! and times, strings with regexp metacharacters, and every primitive
//! type, nested in records, arrays, sets, maps, unions, options, errors
//! and named types.  Inputs are hundreds of rows, so they run in several
//! batches, and a batch's vectors mix types.  The Kelvin sign, which the
//! SUP reader normalizes to K, has a test of its own ([`kelvin_sign`]),
//! which builds its strings from bytes.
//!
//! Rust's keyword search matches case variants whose UTF-8 encodings
//! have another length (`search s` matches "ſ"), as Go's regexp search
//! does but Go's keyword search doesn't (port/DIVERGENCES.md).  For
//! those terms, Go runs the regexp search `/(?i)term/` instead (see
//! [`go_term`]).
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

/// Primitive values and small containers.
const ATOMS: &[&str] = &[
    // Strings with case variants (the long s ſ, whose UTF-8 is longer
    // than s's, dotted İ and dotless ı, ß and ẞ), sigmas, and combining
    // characters.
    r#""foo""#,
    r#""FOO bar""#,
    r#""Foo""#,
    r#""xKy""#,
    r#""xky""#,
    r#""XKY""#,
    r#""ſ""#,
    r#""xſy""#,
    r#""STRAẞE""#,
    r#""S""#,
    r#""mass""#,
    r#""maß""#,
    r#""İstanbul""#,
    r#""istanbul""#,
    r#""ıi""#,
    r#""ΣΑΣ""#,
    r#""σας""#,
    r#""é""#,
    r#""e\u0301""#,
    r#""ǅ""#,
    r#""ǆ""#,
    r#""\ufffd""#,
    r#""""#,
    // Strings with regexp and glob metacharacters.
    r#""a.b""#,
    r#""axb""#,
    r#""a*b""#,
    r#""aaab""#,
    r#""(x)""#,
    r#""[a]""#,
    r#""a\\b""#,
    r#""a=b""#,
    r#""x+y?""#,
    r#""^$""#,
    r#""a\nb""#,
    // Strings that look like other types.
    r#""1""#,
    r#""10""#,
    r#""1.5""#,
    r#""255""#,
    r#""10.0.0.1""#,
    r#""::1""#,
    r#""10.0.0.0/8""#,
    r#""1s""#,
    r#""2020-01-01T00:00:00Z""#,
    r#""true""#,
    r#""null""#,
    // Other primitive types.
    "1",
    "10",
    "-1",
    "255::uint8",
    "1::uint8",
    "1::int32",
    "1.",
    "1.5",
    "1.5::float32",
    "NaN",
    "true",
    "false",
    "null",
    "10.0.0.1",
    "10.1.2.3",
    "192.168.1.1",
    "::1",
    "fe80::1",
    "10.0.0.0/8",
    "10.0.0.0/16",
    "::/0",
    "1s",
    "1000000000ns",
    "2020-01-01T00:00:00Z",
    "2020-01-01T00:00:00.5Z",
    "0x666f6f",
    "0x01",
    "<string>",
    "<int64>",
    "00000000-0000-0000-0000-000000000001",
    // Named types, unions and enums.
    r#""foo"::mystr"#,
    "1::myint",
    r#""foo"::(int64|string)"#,
    "1::(int64|string)",
    r#""a.b"::(string|ip)"#,
    "10.0.0.1::(string|ip)",
    r#""foo"::enum(foo,bar)"#,
    r#""bar"::enum(foo,bar)"#,
    // Errors.
    r#"error("foo")"#,
    "error(1)",
    "error({a:\"xKy\"})",
];

/// The declarations of the named types of [`ATOMS`], which go before the
/// rows of an input.
const PRELUDE: &str = "type mystr=string\ntype myint=int64\n";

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
    match r.below(11) {
        0 => format!("{{a:{}}}", value(r, d)),
        1 => format!("{{a:{},b:{}}}", value(r, d), value(r, d)),
        2 => format!("{{b:{}}}", value(r, d)),
        3 => format!("[{}]", value(r, d)),
        4 => format!("[{},{}]", value(r, d), value(r, d)),
        5 => format!("set[{},{}]", value(r, d), value(r, d)),
        6 => format!("map{{{}:{}}}", key(r, d), value(r, d)),
        7 => format!("error({})", value(r, d)),
        8 => format!("{{a:{},b?:{}}}", value(r, d), value(r, d)),
        9 => format!("{{a:{},b?:none::string}}", value(r, d)),
        // A union of a record and a string, holding either.
        _ => [
            format!("{{x:{}}}::({{x:string}}|string)", ATOMS[r.below(21)]),
            format!("{}::({{x:string}}|string)", ATOMS[r.below(21)]),
        ][r.below(2)]
        .clone(),
    }
}

/// A random value for a map key, which has no error in it, since Go
/// panics on a lookup in a map with error keys (port/DIVERGENCES.md,
/// "index and dot: a lookup in a map with error keys panics").
fn key(r: &mut Rng, depth: u32) -> String {
    loop {
        let k = value(r, depth);
        if !k.contains("error(") {
            return k;
        }
    }
}

/// Whether SUP reads `row`.  Some values don't parse (e.g., a map whose
/// entries have different types, or an IPv6 address as a map key), and
/// those rows are left out.
fn parses(row: &str) -> bool {
    let text = format!("{PRELUDE}{row}");
    let sctx = superdb::Context::new();
    let mut r = superdb::sup::Reader::new(&sctx, text.as_bytes());
    matches!(r.read(), Ok(Some(_)))
}

/// `n` input rows `{a:...}` of random values (sometimes not records, or
/// with `a` an option).
fn rows(seed: u64, n: usize) -> Vec<String> {
    let mut r = Rng(seed);
    let mut out = Vec::new();
    while out.len() < n {
        let a = value(&mut r, 3);
        let row = match r.below(10) {
            0 => a,
            1 => format!("{{a?:{a}}}"),
            2 => format!("{{a?:none::string,b:{a}}}"),
            _ => format!("{{a:{a}}}"),
        };
        if parses(&row) {
            out.push(row);
        }
    }
    out
}

/// Search terms: keywords, quoted strings, globs, regexps, numbers, IPs,
/// nets, times, durations and Booleans.
const TERMS: &[&str] = &[
    "foo",
    "FOO",
    "k",
    "K",
    "xky",
    "s",
    "S",
    "ſ",
    "ß",
    "ss",
    "i",
    "İ",
    "ı",
    "σ",
    "Σ",
    "ς",
    "é",
    "ǅ",
    "bar",
    "'a.b'",
    "\"a*b\"",
    "'(x)'",
    "'[a]'",
    "'a\\\\b'",
    "'x+y?'",
    "'^$'",
    "a\\*b",
    "a\\=b",
    "'\\ufffd'",
    "''",
    "a*b",
    "a*",
    "*b",
    "*K*",
    "*é*",
    "/a.b/",
    "/(?i)k/",
    "/(?i)xky/",
    "/(?i)İ/",
    "/(?i)ſ/",
    "/^1$/",
    "/\\d+/",
    "/^$/",
    "/[[:upper:]]/",
    "/\\bbar\\b/",
    "/x\\+y/",
    "/(?s)a.b/",
    "1",
    "10",
    "-1",
    "255",
    "1.5",
    "1.",
    "0x01",
    "true",
    "10.0.0.1",
    "::1",
    "fe80::1",
    "10.0.0.0/8",
    "10.0.0.0/16",
    "192.168.0.0/16",
    "::/0",
    "1s",
    "2020-01-01T00:00:00Z",
    "00000000-0000-0000-0000-000000000001",
];

/// Regular expressions for `grep` and `~`, as SUP strings.
const PATTERNS: &[&str] = &[
    "foo",
    "(?i)foo",
    "k",
    "(?i)k",
    "(?i)xky",
    "(?i)K",
    "(?i)ſ",
    "(?i)s",
    "(?i)İ",
    "(?i)ı",
    "(?i)σ",
    "(?i)ǅ",
    "é",
    "a.b",
    "a\\\\.b",
    "^a",
    "b$",
    "^$",
    "",
    "\\\\d+",
    "[[:alpha:]]+\\\\.",
    "a\\\\*b",
    "\\\\(x\\\\)",
    "\\\\x{D800}",
    "\\\\x{FFFD}",
    "(?s)a.b",
    "a\\nb",
    "1",
    "10\\\\.0",
];

/// Patterns for `like`, as SUP strings.
const LIKES: &[&str] = &[
    "foo", "foo%", "%oo", "%o%", "f_o", "%", "_", "", "a.b", "a*b", "%K%", "x_y", "\\\\%", "%é",
    "a%b%",
];

/// A query run as is by both Rust and Go.
fn same(q: String) -> (String, String) {
    (q.clone(), q)
}

/// A search term as Go's query gives it: a keyword with a letter whose
/// case variants include one of another UTF-8 length (e.g., `s`, whose
/// variants include ſ) becomes the regexp search `/(?i)term/`, which
/// matches what Rust's keyword search matches; Go's keyword search misses
/// those variants (port/DIVERGENCES.md, "search: keywords miss case
/// variants of another length").
fn go_term(term: &str) -> String {
    let odd = |c: char| {
        let r = u32::from(c);
        let mut f = superdb_regexp::unicode::simple_fold(r);
        while f != r {
            if char::from_u32(f).is_some_and(|f| f.len_utf8() != c.len_utf8()) {
                return true;
            }
            f = superdb_regexp::unicode::simple_fold(f);
        }
        false
    };
    if term.chars().all(char::is_alphabetic) && term.chars().any(odd) {
        format!("/(?i){term}/")
    } else {
        term.to_string()
    }
}

/// A search for `terms` joined by `op` in Rust's query and Go's (see
/// [`go_term`]), after `prefix`, which is an operator before the search
/// or `not ` after it.
fn search(prefix: &str, terms: &[&str], op: &str) -> (String, String) {
    let rust: Vec<String> = terms.iter().map(|t| t.to_string()).collect();
    let go: Vec<String> = terms.iter().map(|t| go_term(t)).collect();
    // A regexp can't follow another term without an operator.
    let go_op = if op == " " { " and " } else { op };
    let (before, not) = match prefix.strip_suffix("not ") {
        Some(before) => (before, "not "),
        None => (prefix, ""),
    };
    (
        format!("{before}search {not}{}", rust.join(op)),
        format!("{before}search {not}{}", go.join(go_op)),
    )
}

/// The queries for one seed, each in Rust's form and Go's: a few of each
/// kind.
fn queries(r: &mut Rng) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for _ in 0..6 {
        let t = TERMS[r.below(TERMS.len())];
        out.push(search("", &[t], ""));
    }
    // Several terms, and a term searching one field.
    let (t1, t2) = (TERMS[r.below(TERMS.len())], TERMS[r.below(TERMS.len())]);
    // A regexp, an IPv6 net starting with a colon, or a negative number
    // can't follow another term without an operator.
    let t2 = if t2.starts_with(['/', ':', '-']) {
        "foo"
    } else {
        t2
    };
    out.push(search("", &[t1, t2], " or "));
    out.push(search("", &[t1, t2], " "));
    out.push(search("not ", &[t1], ""));
    // A search after a filter, whose output selects some of the values of
    // its input.
    let t3 = TERMS[r.below(TERMS.len())];
    out.push(search("where grep(\"o\", this) | ", &[t3], ""));
    out.push(search("where not grep(\"(?i)k\", this) | ", &[t3], ""));
    for _ in 0..3 {
        let p = PATTERNS[r.below(PATTERNS.len())];
        out.push(same(format!(
            "values {{g:grep(\"{p}\", this),ga:grep(\"{p}\", a),m:a ~ \"{p}\",t:this ~ \"{p}\"}}"
        )));
    }
    for _ in 0..2 {
        let p = LIKES[r.below(LIKES.len())];
        out.push(same(format!(
            "values {{l:a like \"{p}\",n:a not like \"{p}\",t:this like \"{p}\"}}"
        )));
    }
    out
}

/// Queries that every seed runs: match expressions and type assertions.
const FIXED_QUERIES: &[&str] = &[
    "values {s:a.(string),i:a.(int64),u:a.(int64|string),r:a.({x:string}),e:a.(error(string)),o:a.(option(string))}",
    "values match a when string upper(this) when int64 \"i\" when ip \"ip\" when error(string) \"e\" when {x:string} x",
    "values match a when int64|string 1 when [string] 2 when net 3 when option(string) 5 else 4",
    "values match this when {a:string} a when {b:string} b",
    "values match a with b:=this when string b when error(int64) error(this) else typeof(this)",
];

/// Go bugs that make Go's output differ from Rust's, which are logged in
/// port/DIVERGENCES.md: whether `got` (Rust) and `want` (Go) differ only
/// as one of them explains.
fn expected_difference(query: &str, want: &str, got: &str) -> bool {
    // Go's literal fast path searches for U+FFFD for a surrogate escape,
    // which matches nothing in Rust ("functions: wrong results (Go bug)",
    // grep and a literal with a surrogate escape).  (Go's optimizer makes
    // `~` of one a match of U+FFFD too, which Rust's doesn't, but these
    // queries run Go's DAG: "optimizer: a regexp match of a surrogate
    // escape becomes a match of U+FFFD".)
    query.contains("x{D800}") && want.replace(":true", ":false") == got.replace(":true", ":false")
}

/// Checks each of `queries` on `input` against Go: the Rust runtime runs
/// the first query of each pair, compiled by Go, and Go runs the second.
/// Each Go failure (e.g., a panic) is a difference to explain, as are
/// differences in the output.
fn check(sup: &Path, input: &[String], queries: &[(String, String)]) -> Vec<String> {
    let text = format!("{PRELUDE}{}", input.join("\n"));
    // Go doesn't declare all of the types that are only in type values
    // (port/DIVERGENCES.md, "SUP: types only in type values").
    let is_row = |l: &str| !l.starts_with("type ");
    let mut failures = Vec::new();
    for (query, go_query) in queries {
        let main = match compile(sup, query) {
            Ok(m) => m,
            Err(e) => {
                failures.push(format!("Go fails to compile {query}: {e}"));
                continue;
            }
        };
        let got = match run(&main, &text) {
            Ok(got) => got.into_iter().filter(|l| is_row(l)).collect::<Vec<_>>(),
            Err(e) => {
                failures.push(format!("{query}: Rust fails: {e}"));
                continue;
            }
        };
        let want = match run_go(sup, &["-s", "-c", go_query, "-"], &text) {
            Ok(out) => {
                let rows = out.lines().filter(|l| is_row(l));
                rows.map(String::from).collect::<Vec<_>>()
            }
            Err(e) => {
                failures.push(format!(
                    "{query}: Go fails ({})",
                    e.lines().next().unwrap_or("")
                ));
                continue;
            }
        };
        let filters = query.starts_with("search") || query.starts_with("where");
        if got.len() != want.len() && !filters {
            failures.push(format!("{query}: {} lines, want {}", got.len(), want.len()));
            continue;
        }
        if filters {
            // A search keeps rows, so its output doesn't line up with the
            // input: report the first difference.
            if got != want {
                let i = got
                    .iter()
                    .zip(&want)
                    .position(|(g, w)| g != w)
                    .unwrap_or(got.len().min(want.len()));
                failures.push(format!(
                    "{query} (Go: {go_query}): {} rows, want {}; first difference at {i}:\nwant: {:?}\ngot:  {:?}",
                    got.len(),
                    want.len(),
                    want.get(i),
                    got.get(i)
                ));
            }
            continue;
        }
        for (row, (g, w)) in got.iter().zip(&want).enumerate() {
            if g != w && !expected_difference(query, w, g) {
                failures.push(format!(
                    "{query}\nrow:  {}\nwant: {w}\ngot:  {g}",
                    input.get(row).map_or("?", |s| s.as_str())
                ));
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
            std::thread::spawn(move || {
                let mut r = Rng(seed * 7919 + 1);
                let mut qs = queries(&mut r);
                qs.extend(FIXED_QUERIES.iter().map(|q| same(q.to_string())));
                check(&sup, &rows(seed, n), &qs)
            })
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

/// Random searches and matches over random nested values.
#[test]
fn random_searches() {
    check_seeds(superdb_testutil::scaled(1..5, 1..13), 350);
}

/// Every search term on every atom, one atom per row, so every term
/// meets every type.
#[test]
fn every_term_on_every_atom() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let input: Vec<String> = ATOMS.iter().map(|a| format!("{{a:{a}}}")).collect();
    // A search is a filter, so each term's matches are compared as the
    // rows it keeps.
    let mut queries: Vec<(String, String)> = TERMS.iter().map(|t| search("", &[t], "")).collect();
    queries.extend(
        PATTERNS
            .iter()
            .map(|p| same(format!("values {{g:grep(\"{p}\", this),m:a ~ \"{p}\"}}"))),
    );
    queries.extend(
        LIKES
            .iter()
            .map(|p| same(format!("values {{l:a like \"{p}\"}}"))),
    );
    queries.extend(FIXED_QUERIES.iter().map(|q| same(q.to_string())));
    let failures = check(&sup, &input, &queries);
    assert!(
        failures.is_empty(),
        "{} differences:\n\n{}",
        failures.len(),
        failures[..failures.len().min(40)].join("\n\n")
    );
}

/// The Kelvin sign (U+212A), a case variant of k whose UTF-8 is longer.
/// The SUP reader normalizes it to K, so the strings are cast from bytes:
/// "xKy" with the Kelvin sign, the sign alone, "xſy", "STRAẞE", "maß" and
/// ASCII "xky" and "XKY".
const KELVIN_INPUT: &str = "{b:0x78e284aa79}\n{b:0xe284aa}\n{b:0x78c5bf79}\n\
     {b:0x53545241e1ba9e45}\n{b:0x6d61c39f}\n{b:0x786b79}\n{b:0x584b59}";

/// Searches, grep, `~` and `like` on strings with the Kelvin sign, against
/// Go, and Rust's keyword search pinned to match case variants of any
/// length.
#[test]
fn kelvin_sign() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let cast = "values {a:b::string} | ";
    let input: Vec<String> = KELVIN_INPUT.lines().map(String::from).collect();
    let mut queries: Vec<(String, String)> = ["k", "K", "xky", "s", "S", "ß", "kx", "y"]
        .iter()
        .map(|t| search(cast, &[t], ""))
        .collect();
    for q in [
        "search /(?i)k/",
        "search /(?i)xky/",
        "search /k/",
        "search *K*",
        "search /(?i)s/",
        "values {g:grep(\"k\", a),gi:grep(\"(?i)k\", this),m:a ~ \"(?i)xky\",n:a ~ \"k\",l:a like \"%k%\",u:upper(a),w:lower(a)}",
    ] {
        queries.push(same(format!("{cast}{q}")));
    }
    let failures = check(&sup, &input, &queries);
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    // Rust's keyword search, pinned.
    let text = format!("{PRELUDE}{KELVIN_INPUT}");
    let pinned: [(&str, &[&str]); 3] = [
        (
            "k",
            &["\"x\u{212a}y\"", "\"\u{212a}\"", "\"xky\"", "\"XKY\""],
        ),
        ("s", &["\"x\u{17f}y\"", "\"STRA\u{1e9e}E\""]),
        ("\u{df}", &["\"STRA\u{1e9e}E\"", "\"ma\u{df}\""]),
    ];
    for (term, want) in pinned {
        let query = format!("{cast}search {term} | values a");
        let got = run(&compile(&sup, &query).unwrap(), &text).unwrap();
        assert_eq!(got, want, "{query}");
    }
}

/// Compiles `query` with the Rust compiler, runs it on the Rust runtime
/// with `input` on standard input, and returns its output as SUP lines.
fn run_rust_compiled(query: &str, input: &str) -> Vec<String> {
    use superdb_compiler::{compiler, parser};
    let ast = parser::parse_text(query).expect("parsing");
    let env = compiler::Environment {
        dynamic: true,
        ..Default::default()
    };
    let mut main = compiler::analyze(&ast, &env, false).expect("analyzing");
    compiler::optimize(&mut main, &env, 1).expect("optimizing");
    run(&main, input).expect("running")
}

/// Go bugs that Rust fixes, which the queries above avoid: Go fails or
/// gives a wrong result, and Rust gives the right one.
#[test]
fn go_bugs_fixed() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    // grep panics on a pattern of a named string type
    // (port/DIVERGENCES.md, "grep: a pattern of a named string type
    // panics").
    let query = "values grep(a, \"x\")";
    let input = "type mystr=string\n{a:\"x\"::mystr}\n{a:\"y\"::mystr}";
    assert!(
        run_go(&sup, &["-s", "-c", query, "-"], input).is_err(),
        "Go no longer fails on {query}; check port/DIVERGENCES.md"
    );
    let got = run(&compile(&sup, query).unwrap(), input).unwrap();
    assert_eq!(got, ["true", "false"], "{query}");

    // Go's glob turns each byte of a non-ASCII character into a character
    // (port/DIVERGENCES.md, "compiler: globs with non-ASCII characters
    // match nothing"), so these queries run through the Rust compiler.
    let input = "{s:\"ſ\"}\n{s:\"aſb\"}\n{s:\"x\"}";
    let go = run_go(&sup, &["-s", "-c", "search *ſ*", "-"], input).unwrap();
    assert_eq!(
        go, "",
        "Go now matches search *ſ*; check port/DIVERGENCES.md"
    );
    let got = run_rust_compiled("from 'stdio:stdin' | search *ſ*", input);
    assert_eq!(got, ["{s:\"ſ\"}", "{s:\"aſb\"}"]);
    let got = run_rust_compiled("from 'stdio:stdin' | search a*b", input);
    assert_eq!(got, ["{s:\"aſb\"}"]);

    // Go's optimizer makes a regexp match of a surrogate escape a match of
    // U+FFFD (port/DIVERGENCES.md, "optimizer: a regexp match of a
    // surrogate escape becomes a match of U+FFFD").
    let query = "values this ~ \"\\\\x{D800}\"";
    let input = "\"\\ufffd\"";
    let go = run_go(&sup, &["-s", "-c", query, "-"], input).unwrap();
    assert_eq!(go.trim_end(), "true", "Go now gives false for {query}");
    let got = run_rust_compiled(&format!("from 'stdio:stdin' | {query}"), input);
    assert_eq!(got, ["false"], "{query}");
}

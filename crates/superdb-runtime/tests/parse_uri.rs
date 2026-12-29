//! `parse_uri` on the Rust runtime, checked against Go's `super` on
//! hand-written malformed URIs and on random ones built from the pieces
//! Go's `net/url.Parse` looks at: schemes (valid, invalid, upper case),
//! user information, hosts (names, IPv4, IPv6 literals with zones,
//! malformed brackets), ports (empty, leading zeros, out of range, not
//! digits), paths, queries (repeated keys, `+`, `;`, bad escapes) and
//! fragments, with valid, malformed and non-UTF-8 percent escapes and
//! control characters.
//!
//! Each query is compiled by Go (`super compile`, as the ztest runner
//! does), run by Go on the same input, and run on the Rust runtime.  The
//! results must be the same, or both errors (whose messages differ),
//! except for the URIs that [`differs`] knows Rust reads differently
//! (port/DIVERGENCES.md, "URLs: parsed by RFC 3986 rather than net/url").
//!
//! The generator avoids a query key with a non-UTF-8 escape (e.g.,
//! `?%ff=1`): Go keeps the byte in the map's key and Rust a U+FFFD, so two
//! such keys can sort or merge differently (port/DIVERGENCES.md,
//! "parse_uri: non-UTF-8 bytes become U+FFFD").
//!
//! These tests need Go's `super`: set SUPER to its path.  Without it,
//! they pass without checking anything.  SUPER_TEST_SCALE=full checks
//! more random URIs.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_vector::{to_values, unlabel};

const QUERY: &str = "values parse_uri(s)";

fn go_super() -> Option<PathBuf> {
    std::env::var_os("SUPER")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Runs `super` with `args` and `input` on standard input and returns its
/// standard output.
fn run_go(sup: &Path, args: &[&str], input: &str) -> String {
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
    assert!(
        out.status.success(),
        "Go's super failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// Go's DAG for [`QUERY`] on standard input.
fn compile(sup: &Path) -> dag::Main {
    let args = [
        "compile",
        "-dag",
        "-O",
        "-P",
        "1",
        "-f",
        "bsup",
        QUERY,
        "stdio:stdin",
    ];
    let out = Command::new(sup)
        .args(args)
        .output()
        .expect("running super");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    dag::Main::from_bsup(&out.stdout).expect("reading DAG")
}

/// Runs `main` on `input` on the Rust runtime and returns its output as
/// SUP lines.
fn run(main: &dag::Main, input: &str) -> Vec<String> {
    let mut env = Environment::new();
    env.add_source("stdio:stdin", input.as_bytes().to_vec());
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let mut q = Query::new(&rctx, Arc::new(env), main).unwrap();
    let mut f = superdb::sup::Formatter::new();
    let mut out = Vec::new();
    while let Some(vec) = q.pull(false).unwrap() {
        if let (Some(vec), _) = unlabel(&vec) {
            for v in to_values(vec).unwrap() {
                out.extend(f.format(&v).lines().map(String::from));
            }
        }
    }
    out
}

/// The SUP input of a record `{s:<uri>}` for each URI.
fn input(uris: &[String]) -> String {
    uris.iter()
        .map(|u| {
            let s = superdb::sup::format_value(&superdb::Value::String(u.clone()));
            format!("{{s:{s}}}\n")
        })
        .collect()
}

/// Whether Rust is known to read `uri` differently from Go.
fn differs(uri: &str) -> bool {
    let (rest, fragment) = uri.split_once('#').unwrap_or((uri, ""));
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let bad_escape = |s: &str| {
        s.split('%')
            .skip(1)
            .any(|e| e.len() < 2 || !e.as_bytes()[..2].iter().all(u8::is_ascii_hexdigit))
    };
    // Whether there's a scheme and what follows it.
    let (has_scheme, rest) = match rest.split_once(':') {
        Some((s, r)) if !s.contains('/') => (true, r),
        _ => (false, rest),
    };
    if query.contains(';')
        || bad_escape(query)
        || fragment.contains(|c: char| c.is_ascii_control())
        || (!has_scheme && rest.starts_with("///"))
    {
        return true;
    }
    let Some(rest) = rest.strip_prefix("//") else {
        // An opaque part's escapes.
        return has_scheme
            && !rest.starts_with('/')
            && (bad_escape(rest)
                || rest.contains(|c: char| !c.is_ascii() || " \"<>[]\\^`{|}".contains(c)));
    };
    let authority = rest.split('/').next().unwrap_or("");
    let (userinfo, host) = authority.rsplit_once('@').unwrap_or(("", authority));
    let literal = host.starts_with('[');
    userinfo.contains('@')
        || !userinfo.is_ascii()
        || host.contains(['<', '>', '"', '%'])
        || (!literal && host.matches(':').count() > 1)
}

/// `sup` with each run of U+FFFD, or of the escape `\ufffd` that Go writes
/// for each non-UTF-8 byte, as one.
fn replacements(sup: &str) -> String {
    let mut s = sup.replace("\\ufffd", "\u{FFFD}");
    while s.contains("\u{FFFD}\u{FFFD}") {
        s = s.replace("\u{FFFD}\u{FFFD}", "\u{FFFD}");
    }
    s
}

/// Parses each of `uris` with Go and Rust and returns the differences.
fn check(sup: &Path, uris: &[String]) -> Vec<String> {
    let input = input(uris);
    let want: Vec<String> = run_go(sup, &["-s", "-c", QUERY, "-"], &input)
        .lines()
        .map(String::from)
        .collect();
    let got = run(&compile(sup), &input);
    assert_eq!(got.len(), want.len(), "number of results");
    let mut failures = Vec::new();
    for ((u, g), w) in uris.iter().zip(&got).zip(&want) {
        if differs(u) || (g.starts_with("error(") && w.starts_with("error(")) {
            continue;
        }
        if replacements(g) != replacements(w) {
            failures.push(format!("uri:  {u:?}\nwant: {w}\ngot:  {g}"));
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

/// URIs that reach each of `net/url`'s errors and special cases.
const MALFORMED: &[&str] = &[
    "",
    "*",
    ":",
    "::",
    ":no-scheme",
    "1http://h",
    "h_ttp://h",
    "a+b.c-d://h/p",
    "HTTP://Host/Path",
    "scheme:",
    "scheme:opaque",
    "scheme:opaque?q=1#f",
    "scheme:?",
    "scheme:/abs",
    "scheme:///p",
    "///p",
    "//h/p",
    "//h:80/p",
    "/a:b",
    "a:b/c",
    "a/b:c",
    "./a:b",
    "rel/path?x=1",
    "?",
    "??",
    "?a?b",
    "#",
    "##",
    "#%zz",
    "#%ff%c3%a9",
    "http://h/p#frag#more",
    "http://h/%zz",
    "http://h/%",
    "http://h/%2",
    "http://h/%41%2f%2F",
    "http://h/%ff%fe",
    "http://h/%e2%82x",
    "http://h/a+b c",
    "http://h/\u{7f}",
    "http://h/\tx",
    "http://h\n/",
    "http://h/é",
    "http://u@h",
    "http://u:@h",
    "http://:p@h",
    "http://@h",
    "http://u:p@q@h",
    "http://u%41:p%42@h",
    "http://u%zz@h",
    "http://u%ff@h",
    "http://u p@h",
    "http://u/p@h",
    "http://u[@h",
    "http://h:",
    "http://h:0",
    "http://h:0080",
    "http://h:65535",
    "http://h:65536",
    "http://h:99999999999999999999999",
    "http://h:x",
    "http://h:1:2",
    "foo://h:1:2",
    "foo://h:1:x",
    "mongodb://a:1,b:2/db",
    "http://[::1]",
    "http://[::1]:8080/p",
    "http://[::1]:",
    "http://[::1]x",
    "http://[::1]:x",
    "http://[::1",
    "http://::1]",
    "http://x[::1]",
    "http://[1.2.3.4]",
    "http://[::ffff:1.2.3.4]",
    "http://[fe80::1%25en0]:80",
    "http://[fe80::1%25%65n0]",
    "http://[fe80::1%25en%200]",
    "http://[fe80::1%25en%0a]",
    "http://[fe80::1%en0]",
    "http://[%31::]",
    "http://[]",
    "http://[x]",
    "http://[::1::2]",
    "http://[1:2:3:4:5:6:7:8:9]",
    "http://[1:2:3]",
    "http://[1::2::3]",
    "http://[::1.2.3]",
    "http://[::1.2.3.256]",
    "http://[::01.2.3.4]",
    "http://[12345::]",
    "http://[::g]",
    "http://[:1]",
    "http://[1:]",
    "http://h%41",
    "http://h%2541",
    "http://h%c3%a9",
    "http://h%zz",
    "http://h<>",
    "http://h\"",
    "http://h{",
    "http://h_x",
    "http://h x",
    "http://é.com",
    "http://h/?a=1&a=2&b=3&c=",
    "http://h/?a=1;b=2",
    "http://h/?a=1&;&b",
    "http://h/?=&=x&&",
    "http://h/?a+b=c+d",
    "http://h/?%41=%42&%zz=1&ok=%zz&k=%ff",
    "http://h/?k=%c3%a9&%c3%a9=v",
    "http://h/?b=1&a=2&aa=0&a=1",
    "http://h/?q",
    "http://h/?",
    "http://h?#",
    "mailto:a@b.c",
    "urn:isbn:0451450523",
    "file:///etc/passwd",
    "file:/x",
    "s3://bucket/key?versionId=1",
];

#[test]
fn malformed_uris() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let uris: Vec<String> = MALFORMED.iter().map(|s| s.to_string()).collect();
    assert_none(check(&sup, &uris));
}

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

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }

    fn chance(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

/// A percent escape: valid ASCII, valid UTF-8 sequences, malformed, and,
/// if `high`, bytes that aren't UTF-8.
fn escape(r: &mut Rng, high: bool) -> String {
    match r.below(if high { 5 } else { 4 }) {
        0 => format!("%{:02X}", r.below(0x80)),
        1 => format!("%{:02x}", r.below(0x80)),
        2 => r
            .pick(&["%C3%A9", "%e2%82%ac", "%F0%9F%98%80", "%25", "%2B"])
            .into(),
        3 => r.pick(&["%", "%z", "%zz", "%4", "%g1", "%%", "%-1"]).into(),
        _ => r
            .pick(&["%ff", "%80", "%C3", "%e2%82", "%ed%a0%80", "%fe%ff"])
            .into(),
    }
}

/// `n` pieces of text from `chars` (one character each), escapes and,
/// rarely, a control character.
fn text(r: &mut Rng, chars: &str, n: usize, high: bool) -> String {
    let chars: Vec<char> = chars.chars().collect();
    let mut s = String::new();
    for _ in 0..n {
        match r.below(12) {
            0 | 1 => s.push_str(&escape(r, high)),
            2 if r.chance(8) => s.push(
                r.pick(&["\t", "\n", "\u{7f}", "\u{1}"])
                    .chars()
                    .next()
                    .unwrap(),
            ),
            _ => s.push(chars[r.below(chars.len())]),
        }
    }
    s
}

const ALNUM: &str = "abcxyzABCXYZ0189";
const SUB_DELIMS: &str = "!$&'()*+,;=";
const OTHER: &str = " \"<>[]{}|\\^`é€-._~:@/?#";

fn all_chars() -> String {
    format!("{ALNUM}{SUB_DELIMS}{OTHER}")
}

fn scheme(r: &mut Rng) -> String {
    r.pick(&[
        "", "", "http", "https", "HTTP", "Https", "s3", "file", "foo", "a+b.c-d", "1x", "x_y", "é",
        "mailto", "urn",
    ])
    .into()
}

fn host(r: &mut Rng) -> String {
    match r.below(8) {
        0 => r
            .pick(&[
                "h",
                "example.com",
                "a.b-c.d",
                "localhost",
                "é.com",
                "h_x",
                "H",
            ])
            .into(),
        1 => format!(
            "{}.{}.{}.{}",
            r.below(300),
            r.below(256),
            r.below(256),
            r.below(256)
        ),
        2 => format!(
            "[{}]",
            r.pick(&[
                "::1",
                "fe80::1%25en0",
                "fe80::1%25%65n0",
                "::ffff:1.2.3.4",
                "1:2:3:4:5:6:7:8",
                "1.2.3.4",
                "::1::2",
                "1:2:3",
                "",
                "x",
                "12345::",
                "::1.2.3",
                "fe80::1%en0",
                "%31::",
            ])
        ),
        3 => r
            .pick(&["[::1", "::1]", "x[::1]", "[::1]x", "[[::1]]"])
            .into(),
        4 => {
            let n = 1 + r.below(6);
            text(r, &format!("{ALNUM}{SUB_DELIMS}.-_~<>\" "), n, true)
        }
        5 => String::new(),
        _ => {
            let n = 1 + r.below(6);
            text(r, ALNUM, n, false)
        }
    }
}

fn port(r: &mut Rng) -> String {
    match r.below(6) {
        0 => String::new(),
        1 => r
            .pick(&[
                ":",
                ":0",
                ":80",
                ":0080",
                ":65535",
                ":65536",
                ":99999999999999999999",
            ])
            .into(),
        2 => r.pick(&[":x", ":1:2", ":-1", ": 1", ":8a"]).into(),
        _ => format!(":{}", r.below(70000)),
    }
}

fn userinfo(r: &mut Rng) -> String {
    match r.below(4) {
        0 => {
            let n = r.below(5);
            let u = text(r, &format!("{ALNUM}{SUB_DELIMS}-._~ @/[%"), n, true);
            format!("{u}@")
        }
        1 => {
            let (n, m) = (r.below(5), r.below(5));
            let u = text(r, &format!("{ALNUM}{SUB_DELIMS}-._~@"), n, true);
            let p = text(r, &format!("{ALNUM}{SUB_DELIMS}-._~:@"), m, true);
            format!("{u}:{p}@")
        }
        _ => String::new(),
    }
}

fn path(r: &mut Rng) -> String {
    let mut p = String::new();
    for _ in 0..r.below(4) {
        p.push('/');
        let n = r.below(6);
        p.push_str(&text(r, &format!("{ALNUM}{SUB_DELIMS}-._~:@ é"), n, true));
    }
    p
}

/// A query whose keys have no non-UTF-8 escape (see the module comment).
fn query(r: &mut Rng) -> String {
    match r.below(4) {
        0 => String::new(),
        1 => "?".into(),
        _ => {
            let mut settings = Vec::new();
            for _ in 0..r.below(6) {
                let (n, m) = (r.below(4), r.below(4));
                let key = text(r, &format!("{ALNUM}+ é"), n, false);
                let val = text(r, &format!("{ALNUM}+=?/ é"), m, true);
                settings.push(match r.below(6) {
                    0 => key,
                    1 => format!("{key};{val}"),
                    2 => String::new(),
                    _ => format!("{key}={val}"),
                });
            }
            if !settings.is_empty() && r.chance(4) {
                // Keys repeat.
                let s = settings[r.below(settings.len())].clone();
                settings.push(s);
            }
            format!("?{}", settings.join("&"))
        }
    }
}

fn fragment(r: &mut Rng) -> String {
    match r.below(3) {
        0 => {
            let n = r.below(6);
            format!("#{}", text(r, &all_chars(), n, true))
        }
        _ => String::new(),
    }
}

/// A random URI: usually of URL parts, sometimes random text.
fn uri(r: &mut Rng) -> String {
    if r.chance(6) {
        // Text without escapes of non-UTF-8 bytes, which could land in a
        // query key.
        let n = r.below(16);
        return text(r, &all_chars(), n, false);
    }
    let scheme = scheme(r);
    let sep = r.pick(&["://", "://", "://", ":", ":/", ":///", "//", ""]);
    let prefix = if scheme.is_empty() {
        r.pick(&["//", "//", "", "/", "///"]).to_string()
    } else {
        format!("{scheme}{sep}")
    };
    let mut s = prefix;
    if s.ends_with("//") {
        s.push_str(&userinfo(r));
        s.push_str(&host(r));
        s.push_str(&port(r));
    }
    s.push_str(&path(r));
    s.push_str(&query(r));
    s.push_str(&fragment(r));
    s
}

#[test]
fn random_uris() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let seeds = superdb_testutil::scaled(1..3, 1..17);
    let n = 2000;
    let threads: Vec<_> = seeds
        .map(|seed: u64| {
            let sup = sup.clone();
            std::thread::spawn(move || {
                let mut r = Rng(0x9e37_79b9_7f4a_7c15 ^ seed.wrapping_mul(0x2545_f491_4f6c_dd1d));
                let uris: Vec<String> = (0..n).map(|_| uri(&mut r)).collect();
                check(&sup, &uris)
                    .into_iter()
                    .map(|f| format!("seed {seed}\n{f}"))
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let failures: Vec<String> = threads
        .into_iter()
        .flat_map(|t| t.join().unwrap())
        .collect();
    assert_none(failures);
}

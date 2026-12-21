//! A BSUP file gives a query the same results as the same values read
//! from SUP, in the same order.  A scan whose values the query doesn't
//! need in order (an unordered scan) loads a column frame's values a type
//! at a time, out of order, so this checks that only such queries get
//! one: operators whose results depend on the order of their input
//! (head, tail, skip, uniq, top, count, collect, sort's
//! stability, fork paths with any of them) must see the values in order.
//!
//! The values are random records of a few types (a field of several
//! types, and fields sometimes missing), so a frame's root vector is
//! dynamic, with a vector for each type, and many values are equal or
//! have equal sort keys.  A file is several files concatenated.  With
//! `$SUPER_TEST_SCALE=full`, many more cases run.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

/// A small deterministic random number generator (splitmix64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
        xs[self.below(xs.len())]
    }
}

const XS: &[&str] = &["1", "2", "\"a\"", "\"b\"", "[1]", "true", "{y:1}", "1.5"];

/// A random record of `k` (a sort key with many ties), `x` (of several
/// types) and `s`, `x` and `s` sometimes missing.
fn record(rng: &mut Rng, n: usize) -> String {
    let mut fields = vec![format!("k:{}", rng.below(3))];
    if rng.below(5) != 0 {
        fields.push(format!("x:{}", rng.pick(XS)));
    }
    if rng.below(4) != 0 {
        fields.push(format!("s:\"s{}\"", n % 7));
    }
    format!("{{{}}}", fields.join(","))
}

/// The queries, with `N` for a count.  Each one's output is determined
/// by the order of its input (an aggregation's or fork's output is
/// sorted).
const QUERIES: &[&str] = &[
    "pass",
    "head N",
    "tail N",
    "skip N",
    "head N | sort k",
    "tail N | sort k",
    "sort k",
    "sort k desc",
    "sort k | head N",
    "sort k desc | tail N",
    "top N k",
    "where k > 0 | head N | sort s",
    "uniq",
    "uniq | count()",
    "values x | uniq -c",
    // Which values distinct keeps, and their order, depend on how the
    // values are batched when they're of several types (in Go too), so
    // only their number is checked.
    "distinct k | count()",
    "count",
    "head N | count() by typeof(x) | sort this",
    "collect(s)",
    "head N | collect(x)",
    "collect(x) by k | sort this",
    "any(x)",
    "values x | fuse",
    "fork (head N) (count()) | sort this",
    "fork (where k == 1 | head N) (sort k | tail N) (pass) | sort this",
    "switch k (case 0 => head N case 1 => tail N default => pass) | sort this",
    "head N | count()",
    "count() by k | sort this",
];

fn run(bin: &Path, dir: &Path, args: &[&str]) -> String {
    let out = Command::new(bin)
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .stdin(Stdio::null())
        .output()
        .expect("run super");
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

#[test]
fn bsup_order_matches_sup() {
    let rust = Path::new(env!("CARGO_BIN_EXE_super"));
    let files = superdb_testutil::scaled(8, 60);
    let mut rng = Rng(0x0dde_2ed5_ca75);
    let mut failures = Vec::new();
    for case in 0..files {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut all = Vec::new();
        let mut sup = String::new();
        let mut n = 0;
        for part in 0..rng.below(3) + 1 {
            let mut input = String::new();
            for _ in 0..rng.below(300) + 1 {
                input += &record(&mut rng, n);
                input += "\n";
                n += 1;
            }
            let src = format!("part{part}.sup");
            fs::write(dir.join(&src), &input).unwrap();
            let out = format!("part{part}.bsup");
            let msg = run(rust, dir, &["-o", &out, "-c", &format!("from {src}")]);
            assert!(msg.is_empty(), "case {case}: writing {src}: {msg}");
            all.extend(fs::read(dir.join(&out)).unwrap());
            sup += &input;
        }
        fs::write(dir.join("all.bsup"), all).unwrap();
        fs::write(dir.join("data.sup"), &sup).unwrap();
        for q in QUERIES {
            let q = q.replace('N', &(rng.below(n + 2) + 1).to_string());
            for flags in [&["-dynamic", "-s"][..], &["-s"]] {
                let query = |file: &str| {
                    let c = format!("from {file} | {q}");
                    let mut a: Vec<&str> = flags.to_vec();
                    a.extend(["-c", c.as_str()]);
                    run(rust, dir, &a)
                };
                // An error quotes the query.
                let got = query("all.bsup").replace("all.bsup", "data.sup");
                let want = query("data.sup");
                if got != want {
                    failures.push(format!(
                        "case {case} {flags:?}: {q}\n  bsup: {got:.500?}\n  sup:  {want:.500?}"
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} failures; the first:\n{}",
        failures.len(),
        failures[..failures.len().min(10)].join("\n")
    );
}

/// The `data_bytes_loaded` of `super -stats` running `query` in `dir`.
fn data_bytes_loaded(bin: &Path, dir: &Path, query: &str) -> u64 {
    let out = run(bin, dir, &["-stats", "-s", "-c", query]);
    let k = out.find("data_bytes_loaded:").expect(&out) + "data_bytes_loaded:".len();
    let n: String = out[k..].chars().take_while(char::is_ascii_digit).collect();
    n.parse().unwrap()
}

#[test]
fn unordered_scans_skip_the_tags() {
    // A query that doesn't need the values in order (a filter, then
    // count) loads a frame's vectors of each type on their own, without
    // the tags that order them; with head before the filter, it needs the
    // order.  The bytes loaded unordered are Go's, if $SUPER is set (Go
    // wrongly reads the scan under head unordered too).
    let rust = Path::new(env!("CARGO_BIN_EXE_super"));
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("m.sup"), "{x:1,s:\"a\"}\n{x:\"b\",s:\"c\"}\n").unwrap();
    let msg = run(rust, dir, &["-o", "m.bsup", "-c", "from m.sup"]);
    assert!(msg.is_empty(), "{msg}");
    let unordered = "from m.bsup | where s=='a' | count()";
    let ordered = "from m.bsup | head 9 | where s=='a' | count()";
    let (u, o) = (
        data_bytes_loaded(rust, dir, unordered),
        data_bytes_loaded(rust, dir, ordered),
    );
    assert!(0 < u && u < o, "unordered {u}, ordered {o}");
    if let Some(go) = std::env::var_os("SUPER") {
        let go = Path::new(&go);
        assert_eq!(u, data_bytes_loaded(go, dir, unordered));
    }
}

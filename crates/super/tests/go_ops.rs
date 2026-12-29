//! The runtime's database operators against Go's `super db`: table scans
//! (with `@branch` and `@commit`, on ascending, descending, multi-key,
//! nested-key, keyless, typed and empty tables, with overlapping objects
//! and keys of mixed types and missing keys), pruning filters, parallel
//! scans, every meta scan, load, delete-where, put, get and deref.
//!
//! Go's and Rust's `super db` each make a lake with the same data; Rust
//! compiles each query with its compiler against its lake and runs it on its
//! runtime at parallelism 1, 2 and 3, and the output must be Go's.  Writes
//! must leave the same values in both.
//!
//! The filters that prune are also checked against a scan without a
//! database (Go's `super` on a dump of the table), so a pruner that drops
//! an object it shouldn't fails even when Go's and Rust's agree.
//!
//! The tests run `$SUPER` (the pinned Go `super`) with `HOME` and the
//! lakes in a temporary directory.  Without `$SUPER` they check nothing.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use superdb_compiler::parser::parse_text;
use superdb_db::compiler::{ChildContext, Compiler};
use superdb_db::database::{CommitMessage, Database};
use superdb_db::exec::{self, Engine, Environment, QueryCompiler};
use superdb_db::storage::{FileSystem, Uri};
use superdb_db::{Root, api};
use superdb_runtime::context::Context;
use superdb_runtime::vio::Puller;
use superdb_sio::Writer as _;
use superdb_vector::{Any, to_values, unlabel};

/// Rust's `super`.
const RUST: &str = env!("CARGO_BIN_EXE_super");

fn go_super() -> Option<PathBuf> {
    match std::env::var_os("SUPER") {
        Some(s) => Some(PathBuf::from(s)),
        None => {
            eprintln!("SUPER isn't set: not comparing with Go");
            None
        }
    }
}

struct Go {
    bin: PathBuf,
    tmp: tempfile::TempDir,
}

impl Go {
    fn new(bin: PathBuf) -> Go {
        let go = Go {
            bin,
            tmp: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(go.home()).unwrap();
        go
    }

    fn home(&self) -> PathBuf {
        self.tmp.path().join("home")
    }

    /// A lake for Go's `super`.
    fn lake(&self, name: &str) -> Lake<'_> {
        self.lake_of(self.bin.clone(), name)
    }

    /// A lake for Rust's `super`.
    fn rust_lake(&self, name: &str) -> Lake<'_> {
        self.lake_of(RUST.into(), name)
    }

    fn lake_of(&self, bin: PathBuf, name: &str) -> Lake<'_> {
        let lake = Lake {
            go: self,
            bin,
            path: self.tmp.path().join(name),
        };
        let out = self.run(
            &lake.bin,
            &["db", "init", "-q", lake.path.to_str().unwrap()],
            "",
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        lake
    }

    fn run(&self, bin: &Path, args: &[&str], stdin: &str) -> Output {
        use std::io::Write;
        let mut child = Command::new(bin)
            .args(args)
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env_remove("SUPER_DB")
            .env("SUPERDB_USER", "tester")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// Go's `super -s -c query` without a database.
    fn query(&self, query: &str) -> Run {
        run_of(self.run(&self.bin, &["-s", "-c", query], ""))
    }
}

/// A query's output as SUP lines (without type declarations) and its
/// error, if it failed.
#[derive(Clone, Debug, PartialEq)]
struct Run {
    lines: Vec<String>,
    err: Option<String>,
}

impl Run {
    fn masked(&self) -> Run {
        Run {
            // Rust has the scopes of these types, where Go quotes their
            // names.
            lines: self
                .lines
                .iter()
                .map(|l| {
                    ["db.BranchTip", "commits.Commit", "commits.Add"]
                        .iter()
                        .fold(mask(l), |l, name| l.replace(&format!("\"{name}\""), name))
                })
                .collect(),
            err: self.err.as_deref().map(mask),
        }
    }

    fn sorted(&self) -> Run {
        let mut r = self.clone();
        r.lines.sort();
        r
    }
}

fn run_of(out: Output) -> Run {
    let lines = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with("type ") && !l.starts_with("scope "))
        .map(String::from)
        .collect();
    let err = (!out.status.success()).then(|| {
        String::from_utf8(out.stderr)
            .unwrap()
            .trim_end()
            .to_string()
    });
    Run { lines, err }
}

struct Lake<'a> {
    go: &'a Go,
    /// The `super` that makes and reads the lake.
    bin: PathBuf,
    path: PathBuf,
}

impl Lake<'_> {
    fn try_db_in(&self, stdin: &str, args: &[&str]) -> Output {
        let mut all = vec!["db", "-attach", self.path.to_str().unwrap()];
        all.extend_from_slice(args);
        self.go.run(&self.bin, &all, stdin)
    }

    fn db_in(&self, stdin: &str, args: &[&str]) -> String {
        let out = self.try_db_in(stdin, args);
        assert!(
            out.status.success(),
            "super db {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn db(&self, args: &[&str]) -> String {
        self.db_in("", args)
    }

    /// `super db -s -c query`.
    fn run(&self, query: &str) -> Run {
        run_of(self.try_db_in("", &["-s", "-c", query]))
    }

    fn lines(&self, query: &str) -> Vec<String> {
        let r = self.run(query);
        assert_eq!(r.err, None, "{query}");
        r.lines
    }

    fn load(&self, table: &str, data: &str) {
        self.db_in(data, &["load", "-q", "-i", "sup", "-use", table, "-"]);
    }

    fn root(&self) -> Arc<Root> {
        let engine: Arc<dyn superdb_db::storage::Engine> = Arc::new(FileSystem::new());
        Arc::new(Root::open(engine, Uri::parse(self.path.to_str().unwrap()).unwrap()).unwrap())
    }

    /// Rust runs `query` against the lake at `parallelism`.
    fn rust(&self, query: &str, parallelism: usize) -> Run {
        rust_run(&self.root(), query, parallelism)
    }

    /// What the lake's `super` sees of its tables: their values (sorted, since a
    /// keyless table's order isn't defined) and commit messages.
    fn state(&self) -> Vec<String> {
        self.state_with(&mask)
    }

    /// [`Lake::state`] with commit messages cut to their first line.  Go
    /// runs a delete-where with a deleter per CPU and merges their
    /// output, so how the kept values are cut into objects, and the order
    /// in which the message lists the deleted objects, vary.
    fn state_cut(&self) -> Vec<String> {
        self.state_with(&|m| m.split("\\n").next().unwrap().to_string())
    }

    fn state_with(&self, message: &dyn Fn(&str) -> String) -> Vec<String> {
        let mut out = Vec::new();
        for name in self.lines("from :tables | sort name | values name") {
            let t = name.trim_matches('"');
            out.push(format!("table {t}"));
            for b in self.lines(&format!(
                "from {t}:branches | sort branch.name | values branch.name"
            )) {
                let b = b.trim_matches('"');
                out.push(format!("branch {b}"));
                let mut vals = self.lines(&format!("from {t}@{b}"));
                vals.sort();
                out.extend(vals);
            }
            out.extend(
                self.lines(&format!("from {t}:log | message.is_ok() | values message"))
                    .iter()
                    .map(|m| message(m)),
            );
        }
        out.iter().map(|l| mask(l)).collect()
    }
}

/// Rust compiles `query` against `root` and runs it at `parallelism`.
fn rust_run(root: &Arc<Root>, query: &str, parallelism: usize) -> Run {
    let comp = QueryCompiler::new(Environment::new(Engine::Remote, Some(root.clone())));
    let ast = match parse_text(query) {
        Ok(ast) => ast,
        Err(e) => {
            return Run {
                lines: Vec::new(),
                err: Some(e.to_string()),
            };
        }
    };
    let rctx = Context::new(superdb::Context::new());
    let qctx = ChildContext::new(&rctx);
    let mut q: Box<dyn Puller> = match comp.new_query(qctx.ctx(), &ast, parallelism) {
        Ok(q) => q,
        Err(e) => {
            return Run {
                lines: Vec::new(),
                err: Some(e.to_string()),
            };
        }
    };
    drain(&mut *q)
}

fn drain(q: &mut dyn Puller) -> Run {
    let mut out = Vec::new();
    let mut w = superdb_sio::supio::Writer::new(
        &mut out,
        superdb_sio::supio::WriterOpts {
            pretty: 0,
            superfused: false,
            color: false,
        },
    );
    let mut err = None;
    loop {
        match q.pull(false) {
            Ok(Some(vec)) => {
                if matches!(vec, Any::Control(_)) {
                    continue;
                }
                let (Some(vec), label) = unlabel(&vec) else {
                    continue;
                };
                if label == "main" || label.is_empty() {
                    for v in to_values(vec).unwrap() {
                        w.write(&v).unwrap();
                    }
                }
            }
            Ok(None) => break,
            Err(e) => {
                err = Some(e.message().to_string());
                break;
            }
        }
    }
    let _ = q.pull(true);
    w.close().unwrap();
    drop(w);
    Run {
        lines: String::from_utf8(out)
            .unwrap()
            .lines()
            .filter(|l| !l.starts_with("type ") && !l.starts_with("scope "))
            .map(String::from)
            .collect(),
        err,
    }
}

/// `s` with UUIDs (but the nil UUID), commit IDs as bytes, times and data
/// object sizes masked.
fn mask(s: &str) -> String {
    let mut out = String::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if i + 36 <= b.len() && is_uuid(&b[i..i + 36]) {
            if b[i..i + 36].iter().all(|&c| c == b'0' || c == b'-') {
                out.push_str(&s[i..i + 36]);
            } else {
                out.push_str("<id>");
            }
            i += 36;
            continue;
        }
        if s[i..].starts_with("0x")
            && i + 34 <= b.len()
            && b[i + 2..i + 34].iter().all(u8::is_ascii_hexdigit)
        {
            out.push_str("<bytes>");
            i += 34;
            continue;
        }
        // A time like 2026-12-17T01:02:03.123456Z.
        if i + 20 <= b.len()
            && b[i..i + 4].iter().all(u8::is_ascii_digit)
            && b[i + 4] == b'-'
            && b[i + 10] == b'T'
        {
            let n = s[i..].find('Z').map_or(0, |n| n + 1);
            if n > 0 {
                out.push_str("<time>");
                i += n;
                continue;
            }
        }
        if s[i..].starts_with(" in ") {
            let rest = &s[i + 4..];
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0 && rest[digits..].starts_with(" data bytes") {
                out.push_str(" in <size> data bytes");
                i += 4 + digits + " data bytes".len();
                continue;
            }
        }
        let c = s[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

fn is_uuid(s: &[u8]) -> bool {
    s.iter().enumerate().all(|(k, &c)| match k {
        8 | 13 | 18 | 23 => c == b'-',
        _ => c.is_ascii_hexdigit(),
    })
}

/// Loads, in order, into each sorted table.  They overlap (the first two),
/// don't (the third), have float and null keys (the fourth), and a
/// duplicate key (the fifth).  Keys stay numeric so filters on them
/// type-check and prune; [`MIXED`] has the rest.
const LOADS: &[&str] = &[
    r#"{x:1,s:"a"} {x:5,s:"b"} {x:3,s:"c"} {x:7,s:"d"}"#,
    r#"{x:2,s:"e"} {x:4,s:"f"} {x:6,s:"g"} {x:4,s:"h"}"#,
    r#"{x:10,s:"i"} {x:12,s:"j"}"#,
    r#"{x:null,s:"null"} {x:4.5,s:"float"} {x:-1,s:"neg"}"#,
    r#"{x:3,s:"dup3"} {x:11,s:"k"}"#,
];

/// Keys of other types and missing keys, loaded after [`LOADS`] into the
/// mixed tables, whose scans must merge them in Go's order.  (Go's type
/// checker rejects comparisons on their keys, so nothing prunes them.)
const MIXED: &str = r#"{s:"nokey"} {x:"str",s:"string"} {x:{a:1},s:"rec"} {x:[1],s:"arr"} {x:2,s:"two"} {s:"nokey2"}"#;

/// Makes the tables the query tests read in a lake.  Returns the ID of a
/// commit of table asc before its last two loads.
fn fixture(g: &Lake) -> String {
    for (t, key) in [
        ("asc", "x:asc"),
        ("desc", "x:desc"),
        ("mixasc", "x:asc"),
        ("mixdesc", "x:desc"),
    ] {
        g.db(&[
            "create",
            "-q",
            "-objectcap",
            "3",
            "-framecap",
            "2",
            "-orderby",
            key,
            t,
        ]);
    }
    g.db(&["create", "-q", "-orderby", "x", "big"]);
    g.db(&[
        "create",
        "-q",
        "-objectcap",
        "4",
        "-orderby",
        "a:asc,b:desc",
        "multi",
    ]);
    g.db(&[
        "create",
        "-q",
        "-objectcap",
        "2",
        "-orderby",
        "k.id",
        "nested",
    ]);
    g.db(&["create", "-q", "-objectcap", "3", "nokey"]);
    g.db(&[
        "create",
        "-q",
        "-orderby",
        "x",
        "-type",
        "{x:int64,s:string}",
        "typed",
    ]);
    g.db(&["create", "-q", "-orderby", "x", "empty"]);
    let mut commit = String::new();
    for (k, data) in LOADS.iter().enumerate() {
        g.load("asc", data);
        g.load("desc", data);
        g.load("nokey", data);
        g.load("mixasc", data);
        g.load("mixdesc", data);
        if k == 2 {
            commit = g
                .lines("from asc:branches | values branch.commit")
                .remove(0);
        }
    }
    for t in ["mixasc", "mixdesc", "nokey"] {
        g.load(t, MIXED);
    }
    g.load("typed", LOADS[0]);
    g.load("typed", LOADS[1]);
    // One object of many frames.
    let big: String = (0..30000)
        .map(|i| format!("{{x:{},y:\"v{}\"}}\n", (i * 7919) % 30000, i % 13))
        .collect();
    g.load("big", &big);
    g.load(
        "multi",
        "{a:1,b:1,c:1} {a:2,b:5,c:2} {a:1,b:9,c:3} {a:3,b:0,c:4} {a:2,b:5,c:5}",
    );
    g.load(
        "multi",
        "{a:2,b:7,c:6} {a:1,b:4,c:7} {a:4,b:4,c:8} {a:0,b:1,c:9}",
    );
    g.load("nested", "{k:{id:3},v:1} {k:{id:1},v:2} {k:{id:2},v:3}");
    g.load("nested", "{k:{id:2},v:4} {k:{id:5},v:5} {k:{id:0},v:6}");
    g.db(&["branch", "-q", "-use", "asc", "dev"]);
    g.load("asc@dev", r#"{x:8,s:"dev"} {x:0,s:"dev0"}"#);
    commit
}

/// Queries whose output order is defined (scans of sorted tables), so
/// Rust's must be Go's in order.  `$C` is the commit of [`fixture`].
const ORDERED: &[&str] = &[
    "from asc",
    "from desc",
    "from mixasc",
    "from mixdesc",
    "from mixasc | head 4",
    "from mixdesc | tail 4",
    "from multi",
    "from nested",
    "from typed",
    "from empty",
    "from asc@dev",
    "from asc@main",
    "from asc@$C",
    "from desc | head 3",
    "from asc | tail 4",
    "from asc | x > 3 | values s",
    "from asc | values x",
    "from big | x >= 29990",
    "from big | head 5",
    "from big | tail 5",
    "from big | values y | head 3",
    "from asc:objects | values {count,min,max}",
    "from desc:objects | values {count,min,max}",
    "from asc@dev:objects | values {count,min,max}",
    "from asc@$C:objects | values {count,min,max}",
    "from asc:partitions | values {min,max,n:len(objects)}",
    "from desc:partitions | values {min,max,n:len(objects)}",
    "from multi:partitions | values {min,max,n:len(objects)}",
    "from mixasc:partitions | values {min,max,n:len(objects)}",
    "from mixdesc:partitions | values {min,max,n:len(objects)}",
    "from mixasc:objects | values {count,min,max}",
    "from nokey:partitions | values {min,max,n:len(objects)}",
    "from empty:objects",
    "from asc:log | message.is_ok() | values {author,message}",
    "from asc:log | values typeof(this)",
    "from asc@$C:log | message.is_ok() | values message",
    "from asc:rawlog | values typeof(this)",
    "from asc:rawlog | count()",
    "from asc:objects | max > 6 | values {min,max}",
    "from asc:objects | min < 2 | values {min,max}",
    "from :tables | sort name | values {name,sortkeys,objectcap,framecap,type}",
    "from :branches | sort table.name, branch.name | values [table.name, branch.name]",
    "from asc:branches | sort branch.name | values branch.name",
    // Errors.
    "from asc@nope",
    "from asc:bogus",
    "from nope",
    "from :bogus",
];

/// Queries whose output order isn't defined, so they're compared as sets.
const UNORDERED: &[&str] = &[
    "from nokey",
    "from asc | count()",
    "from asc | sum(x)",
    "from asc | count() by typeof(x)",
    "from nokey | s > 'm'",
    "from mixasc | count() by typeof(x)",
    "from big | count()",
    "from big | y == 'v3' | count()",
    "from big | sum(x) by y",
    "from asc | join (from desc) on left.x=right.x | values {l:left.s,r:right.s}",
    "from asc | values {x, n:x+1} | n > 5",
    "from (from asc | x < 3) (from desc | x > 10)",
    "from '/^[ad]/' | count() by s",
    "from asc | where s like 'd%'",
];

/// Filters on the sort key, which prune, by table.
const PRUNED: &[(&str, &str)] = &[
    ("asc", "x > 3"),
    ("asc", "x >= 4"),
    ("asc", "x < 3"),
    ("asc", "x <= 4"),
    ("asc", "x == 4"),
    ("asc", "x == 11"),
    ("asc", "x > 4 and x < 7"),
    ("asc", "x == 2 or x == 10"),
    ("asc", "x == 4.5"),
    ("asc", "x > 100"),
    ("asc", "x < -100"),
    ("asc", "x is null"),
    ("asc", "x > 3 and s != 'h'"),
    ("desc", "x > 3"),
    ("desc", "x < 3"),
    ("desc", "x == 4"),
    ("desc", "x is null"),
    ("desc", "x == 4.5"),
    ("desc", "x > 4 and x < 7"),
    ("multi", "a == 2"),
    ("multi", "a > 1"),
    ("multi", "a == 2 and b == 5"),
    ("nested", "k.id > 2"),
    ("nested", "k.id == 2"),
    ("typed", "x >= 4"),
    ("big", "x < 10"),
    ("big", "x > 15000 and x < 15010"),
];

fn subst(q: &str, commit: &str) -> String {
    q.replace("$C", commit.trim_matches('"'))
}

#[test]
fn queries_match_go() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let (g, r) = (go.lake("g"), go.rust_lake("r"));
    let (gc, rc) = (fixture(&g), fixture(&r));
    let root = r.root();
    let mut bad = Vec::new();
    let mut check = |q: &str, ordered: bool| {
        let want = g.run(&subst(q, &gc)).masked();
        let q = &subst(q, &rc);
        let want = if ordered { want } else { want.sorted() };
        for p in [1, 2, 3] {
            let got = rust_run(&root, q, p).masked();
            let got = if ordered { got } else { got.sorted() };
            if got != want {
                bad.push(format!("{q} (-P {p}):\n  go:   {want:?}\n  rust: {got:?}"));
            }
        }
    };
    for q in ORDERED {
        check(q, true);
    }
    for q in UNORDERED {
        check(q, false);
    }
    for (t, f) in PRUNED {
        check(&format!("from {t} | {f}"), true);
    }
    assert!(
        bad.is_empty(),
        "{} mismatches:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Makes the tables of [`sorted_merges_match_go`].
fn merge_fixture(g: &Lake) {
    for (t, key) in [("a", "x:asc"), ("d", "x:desc"), ("m", "a:asc,b:desc")] {
        g.db(&[
            "create",
            "-q",
            "-objectcap",
            "5",
            "-framecap",
            "2",
            "-orderby",
            key,
            t,
        ]);
    }
    let mut seed = 12345u64;
    let mut rnd = |n: u64| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) % n
    };
    for k in 0..25 {
        let (mut s, mut m) = (String::new(), String::new());
        for i in 0..12 {
            let base = if k % 3 == 0 { 0 } else { k * 7 };
            let x = base + rnd(60);
            s.push_str(&format!("{{x:{x},k:{k},i:{i}}} "));
            m.push_str(&format!("{{a:{},b:{},k:{k},i:{i}}} ", rnd(5), rnd(5)));
        }
        g.load("a", &s);
        g.load("d", &s);
        g.load("m", &m);
    }
    // Objects whose first keys are null or missing (which the writer
    // records as null), one per load, among others: missing sorts
    // before null and between records and arrays.
    for t in ["n", "x"] {
        g.db(&["create", "-q", "-orderby", "k:asc", t]);
    }
    g.load("n", "{k:null,o:1} {k:null,o:11}");
    g.load("n", "{x:1,o:2} {x:2,o:3}");
    for data in [
        "{k:1} {k:\"b\"}",
        "{k:1.5} {k:\"a\"}",
        "{k:2::uint8} {k:{r:1}}",
        "{k:[1]} {k:null}",
        "{x:1}",
    ] {
        g.load("x", data);
    }
}

/// Scans that merge many overlapping objects (random keys, ascending,
/// descending and on two keys) give Go's values in Go's order at every
/// parallelism.
#[test]
fn sorted_merges_match_go() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let (g, r) = (go.lake("g"), go.rust_lake("r"));
    for lake in [&g, &r] {
        merge_fixture(lake);
    }
    let root = r.root();
    let mut bad = Vec::new();
    for q in [
        "from n",
        "from n | head 1",
        "from n | tail 1",
        "from x",
        "from x | head 3",
        "from x | tail 3",
        "from a",
        "from d",
        "from m",
        "from a | x > 50",
        "from d | x < 70",
        "from a | head 17",
        "from d | head 23",
        "from a | tail 9",
        "from d | tail 31",
        "from a | x > 20 | head 5",
        "from m | head 13",
        "from a | skip 30 | head 4",
        "from a:partitions | values {min,max,n:len(objects)}",
    ] {
        let want = g.run(q).masked();
        for p in [1, 2, 4, 8] {
            let got = rust_run(&root, q, p).masked();
            if got != want {
                bad.push(format!("{q} (-P {p}):\n  go:   {want:?}\n  rust: {got:?}"));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{} mismatches:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// The filters that prune give the values a scan without pruning gives
/// (Go's `super` on a dump of the table).
#[test]
fn pruning_drops_nothing() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let (g, r) = (go.lake("g"), go.rust_lake("r"));
    fixture(&g);
    fixture(&r);
    let root = r.root();
    let mut bad = Vec::new();
    for (t, f) in PRUNED {
        let dump = go.tmp.path().join(format!("{t}.sup"));
        if !dump.exists() {
            std::fs::write(&dump, g.lines(&format!("from {t}")).join("\n")).unwrap();
        }
        let want = go
            .query(&format!("from '{}' | {f}", dump.display()))
            .sorted();
        let got = rust_run(&root, &format!("from {t} | {f}"), 1).sorted();
        let gogot = g.run(&format!("from {t} | {f}")).sorted();
        if got != want {
            bad.push(format!(
                "rust: from {t} | {f}:\n  want: {want:?}\n  got:  {got:?}"
            ));
        }
        if gogot != want {
            bad.push(format!(
                "go: from {t} | {f}:\n  want: {want:?}\n  got:  {gogot:?}"
            ));
        }
    }
    assert!(
        bad.is_empty(),
        "{} mismatches:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Steps that write, each run by Go on one lake and Rust on its twin.
const WRITES: &[&str] = &[
    // load, to main and to a branch, with and without a message.
    "values {x:100,s:'load'} | load asc",
    "from asc | x > 6 | values {x, s:s+'!'} | load asc@dev (message 'to dev')",
    "from asc@dev | x == 8 | load desc (author 'me' message 'msg' meta '{m:1}')",
    "values 1 | load nope",
    "values 1 | load asc@nope",
    // put, get and deref (from Go's db/ztests/put.yaml and deref.yaml).
    "values {k:'a',content:'hello'},{k:'a',content:'dup'},{k:'b',content:'world'} | values put(msgs, this)",
    "from msgs",
    "values {k:'a',content:'other'} | values put(msgs, this) | values get(msgs, this)?.content",
    "values {id:put(msgs, {k:'c',content:'c'}), x:1} | values x",
    "values 'd','e' | values {id:put(msgs, {k:this,content:this}), x:this} | where x=='d' | values id",
    "values ['c','d','e'] | unnest this | values get(msgs, this)?.content",
    "values {id:1,msgs:['hi','there','hi']} | values {id, msgs:[unnest msgs | values put(msgs, {k:this, content:this})]} | load traces",
    "from traces | unnest msgs | values deref(this)?.content",
    "values put('msgs@exp1', {k:'x',content:'on exp1'}) | values get('msgs@exp1', this)?.content",
    "values get(msgs, 'x') ?? 'not on main'",
    "values put(msgs, {nokey:1})",
    "values put(nokey, {k:'q'})",
    "values {k:'z',text:'hello'} | values deref(put(msgs, this))",
    "values {id:1,author:put(users, {id:7,name:'ann'}),body:put(msgs, {k:'b2',text:'hi'})} | load posts",
    "from posts | values [deref(author)?.name, deref(body)?.text]",
    "from posts | values [author, body] | unnest this | values deref(this)",
    "from posts | values get(msgs, body)?.text",
    "from posts | values deref(id)",
    "values get(asc, 4)",
    "values get(asc, 'str')",
    "values [get(asc, 99), get(desc, 12), get(nested, {id:5})]",
    "values 3, 11, 4.5 | values get(asc, this)",
    "values get('asc@dev', 0)",
    // Keys of mixed types, and missing keys, which sort between the
    // primitives and the records and arrays.
    "values 2, 'str', {a:1}, [1], 4.5, null, 99 | values get(mixasc, this)",
    "values 2, 'str', {a:1}, [1], 4.5, null, 99 | values get(mixdesc, this)",
];

/// Queries of [`WRITES`] whose results differ from Go's because of a Go
/// bug that port/DIVERGENCES.md lists (`why`), with Rust's results.
const GO_BUGS: &[(&str, &str, &[&str])] = &[
    (
        "values 2, 'str', {a:1}, [1], 4.5, null, 99 | values get(mixasc, this)",
        IN_CONTAINER,
        &[
            "{x:2,s:\"two\"}",
            "{x:\"str\",s:\"string\"}",
            "{x:{a:1},s:\"rec\"}",
            "{x:[1],s:\"arr\"}",
            "{x:4.5,s:\"float\"}",
            "{x:null,s:\"null\"}",
        ],
    ),
    (
        "values 2, 'str', {a:1}, [1], 4.5, null, 99 | values get(mixdesc, this)",
        IN_CONTAINER,
        &[
            "{x:2,s:\"two\"}",
            "{x:\"str\",s:\"string\"}",
            "{x:{a:1},s:\"rec\"}",
            "{x:[1],s:\"arr\"}",
            "{x:4.5,s:\"float\"}",
            "{x:null,s:\"null\"}",
        ],
    ),
];

/// A lookup reads the frames whose zone maps bound only some of their keys,
/// so it finds the record, array and null keys there, which Go misses.  (See
/// also "lake: `get`, `deref` and `put` miss rows by the types of their keys"
/// in port/DIVERGENCES.md.)
const IN_CONTAINER: &str = "bsup: zone-map pruning skips frames whose container equals an `in` literal (Go bug, fixed in Rust)";

#[test]
fn writes_match_go() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let (g, r) = (go.lake("g"), go.rust_lake("r"));
    for lake in [&g, &r] {
        fixture(lake);
        lake.db(&["create", "-q", "-orderby", "k", "msgs"]);
        lake.db(&["create", "-q", "-orderby", "id", "traces"]);
        lake.db(&["create", "-q", "-orderby", "id", "users"]);
        lake.db(&["create", "-q", "-orderby", "id", "posts"]);
        lake.db(&["branch", "-q", "-use", "msgs", "exp1"]);
    }
    let mut bad = Vec::new();
    let msgs_log = "from msgs:log | message.is_ok() | values id";
    for q in WRITES {
        let before = [g.lines(msgs_log), r.lines(msgs_log)];
        let want = g.run(q).masked();
        let got = r.rust(q, 1).masked();
        if let Some((_, why, lines)) = GO_BUGS.iter().find(|b| b.0 == *q) {
            if got == want || got.err.is_some() || got.lines != *lines {
                bad.push(format!("{q} ({why}):\n  go:   {want:?}\n  rust: {got:?}"));
            }
        } else if got != want {
            bad.push(format!("{q}:\n  go:   {want:?}\n  rust: {got:?}"));
        }
        if q.contains("load traces") {
            // The puts to msgs were committed before the load to traces,
            // as each putter is flushed before the load commits.
            for (lake, before) in [&g, &r].into_iter().zip(before) {
                let t = lake.lines("from traces:log | message.is_ok() | values id");
                let new: Vec<String> = lake
                    .lines(msgs_log)
                    .into_iter()
                    .filter(|id| !before.contains(id))
                    .collect();
                assert!(
                    !new.is_empty() && new.iter().all(|m| *m < t[0]),
                    "{new:?} {t:?}"
                );
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{} mismatches:\n{}",
        bad.len(),
        bad.join("\n")
    );
    assert_eq!(g.state(), r.state());
}

/// Loads into tables whose type has a ref (alone and in a union), which
/// cast the loaded values to it.
#[test]
fn ref_typed_tables_match_go() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let (g, r) = (go.lake("g"), go.rust_lake("r"));
    for g in [&g, &r] {
        g.db(&["create", "-q", "-orderby", "id", "users"]);
        let u = g
            .lines("from :tables | where name=='users' | values id")
            .remove(0);
        let u = u.trim_matches('"');
        for (t, author) in [
            ("posts", format!("ref({u},int64)")),
            ("posts2", format!("ref({u},int64)|null")),
        ] {
            let ty = format!("{{id:int64,author:{author}}}");
            g.db(&["create", "-q", "-orderby", "id", "-type", &ty, t]);
        }
    }
    for q in [
        "values {id:1,author:7} | load posts",
        "values {id:2,author:'8'} | load posts",
        "from posts | values {author, t:typeof(author)}",
        "values {id:1,author:7},{id:2,author:null} | load posts2",
        "from posts2 | values {author, t:typeof(author)}",
    ] {
        assert_eq!(r.rust(q, 1).masked(), g.run(q).masked(), "{q}");
    }
    assert_eq!(g.state(), r.state());
}

/// A ref to a dropped table derefs to an error, and deref needs a
/// database.
#[test]
fn deref_errors_match_go() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let (g, r) = (go.lake("g"), go.rust_lake("r"));
    for g in [&g, &r] {
        g.db(&["create", "-q", "-orderby", "k", "msgs"]);
        g.db(&["create", "-q", "-orderby", "id", "users"]);
        g.db(&["create", "-q", "-orderby", "id", "posts"]);
        g.run("values {id:1,author:put(users, {id:7,name:'ann'}),body:put(msgs, {k:'b',text:'hi'})} | load posts");
        g.db(&["drop", "-q", "-f", "users"]);
    }
    let m = g
        .lines("from :tables | where name=='msgs' | values id")
        .remove(0);
    let q = "from posts | values [deref(author), deref(body)?.text]";
    assert_eq!(r.rust(q, 1).masked(), g.run(q).masked());
    // Without a database.
    let q = format!("values 'a'::ref({m},string) | values deref(this)");
    let comp = QueryCompiler::new(Environment::new(Engine::Local, None));
    let ast = parse_text(&q).unwrap();
    let rctx = Context::new(superdb::Context::new());
    let mut rq: Box<dyn Puller> = comp.new_query(&rctx, &ast, 1).unwrap();
    assert_eq!(drain(&mut *rq), go.query(&q));
}

/// A table scan in a subquery of unnest's `into`, which Go's rungen
/// panics on, is an error (port/DIVERGENCES.md).
#[test]
fn unnest_into_table_scan_errors() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let g = go.rust_lake("r");
    g.db(&["create", "-q", "-orderby", "x", "t"]);
    g.load("t", "{x:1}");
    let got = g.rust("values {a:[1,2]} | unnest a into (from t)", 1);
    assert_eq!(
        got.err.as_deref(),
        Some("internal error: table scan cannot have a parent operator")
    );
}

/// Delete-where on twin lakes: Go's `super db delete -where` and Rust's
/// leave the same values (objects may be cut differently).
#[test]
fn delete_where_matches_go() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let (g, r) = (go.lake("g"), go.rust_lake("r"));
    fixture(&g);
    fixture(&r);
    let local = api::Local::from_root(r.root(), &exec::new_compiler_for_db);
    let root = r.root();
    for (t, branch, filter) in [
        ("asc", "main", "x > 3"),
        ("asc", "dev", "x == 8 or s == 'a'"),
        ("desc", "main", "x < 2 or x > 10"),
        ("nokey", "main", "s == 'nokey' or s == 'f'"),
        ("mixasc", "main", "s == 'rec' or s == 'nokey2' or s == 'a'"),
        ("mixdesc", "main", "s > 'm'"),
        ("multi", "main", "a == 2"),
        ("nested", "main", "k.id >= 3"),
        ("big", "main", "x % 3 == 0"),
        // Matches nothing: Go's error.
        ("asc", "main", "x == 9999"),
    ] {
        let out = g.try_db_in(
            "",
            &[
                "delete",
                "-q",
                "-use",
                &format!("{t}@{branch}"),
                "-where",
                filter,
            ],
        );
        let id = root.table_id(t).unwrap();
        let ctx = Context::new(superdb::Context::new());
        let res = local.delete_where(&ctx, id, branch, filter, &CommitMessage::default());
        match res {
            Ok(_) => assert!(
                out.status.success(),
                "{t} {filter}: {}",
                String::from_utf8_lossy(&out.stderr)
            ),
            Err(e) => assert_eq!(
                String::from_utf8_lossy(&out.stderr).trim_end(),
                e.to_string(),
                "{t} {filter}"
            ),
        }
        let q = format!("from {t}@{branch}");
        assert_eq!(g.run(&q).sorted(), r.run(&q).sorted(), "{t} {filter}");
        assert_eq!(r.rust(&q, 1).sorted(), r.run(&q).sorted(), "{t} {filter}");
    }
    assert_eq!(g.state_cut(), r.state_cut());
}

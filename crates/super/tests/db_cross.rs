//! `super db` against Go's `super db`, on shared lakes.
//!
//! * Shared lakes: Go and Rust take turns running the steps of a script
//!   on one lake (twice, so each runs every step once), and after each
//!   step both read the lake and must see the same tables, branches,
//!   values, objects and history.  So Rust's commands work on a lake Go
//!   made and Go reads every lake Rust's commands write.
//! * Twin lakes: Go runs the script on one lake and Rust on another; each
//!   step's output and error must match Go's, with IDs, times and object
//!   sizes masked (sizes may differ: P4-PLAN.md decision 5).
//!
//! The Go binary is `$SUPER`.  Without it the tests pass without checking
//! anything.  Every lake and HOME is in a temporary directory.

use std::path::Path;
use std::process::{Command, Stdio};

const RUST: &str = env!("CARGO_BIN_EXE_super");

fn go() -> Option<String> {
    let go = std::env::var("SUPER").ok().filter(|s| !s.is_empty());
    if go.is_none() {
        eprintln!("SUPER not set: skipping the Go cross-check");
    }
    go
}

/// The output of one command.
#[derive(Debug, PartialEq, Eq)]
struct Out {
    ok: bool,
    stdout: String,
    stderr: String,
}

/// Runs `bin db -attach lake args` in `dir` (also HOME), with `stdin`.
fn run(bin: &str, dir: &Path, args: &[String], stdin: Option<&str>) -> Out {
    run_at(bin, dir, "lake", args, stdin)
}

/// Runs `bin db -attach at args` in `dir` (also HOME), with `stdin`.
fn run_at(bin: &str, dir: &Path, at: &str, args: &[String], stdin: Option<&str>) -> Out {
    let mut c = Command::new(bin);
    c.arg("db")
        .arg("-attach")
        .arg(at)
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .env("SUPERDB_USER", "test")
        .env_remove("SUPER_HEAD_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn().unwrap();
    {
        use std::io::Write;
        let mut w = child.stdin.take().unwrap();
        if let Some(s) = stdin {
            w.write_all(s.as_bytes()).unwrap();
        }
    }
    let out = child.wait_with_output().unwrap();
    Out {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn query(bin: &str, dir: &Path, q: &str) -> Vec<String> {
    let out = run(bin, dir, &["-s".into(), "-c".into(), q.into()], None);
    assert!(out.ok, "{bin}: {q}: {}", out.stderr);
    out.stdout.lines().map(String::from).collect()
}

fn args(s: &[&str]) -> Vec<String> {
    s.iter().map(|s| s.to_string()).collect()
}

/// A step of the script: the arguments after `db -attach lake` (which may
/// depend on the lake, as read by `bin`) and standard input.
struct Step {
    args: fn(bin: &str, dir: &Path) -> Vec<String>,
    stdin: Option<&'static str>,
}

/// The IDs of the objects at the tip of `t`, in key order.
fn object_ids(bin: &str, dir: &Path, table: &str) -> Vec<String> {
    query(
        bin,
        dir,
        &format!("from {table}:objects | sort defuse(min), count | values id"),
    )
}

/// The commit IDs of `table`'s main branch, oldest first.
fn commit_ids(bin: &str, dir: &Path, table: &str) -> Vec<String> {
    let mut ids = query(
        bin,
        dir,
        &format!("from {table}:log | where nameof(this)=='Commit' | values id"),
    );
    ids.reverse();
    ids
}

macro_rules! step {
    ($($a:expr),* ; $stdin:expr) => {
        Step { args: |_, _| args(&[$($a),*]), stdin: $stdin }
    };
    ($($a:expr),*) => {
        Step { args: |_, _| args(&[$($a),*]), stdin: None }
    };
}

/// A step that runs `manage -q -config c.yaml` on the YAML `$y`.
macro_rules! config {
    ($y:expr) => {
        Step {
            args: |_, dir| {
                std::fs::write(dir.join("c.yaml"), format!("{}\n", $y)).unwrap();
                args(&["manage", "-q", "-config", "c.yaml"])
            },
            stdin: None,
        }
    };
}

fn script() -> Vec<Step> {
    vec![
        step!("create", "-orderby", "x:desc", "-objectcap", "3", "t"),
        step!("create", "u"),
        step!("create", "-orderby", "a.b", "s"),
        step!("create", "-orderby", "x", "t"),
        step!("use", "t"),
        step!("load", "-use", "t", "-" ;
            Some("{x:1,s:\"a\"}\n{x:5,s:\"b\"}\n{x:3,s:\"c\"}\n{x:8,s:\"d\"}\n{x:2,s:\"e\"}\n{x:7,s:\"f\"}\n{x:4}\n")),
        step!("load", "-use", "u", "-" ;
            Some("1\n\"two\"\n{three:3}\n[4]\nmap{5:5}\nnull\n")),
        step!("load", "-use", "s", "-message", "nested", "-meta", "{m:1}", "-" ;
            Some("{a:{b:2},v:1}\n{a:{b:1},v:2}\n{a:{c:1},v:3}\n{v:4}\n")),
        step!("load", "-use", "t", "-i", "csv", "-" ; Some("x,s\n10,g\n9,h\n")),
        step!("branch", "-use", "t", "dev"),
        step!("load", "-use", "t@dev", "-" ; Some("{x:6,s:\"dev\"}\n{x:0}\n")),
        step!("ls", "t"),
        step!("branch", "-use", "t"),
        step!("merge", "-use", "t@dev", "main"),
        step!("delete", "-use", "t", "-where", "x > 8"),
        Step {
            args: |bin, dir| {
                let mut a = args(&["compact", "-use", "t"]);
                a.extend(object_ids(bin, dir, "t").into_iter().take(3));
                a
            },
            stdin: None,
        },
        Step {
            args: |bin, dir| {
                let mut a = args(&["delete", "-use", "t"]);
                a.extend(object_ids(bin, dir, "t").into_iter().take(1));
                a
            },
            stdin: None,
        },
        Step {
            // Revert the first load.
            args: |bin, dir| {
                let mut a = args(&["revert", "-use", "t"]);
                a.push(commit_ids(bin, dir, "t")[0].clone());
                a
            },
            stdin: None,
        },
        step!("rename", "u", "u2"),
        step!("log", "-use", "s"),
        // Go's vacuum deletes objects that another branch holds
        // (port/DIVERGENCES.md, "db vacuum: deletes objects another
        // branch still holds"), so drop the branch first.
        step!("branch", "-d", "-use", "t", "dev"),
        step!("vacate", "-dryrun", "-use", "t"),
        // A timestamp (a time of day once parsed as the timestamp), and
        // the prompt's time, which has no fraction.
        step!("vacate", "-dryrun", "-use", "t", "2024-01-01T00:00:00.5Z"),
        step!(
            "vacate",
            "-dryrun",
            "-use",
            "t",
            "2024-01-01T00:00:00+01:00"
        ),
        step!(
            "vacate",
            "-dryrun",
            "-use",
            "t",
            "2024-01-01T0:00:00,1234567891Z"
        ),
        step!("vacate", "-use", "t", "2024-01-01T00:00:00.5Z" ; Some("n\n")),
        step!("vacate", "-f", "-use", "t", "2024-01-01T00:00:00Z"),
        step!("vacuum", "-dryrun", "-use", "t"),
        step!("vacuum", "-f", "-use", "t"),
        step!("manage", "-q"),
        step!("drop", "-f", "s"),
        step!(
            "-s",
            "-c",
            "create table q (a int64, b string); insert into q values (1, 'x'), (2, 'y')"
        ),
        step!("-s", "-c", "drop table q"),
        // Errors.
        step!("load", "-use", "nope", "-" ; Some("1\n")),
        step!("create", "t"),
        step!("use", "t@nobranch"),
        step!("merge", "-use", "t", "dev"),
        step!("compact", "-use", "t", "not-an-id"),
        step!("delete", "-use", "t", "-where", "x >"),
        step!("rename", "nope", "x"),
        step!("drop", "-f", "nope"),
        step!("ls"),
        step!("vacate", "-dryrun", "-use", "t", ""),
        step!("vacate", "-dryrun", "-use", "t", "2024-01-01"),
        step!("vacate", "-dryrun", "-use", "t", "2024-13-01T00:00:00Z"),
        step!("vacate", "-dryrun", "-use", "t", "2024-02-30T00:00:00Z"),
        step!("vacate", "-dryrun", "-use", "t", "2024-01-01T24:00:00Z"),
        step!("vacate", "-dryrun", "-use", "t", "2024-01-01T00:00:00Zx"),
        step!(
            "vacate",
            "-dryrun",
            "-use",
            "t",
            "2024-01-01T00:00:00+25:00"
        ),
        step!("vacate", "-dryrun", "-use", "t", "2024-01-01T00:00:00+0100"),
        step!("vacate", "-dryrun", "-use", "t", "\u{e9}"),
        step!("manage", "-q", "-interval", "2d"),
        step!("manage", "-q", "-interval", "1e3s"),
        step!("manage", "-q", "-interval", "1h2m3.5s"),
        config!("interval: 60"),
        config!("interval: -60"),
        config!("interval: 1.5"),
        config!("interval: true"),
        config!("interval: [1]"),
        config!("interval: 2d"),
        config!("interval: \"60\""),
        config!("interval: 1h\ntables: [{table: t, branch: main}]"),
        config!("- a"),
        config!("x"),
        config!("tables: x"),
        config!("tables: [x]"),
        config!("tables: [{table: [1]}]"),
        config!("foo: 1"),
        config!("tables:\n  - table: t\n    other: 1"),
        config!("interval: 1m\ninterval: 2m"),
        // Help shows Go's defaults: "auto" and "1m0s".
        step!("load", "-h"),
        step!("manage", "-h"),
    ]
}

/// What a reader sees in the lake: its tables, and each table's
/// branches, values, objects (without IDs or sizes) and commits.
fn view(bin: &str, dir: &Path) -> Vec<String> {
    let mut v = query(
        bin,
        dir,
        "from :tables | sort name | values {name,sortkeys,objectcap,framecap,sql}",
    );
    for name in query(bin, dir, "from :tables | sort name | values name") {
        let name: String = name.trim_matches('"').into();
        v.push(format!("== {name}"));
        let branches = query(
            bin,
            dir,
            &format!("from '{name}':branches | sort branch.name | values branch.name"),
        );
        for b in &branches {
            let b = b.trim_matches('"');
            v.push(format!("-- {b}"));
            v.extend(query(bin, dir, &format!("from '{name}'@'{b}' | sort this")));
            v.extend(query(
                bin,
                dir,
                &format!("from '{name}'@'{b}':objects | sort defuse(min), count | values {{type,min,max,count}}"),
            ));
            v.extend(query(
                bin,
                dir,
                &format!(
                    "from '{name}'@'{b}':log | where nameof(this)=='Commit' | values {{author,message:regexp_replace(message, '[0-9a-f-]{{36}} .*', 'OBJECT'),meta}}"
                ),
            ));
        }
    }
    v
}

/// Masks what may differ between two lakes: IDs, times, object sizes.
fn mask(s: &str) -> String {
    let re = |s: &str, pat: &str, with: &str| -> String {
        let re = regex_lite(pat);
        re(s, with)
    };
    let s = re(s, "uuid", "ID");
    let s = re(&s, "time", "TIME");
    re(&s, "size", "SIZE")
}

/// A tiny matcher for the three patterns `mask` needs (the workspace has
/// no regexp crate the tests can use).
fn regex_lite(kind: &str) -> impl Fn(&str, &str) -> String + '_ {
    move |s: &str, with: &str| {
        let b = s.as_bytes();
        let mut out = String::new();
        let mut i = 0;
        while i < b.len() {
            if let Some(n) = match kind {
                "uuid" => match_uuid(&b[i..]),
                "time" => match_time(&b[i..]),
                _ => match_size(&b[i..]),
            } {
                out.push_str(with);
                i += n;
                continue;
            }
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    }
}

fn hex(b: &[u8]) -> bool {
    b.iter().all(|c| c.is_ascii_hexdigit())
}

/// xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx or 0x and 32 hex digits.
fn match_uuid(b: &[u8]) -> Option<usize> {
    if b.len() >= 36
        && [8, 13, 18, 23].iter().all(|&k| b[k] == b'-')
        && [0..8, 9..13, 14..18, 19..23, 24..36]
            .iter()
            .all(|r| hex(&b[r.clone()]))
    {
        return Some(36);
    }
    if b.len() >= 34 && b.starts_with(b"0x") && hex(&b[2..34]) {
        return Some(34);
    }
    None
}

/// An RFC 3339 time in UTC: 2026-01-02T03:04:05[.nnn]Z.  Times in 2024
/// are the script's own (e.g., in vacate's prompt), so they stay.
fn match_time(b: &[u8]) -> Option<usize> {
    if b.len() < 20 || b[4] != b'-' || b[10] != b'T' || !b[..4].iter().all(u8::is_ascii_digit) {
        return None;
    }
    if b.starts_with(b"2024-") {
        return None;
    }
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    (b.get(i) == Some(&b'Z')).then_some(i + 1)
}

/// "<n> data bytes", "<n>B bytes", "<n>KB bytes" and "size:<n>".
fn match_size(b: &[u8]) -> Option<usize> {
    if let Some(rest) = b.strip_prefix(b"size:") {
        let n = rest.iter().take_while(|c| c.is_ascii_digit()).count();
        return (n > 0).then_some(5 + n);
    }
    if !b[0].is_ascii_digit() {
        return None;
    }
    let n = b
        .iter()
        .take_while(|c| c.is_ascii_digit() || **c == b'.')
        .count();
    for suffix in [&b" data bytes"[..], b"B bytes", b"KB bytes", b"MB bytes"] {
        if b[n..].starts_with(suffix) {
            return Some(n + suffix.len());
        }
    }
    None
}

#[test]
fn masks() {
    assert_eq!(
        mask("01a284ce-151f-7bc3-bbbf-0e7f96ec6e24 1 value in 87 data bytes 2026-12-17T16:20:28Z"),
        "ID 1 value in SIZE TIME"
    );
    assert_eq!(
        mask("{size:27822,x:0x01a284ce151f7bc3bbbf0e7f96ec6e24}"),
        "{SIZE,x:ID}"
    );
    assert_eq!(mask("653B bytes 20 records"), "SIZE 20 records");
}

#[test]
fn shared_lakes_go_first() {
    shared_lakes(0);
}

#[test]
fn shared_lakes_rust_first() {
    shared_lakes(1);
}

fn shared_lakes(first: usize) {
    let Some(go) = go() else { return };
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let bins = [go.as_str(), RUST];
    let init = run(bins[first], dir, &args(&["init", "-q", "lake"]), None);
    assert!(init.ok, "{init:?}");
    for (k, step) in script().iter().enumerate() {
        let bin = bins[(k + first) % 2];
        let a = (step.args)(bin, dir);
        let out = run(bin, dir, &a, step.stdin);
        let who = if bin == RUST { "Rust" } else { "Go" };
        let go_view = view(&go, dir);
        let rust_view = view(RUST, dir);
        assert_eq!(
            go_view, rust_view,
            "Go's view (left) and Rust's of the lake after {who} ran {a:?}: {out:?}"
        );
    }
}

#[test]
fn twin_lakes() {
    let Some(go) = go() else { return };
    let mut diffs = Diffs::default();
    let gdir = tempfile::tempdir().unwrap();
    let rdir = tempfile::tempdir().unwrap();
    let (gdir, rdir) = (gdir.path(), rdir.path());
    for (bin, dir) in [(go.as_str(), gdir), (RUST, rdir)] {
        let init = run(bin, dir, &args(&["init", "-q", "lake"]), None);
        assert!(init.ok, "{init:?}");
    }
    for step in script() {
        let ga = (step.args)(&go, gdir);
        let ra = (step.args)(RUST, rdir);
        let g = run(&go, gdir, &ga, step.stdin);
        let r = run(RUST, rdir, &ra, step.stdin);
        // Go lists branches in a random order (port/DIVERGENCES.md, "db:
        // branches listed in a varying order").
        let listing = ga[0] == "ls" || (ga[0] == "branch" && ga.len() == 3);
        let masked = |o: &Out| {
            // Help shows the HOME directory.
            let unhome = |s: &str| {
                s.replace(&*gdir.to_string_lossy(), "D")
                    .replace(&*rdir.to_string_lossy(), "D")
            };
            let mut stdout = mask(&unhome(&o.stdout));
            if listing {
                let mut lines: Vec<&str> = stdout.lines().collect();
                lines.sort();
                stdout = lines.join("\n");
            }
            Out {
                ok: o.ok,
                stdout,
                stderr: config_error(&ga, mask(&o.stderr)),
            }
        };
        diffs.check(
            masked(&g),
            masked(&r),
            format!("Go's output (left) and Rust's for {ga:?}"),
        );
        diffs.check(
            view(&go, gdir),
            view(&go, rdir),
            format!("Go's view of Go's lake (left) and of Rust's after {ga:?}"),
        );
    }
    diffs.finish();
}

/// For a `-config` step, just the first line of an error: Go's YAML
/// errors go on with an excerpt of the file Rust's leave out
/// (port/DIVERGENCES.md, "super db manage: YAML errors").
fn config_error(args: &[String], stderr: String) -> String {
    if args.iter().any(|a| a == "-config") {
        return stderr.lines().next().unwrap_or("").to_string();
    }
    stderr
}

/// Runs `bin db args` in `dir` with HOME `dir/home` and no attached
/// database, with `dir` in the output as "D".
fn bare(bin: &str, dir: &Path, a: &[&str]) -> Out {
    let out = Command::new(bin)
        .arg("db")
        .args(a)
        .current_dir(dir)
        .env("HOME", dir.join("home"))
        .env("USERPROFILE", dir.join("home"))
        .env("SUPERDB_USER", "test")
        .env_remove("SUPER_HEAD_DIR")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let d = dir.to_string_lossy();
    let fix = |b: &[u8]| String::from_utf8_lossy(b).replace(&*d, "D");
    Out {
        ok: out.status.success(),
        stdout: fix(&out.stdout),
        stderr: fix(&out.stderr),
    }
}

/// The attach and head state files and init's errors, as Go's: each
/// case runs in a new directory for each binary, and the outputs and the
/// files left in HOME must match.
#[test]
fn state_files() {
    let Some(go) = go() else { return };
    let mut diffs = Diffs::default();
    type Setup = fn(&Path);
    let cases: &[(Setup, &[&[&str]])] = &[
        // A database under a file.
        (
            |d| std::fs::write(d.join("f"), "").unwrap(),
            &[&["init", "f/x"], &["init", "f/x/y"], &["init", "f"]],
        ),
        // .super_attach is a directory: reading it fails.
        (
            |d| std::fs::create_dir_all(d.join("home/.super_attach")).unwrap(),
            &[&["ls"]],
        ),
        // .super_head is an empty directory: attach removes it.
        (
            |d| std::fs::create_dir_all(d.join("home/.super_head")).unwrap(),
            &[&["init", "-q", "lake"], &["attach", "lake"]],
        ),
        // .super_head is a directory that isn't empty.
        (
            |d| std::fs::create_dir_all(d.join("home/.super_head/x")).unwrap(),
            &[&["init", "-q", "lake"], &["attach", "lake"]],
        ),
    ];
    for (setup, cmds) in cases {
        let mut results = Vec::new();
        for bin in [go.as_str(), RUST] {
            let dir = tempfile::tempdir().unwrap();
            let dir = dir.path();
            std::fs::create_dir_all(dir.join("home")).unwrap();
            setup(dir);
            let outs: Vec<Out> = cmds.iter().map(|a| bare(bin, dir, a)).collect();
            let mut home: Vec<String> = std::fs::read_dir(dir.join("home"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            home.sort();
            results.push((outs, home));
        }
        let rust = results.pop().unwrap();
        let go = results.pop().unwrap();
        diffs.check(go, rust, format!("Go (left) and Rust for {cmds:?}"));
    }
    diffs.finish();
}

/// The mismatches of a test, reported together at its end so that one
/// doesn't hide the others.
#[derive(Default)]
struct Diffs(Vec<String>);

impl Diffs {
    fn check<T: PartialEq + std::fmt::Debug>(&mut self, left: T, right: T, what: String) {
        if left != right {
            self.0
                .push(format!("{what}\n  left: {left:?}\n right: {right:?}"));
        }
    }

    fn finish(self) {
        assert!(
            self.0.is_empty(),
            "{} mismatches:\n{}",
            self.0.len(),
            self.0.join("\n")
        );
    }
}

/// Go's `super db serve` on a new lake in `dir`, stopped when dropped.
struct Service {
    child: std::process::Child,
    url: String,
}

impl Service {
    fn start(go: &str, dir: &Path) -> Service {
        let init = run(go, dir, &args(&["init", "-q", "lake"]), None);
        assert!(init.ok, "{init:?}");
        let child = Command::new(go)
            .args(["db", "serve", "-l", "localhost:0", "-portfile", "port"])
            .args(["-log.path", "service.log", "lake"])
            .current_dir(dir)
            .env("HOME", dir)
            .env("USERPROFILE", dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut svc = Service {
            child,
            url: String::new(),
        };
        // Wait for the service to write its port, which it does once it
        // listens.
        let port = dir.join("port");
        for _ in 0..500 {
            if let Ok(p) = std::fs::read_to_string(&port)
                && !p.trim().is_empty()
            {
                svc.url = format!("http://localhost:{}", p.trim());
                return svc;
            }
            if let Some(status) = svc.child.try_wait().unwrap() {
                panic!("super db serve exited: {status}");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("super db serve wrote no port file");
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        // Go ignores some signals; kill it outright.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn remote_twins() {
    // The script through Go's client and through Rust's, each against a
    // Go service of its own: outputs and errors must match.
    let Some(go) = go() else { return };
    let mut diffs = Diffs::default();
    let gdir = tempfile::tempdir().unwrap();
    let rdir = tempfile::tempdir().unwrap();
    let (gdir, rdir) = (gdir.path(), rdir.path());
    let gsvc = Service::start(&go, gdir);
    let rsvc = Service::start(&go, rdir);
    for step in script() {
        let ga = (step.args)(&go, gdir);
        let ra = (step.args)(RUST, rdir);
        let mut g = run_at(&go, gdir, &gsvc.url, &ga, step.stdin);
        let r = run_at(RUST, rdir, &rsvc.url, &ra, step.stdin);
        if ga[0] == "branch" && ga[1] == "-d" {
            // Go's client can't remove a remote branch (port/
            // DIVERGENCES.md, "client: removing a remote branch"), so
            // remove Go's with Rust's client, keeping the lakes alike.
            assert_eq!(g.stderr, "TBD remote.RemoveBranch\n");
            g = run_at(RUST, gdir, &gsvc.url, &ga, step.stdin);
        }
        if ga[0] == "drop" && !g.ok {
            // Rust's drop doesn't quote the name of a missing table
            // (port/DIVERGENCES.md, "db: table folders").
            assert_eq!(g.stderr, "\"nope\": table not found\n");
            g.stderr = "nope: table not found\n".into();
        }
        let listing = ga[0] == "ls" || (ga[0] == "branch" && ga.len() == 3);
        let masked = |o: &Out| {
            // Help shows the HOME directory.
            let unhome = |s: &str| {
                s.replace(&*gdir.to_string_lossy(), "D")
                    .replace(&*rdir.to_string_lossy(), "D")
            };
            let mut stdout = mask(&unhome(&o.stdout));
            if listing {
                let mut lines: Vec<&str> = stdout.lines().collect();
                lines.sort();
                stdout = lines.join("\n");
            }
            Out {
                ok: o.ok,
                stdout,
                stderr: config_error(&ga, mask(&o.stderr).replace(&rsvc.url, &gsvc.url)),
            }
        };
        diffs.check(
            masked(&g),
            masked(&r),
            format!("Go's output (left) and Rust's for {ga:?}"),
        );
        diffs.check(
            view(&go, gdir),
            view(&go, rdir),
            format!("Go's view of the lakes after {ga:?}"),
        );
    }
    diffs.finish();
}

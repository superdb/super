//! `super` with S3 (rustfs): lakes in S3, `s3://` inputs and outputs,
//! and the service on an S3 lake, each checked against Go's `super`
//! (`$SUPER`) where Go is given, and a signal during a load into S3.
//!
//! * Shared lakes: Go and Rust take turns running the steps of a script
//!   on one S3 lake (twice, so each runs every step once), and after each
//!   step both read the lake and must see the same values, tables,
//!   objects and history.
//! * Inputs and outputs: each reads the objects the other writes, small
//!   and large (a multipart upload), and `-split` output.
//! * The Rust service on an S3 lake, with Go's client; Go then reads the
//!   lake directly.
//! * SIGINT and SIGTERM during a load into an S3 lake leave a whole
//!   commit or none, no data object that no commit holds, and no
//!   multipart upload in progress.  (The lake's writer checks for a
//!   cancellation between objects, so an upload under way finishes and its
//!   object is removed with the rest of the load; a writer dropped
//!   mid-upload aborts it, which superdb-db's s3_tests check.)
//! * SIGINT while `super -o s3://...` or `-split` writes leaves the
//!   object at the key as it was and no upload open.
//! * Settings come from Go's variables only, and a missing key or missing
//!   credentials fail with Go's errors.
//!
//! Without rustfs (see `superdb_testutil::rustfs`) the tests pass without
//! checking anything, and without `$SUPER` the cross-checks do.  Every
//! HOME is a temporary directory and every server binds 127.0.0.1.

// The load tests signal super with kill(2), and the rustfs the tests
// run is fetched for Linux and macOS only, so this is Unix-only.
#![cfg(unix)]

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use superdb_testutil::rustfs::Rustfs;

const RUST: &str = env!("CARGO_BIN_EXE_super");
const BUCKET: &str = "bucket";

fn go() -> Option<String> {
    let go = std::env::var("SUPER").ok().filter(|s| !s.is_empty());
    if go.is_none() {
        eprintln!("SUPER not set: skipping the Go cross-check");
    }
    go
}

/// A rustfs with a bucket, and a temporary HOME.
struct S3 {
    fs: Rustfs,
    home: tempfile::TempDir,
}

impl S3 {
    fn start() -> Option<S3> {
        let Some(fs) = Rustfs::start() else {
            eprintln!("skipping: no rustfs (see superdb_testutil::rustfs)");
            return None;
        };
        fs.create_bucket(BUCKET);
        Some(S3 {
            fs,
            home: tempfile::tempdir().unwrap(),
        })
    }

    fn dir(&self) -> &Path {
        self.home.path()
    }

    fn cmd(&self, bin: &str, args: &[&str]) -> Command {
        let mut c = Command::new(bin);
        c.args(args)
            .current_dir(self.dir())
            .env("HOME", self.dir())
            .env("USERPROFILE", self.dir())
            .env("SUPERDB_USER", "test")
            .env_remove("SUPER_HEAD_DIR")
            .envs(self.fs.env())
            .stdin(Stdio::null());
        c
    }

    fn run(&self, bin: &str, args: &[&str]) -> Output {
        self.cmd(bin, args).output().unwrap()
    }

    /// Runs `bin args`, which must succeed, and returns its output.
    fn ok(&self, bin: &str, args: &[&str]) -> String {
        let out = self.run(bin, args);
        assert!(
            out.status.success(),
            "{bin} {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    /// The lines of `bin db -attach lake -s -c q`.
    fn query(&self, bin: &str, lake: &str, q: &str) -> Vec<String> {
        self.ok(bin, &["db", "-attach", lake, "-s", "-c", q])
            .lines()
            .map(String::from)
            .collect()
    }

    /// The keys of the bucket under `prefix`.
    fn keys(&self, prefix: &str) -> BTreeSet<String> {
        let mut keys = BTreeSet::new();
        let mut token = String::new();
        loop {
            let mut q = format!("{BUCKET}?list-type=2&prefix={prefix}");
            if !token.is_empty() {
                q.push_str(&format!("&continuation-token={}", urlencode(&token)));
            }
            let body = String::from_utf8(self.fs.curl(&[], &q).unwrap()).unwrap();
            keys.extend(tags(&body, "Key"));
            match tags(&body, "NextContinuationToken").into_iter().next() {
                Some(t) => token = t,
                None => return keys,
            }
        }
    }

    /// The number of multipart uploads in progress in the bucket.
    fn uploads(&self) -> usize {
        let body = self.fs.curl(&[], &format!("{BUCKET}?uploads")).unwrap();
        String::from_utf8_lossy(&body).matches("<Upload>").count()
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.dir().join(name), text).unwrap();
    }
}

/// The text of each `<tag>` element of `xml`.
fn tags(xml: &str, tag: &str) -> Vec<String> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    xml.split(&open)
        .skip(1)
        .filter_map(|s| s.split_once(&close).map(|(v, _)| v.replace("&amp;", "&")))
        .collect()
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// What a reader sees of an S3 lake: everything a step can change.
fn view(s3: &S3, bin: &str, lake: &str) -> Vec<String> {
    let mut v = s3.query(bin, lake, "from :tables | sort name | values name");
    for t in s3.query(bin, lake, "from :tables | sort name | values name") {
        let t = t.trim_matches('"');
        v.push(format!("== {t}"));
        v.extend(s3.query(bin, lake, &format!("from {t} | sort this")));
        v.extend(s3.query(
            bin,
            lake,
            &format!("from {t}:branches | sort branch.name | values branch.name"),
        ));
        v.extend(s3.query(
            bin,
            lake,
            &format!(
                "from {t}:objects | sort id | values {{id,count,min:defuse(min),max:defuse(max)}}"
            ),
        ));
        v.extend(s3.query(
            bin,
            lake,
            &format!("from {t}:log | where nameof(this)=='Commit' | values {{id,parent,message}}"),
        ));
    }
    v
}

#[test]
fn shared_lake() {
    let Some(go) = go() else { return };
    let Some(s3) = S3::start() else { return };
    s3.write("a.sup", "{x:3,s:\"a\"}\n{x:1,s:\"b\"}\n");
    s3.write("b.sup", "{x:2,s:\"c\"}\n{x:5,s:\"d\"}\n");
    s3.write("c.sup", "{x:4,s:\"e\"}\n");
    s3.fs
        .put_object(BUCKET, "in/d.sup", b"{x:6,s:\"f\"}\n{x:0,s:\"g\"}\n");
    let steps: &[&[&str]] = &[
        &["create", "-q", "-orderby", "x", "t"],
        &["load", "-q", "-use", "t", "a.sup"],
        &["load", "-q", "-use", "t", "b.sup"],
        &["branch", "-q", "-use", "t", "dev"],
        &["load", "-q", "-use", "t@dev", "c.sup"],
        &["merge", "-q", "-use", "t@dev", "main"],
        &["load", "-q", "-use", "t", "s3://bucket/in/d.sup"],
        &["delete", "-q", "-use", "t", "-where", "x==3"],
        &["create", "-q", "u"],
        &["-s", "-c", "from t | x>=5 | load u"],
        &["rename", "-q", "u", "v"],
        &["drop", "-q", "-f", "v"],
    ];
    for (i, first) in [&go, &RUST.to_string()].into_iter().enumerate() {
        let lake = format!("s3://{BUCKET}/lake{i}");
        let bins = if i == 0 {
            [go.as_str(), RUST]
        } else {
            [RUST, go.as_str()]
        };
        s3.ok(first, &["db", "init", "-q", &lake]);
        for (k, step) in steps.iter().enumerate() {
            let bin = bins[k % 2];
            let mut args = vec!["db", "-attach", &lake];
            args.extend_from_slice(step);
            s3.ok(bin, &args);
            let (g, r) = (view(&s3, &go, &lake), view(&s3, RUST, &lake));
            assert_eq!(r, g, "after {bin} ran {step:?}: Rust's view, then Go's");
        }
        // The lake ends with t holding every value but the deleted one.
        assert_eq!(
            s3.query(RUST, &lake, "from t | values x"),
            ["0", "1", "2", "4", "5", "6"]
        );
    }
}

#[test]
fn inputs_and_outputs() {
    let Some(s3) = S3::start() else { return };
    let go = go();
    let both: Vec<&str> = match &go {
        Some(g) => vec![RUST, g.as_str()],
        None => vec![RUST],
    };
    s3.fs
        .put_object(BUCKET, "a.sup", b"{x:1,s:\"a\"}\n{x:2,s:\"b\"}\n");
    s3.fs.put_object(BUCKET, "b.json", b"{\"x\":3}\n");

    // Reading: several inputs, a format detected, a query's from, a
    // missing object.
    for &bin in &both {
        assert_eq!(
            s3.ok(
                bin,
                &[
                    "-s",
                    "-c",
                    "sort x",
                    "s3://bucket/a.sup",
                    "s3://bucket/b.json"
                ]
            ),
            "{x:1,s:\"a\"}\n{x:2,s:\"b\"}\n{x:3}\n"
        );
        assert_eq!(
            s3.ok(bin, &["-s", "-c", "from 's3://bucket/a.sup' | count()"]),
            "2\n"
        );
        // A write to a missing bucket says so.
        let out = s3.run(bin, &["-o", "s3://nobucket/x.sup", "s3://bucket/a.sup"]);
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .starts_with("NoSuchBucket: The specified bucket does not exist\n"),
            "{bin}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let out = s3.run(bin, &["-s", "s3://bucket/missing.sup"]);
        assert!(!out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            "s3://bucket/missing.sup: file does not exist\n"
        );
        // Typing a missing object to compile a query (-static) reports
        // the engine's error without the path, as Go does.
        let out = s3.run(bin, &["-static", "-s", "-c", "from 's3://bucket/nope.sup'"]);
        assert!(!out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            "file does not exist at line 1, column 6:\n\
             from 's3://bucket/nope.sup'\n     ~~~~~~~~~~~~~~~~~~~~~~\n",
            "{bin}"
        );
    }
    // Rust's errors for missing objects under -static are Go's.
    if let Some(g) = &go {
        for args in [
            &["-static", "-s", "s3://bucket/missing.sup"][..],
            &[
                "-static",
                "-s",
                "-c",
                "from 's3://bucket/nope.sup' | count()",
            ],
            &["-static", "-s", "-c", "from 's3://nobucket/x.sup'"],
            &["-static", "-s", "-c", "from 's3://bucket/a.sup' | count()"],
        ] {
            let (r, g) = (s3.run(RUST, args), s3.run(g, args));
            assert_eq!(
                (
                    r.status.code(),
                    String::from_utf8_lossy(&r.stdout),
                    String::from_utf8_lossy(&r.stderr)
                ),
                (
                    g.status.code(),
                    String::from_utf8_lossy(&g.stdout),
                    String::from_utf8_lossy(&g.stderr)
                ),
                "{args:?}"
            );
        }
    }

    // Each reads what the other writes, small and large (a multipart
    // upload, and a BSUP file read by seeking).
    let big = s3.dir().join("big.sup");
    let mut text = String::new();
    for i in 0..300_000u64 {
        let h = i.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        text.push_str(&format!(
            "{{i:{i},h:\"{h:016x}{:016x}\"}}\n",
            h.rotate_left(17)
        ));
    }
    std::fs::write(&big, text).unwrap();
    let big = big.to_str().unwrap();
    for &writer in &both {
        let w = if writer == RUST { "rust" } else { "go" };
        let small = format!("s3://bucket/out/{w}/a.bsup");
        let large = format!("s3://bucket/out/{w}/big.bsup");
        s3.ok(writer, &["-f", "bsup", "-o", &small, "s3://bucket/a.sup"]);
        s3.ok(writer, &["-f", "bsup", "-o", &large, big]);
        for &reader in &both {
            assert_eq!(
                s3.ok(reader, &["-s", &small]),
                "{x:1,s:\"a\"}\n{x:2,s:\"b\"}\n",
                "{reader} reading {small}"
            );
            assert_eq!(
                s3.ok(reader, &["-f", "line", "-c", "count()", &large]),
                "300000\n",
                "{reader} reading {large}"
            );
            assert_eq!(
                s3.ok(reader, &["-s", "-c", "i==123456 | values h", &large]),
                format!(
                    "\"{:016x}{:016x}\"\n",
                    123456u64.wrapping_mul(0x9e37_79b9_7f4a_7c15),
                    123456u64
                        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                        .rotate_left(17)
                ),
                "{reader} reading {large}"
            );
        }
    }
    assert_eq!(s3.uploads(), 0);

    // -split writes a file per type.
    s3.ok(
        RUST,
        &[
            "-f",
            "sup",
            "-split",
            "s3://bucket/split",
            "-c",
            "values 1, 'a', 2",
        ],
    );
    assert_eq!(
        s3.keys("split/"),
        BTreeSet::from(["split/0.sup".to_string(), "split/1.sup".to_string()])
    );
    for &bin in &both {
        assert_eq!(s3.ok(bin, &["-s", "s3://bucket/split/0.sup"]), "1\n2\n");
        assert_eq!(s3.ok(bin, &["-s", "s3://bucket/split/1.sup"]), "\"a\"\n");
    }
}

/// The address in a portfile, once the service has written it.
fn await_portfile(path: &Path, child: &mut Child) -> String {
    let start = Instant::now();
    loop {
        if let Ok(s) = std::fs::read_to_string(path)
            && !s.is_empty()
        {
            return s.trim().to_string();
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!("super db serve exited: {status}");
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "super db serve didn't write its portfile"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn service_on_s3_lake() {
    let Some(go) = go() else { return };
    let Some(s3) = S3::start() else { return };
    let lake = format!("s3://{BUCKET}/served");
    s3.write("a.sup", "{x:2}\n{x:1}\n");
    let portfile = s3.dir().join("port");
    let mut serve = s3
        .cmd(
            RUST,
            &[
                "db",
                "serve",
                "-l",
                "127.0.0.1:0",
                "-portfile",
                portfile.to_str().unwrap(),
                "-log.level",
                "warn",
                &lake,
            ],
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let port = await_portfile(&portfile, &mut serve);
    let url = format!("http://127.0.0.1:{port}");
    let res = std::panic::catch_unwind(|| {
        s3.ok(
            &go,
            &["db", "-attach", &url, "create", "-q", "-orderby", "x", "t"],
        );
        s3.ok(
            &go,
            &["db", "-attach", &url, "load", "-q", "-use", "t", "a.sup"],
        );
        assert_eq!(s3.query(&go, &url, "from t | values x"), ["1", "2"]);
        // Go reads the lake the Rust service wrote, and the service sees
        // what Go adds directly.
        assert_eq!(s3.query(&go, &lake, "from t | values x"), ["1", "2"]);
        s3.write("b.sup", "{x:0}\n");
        s3.ok(
            &go,
            &["db", "-attach", &lake, "load", "-q", "-use", "t", "b.sup"],
        );
        assert_eq!(s3.query(RUST, &url, "from t | values x"), ["0", "1", "2"]);
    });
    let _ = serve.kill();
    let _ = serve.wait();
    if let Err(e) = res {
        std::panic::resume_unwind(e);
    }
}

/// Delays, in milliseconds, after which to signal a load.
const DELAYS: &[u64] = &[0, 10, 30, 60, 100, 150, 250, 400, 600, 900, 1300, 1800];

fn signal(child: &Child, sig: libc::c_int) {
    // SAFETY: kill(2) on a child this test started and hasn't reaped.
    unsafe {
        libc::kill(child.id() as libc::pid_t, sig);
    }
}

/// Waits for a signaled `super`, failing if it hangs, and says whether it
/// finished its work (status 0) rather than stopping (status 1) or dying
/// before it installed its handlers.
fn finished(mut child: Child) -> Option<bool> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            let mut stderr = String::new();
            use std::io::Read;
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut stderr)
                .unwrap();
            return match status.code() {
                Some(0) => Some(true),
                Some(1) => {
                    assert_eq!(stderr, "", "stderr of a signaled super");
                    Some(false)
                }
                None => None,
                Some(c) => panic!("exit status {c}: {stderr}"),
            };
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("super didn't end after its signal");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn load_interrupted() {
    let Some(s3) = S3::start() else { return };
    let lake = format!("s3://{BUCKET}/lake");
    s3.ok(RUST, &["db", "init", "-q", &lake]);
    s3.ok(
        RUST,
        &["db", "-attach", &lake, "create", "-q", "-orderby", "x", "t"],
    );
    let id = s3.query(RUST, &lake, "from :tables | values id")[0].clone();
    let id = id.trim_start_matches("0x");
    // Large enough for data objects of several parts (multipart uploads)
    // and a load that takes a while.
    const N: u64 = 400_000;
    let mut text = String::new();
    for i in 0..N {
        let x = (1 + i * 7919) % 1_000_003;
        let h = i.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        text.push_str(&format!(
            "{{x:{x},s:\"{h:016x}{:016x}\"}}\n",
            h.rotate_left(29)
        ));
    }
    s3.write("in.sup", &text);
    s3.ok(RUST, &["-f", "bsup", "-o", "in.bsup", "in.sup"]);
    let (mut loads, mut stopped) = (0usize, 0);
    for (k, &delay) in DELAYS.iter().enumerate() {
        let sig = if k % 2 == 0 {
            libc::SIGINT
        } else {
            libc::SIGTERM
        };
        let child = s3
            .cmd(
                RUST,
                &["db", "-attach", &lake, "load", "-q", "-use", "t", "in.bsup"],
            )
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(delay));
        signal(&child, sig);
        match finished(child) {
            Some(true) => loads += 1,
            Some(false) => stopped += 1,
            None => {}
        }
        // No upload is left open, every stored object is held by a
        // commit, and every commit is whole.
        assert_eq!(
            s3.uploads(),
            0,
            "multipart uploads left after delay {delay}"
        );
        let stored: BTreeSet<String> = s3
            .keys(&format!("lake/{id}/data/"))
            .into_iter()
            .map(|k| {
                k.rsplit('/')
                    .next()
                    .unwrap()
                    .trim_end_matches(".bsup")
                    .to_string()
            })
            .collect();
        let mut committed = BTreeSet::new();
        for c in s3.query(
            RUST,
            &lake,
            "from t:log | where nameof(this)=='Commit' | values id",
        ) {
            committed.extend(s3.query(RUST, &lake, &format!("from t@{c}:objects | values id")));
        }
        let committed: BTreeSet<String> = committed
            .into_iter()
            .map(|s| s.trim_start_matches("0x").to_string())
            .collect();
        assert!(
            stored.is_subset(&committed),
            "data objects no commit holds after delay {delay}: {:?}",
            stored.difference(&committed).collect::<Vec<_>>()
        );
        assert_eq!(
            s3.query(
                RUST,
                &lake,
                "from t:log | where nameof(this)=='Commit' | count()"
            ),
            [format!("{loads}")]
        );
        assert_eq!(
            s3.query(RUST, &lake, "from t | count()"),
            [format!("{}", loads as u64 * N)]
        );
    }
    assert!(stopped > 0, "no load was stopped by its signal");
}

/// SIGINT while `super` writes to S3 leaves the object at the key as it
/// was and no multipart upload open, for `-o` and `-split`, small (one
/// put) and large (a multipart upload under way), as Go's does: its
/// upload fails with the canceled context.  The query reads standard
/// input, which stays open, so the signal always lands mid-query.
#[test]
fn output_interrupted() {
    use std::io::Write;
    let Some(s3) = S3::start() else { return };
    let mut large = String::new();
    for i in 0..300_000u64 {
        large.push_str(&format!("{{x:{i},s:\"{:032x}\"}}\n", i * 7919));
    }
    for (name, text) in [("small", "{x:1}\n"), ("large", large.as_str())] {
        for split in [false, true] {
            let (dir, key) = match split {
                false => (name.to_string(), name.to_string()),
                true => (format!("{name}-split"), format!("{name}-split/0.sup")),
            };
            s3.fs.put_object(BUCKET, &key, b"old");
            let url = format!("s3://{BUCKET}/{dir}");
            let flag = if split { "-split" } else { "-o" };
            let mut child = s3
                .cmd(RUST, &["-s", flag, &url, "-"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            // Held open until super exits.
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(text.as_bytes()).unwrap();
            stdin.flush().unwrap();
            if name == "large" {
                // Wait for the upload to start.
                let start = Instant::now();
                while s3.uploads() == 0 {
                    assert!(
                        start.elapsed() < Duration::from_secs(60),
                        "no upload started"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            } else {
                std::thread::sleep(Duration::from_millis(300));
            }
            signal(&child, libc::SIGINT);
            let out = child.wait_with_output().unwrap();
            drop(stdin);
            let what = format!("{name} {flag}");
            assert_eq!(out.status.code(), Some(1), "{what}");
            // Quietly, where Go's prints "context canceled" (see
            // port/DIVERGENCES.md).
            assert_eq!(String::from_utf8_lossy(&out.stderr), "", "{what}");
            assert_eq!(
                s3.fs.curl(&[], &format!("{BUCKET}/{key}")).unwrap(),
                b"old",
                "{what}"
            );
            assert_eq!(s3.uploads(), 0, "{what}");
        }
    }
}

/// The S3 settings come from Go's variables only, a missing key and
/// missing credentials fail as Go's do, and Go's alternate names for the
/// keys work.
#[test]
fn settings_and_errors() {
    let Some(s3) = S3::start() else { return };
    s3.fs.put_object(BUCKET, "x", b"1\n");
    let mut bins = vec![RUST.to_string()];
    bins.extend(go());
    let run = |bin: &str, args: &[&str], env: &[(&str, &str)], remove: &[&str]| {
        let mut c = s3.cmd(bin, args);
        for k in remove {
            c.env_remove(k);
        }
        c.envs(env.iter().copied());
        let out = c.output().unwrap();
        (
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };
    let x = format!("s3://{BUCKET}/x");
    let none: &[&str] = &[];
    for bin in &bins {
        // Variables Go's SDK doesn't read are ignored.
        let ignored = [
            ("AWS_ENDPOINT_URL", "http://127.0.0.1:1"),
            ("AWS_ENDPOINT", "http://127.0.0.1:1"),
            ("AWS_ALLOW_HTTP", "false"),
            ("AWS_BUCKET", "nope"),
            ("AWS_SKIP_SIGNATURE", "true"),
            ("AWS_VIRTUAL_HOSTED_STYLE_REQUEST", "true"),
        ];
        assert_eq!(
            run(bin, &["-s", &x], &ignored, none),
            ("1\n".into(), "".into()),
            "{bin}"
        );
        // Go's SDK's other names for the keys.
        let keys = [
            ("AWS_ACCESS_KEY", superdb_testutil::rustfs::ACCESS_KEY),
            ("AWS_SECRET_KEY", s3.fs.secret_key()),
        ];
        let remove = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"];
        assert_eq!(
            run(bin, &["-s", &x], &keys, &remove),
            ("1\n".into(), "".into()),
            "{bin}"
        );
    }
    // The rest must match Go's output, if Go is given, and else these.
    let no_creds = format!(
        "{x}: NoCredentialProviders: no valid providers in chain. Deprecated.\n\tFor verbose messaging see aws.Config.CredentialsChainVerboseErrors\n"
    );
    let no_key = |op: &str| {
        format!(
            "InvalidParameter: 1 validation error(s) found.\n- minimum field size of 1, {op}Input.Key.\n"
        )
    };
    let root = format!("s3://{BUCKET}");
    let cases: Vec<(Vec<&str>, Vec<&str>, String)> = vec![
        (
            vec!["-s", &x],
            vec![
                "AWS_ACCESS_KEY_ID",
                "AWS_SECRET_ACCESS_KEY",
                "AWS_SESSION_TOKEN",
                "AWS_PROFILE",
                "AWS_SHARED_CREDENTIALS_FILE",
                "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
                "AWS_CONTAINER_CREDENTIALS_FULL_URI",
                "AWS_WEB_IDENTITY_TOKEN_FILE",
            ],
            no_creds,
        ),
        (
            vec!["-s", &root],
            vec![],
            format!("{root}: {}\n", no_key("HeadObject")),
        ),
        (
            vec!["-s", "-o", &root, "-c", "values 1"],
            vec![],
            format!("{}\n", no_key("PutObject")),
        ),
    ];
    for (args, remove, want) in &cases {
        let rust = run(RUST, args, &[], remove);
        assert_eq!(rust.1, *want, "{args:?}");
        if let Some(go) = go() {
            assert_eq!(run(&go, args, &[], remove), rust, "Go and Rust: {args:?}");
        }
    }
}

/// A forwarding proxy to `upstream`: a CONNECT is answered and then
/// tunneled, any other request (absolute-form, as Go sends plain http) is
/// passed through as it is.  Counts the connections it takes.
fn forwarding_proxy(upstream: u16) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n = count.clone();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let Ok(client) = client else { return };
            n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(client.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() {
                    return;
                }
                let mut server = TcpStream::connect(("127.0.0.1", upstream)).unwrap();
                if first.starts_with("CONNECT ") {
                    // Skip the CONNECT's headers.
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    (&client).write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
                } else {
                    server.write_all(first.as_bytes()).unwrap();
                }
                let pending = reader.buffer().to_vec();
                server.write_all(&pending).unwrap();
                let (mut c, mut s) = (client.try_clone().unwrap(), server.try_clone().unwrap());
                let up = std::thread::spawn(move || {
                    let _ = std::io::copy(&mut c, &mut s);
                    let _ = s.shutdown(std::net::Shutdown::Write);
                });
                let mut c = client;
                let _ = std::io::copy(&mut server, &mut c);
                let _ = c.shutdown(std::net::Shutdown::Both);
                let _ = up.join();
            });
        }
    });
    (port, count)
}

/// The proxy for S3 requests is Go's choice: the request scheme's
/// variable (`HTTP_PROXY` for http; `ALL_PROXY` isn't read), never for
/// loopback, and not for a host in `NO_PROXY`.
#[test]
fn proxies() {
    let Some(s3) = S3::start() else { return };
    s3.fs.put_object(BUCKET, "x", b"1\n");
    let mut bins = vec![RUST.to_string()];
    bins.extend(go());
    let x = format!("s3://{BUCKET}/x");
    let (port, count) = forwarding_proxy(s3.fs.port());
    let proxy = format!("http://127.0.0.1:{port}");
    let dead = "http://127.0.0.1:1";
    let read = |bin: &str, env: &[(&str, &str)]| {
        let out = s3
            .cmd(bin, &["-s", &x])
            .envs(env.iter().copied())
            .output()
            .unwrap();
        (
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };
    let ok = ("1\n".to_string(), String::new());
    let far = format!("http://s3.invalid:{}", s3.fs.port());
    for bin in &bins {
        // Loopback: direct, whatever is set.
        let env = [
            ("HTTP_PROXY", dead),
            ("HTTPS_PROXY", dead),
            ("ALL_PROXY", dead),
        ];
        assert_eq!(read(bin, &env), ok, "{bin}");
        // Another host over http: HTTP_PROXY, not HTTPS_PROXY or ALL_PROXY.
        let before = count.load(std::sync::atomic::Ordering::SeqCst);
        let env = [
            ("AWS_ENDPOINT_URL_S3", far.as_str()),
            ("HTTP_PROXY", proxy.as_str()),
            ("HTTPS_PROXY", dead),
            ("ALL_PROXY", dead),
        ];
        assert_eq!(read(bin, &env), ok, "{bin}");
        assert!(
            count.load(std::sync::atomic::Ordering::SeqCst) > before,
            "{bin}"
        );
        // Lowercase too, the uppercase first.
        let env = [
            ("AWS_ENDPOINT_URL_S3", far.as_str()),
            ("HTTP_PROXY", proxy.as_str()),
            ("http_proxy", dead),
        ];
        assert_eq!(read(bin, &env), ok, "{bin}");
        let env = [
            ("AWS_ENDPOINT_URL_S3", far.as_str()),
            ("http_proxy", proxy.as_str()),
        ];
        assert_eq!(read(bin, &env), ok, "{bin}");
        // In NO_PROXY: direct, so the name doesn't resolve.
        let before = count.load(std::sync::atomic::Ordering::SeqCst);
        let env = [
            ("AWS_ENDPOINT_URL_S3", far.as_str()),
            ("HTTP_PROXY", proxy.as_str()),
            ("NO_PROXY", "example.com,.invalid"),
            ("AWS_MAX_ATTEMPTS", "1"),
        ];
        let (out, err) = read(bin, &env);
        assert_eq!(out, "", "{bin}");
        assert!(!err.is_empty(), "{bin}");
        assert_eq!(
            count.load(std::sync::atomic::Ordering::SeqCst),
            before,
            "{bin}"
        );
    }
}

/// Whole-object reads from S3 stream in a few large requests, and reads
/// that need little (a query a zone map prunes, a Parquet projection)
/// fetch little, through `super` itself: an object larger than a
/// reader's cache (64 MiB) read by BSUP's decoding threads finishes, each
/// byte fetched once.
#[test]
fn reads_fetch_what_they_need() {
    let Some(s3) = S3::start() else { return };
    // Records of hard-to-compress strings, in order of i: about 85 MiB
    // of BSUP.
    let n = 1_000_000;
    let mut json = String::with_capacity(n * 120);
    let mut x: u64 = 0x2545_f491_4f6c_dd1d;
    for i in 0..n {
        let mut s = String::with_capacity(96);
        for _ in 0..12 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            s.push_str(&format!("{x:016x}")[..8]);
        }
        json.push_str(&format!(
            "{{\"i\":{i},\"s\":\"{s}\",\"t\":\"{}\"}}\n",
            &s[..24]
        ));
    }
    s3.write("big.json", &json);
    drop(json);
    s3.ok(RUST, &["-f", "bsup", "-o", "big.bsup", "big.json"]);
    s3.ok(
        RUST,
        &[
            "-f",
            "parquet",
            "-o",
            "big.parquet",
            "-c",
            "values {i,s,t}",
            "big.json",
        ],
    );
    let bsup = std::fs::read(s3.dir().join("big.bsup")).unwrap();
    assert!(bsup.len() > 64 << 20, "{} bytes of BSUP", bsup.len());
    s3.fs.put_object(BUCKET, "big.bsup", &bsup);
    let parquet = std::fs::read(s3.dir().join("big.parquet")).unwrap();
    s3.fs.put_object(BUCKET, "big.parquet", &parquet);

    let (port, counts) = superdb_testutil::rustfs::counting_proxy(s3.fs.port());
    let run = |args: &[&str]| -> (String, usize, usize) {
        let start = Instant::now();
        let out = s3
            .cmd(RUST, args)
            .env("AWS_ENDPOINT_URL_S3", format!("http://127.0.0.1:{port}"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "{args:?} took {:?}",
            start.elapsed()
        );
        let (gets, bytes) = counts.take();
        (String::from_utf8(out.stdout).unwrap(), gets, bytes)
    };

    let (out, gets, bytes) = run(&["-s", "-c", "values this | count()", "s3://bucket/big.bsup"]);
    assert_eq!(out, "1000000\n");
    assert!(gets <= 64, "{gets} GETs to read {} bytes", bsup.len());
    assert!(
        bytes <= bsup.len() + (1 << 20),
        "{bytes} bytes fetched of {}",
        bsup.len()
    );

    // The zone maps prune every frame.
    let (out, gets, bytes) = run(&["-s", "-c", "where i < 0 | count()", "s3://bucket/big.bsup"]);
    assert_eq!(out, "0\n");
    assert!(gets <= 16, "{gets} GETs for a pruned query");
    assert!(bytes <= 2 << 20, "{bytes} bytes for a pruned query");

    // One column of three: its chunks, a GET each (S3 reads a range a
    // request, and they're a row group apart; `super` writes row groups
    // of 1024 rows).  All three columns of a row group are adjacent, and
    // read in order, so they're read ahead in a few GETs.
    let (out, gets, _) = run(&[
        "-s",
        "-c",
        "values this | count()",
        "s3://bucket/big.parquet",
    ]);
    assert_eq!(out, "1000000\n");
    assert!(gets <= 64, "{gets} GETs for all of a Parquet file");
    let (out, gets, bytes) = run(&["-s", "-c", "values t | count()", "s3://bucket/big.parquet"]);
    assert_eq!(out, "1000000\n");
    assert!(gets <= n / 1024 + 8, "{gets} GETs for a Parquet column");
    assert!(
        bytes <= parquet.len() / 3,
        "{bytes} bytes for a Parquet column of {}",
        parquet.len()
    );
}

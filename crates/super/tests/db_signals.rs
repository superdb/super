//! SIGINT and SIGTERM during `super db` writes end cleanly: the write
//! either commits whole or leaves the lake as it was, with no partial
//! commit and no data objects that no commit holds.
//!
//! Each test runs the Rust `super` in a temporary lake (with HOME there
//! too), signals it after each of a range of delays, and checks the lake
//! after every run.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const SUPER: &str = env!("CARGO_BIN_EXE_super");

/// Delays, in milliseconds, after which to signal a write.
const DELAYS: &[u64] = &[0, 5, 20, 50, 100, 150, 250, 400, 600, 900, 1300, 1800];

struct Lake {
    dir: tempfile::TempDir,
}

impl Lake {
    fn new() -> Lake {
        let lake = Lake {
            dir: tempfile::tempdir().unwrap(),
        };
        lake.ok(&["db", "init", "-q", "lake"]);
        lake
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("lake")
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(SUPER);
        c.args(args)
            .current_dir(self.dir.path())
            .env("HOME", self.dir.path())
            .env("SUPERDB_USER", "test")
            .env_remove("SUPER_HEAD_DIR");
        c
    }

    /// Runs `super args` with `-attach lake` after "db", which must
    /// succeed.
    fn db(&self, args: &[&str]) -> String {
        let mut a = vec!["db", "-attach", "lake"];
        a.extend_from_slice(args);
        self.ok(&a)
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.cmd(args).output().unwrap();
        check(args, &out);
        String::from_utf8(out.stdout).unwrap()
    }

    fn spawn_db(&self, args: &[&str], stdin: Stdio) -> Child {
        let mut a = vec!["db", "-attach", "lake"];
        a.extend_from_slice(args);
        self.cmd(&a)
            .stdin(stdin)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// The query's output, one line per value.
    fn query(&self, q: &str) -> Vec<String> {
        self.db(&["-f", "line", "-c", q])
            .lines()
            .map(String::from)
            .collect()
    }

    /// The IDs of the data objects in storage for table `t`.
    fn stored_objects(&self, table_id: &str) -> BTreeSet<String> {
        let dir = self.path().join(table_id).join("data");
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return BTreeSet::new();
        };
        rd.map(|e| {
            let name = e.unwrap().file_name().into_string().unwrap();
            name.strip_suffix(".bsup")
                .unwrap_or_else(|| panic!("unexpected file {name} in {}", dir.display()))
                .to_string()
        })
        .collect()
    }

    /// The IDs of the data objects any commit of branch main holds.
    fn committed_objects(&self, table: &str) -> BTreeSet<String> {
        let commits = self.query(&format!(
            "from {table}:log | where nameof(this)=='Commit' | values id"
        ));
        let mut ids = BTreeSet::new();
        for c in commits {
            ids.extend(self.query(&format!("from {table}@{c}:objects | values id")));
        }
        ids
    }

    /// Checks that every stored data object is held by a commit and
    /// returns the number of commits.
    fn check_no_orphans(&self, table: &str) -> usize {
        let id = self.query(&format!("from :tables | name=='{table}' | values id"));
        let stored = self.stored_objects(&id[0]);
        let committed = self.committed_objects(table);
        assert!(
            stored.is_subset(&committed),
            "data objects no commit holds: {:?}",
            stored.difference(&committed).collect::<Vec<_>>()
        );
        self.query(&format!(
            "from {table}:log | where nameof(this)=='Commit' | count()"
        ))[0]
            .parse()
            .unwrap()
    }
}

fn check(args: &[&str], out: &Output) {
    assert!(
        out.status.success(),
        "super {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn signal(child: &Child, sig: libc::c_int) {
    // SAFETY: kill(2) on a child this test started and hasn't reaped.
    unsafe {
        libc::kill(child.id() as libc::pid_t, sig);
    }
}

/// How a signaled command ended.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// It finished its work before the signal took effect.
    Finished,
    /// It stopped with exit status 1, as super does on a signal.
    Stopped,
    /// The signal killed it before super installed its handlers.
    Killed,
}

/// Waits for `child`, failing the test if it doesn't end promptly after
/// its signal (a hang), and returns how it ended.
fn wait(mut child: Child) -> End {
    let deadline = Instant::now() + Duration::from_secs(30);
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
                Some(0) => End::Finished,
                Some(1) => {
                    // super ends quietly on a signal (no "context canceled").
                    assert_eq!(stderr, "", "stderr of a signaled super");
                    End::Stopped
                }
                None => End::Killed,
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

/// A BSUP file of `n` records `{x:<int>,s:<string>}` with keys in an
/// order that makes overlapping objects.
fn write_input(dir: &Path, name: &str, start: u64, n: u64) -> PathBuf {
    let path = dir.join(name);
    let mut text = String::new();
    for i in 0..n {
        let x = (start + i * 7919) % 1_000_003;
        text.push_str(&format!("{{x:{x},s:\"value {i} of {name}\"}}\n"));
    }
    let sup = dir.join(format!("{name}.sup"));
    std::fs::write(&sup, text).unwrap();
    let out = Command::new(SUPER)
        .args(["-f", "bsup", "-o"])
        .arg(&path)
        .arg(&sup)
        .output()
        .unwrap();
    check(&["-f", "bsup"], &out);
    path
}

fn sigs() -> impl Iterator<Item = (u64, libc::c_int)> {
    DELAYS.iter().enumerate().map(|(k, &d)| {
        let sig = if k % 2 == 0 {
            libc::SIGINT
        } else {
            libc::SIGTERM
        };
        (d, sig)
    })
}

fn count(lake: &Lake, table: &str) -> u64 {
    lake.query(&format!("from {table} | count()"))[0]
        .parse()
        .unwrap()
}

#[test]
fn load_interrupted() {
    let lake = Lake::new();
    lake.db(&["create", "-q", "-orderby", "x", "-objectcap", "7000", "t"]);
    const N: u64 = 60_000;
    let input = write_input(lake.dir.path(), "in.bsup", 1, N);
    let input = input.to_str().unwrap();
    let mut loads = 0;
    let mut stopped = 0;
    for (delay, sig) in sigs() {
        let child = lake.spawn_db(&["load", "-q", "-use", "t", input], Stdio::null());
        std::thread::sleep(Duration::from_millis(delay));
        signal(&child, sig);
        match wait(child) {
            End::Finished => loads += 1,
            End::Stopped => stopped += 1,
            End::Killed => {}
        }
        assert_eq!(lake.check_no_orphans("t"), loads, "commits");
        assert_eq!(count(&lake, "t"), loads as u64 * N, "values");
    }
    // The delays should catch loads in progress, not only before or after.
    assert!(stopped > 0, "no load was stopped by its signal");
}

#[test]
fn load_from_blocked_pipe() {
    // A load reading a pipe that stays open (as from a terminal) ends at
    // once on a signal, without waiting for more input.
    let lake = Lake::new();
    lake.db(&["create", "-q", "t"]);
    for sig in [libc::SIGINT, libc::SIGTERM] {
        let mut child = lake.spawn_db(&["load", "-q", "-use", "t", "-"], Stdio::piped());
        let mut stdin = child.stdin.take().unwrap();
        use std::io::Write;
        stdin.write_all(b"{a:1}\n{a:2}\n").unwrap();
        stdin.flush().unwrap();
        std::thread::sleep(Duration::from_millis(500));
        signal(&child, sig);
        assert_eq!(wait(child), End::Stopped);
        drop(stdin);
        assert_eq!(lake.check_no_orphans("t"), 0);
    }
}

/// A table of several overlapping objects (for compaction and deletes).
fn overlapping_table(lake: &Lake) -> (Vec<String>, u64) {
    lake.db(&["create", "-q", "-orderby", "x", "t"]);
    let mut total = 0;
    for k in 0..6 {
        let n = 8_000;
        let input = write_input(lake.dir.path(), &format!("in{k}.bsup"), k, n);
        lake.db(&["load", "-q", "-use", "t", input.to_str().unwrap()]);
        total += n;
    }
    let ids = lake.query("from t:objects | values id");
    assert_eq!(ids.len(), 6);
    (ids, total)
}

#[test]
fn compact_interrupted() {
    let lake = Lake::new();
    let (_, total) = overlapping_table(&lake);
    let sum = lake.query("from t | sum(x)");
    let mut commits = lake.check_no_orphans("t");
    let mut stopped = 0;
    for (delay, sig) in sigs() {
        // Compact whatever objects the tip holds now.
        let ids = lake.query("from t:objects | values id");
        if ids.len() < 2 {
            // A compaction finished, leaving one object.
            break;
        }
        let mut args = vec!["compact", "-q", "-use", "t"];
        args.extend(ids.iter().map(String::as_str));
        let child = lake.spawn_db(&args, Stdio::null());
        std::thread::sleep(Duration::from_millis(delay));
        signal(&child, sig);
        match wait(child) {
            End::Finished => commits += 1,
            End::Stopped => stopped += 1,
            End::Killed => {}
        }
        assert_eq!(lake.check_no_orphans("t"), commits, "commits");
        assert_eq!(count(&lake, "t"), total, "values");
        assert_eq!(lake.query("from t | sum(x)"), sum, "sum");
    }
    assert!(stopped > 0, "no compaction was stopped by its signal");
}

#[test]
fn delete_where_interrupted() {
    let lake = Lake::new();
    let (_, total) = overlapping_table(&lake);
    let deleted: u64 = lake.query("from t | x % 3 == 0 | count()")[0]
        .parse()
        .unwrap();
    let mut commits = lake.check_no_orphans("t");
    let mut stopped = 0;
    for (delay, sig) in sigs() {
        let child = lake.spawn_db(
            &["delete", "-q", "-use", "t", "-where", "x % 3 == 0"],
            Stdio::null(),
        );
        std::thread::sleep(Duration::from_millis(delay));
        signal(&child, sig);
        let end = wait(child);
        match end {
            End::Finished => commits += 1,
            End::Stopped => stopped += 1,
            End::Killed => {}
        }
        assert_eq!(lake.check_no_orphans("t"), commits, "commits");
        let n = count(&lake, "t");
        if commits > 6 {
            assert_eq!(n, total - deleted, "values after the delete");
            break;
        }
        assert_eq!(n, total, "values before the delete");
    }
    assert!(stopped > 0, "no delete was stopped by its signal");
}

#[test]
fn manage_interrupted() {
    let lake = Lake::new();
    let (_, total) = overlapping_table(&lake);
    let mut commits = lake.check_no_orphans("t");
    for (delay, sig) in sigs() {
        let child = lake.spawn_db(&["manage", "-q"], Stdio::null());
        std::thread::sleep(Duration::from_millis(delay));
        signal(&child, sig);
        if wait(child) == End::Finished {
            commits = lake.check_no_orphans("t");
        }
        let now = lake.check_no_orphans("t");
        assert!(now >= commits, "commits");
        commits = now;
        assert_eq!(count(&lake, "t"), total, "values");
    }
}

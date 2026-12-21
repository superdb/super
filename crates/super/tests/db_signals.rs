//! SIGINT and SIGTERM during `super db` writes end cleanly: the write
//! either commits whole or leaves the lake as it was, with no partial
//! commit and no data objects that no commit holds.
//!
//! Each test runs the Rust `super` in a temporary lake (with HOME there
//! too), signals it, and checks the lake after every run.
//!
//! The load, compact and delete tests signal a write at a point where it
//! has visibly started and can't finish, so neither a slow start (a
//! signal before super handles signals) nor a fast write (a signal after
//! it committed) can make them miss: see [`run_gated`] and
//! [`load_from_pipe`].  `manage` signals after a range of delays.

// Signals (kill(2)) and fifos are Unix-only.
#![cfg(unix)]

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const SUPER: &str = env!("CARGO_BIN_EXE_super");

/// Delays, in milliseconds, after which to signal `manage`.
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
            .env("USERPROFILE", self.dir.path())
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

    /// The ID of table `table`.
    fn table_id(&self, table: &str) -> String {
        self.query(&format!("from :tables | name=='{table}' | values id"))
            .remove(0)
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
        let stored = self.stored_objects(&self.table_id(table));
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

/// The names of the finished objects in `dir` (not temporary files of
/// objects being written, or the commit snapshots that reads cache).
fn finished_objects(dir: &Path) -> BTreeSet<String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return BTreeSet::new();
    };
    rd.map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| !n.starts_with(".tmp-") && !n.ends_with(".snap.bsup"))
        .collect()
}

/// Puts a new FIFO at `path`, replacing what's there.
fn make_fifo(scratch: &Path, path: &Path) {
    let tmp = scratch.join("fifo");
    let c = std::ffi::CString::new(tmp.to_str().unwrap()).unwrap();
    // SAFETY: mkfifo(3) with a NUL-terminated path.
    let rc = unsafe { libc::mkfifo(c.as_ptr(), 0o644) };
    assert_eq!(rc, 0, "mkfifo: {}", std::io::Error::last_os_error());
    std::fs::rename(&tmp, path).unwrap();
}

/// Opens the FIFO at `path` for writing if a reader has it open, as one
/// blocked opening it does.
fn open_fifo_writer(path: &Path) -> Option<File> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    match std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => {
            // SAFETY: fcntl(2) on an open descriptor, clearing O_NONBLOCK.
            unsafe {
                let fl = libc::fcntl(f.as_raw_fd(), libc::F_GETFL);
                libc::fcntl(f.as_raw_fd(), libc::F_SETFL, fl & !libc::O_NONBLOCK);
            }
            Some(f)
        }
        Err(e) if e.raw_os_error() == Some(libc::ENXIO) => None,
        Err(e) => panic!("{}: {e}", path.display()),
    }
}

/// What a signaled write had done when [`run_gated`] signaled it.
#[derive(Debug)]
struct Gated {
    end: End,
    /// A new data object was in storage.
    objects_written: bool,
    /// A new commit object was in storage.
    commit_written: bool,
}

/// The name of super's thread that cancels on a signal and then ends
/// (see crates/super/src/signals.rs).
const SIGNAL_THREAD: &str = "super-signals";

/// Reports whether process `pid` has a thread named `name`.
#[cfg(target_os = "linux")]
fn has_thread(pid: u32, name: &str) -> bool {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return false;
    };
    tasks.into_iter().any(|t| {
        std::fs::read_to_string(t.unwrap().path().join("comm"))
            .is_ok_and(|comm| comm.trim_end() == name)
    })
}

/// Reports whether process `pid` has a thread named `name`.
#[cfg(target_os = "macos")]
fn has_thread(pid: u32, name: &str) -> bool {
    use std::mem::size_of;
    // <sys/proc_info.h>'s PROC_PIDLISTTHREADS, which the libc crate
    // lacks: the IDs of the process's threads.
    const PROC_PIDLISTTHREADS: libc::c_int = 6;
    let pid = pid as libc::c_int;
    let mut ids = vec![0u64; 1024];
    // SAFETY: proc_pidinfo(3) writes at most the buffer's size.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            PROC_PIDLISTTHREADS,
            0,
            ids.as_mut_ptr().cast(),
            (ids.len() * size_of::<u64>()) as libc::c_int,
        )
    };
    if n <= 0 {
        return false;
    }
    ids.truncate(n as usize / size_of::<u64>());
    ids.into_iter().any(|id| {
        // SAFETY: as above, into a zeroed proc_threadinfo.
        unsafe {
            let mut info: libc::proc_threadinfo = std::mem::zeroed();
            let size = size_of::<libc::proc_threadinfo>() as libc::c_int;
            let n = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTHREADINFO,
                id,
                (&mut info as *mut libc::proc_threadinfo).cast(),
                size,
            );
            n == size
                && std::ffi::CStr::from_ptr(info.pth_name.as_ptr()).to_bytes() == name.as_bytes()
        }
    })
}

/// Runs `super db -attach lake args`, a write to the table with ID
/// `table_id`, signals it with `sig` at its `k`th read (from 1) of the
/// branch journal's `HEAD`, and returns how it ended.  A write reads
/// `HEAD` as it starts, after writing its data objects, and after writing
/// its commit object, just before it adds the commit to the journal.
///
/// `HEAD` is a FIFO the test serves: super blocks reading it until the
/// test writes its content and closes it.  So the test sees each read and
/// signals super while it waits on one: it has started (and handles
/// signals, which it does before it opens the lake) and can't have
/// finished.  Super cancels in another thread, so the test waits for that
/// before it lets super go on.  Each read gets a fresh FIFO, so the next
/// open is super's next read.  Afterward `HEAD` is a file again, naming
/// the journal's last entry.
fn run_gated(lake: &Lake, table_id: &str, args: &[&str], k: usize, sig: libc::c_int) -> Gated {
    let table = lake.path().join(table_id);
    let head = table.join("branches").join("HEAD");
    let content = std::fs::read(&head).unwrap();
    let data = table.join("data");
    let commits = table.join("commits");
    let (data0, commits0) = (finished_objects(&data), finished_objects(&commits));
    make_fifo(lake.dir.path(), &head);
    let mut child = lake.spawn_db(args, Stdio::null());
    let mut reads = 0;
    let mut written = None;
    while child.try_wait().unwrap().is_none() {
        let Some(mut w) = open_fifo_writer(&head) else {
            // Super isn't reading HEAD now: look again shortly.
            std::thread::sleep(Duration::from_millis(1));
            continue;
        };
        make_fifo(lake.dir.path(), &head);
        reads += 1;
        if reads == k {
            written = Some((
                finished_objects(&data) != data0,
                finished_objects(&commits) != commits0,
            ));
            // Super cancels in its signal thread, which then ends.  The
            // thread runs before super opens the lake, but names itself
            // once it starts, so wait for its name to be sure the test
            // can see it.  After the signal, wait for the thread to end
            // before super goes on, so the cancellation is in effect for
            // whatever super does next.
            let pid = child.id();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !has_thread(pid, SIGNAL_THREAD) {
                assert!(
                    Instant::now() < deadline,
                    "super has no {SIGNAL_THREAD} thread"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            signal(&child, sig);
            while has_thread(pid, SIGNAL_THREAD) {
                assert!(Instant::now() < deadline, "super's signal thread hung");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        // A reader that has gone (super ended) is no error.
        let _ = w.write_all(&content);
    }
    restore_head(&head);
    let (objects_written, commit_written) =
        written.unwrap_or_else(|| panic!("{args:?} read HEAD only {reads} times, not {k}"));
    Gated {
        end: wait(child),
        objects_written,
        commit_written,
    }
}

/// Runs the write `args` to table `table`, signaling the `k`th run at
/// its `k`th read of `HEAD` (see [`run_gated`]), with SIGINT and SIGTERM
/// in turn, until a run commits.  A run signaled before it wrote its
/// commit object must stop and leave the lake as it was, which
/// `unchanged` checks; one signaled after must commit whole, which the
/// caller checks.  Returns the number of stopped runs that had written
/// data objects.
fn signal_each_read(lake: &Lake, table: &str, args: &[&str], unchanged: impl Fn()) -> usize {
    let id = lake.table_id(table);
    let mut stopped_after_objects = 0;
    for k in 1.. {
        let sig = if k % 2 == 1 {
            libc::SIGINT
        } else {
            libc::SIGTERM
        };
        let g = run_gated(lake, &id, args, k, sig);
        // Super checks for a cancellation just before it writes its
        // commit object, and commits once it has.
        if g.commit_written {
            assert_eq!(g.end, End::Finished, "read {k}: {g:?}");
            return stopped_after_objects;
        }
        assert_eq!(g.end, End::Stopped, "read {k}: {g:?}");
        if g.objects_written {
            stopped_after_objects += 1;
        }
        unchanged();
    }
    unreachable!()
}

/// Makes `head` a file naming the last entry of its journal.
fn restore_head(head: &Path) {
    let dir = head.parent().unwrap();
    let last = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| {
            let name = e.unwrap().file_name().into_string().unwrap();
            name.strip_suffix(".bsup")?.parse::<u64>().ok()
        })
        .max()
        .unwrap();
    let tmp = dir.join("HEAD.tmp");
    std::fs::write(&tmp, last.to_string()).unwrap();
    std::fs::rename(&tmp, head).unwrap();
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
    let unchanged = || {
        assert_eq!(lake.check_no_orphans("t"), 0, "commits");
        assert_eq!(count(&lake, "t"), 0, "values");
    };
    for sig in [libc::SIGINT, libc::SIGTERM] {
        load_from_pipe(&lake, &lake.table_id("t"), input, sig);
        unchanged();
    }
    let args = ["load", "-q", "-use", "t", input];
    let n = signal_each_read(&lake, "t", &args, unchanged);
    assert!(n > 0, "no load was stopped after writing data objects");
    assert_eq!(lake.check_no_orphans("t"), 1, "commits");
    assert_eq!(count(&lake, "t"), N, "values");
}

/// Loads `input` through a pipe, signaling the load with `sig` once it
/// has stored a data object and while the pipe is open, so it can't have
/// finished: it reads to the end of its input before it commits.
fn load_from_pipe(lake: &Lake, table_id: &str, input: &str, sig: libc::c_int) {
    let data = lake.path().join(table_id).join("data");
    let data0 = finished_objects(&data);
    let mut child = lake.spawn_db(&["load", "-q", "-use", "t", "-"], Stdio::piped());
    let mut stdin = child.stdin.take().unwrap();
    let bytes = std::fs::read(input).unwrap();
    let mut chunks = bytes.chunks(4096);
    while finished_objects(&data) == data0 {
        let chunk = chunks
            .next()
            .expect("the load stored no data object before the end of its input");
        stdin.write_all(chunk).unwrap();
    }
    signal(&child, sig);
    assert_eq!(wait(child), End::Stopped);
    drop(stdin);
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
    let (ids, total) = overlapping_table(&lake);
    let sum = lake.query("from t | sum(x)");
    let commits = lake.check_no_orphans("t");
    let check = |commits| {
        assert_eq!(lake.check_no_orphans("t"), commits, "commits");
        assert_eq!(count(&lake, "t"), total, "values");
        assert_eq!(lake.query("from t | sum(x)"), sum, "sum");
    };
    let mut args = vec!["compact", "-q", "-use", "t"];
    args.extend(ids.iter().map(String::as_str));
    let n = signal_each_read(&lake, "t", &args, || {
        check(commits);
        assert_eq!(lake.query("from t:objects | values id"), ids, "objects");
    });
    assert!(
        n > 0,
        "no compaction was stopped after writing data objects"
    );
    check(commits + 1);
    assert_eq!(lake.query("from t:objects | values id").len(), 1, "objects");
}

#[test]
fn delete_where_interrupted() {
    let lake = Lake::new();
    let (_, total) = overlapping_table(&lake);
    let deleted: u64 = lake.query("from t | x % 3 == 0 | count()")[0]
        .parse()
        .unwrap();
    let commits = lake.check_no_orphans("t");
    let args = ["delete", "-q", "-use", "t", "-where", "x % 3 == 0"];
    // A delete writes its data objects and its commit object together, so
    // it is signaled before it writes anything or after it can't stop.
    signal_each_read(&lake, "t", &args, || {
        assert_eq!(lake.check_no_orphans("t"), commits, "commits");
        assert_eq!(count(&lake, "t"), total, "values before the delete");
    });
    assert_eq!(lake.check_no_orphans("t"), commits + 1, "commits");
    assert_eq!(
        count(&lake, "t"),
        total - deleted,
        "values after the delete"
    );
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

//! The runner's own tests, including the negative control PORT.md
//! requires: fixtures with deliberately wrong expected output, which the
//! runner must report as failing.
//!
//! The tree in testdata/tree runs against testdata/bin/super, a stand-in
//! that copies stdin to stdout, so these tests need no real super.  The
//! tree in testdata/real runs against $SUPER when it's set.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use xtask::runner::{self, Config, Outcome};
use xtask::ztest::ExternalSuper;

fn testdata() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/testdata")
}

fn run_tree(root: &Path, super_bin: &Path) -> Vec<(String, Outcome)> {
    let cases = runner::load(root, &[]).unwrap();
    let spq = ExternalSuper {
        super_path: super_bin.to_path_buf(),
        env: vec![],
    };
    let cfg = Config {
        spq: &spq,
        script_path: super_bin.parent().unwrap().display().to_string(),
        jobs: 4,
        timeout: Duration::from_secs(60),
        ztest_tag: String::new(),
        no_scripts: None,
        s3: None,
    };
    let refs: Vec<_> = cases.iter().collect();
    let outcomes = runner::run_all(&refs, &Default::default(), &cfg, &|_, _| {});
    cases.into_iter().map(|c| c.id).zip(outcomes).collect()
}

fn fail_msg(o: &Outcome) -> &str {
    match o {
        Outcome::Fail(m) => m,
        o => panic!("expected a failure, got {o:?}"),
    }
}

#[test]
fn negative_control() {
    let results = run_tree(&testdata().join("tree"), &testdata().join("bin/super"));
    let ids: Vec<&str> = results.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "ztests/pass.yaml",
            "ztests/spq.yaml/1",
            "ztests/spq.yaml/2",
            "ztests/spq.yaml/3",
            "ztests/spq.yaml/4",
            "ztests/spq.yaml/5",
            "ztests/wrong.yaml",
        ]
    );
    let get = |id: &str| &results.iter().find(|(i, _)| i == id).unwrap().1;
    assert_eq!(*get("ztests/pass.yaml"), Outcome::Pass);
    assert_eq!(*get("ztests/spq.yaml/1"), Outcome::Pass);
    assert_eq!(*get("ztests/spq.yaml/3"), Outcome::Skip("not today".into()));
    assert_eq!(*get("ztests/spq.yaml/4"), Outcome::Pass);

    // The deliberately wrong expectations fail, with a diff.
    let msg = fail_msg(get("ztests/wrong.yaml"));
    assert!(
        msg.contains("wrong.yaml:1: expected and actual stdout differ"),
        "{msg}"
    );
    assert!(msg.contains("-deliberately wrong\n+actual\n"), "{msg}");
    let msg = fail_msg(get("ztests/spq.yaml/2"));
    assert!(
        msg.contains("spq.yaml:10: expected and actual output differ"),
        "{msg}"
    );
    assert!(msg.contains("-b\n+a\n"), "{msg}");
    let msg = fail_msg(get("ztests/spq.yaml/5"));
    assert!(msg.contains("expected and actual error differ"), "{msg}");
    assert!(
        msg.contains("-deliberately wrong\n+query failed\n"),
        "{msg}"
    );
}

/// The negative control against a real super, when $SUPER is set.
#[test]
fn negative_control_real_super() {
    let Some(super_bin) = std::env::var_os("SUPER") else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let results = run_tree(&testdata().join("real"), Path::new(&super_bin));
    assert_eq!(results[0], ("ztests/values.yaml/1".into(), Outcome::Pass));
    let msg = fail_msg(&results[1].1);
    assert!(msg.contains("-2\n+1\n"), "{msg}");
    let msg = fail_msg(&results[2].1);
    assert!(msg.contains("expected and actual error differ"), "{msg}");
    assert!(msg.contains("-deliberately wrong error\n"), "{msg}");
}

/// Copies a directory tree.
fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dst = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_tree(&e.path(), &dst);
        } else {
            fs::copy(e.path(), dst).unwrap();
        }
    }
}

/// Runs the xtask binary with its own temporary pass list, skip list
/// and pin file.
struct Cli {
    dir: tempfile::TempDir,
    tree: PathBuf,
    super_bin: PathBuf,
}

impl Cli {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("pin"), "0000\n").unwrap();
        Cli {
            dir,
            tree: testdata().join("tree"),
            super_bin: testdata().join("bin/super"),
        }
    }

    /// A Cli on a private, editable copy of testdata/tree.
    fn with_tree_copy() -> Self {
        let mut cli = Cli::new();
        cli.tree = cli.dir.path().join("tree");
        copy_tree(&testdata().join("tree"), &cli.tree);
        cli
    }

    fn pass_list(&self) -> PathBuf {
        self.dir.path().join("pass")
    }

    fn skip_list(&self) -> PathBuf {
        self.dir.path().join("skip")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_xtask"));
        cmd.arg("ztest")
            .arg("--tree")
            .arg(&self.tree)
            .arg("--super")
            .arg(&self.super_bin)
            .arg("--pass-list")
            .arg(self.pass_list())
            .arg("--skip-list")
            .arg(self.skip_list())
            .arg("--pin")
            .arg(self.dir.path().join("pin"))
            .args(args);
        cmd
    }

    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let out: Output = self.command(args).output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }

    /// Edits a file in the tree copy.
    fn edit(&self, rel: &str, from: &str, to: &str) {
        let path = self.tree.join(rel);
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches(from).count(), 1, "{from:?} in {rel}");
        fs::write(path, text.replacen(from, to, 1)).unwrap();
    }
}

fn listed_ids(pass: &str) -> Vec<&str> {
    pass.lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.split_whitespace().next().unwrap())
        .collect()
}

#[test]
fn cli_run_fails_on_failures() {
    let cli = Cli::new();
    let (code, stdout, stderr) = cli.run(&[]);
    assert_eq!(code, 1, "{stdout}");
    assert!(stdout.contains("--- FAIL: ztests/wrong.yaml\n"), "{stdout}");
    assert!(stdout.contains("--- FAIL: ztests/spq.yaml/2\n"), "{stdout}");
    assert!(stdout.contains("--- FAIL: ztests/spq.yaml/5\n"), "{stdout}");
    assert!(
        stdout.contains(
            "3 passed, 3 failed, 1 skipped by the test, 0 skipped by the skip list, of 7 tests"
        ),
        "{stdout}"
    );
    // testdata/tree is inside this repo, not a repo of its own.
    assert!(
        stderr.contains("is not the top level of a git repository"),
        "{stderr}"
    );

    let (code, stdout, _) = cli.run(&["pass"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("1 passed, 0 failed"), "{stdout}");
}

#[test]
fn cli_pin() {
    let cli = Cli::with_tree_copy();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&cli.tree)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "fixture"]);
    let head = git(&["rev-parse", "HEAD"]);
    let (_, _, stderr) = cli.run(&["pass"]);
    assert!(
        stderr.contains(&format!("is at {head}, not the pinned commit 0000")),
        "{stderr}"
    );
    fs::write(cli.dir.path().join("pin"), format!("{head}\n")).unwrap();
    let (_, _, stderr) = cli.run(&["pass"]);
    assert!(!stderr.contains("warning"), "{stderr}");
}

#[test]
fn cli_update_check_report() {
    let cli = Cli::new();
    // --update adds exactly the passing tests, keeping existing lines.
    fs::write(cli.pass_list(), "# my comment\n\n").unwrap();
    let (code, stdout, _) = cli.run(&["--update"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("update: added 3 tests"), "{stdout}");
    let pass = fs::read_to_string(cli.pass_list()).unwrap();
    assert!(
        pass.starts_with("# my comment\n\nztests/pass.yaml  "),
        "{pass}"
    );
    assert_eq!(
        listed_ids(&pass),
        ["ztests/pass.yaml", "ztests/spq.yaml/1", "ztests/spq.yaml/4"]
    );
    let (_, stdout, _) = cli.run(&["--update"]);
    assert!(stdout.contains("update: no new passing tests"), "{stdout}");
    assert_eq!(fs::read_to_string(cli.pass_list()).unwrap(), pass);

    // --check passes when every pass-listed test passes...
    let (code, stdout, _) = cli.run(&["--check"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(
        stdout.contains("check: all 3 pass-listed tests passed"),
        "{stdout}"
    );

    // ...and fails when one fails or doesn't exist.
    fs::write(
        cli.pass_list(),
        format!("{pass}ztests/wrong.yaml  00000000\nztests/gone.yaml  00000000\n"),
    )
    .unwrap();
    let (code, stdout, _) = cli.run(&["--check"]);
    assert_eq!(code, 1, "{stdout}");
    assert!(
        stdout.contains("check: 2 pass-listed tests are not passing"),
        "{stdout}"
    );
    assert!(stdout.contains("ztests/wrong.yaml: failed"), "{stdout}");
    assert!(stdout.contains("ztests/gone.yaml: not a test"), "{stdout}");
    assert!(stdout.contains("-deliberately wrong\n+actual"), "{stdout}");

    // The skip list keeps a test from running.
    fs::write(cli.pass_list(), &pass).unwrap();
    fs::write(cli.skip_list(), "ztests/wrong.yaml # known bad\n").unwrap();
    let (code, stdout, _) = cli.run(&["--report"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(
        stdout.contains("\nztests                                         3/7\n"),
        "{stdout}"
    );
    assert!(stdout.contains("1 skipped by the skip list"), "{stdout}");
    assert!(!stdout.contains("FAIL: ztests/wrong.yaml"), "{stdout}");

    // A test on both lists is an error.
    fs::write(cli.skip_list(), "ztests/pass.yaml # contradiction\n").unwrap();
    let (code, _, stderr) = cli.run(&[]);
    assert_eq!(code, 2);
    assert!(
        stderr.contains("on both the pass and skip lists"),
        "{stderr}"
    );
}

#[test]
fn cli_update_output() {
    let cli = Cli::with_tree_copy();
    let read = |rel: &str| fs::read_to_string(cli.tree.join(rel)).unwrap();
    let (spq, wrong) = (read("ztests/spq.yaml"), read("ztests/wrong.yaml"));

    // It has to be told which tests.
    let (code, _, stderr) = cli.run(&["--update-output"]);
    assert_eq!(code, 2, "{stderr}");
    assert_eq!(read("ztests/wrong.yaml"), wrong);

    // It changes only those, and adds them to the pass list.
    let (code, stdout, _) = cli.run(&["--update-output", "wrong.yaml", "spq.yaml/2"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(
        stdout.contains("update: changed the expected output of 2 tests\n"),
        "{stdout}"
    );
    assert!(stdout.contains("2 passed, 0 failed"), "{stdout}");
    assert_eq!(
        read("ztests/wrong.yaml"),
        wrong.replace("deliberately wrong\n", "actual\n")
    );
    assert_eq!(
        read("ztests/spq.yaml"),
        spq.replace("  b\n", "  a\n"),
        "only the second test's output"
    );
    let pass = fs::read_to_string(cli.pass_list()).unwrap();
    assert_eq!(
        listed_ids(&pass),
        ["ztests/spq.yaml/2", "ztests/wrong.yaml"]
    );

    // It leaves tests on the skip list alone.
    cli.edit("ztests/wrong.yaml", "      actual", "      skipped");
    fs::write(cli.pass_list(), "").unwrap();
    fs::write(cli.skip_list(), "ztests/wrong.yaml # known bad\n").unwrap();
    let (code, stdout, _) = cli.run(&["--update-output", "wrong.yaml"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(read("ztests/wrong.yaml").contains("      skipped\n"));

    // It doesn't save the error of a super that crashed.
    cli.edit(
        "ztests/spq.yaml",
        "error: |\n  deliberately wrong",
        "error: |\n  right",
    );
    let text = read("ztests/spq.yaml");
    let crash = text.replace("spq: fail", "spq: crash");
    fs::write(cli.tree.join("ztests/spq.yaml"), &crash).unwrap();
    let (code, stdout, _) = cli.run(&["--update-output", "spq.yaml/5"]);
    assert_eq!(code, 1, "{stdout}");
    assert_eq!(read("ztests/spq.yaml"), crash);
    fs::write(cli.tree.join("ztests/spq.yaml"), text).unwrap();

    // Nor what a script put out if its super crashed, whether or not the
    // test looks at what that printed.
    for (script, output) in [
        ("! super -c panic", "stderr"),
        ("! super -c panic > out.txt 2>&1", "out.txt"),
        ("! super -c panic", "stdout"),
        ("! super -c crash", "stdout"),
    ] {
        let text = format!(
            "script: |\n  {script}\n\noutputs:\n  - name: {output}\n    data: |\n      right\n"
        );
        let path = cli.tree.join("ztests/crash.yaml");
        fs::write(&path, &text).unwrap();
        let (code, stdout, _) = cli.run(&["--update-output", "crash.yaml"]);
        assert_eq!(code, 1, "{script}: {stdout}");
        assert_eq!(read("ztests/crash.yaml"), text, "{script}");
        fs::remove_file(path).unwrap();
    }

    // A test whose query starts or stops failing isn't changed, nor is one
    // whose script fails.  Output that's never the same still fails.
    fs::write(cli.skip_list(), "").unwrap();
    cli.edit("ztests/pass.yaml", "super < /dev/null", "exit 3");
    cli.edit("ztests/wrong.yaml", "echo actual", "echo $RANDOM$RANDOM");
    let fixed = read("ztests/spq.yaml");
    fs::write(
        cli.tree.join("ztests/spq.yaml"),
        fixed.replacen("spq: pass", "spq: fail", 1),
    )
    .unwrap();
    let (code, stdout, _) = cli.run(&["--update-output", "ztests/"]);
    assert_eq!(code, 1, "{stdout}");
    assert!(
        stdout.contains("  ztests/spq.yaml/1: its query fails: query failed\n"),
        "{stdout}"
    );
    for id in ["pass.yaml", "spq.yaml/1", "wrong.yaml"] {
        assert!(
            stdout.contains(&format!("--- FAIL: ztests/{id}\n")),
            "{stdout}"
        );
    }
}

#[test]
fn cli_check_skipped_and_changed() {
    let cli = Cli::with_tree_copy();
    let (code, stdout, _) = cli.run(&["--update"]);
    assert_eq!(code, 0, "{stdout}");

    // A pass-listed test that skips itself no longer runs: --check fails.
    cli.edit(
        "ztests/spq.yaml",
        "spq: pass\n\ninput: |\n  a\n\noutput: |\n  a\n",
        "skip: for now\n\nspq: pass\n\ninput: |\n  a\n\noutput: |\n  a\n",
    );
    let (code, stdout, _) = cli.run(&["--check"]);
    assert_eq!(code, 1, "{stdout}");
    assert!(
        stdout.contains("ztests/spq.yaml/1: skipped by the test (for now)"),
        "{stdout}"
    );
    cli.edit("ztests/spq.yaml", "skip: for now\n\n", "");

    // A pass-listed test whose content changed fails --check even if it
    // passes, until --update refreshes its hash.
    cli.edit("ztests/pass.yaml", "  echo hello\n", "  echo hello >&1\n");
    let (code, stdout, _) = cli.run(&["--check"]);
    assert_eq!(code, 1, "{stdout}");
    assert!(
        stdout.contains("ztests/pass.yaml: changed since it was pass-listed"),
        "{stdout}"
    );
    let before = fs::read_to_string(cli.pass_list()).unwrap();
    let (_, stdout, _) = cli.run(&["--update"]);
    assert!(
        stdout.contains("update: refreshed the hashes of 1 changed tests\n  ztests/pass.yaml\n"),
        "{stdout}"
    );
    let after = fs::read_to_string(cli.pass_list()).unwrap();
    assert_ne!(before, after);
    assert_eq!(listed_ids(&before), listed_ids(&after));
    let (code, stdout, _) = cli.run(&["--check"]);
    assert_eq!(code, 0, "{stdout}");

    // --update leaves the hash of a changed test that fails alone.
    cli.edit("ztests/pass.yaml", "      hello\n", "      goodbye\n");
    let (_, stdout, _) = cli.run(&["--update"]);
    assert!(stdout.contains("update: no new passing tests"), "{stdout}");
    assert_eq!(fs::read_to_string(cli.pass_list()).unwrap(), after);
}

#[test]
fn cli_super_path_not_resolved() {
    // bin/super is a link to real/super-go.  Scripts must find bin/super,
    // not fall through PATH because real/ holds no super.
    let mut cli = Cli::new();
    let d = cli.dir.path().to_path_buf();
    fs::create_dir_all(d.join("real")).unwrap();
    fs::create_dir_all(d.join("bin")).unwrap();
    fs::copy(testdata().join("bin/super"), d.join("real/super-go")).unwrap();
    std::os::unix::fs::symlink(d.join("real/super-go"), d.join("bin/super")).unwrap();
    let tree = d.join("tree/ztests");
    fs::create_dir_all(&tree).unwrap();
    fs::write(
        tree.join("which.yaml"),
        format!(
            "script: command -v super\noutputs:\n  - name: stdout\n    data: |\n      {}\n",
            d.join("bin/super").display()
        ),
    )
    .unwrap();
    cli.tree = d.join("tree");
    cli.super_bin = d.join("bin/super");
    let (code, stdout, stderr) = cli.run(&[]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(stdout.contains("1 passed"), "{stdout}");

    // A binary not named super, with no super beside it, is an error.
    cli.super_bin = d.join("real/super-go");
    let (code, _, stderr) = cli.run(&[]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("doesn't hold"), "{stderr}");

    // It's fine if super beside it is the same binary.
    std::os::unix::fs::symlink("super-go", d.join("real/super")).unwrap();
    let (code, stdout, stderr) = cli.run(&[]);
    assert_eq!(code, 1, "{stdout}{stderr}"); // which.yaml expects bin/super
    assert!(stdout.contains("1 failed"), "{stdout}");
}

#[test]
fn cli_interrupt_kills_tests() {
    use nix::errno::Errno;
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    use std::time::{Duration, Instant};

    let mut cli = Cli::new();
    let d = cli.dir.path().to_path_buf();
    let tree = d.join("tree/ztests");
    fs::create_dir_all(&tree).unwrap();
    fs::write(
        tree.join("sleep.yaml"),
        "env: [ZTEST_MARK]\nscript: |\n  echo $$ > \"$ZTEST_MARK\"\n  exec sleep 4321\noutputs: []\n",
    )
    .unwrap();
    cli.tree = d.join("tree");
    let tmp = d.join("tmp");
    fs::create_dir(&tmp).unwrap();
    let mark = d.join("mark");
    let mut xtask = cli
        .command(&[])
        .env("TMPDIR", &tmp)
        .env("ZTEST_MARK", &mark)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let wait_for = |what: &str, mut ok: Box<dyn FnMut() -> bool + '_>| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !ok() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait_for(
        "the test to start",
        Box::new(|| fs::read_to_string(&mark).is_ok_and(|s| s.ends_with('\n'))),
    );
    let sleep_pid = Pid::from_raw(fs::read_to_string(&mark).unwrap().trim().parse().unwrap());
    assert!(fs::read_dir(&tmp).unwrap().count() > 0);

    kill(Pid::from_raw(xtask.id() as i32), Signal::SIGINT).unwrap();
    let mut status = None;
    wait_for(
        "xtask to exit",
        Box::new(|| {
            status = xtask.try_wait().unwrap();
            status.is_some()
        }),
    );
    let gone = || kill(sleep_pid, None) == Err(Errno::ESRCH);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !gone() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let orphaned = !gone();
    if orphaned {
        let _ = kill(sleep_pid, Signal::SIGKILL);
    }
    assert!(!orphaned, "the test's process outlived xtask");
    assert_eq!(status.unwrap().code(), Some(130));
    let left: Vec<_> = fs::read_dir(&tmp)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(left.is_empty(), "temp dirs left behind: {left:?}");
}

/// Without rustfs, --check counts a pass-listed test that needs S3 as not
/// run, not as passed, and doesn't fail for it.
#[test]
fn cli_check_without_rustfs() {
    let cli = Cli::with_tree_copy();
    fs::write(
        cli.tree.join("ztests/s3.yaml"),
        "script: |\n  source s3.sh\n  echo ok\ninputs:\n  - name: s3.sh\n    data: \"\"\noutputs:\n  - name: stdout\n    data: |\n      ok\n",
    )
    .unwrap();
    let cases = runner::load(&cli.tree, &[]).unwrap();
    let mut pass = String::new();
    for id in ["ztests/pass.yaml", "ztests/s3.yaml"] {
        let case = cases.iter().find(|c| c.id == id).unwrap();
        pass.push_str(&format!("{id}  {}\n", runner::test_hash(case).unwrap()));
    }
    fs::write(cli.pass_list(), pass).unwrap();
    let empty = tempfile::tempdir().unwrap();
    let out = cli
        .command(&["--check"])
        .env("RUSTFS", empty.path().join("none"))
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("1 tests not run: needs rustfs"), "{stdout}");
    assert!(
        stdout.contains("check: 1 pass-listed tests passed; 1 not run"),
        "{stdout}"
    );
}

//! Tests of the Rust `super` command that don't need Go's.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn super_cmd(dir: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_super"));
    c.current_dir(dir).stdin(Stdio::null());
    c
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Writes `values {a:1}` as BSUP to `path` with the Rust super.
fn write_bsup(dir: &Path, path: &str) -> Vec<u8> {
    let out = super_cmd(dir)
        .args(["-o", path, "-c", "values {a:1}"])
        .output()
        .expect("run super");
    assert!(out.status.success(), "{}", stderr(&out));
    fs::read(dir.join(path)).expect("read BSUP")
}

/// A BSUP file whose super footer claims sizes far beyond Go's limits
/// fails with Go's messages instead of allocating them while typing the
/// file (which aborted the process), as do short reads and a fused type
/// that doesn't decode.
#[test]
fn crafted_bsup_footer_sizes() {
    let dir = tempfile::tempdir().unwrap();
    let good = write_bsup(dir.path(), "good.bsup");
    let footer_size = u64::from_le_bytes(good[good.len() - 8..].try_into().unwrap()) as usize;
    let footer = good.len() - footer_size;
    let patch = |at: usize, v: u64| {
        let mut b = good.clone();
        b[at..at + 8].copy_from_slice(&v.to_le_bytes());
        b
    };
    let cases = [
        (
            patch(footer + 14, 1 << 62),
            "out-of-range value: footer fused types: found 4611686018427387904, max 104857600",
        ),
        (
            patch(footer + 22, 1 << 63),
            "out-of-range value: footer zone maps: found 9223372036854775808, max 104857600",
        ),
        (
            patch(footer + 30, 1 << 62),
            "out-of-range value: super frame: found 4611686018427387904, max 549755813888",
        ),
        (
            patch(good.len() - 8, 1 << 62),
            "out-of-range value: super footer: found 4611686018427387904, max 104857600",
        ),
        // Sections past the end of the file are read short.
        (patch(footer + 14, 100_000), "unexpected EOF"),
        (good[..26].to_vec(), "unexpected EOF"),
        // A fused type that doesn't decode.
        (
            {
                let mut b = good.clone();
                b[footer + 38..footer + 41].copy_from_slice(&[0x7f, 0xff, 0xff]);
                b
            },
            "super footer fused type: bad type value encoding",
        ),
    ];
    for (bytes, msg) in cases {
        fs::write(dir.path().join("bad.bsup"), bytes).unwrap();
        let out = super_cmd(dir.path())
            .args(["-s", "bad.bsup"])
            .output()
            .expect("run super");
        assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        assert_eq!(stderr(&out), format!("bad.bsup: {msg}\n"));
    }
}

/// Read from standard input (with no file to type), a super footer with
/// a size beyond Go's limits fails with Go's message, as Go's sequential
/// reader checks the footer.
#[test]
fn crafted_bsup_footer_sizes_on_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let good = write_bsup(dir.path(), "good.bsup");
    let footer_size = u64::from_le_bytes(good[good.len() - 8..].try_into().unwrap()) as usize;
    let footer = good.len() - footer_size;
    for (at, v, msg) in [
        (
            14,
            1 << 40,
            "footer fused types: found 1099511627776, max 104857600",
        ),
        (
            22,
            1 << 40,
            "footer zone maps: found 1099511627776, max 104857600",
        ),
        (
            30,
            1 << 62,
            "super frame: found 4611686018427387904, max 549755813888",
        ),
    ] {
        let mut b = good.clone();
        b[footer + at..footer + at + 8].copy_from_slice(&u64::to_le_bytes(v));
        let mut child = super_cmd(dir.path())
            .args(["-s", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run super");
        child.stdin.take().unwrap().write_all(&b).unwrap();
        let out = child.wait_with_output().expect("wait");
        assert_eq!(
            stderr(&out),
            format!("stdio:stdin: out-of-range value: {msg}\n")
        );
    }
}

/// SIGINT or SIGTERM cancels the query and super exits 1, as Go's does,
/// also when it started with SIGINT ignored (as a background job of a
/// non-interactive shell does).  Go also prints "context canceled";
/// Rust's super exits quietly.
#[test]
// Unix-only: sends signals with kill(2).
#[cfg(unix)]
fn sigint_cancels_the_query() {
    let bin = env!("CARGO_BIN_EXE_super");
    for (sig, ignore) in [
        (libc::SIGINT, ""),
        (libc::SIGINT, "trap '' INT; "),
        (libc::SIGTERM, ""),
    ] {
        // super reads a standard input that never ends.
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(format!("{ignore}exec '{bin}' -s -"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run super");
        // A SIGINT before super installs its handler would kill it (as it
        // would Go's) or, with SIGINT ignored, be dropped.  So wait for it
        // to start, then signal until it exits: super takes the first
        // signal and drops the rest.
        std::thread::sleep(std::time::Duration::from_secs(2));
        let pid = child.id() as libc::pid_t;
        let stdin = child.stdin.take();
        let waiter = std::thread::spawn(move || child.wait_with_output().expect("wait"));
        while !waiter.is_finished() {
            // SAFETY: kill(2) on the child this test started, which
            // hasn't been reaped (the waiter hasn't returned).
            unsafe {
                libc::kill(pid, sig);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let out = waiter.join().unwrap();
        drop(stdin);
        assert_eq!(
            out.status.code(),
            Some(1),
            "sig={sig} ignore={ignore:?} {out:?}"
        );
        assert_eq!(stderr(&out), "", "sig={sig} ignore={ignore:?}");
    }
}

/// debug values go to standard error without being defused (Go writes
/// them with a plain supio writer), and a done pull debugs nothing.
#[test]
fn debug_writes_to_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let run = |q: &str| {
        let out = super_cmd(dir.path())
            .args(["-s", "-c", q])
            .output()
            .expect("run super");
        assert!(out.status.success(), "{}", stderr(&out));
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr(&out),
        )
    };
    assert_eq!(
        run("values 1::any | debug this"),
        ("1\n".into(), "1::any\n".into())
    );
    assert_eq!(
        run("values 1 | debug {d:this} | head 0"),
        (String::new(), String::new())
    );
    assert_eq!(
        run("values 1 | debug {d:this} | fork (head 0) (head 0)"),
        (String::new(), String::new())
    );
}

/// `-i parquet` reads standard input redirected from a regular file, as
/// Go does (its os.Stdin is a seekable *os.File), and so does format
/// detection; a pipe isn't seekable and fails as in Go.
#[test]
fn parquet_on_stdin_from_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let out = super_cmd(dir.path())
        .args([
            "-f",
            "parquet",
            "-o",
            "t.parquet",
            "-c",
            "values {a:1},{a:2}",
        ])
        .output()
        .expect("run super");
    assert!(out.status.success(), "{}", stderr(&out));
    for args in [&["-s", "-i", "parquet", "-"][..], &["-s", "-"][..]] {
        let f = fs::File::open(dir.path().join("t.parquet")).unwrap();
        let out = super_cmd(dir.path())
            .args(args)
            .stdin(f)
            .output()
            .expect("run super");
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "{a:1}\n{a:2}\n");
    }
    let mut child = super_cmd(dir.path())
        .args(["-s", "-i", "parquet", "-"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run super");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&fs::read(dir.path().join("t.parquet")).unwrap())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        stderr(&out),
        "stdio:stdin: Parquet format requires seekable input\n"
    );
}

/// A device holds no frames by its size (0), so `-i bsup` reads it as a
/// stream: /dev/zero fails, as in Go (which says `unknown header magic`),
/// rather than reading as empty, and /dev/null is empty.
#[cfg(unix)]
#[test]
fn bsup_device_input() {
    let dir = tempfile::tempdir().unwrap();
    let out = super_cmd(dir.path())
        .args(["-s", "-i", "bsup", "/dev/zero"])
        .output()
        .expect("run super");
    assert!(!out.status.success());
    assert_eq!(stderr(&out), "/dev/zero: malformed BSUP: bad frame size\n");
    let out = super_cmd(dir.path())
        .args(["-s", "-i", "bsup", "/dev/null"])
        .output()
        .expect("run super");
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(out.stdout.is_empty());
}

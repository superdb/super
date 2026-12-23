//! Running a script-style test's shell script.  Ported from Go's
//! `ztest/shell.go`, plus the process handling Go gets from
//! `exec.CommandContext` and `go test`: a timeout, and killing whatever
//! the script left running.

use std::io::{Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::{AccessFlags, Pid, access};

/// What a command did.
#[derive(Debug, Default)]
pub struct ShellOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Why the command failed, in Go's `exec.ExitError` wording (e.g.
    /// "exit status 1"), or `None` if it exited with status zero.
    pub error: Option<String>,
    /// Whether the command was killed for running past its timeout.
    pub timed_out: bool,
}

/// A command's standard input.  Without one it is `/dev/null`, as with
/// Go's nil `cmd.Stdin`.
pub enum Stdin {
    Bytes(Vec<u8>),
    File(std::fs::File),
}

/// Go's `RunShell`: run `script` with `bash -e -o pipefail` in `dir`.
/// The environment holds only `PATH` (`bindir` followed by this
/// process's `PATH`), the home and temp directory variables from Go's
/// `EnvForHomeDirAndPath`, the variables named in `useenvs` that are set
/// in this process, and `extraenvs` (`NAME=value`).
pub fn run_shell(
    dir: &Path,
    bindir: &str,
    script: &str,
    stdin: Option<Vec<u8>>,
    useenvs: &[String],
    extraenvs: &[String],
    timeout: Duration,
) -> Result<ShellOutput, String> {
    let path = format!("{}:{}", bindir, std::env::var("PATH").unwrap_or_default());
    let mut cmd = bash(&path);
    // "-e -o pipefail" ensures a test will fail if any command fails
    // unexpectedly.
    cmd.args(["-e", "-o", "pipefail", "-c", script])
        .current_dir(dir)
        .env_clear();
    for (k, v) in env_for_home_dir_and_path(dir, &path) {
        cmd.env(k, v);
    }
    for name in useenvs {
        if let Some(v) = std::env::var_os(name) {
            cmd.env(name, v);
        }
    }
    for kv in extraenvs {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        cmd.env(k, v);
    }
    run_command(cmd, stdin.map(Stdin::Bytes), timeout)
}

/// A command that runs the bash in `path`.
///
/// Given a path to a program, `Command` uses posix_spawn, but given a name
/// to look up in the child's PATH, it forks.  A fork copies the runner's
/// page tables, which takes long when it has loaded many tests.
fn bash(path: &str) -> Command {
    let mut cmd = Command::new(find_in_path("bash", path));
    cmd.arg0("bash");
    cmd
}

/// The first executable file named `name` in the absolute directories of
/// `path`, or if there's none, `name` itself.
fn find_in_path(name: &str, path: &str) -> PathBuf {
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|file| file.is_file() && access(file, AccessFlags::X_OK).is_ok())
        .unwrap_or_else(|| name.into())
}

/// Go's `EnvForHomeDirAndPath`.
pub fn env_for_home_dir_and_path(dir: &Path, path: &str) -> Vec<(String, String)> {
    let dir = dir.display().to_string();
    let tmp = std::env::temp_dir().display().to_string();
    vec![
        ("PATH".into(), path.into()),
        // Unix
        ("HOME".into(), dir.clone()),
        ("TMPDIR".into(), tmp.clone()),
        // Windows
        ("AppData".into(), dir.clone()),
        ("LocalAppData".into(), dir.clone()),
        ("TMP".into(), tmp),
        ("USERPROFILE".into(), dir),
    ]
}

/// Runs `cmd` in its own process group and collects its output.  Like
/// Go's `cmd.Run` with buffers for stdout and stderr, it waits both for
/// the process to exit and for its output pipes to close (a background
/// process the script started may still hold them).  Past `timeout`, it
/// kills the process group.  Either way, it then kills whatever is left
/// in the group, so no test leaves processes behind.
pub fn run_command(
    cmd: Command,
    stdin: Option<Stdin>,
    timeout: Duration,
) -> Result<ShellOutput, String> {
    run(cmd, stdin, timeout, false)
}

/// [`run_command`], but with standard output and standard error written
/// to one pipe, as Go's `cmd.CombinedOutput` does, so their output stays
/// interleaved as written.  The output is in [`ShellOutput::stdout`].
pub fn run_command_combined(
    cmd: Command,
    stdin: Option<Stdin>,
    timeout: Duration,
) -> Result<ShellOutput, String> {
    run(cmd, stdin, timeout, true)
}

fn run(
    mut cmd: Command,
    stdin: Option<Stdin>,
    timeout: Duration,
    combined: bool,
) -> Result<ShellOutput, String> {
    let deadline = Instant::now() + timeout;
    cmd.process_group(0);
    let mut combined_reader = None;
    if combined {
        let (r, w) = std::io::pipe().map_err(|e| e.to_string())?;
        let w2 = w.try_clone().map_err(|e| e.to_string())?;
        cmd.stdout(w).stderr(w2);
        combined_reader = Some(r);
    } else {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let mut stdin_bytes = None;
    match stdin {
        None => {
            cmd.stdin(Stdio::null());
        }
        Some(Stdin::File(f)) => {
            cmd.stdin(f);
        }
        Some(Stdin::Bytes(b)) => {
            cmd.stdin(Stdio::piped());
            stdin_bytes = Some(b);
        }
    }
    let mut child = crate::cleanup::spawn_group(&mut cmd)?;
    // Drop the command, which holds the write ends of a combined pipe,
    // so the pipe closes when the child's copies do.
    drop(cmd);
    let pgid = Pid::from_raw(child.id() as i32);
    if let Some(b) = stdin_bytes {
        let mut w = child.stdin.take().expect("piped stdin");
        // A process may exit without reading all of stdin; ignore EPIPE.
        thread::spawn(move || {
            let _ = w.write_all(&b);
        });
    }
    let (tx, rx) = mpsc::channel();
    let mut pipes_open = 2;
    if let Some(mut r) = combined_reader {
        pipes_open = 1;
        thread::spawn(move || {
            let mut b = Vec::new();
            let _ = r.read_to_end(&mut b);
            let _ = tx.send((1, b));
        });
    } else {
        let mut stdout_pipe = child.stdout.take().expect("piped stdout");
        let mut stderr_pipe = child.stderr.take().expect("piped stderr");
        let tx2 = tx.clone();
        thread::spawn(move || {
            let mut b = Vec::new();
            let _ = stdout_pipe.read_to_end(&mut b);
            let _ = tx.send((1, b));
        });
        thread::spawn(move || {
            let mut b = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut b);
            let _ = tx2.send((2, b));
        });
    }

    let mut out = ShellOutput::default();
    let mut status: Option<ExitStatus> = None;
    loop {
        if status.is_none() {
            status = child.try_wait().map_err(|e| e.to_string())?;
        }
        if status.is_some() && pipes_open == 0 {
            break;
        }
        if Instant::now() >= deadline {
            out.timed_out = true;
            break;
        }
        // Poll the process; block on the pipes for at most a short while.
        let wait = Duration::from_millis(if status.is_some() { 50 } else { 5 });
        if let Ok((fd, b)) = rx.recv_timeout(wait) {
            pipes_open -= 1;
            if fd == 1 {
                out.stdout = b;
            } else {
                out.stderr = b;
            }
        }
    }
    // Kill the group: the script on timeout, and any stragglers it left
    // either way.  ESRCH (no such group) is fine.
    let _ = killpg(pgid, Signal::SIGKILL);
    crate::cleanup::forget_group(pgid.as_raw());
    if status.is_none() {
        status = Some(child.wait().map_err(|e| e.to_string())?);
    }
    // With the group dead, the pipes close promptly, unless a process
    // that left the group holds them; don't wait for that.
    while pipes_open > 0 {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok((fd, b)) => {
                pipes_open -= 1;
                if fd == 1 {
                    out.stdout = b;
                } else {
                    out.stderr = b;
                }
            }
            Err(_) => break,
        }
    }
    let status = status.expect("status set");
    if out.timed_out {
        out.error = Some(format!("timed out after {:?}", timeout));
    } else if !status.success() {
        out.error = Some(exit_error(status));
    }
    Ok(out)
}

/// Go's `ExitError.Error` wording.
fn exit_error(status: ExitStatus) -> String {
    if let Some(code) = status.code() {
        format!("exit status {code}")
    } else if let Some(sig) = status.signal() {
        match Signal::try_from(sig) {
            Ok(s) => format!("signal: {}", go_signal_name(s)),
            Err(_) => format!("signal: {sig}"),
        }
    } else {
        status.to_string()
    }
}

fn go_signal_name(s: Signal) -> &'static str {
    match s {
        Signal::SIGKILL => "killed",
        Signal::SIGTERM => "terminated",
        Signal::SIGINT => "interrupt",
        Signal::SIGSEGV => "segmentation fault",
        Signal::SIGABRT => "abort trap",
        Signal::SIGPIPE => "broken pipe",
        Signal::SIGHUP => "hangup",
        s => s.as_str(),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn finds_program_in_path() {
        let tmp = tempfile::tempdir().unwrap();
        let file = |dir: &str, mode: u32| {
            let path = tmp.path().join(dir).join("prog");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();
            std::fs::set_permissions(&path, PermissionsExt::from_mode(mode)).unwrap();
            path
        };
        file("not-executable", 0o644);
        let first = file("first", 0o755);
        file("second", 0o755);
        std::fs::create_dir_all(tmp.path().join("directory/prog")).unwrap();
        let find = |dirs: &[&str]| {
            let dirs = dirs.iter().map(|d| tmp.path().join(d));
            let path = std::env::join_paths(dirs).unwrap();
            find_in_path("prog", path.to_str().unwrap())
        };
        assert_eq!(
            find(&["none", "not-executable", "directory", "first", "second"]),
            first
        );
        assert_eq!(find(&["none", "not-executable"]), Path::new("prog"));
        assert_eq!(find_in_path("prog", ""), Path::new("prog"));
    }

    #[test]
    fn bash_is_given_by_path() {
        let mut cmd = bash(&std::env::var("PATH").unwrap());
        assert!(Path::new(cmd.get_program()).is_absolute());
        let out = cmd.args(["-c", "echo $0"]).output().unwrap();
        assert_eq!(out.stdout, b"bash\n");
    }
}

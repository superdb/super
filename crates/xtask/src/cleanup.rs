//! Cleaning up after tests when the runner is interrupted.
//!
//! Each test runs in its own process group, so a SIGINT or SIGTERM sent
//! to the runner (or to its process group, as Ctrl-C does) never reaches
//! the tests.  The runner records every live test process group and
//! temporary directory here; on SIGINT or SIGTERM, [`install_handler`]'s
//! thread kills those groups, removes those directories, and exits.
//!
//! Spawning a test and creating a directory happen under this module's
//! lock, after a check that shutdown hasn't begun, so nothing can start
//! between the handler's cleanup and the runner's exit.
//!
//! The killed tests fail, and the runner's main thread may see that and
//! finish before the handler's thread exits.  So the main thread asks
//! [`interrupted`] before it returns, and exits with the signal's status
//! too, rather than the status of a run that merely had failures.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Mutex;

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

struct Live {
    /// The signal that began shutdown, once it has begun.
    signal: Option<i32>,
    pgids: BTreeSet<i32>,
    dirs: BTreeSet<PathBuf>,
}

static LIVE: Mutex<Live> = Mutex::new(Live {
    signal: None,
    pgids: BTreeSet::new(),
    dirs: BTreeSet::new(),
});

fn live() -> std::sync::MutexGuard<'static, Live> {
    // A panic while holding the lock leaves the sets consistent.
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

const SHUTTING_DOWN: &str = "interrupted";

/// Spawns `cmd`, which must put the child in its own process group, and
/// records that group until [`forget_group`].
pub fn spawn_group(cmd: &mut Command) -> Result<Child, String> {
    let mut live = live();
    if live.signal.is_some() {
        return Err(SHUTTING_DOWN.into());
    }
    let child = cmd
        .spawn()
        .map_err(|e| format!("{:?}: {}", cmd.get_program(), e))?;
    live.pgids.insert(child.id() as i32);
    Ok(child)
}

/// Stops tracking a process group (after it has been killed).
pub fn forget_group(pgid: i32) {
    live().pgids.remove(&pgid);
}

/// A temporary directory that is removed when dropped, or by the signal
/// handler if the runner is interrupted first.
pub struct TempDir {
    dir: Option<tempfile::TempDir>,
}

impl TempDir {
    pub fn new(prefix: &str) -> io::Result<TempDir> {
        let mut live = live();
        if live.signal.is_some() {
            return Err(io::Error::other(SHUTTING_DOWN));
        }
        let dir = tempfile::Builder::new().prefix(prefix).tempdir()?;
        live.dirs.insert(dir.path().to_path_buf());
        Ok(TempDir { dir: Some(dir) })
    }

    pub fn path(&self) -> &Path {
        self.dir.as_ref().expect("dir present until drop").path()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            live().dirs.remove(dir.path());
            // tempfile removes the directory on drop.
        }
    }
}

/// Records that `signal` began shutdown, kills every live test process
/// group, removes every live temporary directory, and keeps new ones from
/// starting.  The signal is recorded before any test is killed, so a
/// runner that sees a test die from this can tell why (see
/// [`interrupted`]).
pub fn shut_down(signal: i32) {
    let mut live = live();
    live.signal = Some(signal);
    for &pgid in &live.pgids {
        let _ = killpg(Pid::from_raw(pgid), Signal::SIGKILL);
    }
    for dir in &live.dirs {
        let _ = std::fs::remove_dir_all(dir);
    }
    live.pgids.clear();
    live.dirs.clear();
}

/// Installs a SIGINT and SIGTERM handler that calls [`shut_down`] and
/// exits with status 128 plus the signal number, as a shell reports a
/// process killed by that signal.
pub fn install_handler() -> io::Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM};
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM])?;
    std::thread::spawn(move || {
        if let Some(sig) = signals.forever().next() {
            shut_down(sig);
            eprintln!("\nxtask: interrupted; killed running tests");
            std::process::exit(exit_status(sig));
        }
    });
    Ok(())
}

/// The signal that interrupted the runner, if one has.
pub fn interrupted() -> Option<i32> {
    live().signal
}

/// The exit status for a run interrupted by `signal`: 128 plus the signal
/// number, as a shell reports a process killed by that signal.
pub fn exit_status(signal: i32) -> i32 {
    128 + signal
}

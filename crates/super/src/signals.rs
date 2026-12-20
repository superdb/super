//! Canceling a query on SIGINT or SIGTERM, as Go's `cli.Init` does.
//!
//! Go's `signalContext` calls `signal.Notify` for SIGINT and SIGTERM
//! (and SIGPIPE; see `main`), which installs a handler even if the
//! process started with the signal ignored (e.g., a job run in the
//! background by a non-interactive shell), and cancels the command's
//! context when the first one arrives.  The query then fails with
//! "context canceled" and `super` exits 1.  Later signals are caught
//! and dropped.  Rust's `super` does the same but exits 1 without the
//! message (see `main`).
//!
//! Here a signal handler writes a byte to a pipe, which is
//! async-signal-safe, and a watcher thread reading the pipe cancels the
//! query that [`watch`] registered, or the next one registered.
//!
//! On Windows, where Go's `signal.Notify` turns Ctrl+C and Ctrl+Break into
//! SIGINT and a console's close, logoff or shutdown into SIGTERM, a console
//! control handler does the same.  Windows runs it on a thread of its own,
//! so it cancels the query itself.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

/// The write end of the pipe the handler writes to.
#[cfg(unix)]
static PIPE_WRITE: AtomicI32 = AtomicI32::new(-1);
/// A signal has arrived.
static SIGNALED: AtomicBool = AtomicBool::new(false);
/// The first signal that arrived, or 0.
static SIGNAL: AtomicI32 = AtomicI32::new(0);
/// The running query's context, if any.
static QUERY: Mutex<Option<Arc<superdb_runtime::Context>>> = Mutex::new(None);

#[cfg(unix)]
extern "C" fn handler(sig: libc::c_int) {
    let fd = PIPE_WRITE.load(Ordering::Relaxed);
    if fd >= 0 {
        // The signal's number (SIGINT and SIGTERM fit in a byte).
        let b = sig as u8;
        // SAFETY: write(2) is async-signal-safe and the buffer is valid.
        // A full pipe (many signals) drops the byte, which is fine.
        unsafe {
            libc::write(fd, (&b as *const u8).cast(), 1);
        }
    }
}

/// Installs the handlers and starts the watcher, once (Go's
/// `signalContext`, called by `cli.Flags.Init`).
pub fn install() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(install_once);
}

/// Go's handling of console control events on Windows: Ctrl+C and
/// Ctrl+Break are SIGINT, and the rest SIGTERM.
#[cfg(windows)]
fn install_once() {
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler,
    };
    unsafe extern "system" fn handler(event: u32) -> windows_sys::core::BOOL {
        let sig = match event {
            CTRL_C_EVENT | CTRL_BREAK_EVENT => libc::SIGINT,
            _ => libc::SIGTERM,
        };
        deliver(sig);
        1
    }
    // SAFETY: the handler is a function that lives for the process.
    unsafe {
        SetConsoleCtrlHandler(Some(handler), 1);
    }
}

#[cfg(unix)]
fn install_once() {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: fds has room for the two descriptors pipe(2) returns.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return;
    }
    let (read_fd, write_fd) = (fds[0], fds[1]);
    // So the handler never blocks on a full pipe.
    // SAFETY: fcntl on a descriptor this function just created.
    unsafe {
        let flags = libc::fcntl(write_fd, libc::F_GETFL);
        libc::fcntl(write_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    PIPE_WRITE.store(write_fd, Ordering::Relaxed);
    std::thread::Builder::new()
        .name("super-signals".into())
        .spawn(move || watch_pipe(read_fd))
        .expect("can start the signal thread");
    for sig in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: the handler only calls write(2), and the sigaction
        // struct is fully initialized (zeroed, then the fields set).
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handler as extern "C" fn(libc::c_int) as libc::sighandler_t;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

/// Waits for the handler's first byte and cancels the query.
#[cfg(unix)]
fn watch_pipe(fd: libc::c_int) {
    let mut b = 0u8;
    loop {
        // SAFETY: reads one byte into a valid buffer.
        let n = unsafe { libc::read(fd, (&mut b as *mut u8).cast(), 1) };
        if n == 1 {
            break;
        }
        if n == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return;
        }
    }
    deliver(i32::from(b));
}

/// Records the first signal and cancels the query, if one is running.
fn deliver(sig: i32) {
    if SIGNAL
        .compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    SIGNALED.store(true, Ordering::SeqCst);
    if let Some(rctx) = QUERY.lock().unwrap().as_ref() {
        rctx.cancel();
    }
}

/// Registers the context of the query about to run, so a signal cancels
/// it, and cancels it at once if a signal has already arrived (as Go's
/// query starts with an already canceled context).
pub fn watch(rctx: &Arc<superdb_runtime::Context>) {
    let mut q = QUERY.lock().unwrap();
    *q = Some(rctx.clone());
    if SIGNALED.load(Ordering::SeqCst) {
        rctx.cancel();
    }
}

/// Reports whether a signal has canceled (or will cancel) the query.
pub fn signaled() -> bool {
    SIGNALED.load(Ordering::SeqCst)
}

/// Go's text for the first signal that arrived, as in the cause of its
/// signal context ("terminated", "interrupt"), or `None` if none has.
pub fn signal_name() -> Option<&'static str> {
    match SIGNAL.load(Ordering::SeqCst) {
        0 => None,
        libc::SIGINT => Some("interrupt"),
        libc::SIGTERM => Some("terminated"),
        _ => Some("signal"),
    }
}

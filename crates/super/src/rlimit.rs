//! Raising the limit on open files, as Go's `os` package does at startup
//! (Go's `os/rlimit.go` and `syscall/rlimit_darwin.go`).
//!
//! A scan of a database can read many data objects at once, and macOS's
//! default soft limit is 256 files.  Like Go, `super` raises the soft
//! limit to the hard limit, which on macOS is capped by the kernel's
//! per-process maximum (`kern.maxfilesperproc`), since setrlimit fails
//! above it.  Failures are ignored, as in Go.

/// Go's `os` init: raises the soft limit on open files to the hard limit.
/// (Windows has no such limit.)
#[cfg(not(unix))]
pub fn raise_open_files() {}

/// Go's `os` init: raises the soft limit on open files to the hard limit.
#[cfg(unix)]
pub fn raise_open_files() {
    // SAFETY: getrlimit and setrlimit only read and write the struct
    // passed to them.
    unsafe {
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) != 0 || lim.rlim_cur == lim.rlim_max {
            return;
        }
        let mut want = lim.rlim_max;
        if let Some(max) = max_files_per_proc() {
            want = want.min(max);
        }
        if want > lim.rlim_cur {
            lim.rlim_cur = want;
            libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
        }
    }
}

/// macOS's `kern.maxfilesperproc` (Go's `adjustFileLimit` on Darwin).
#[cfg(target_os = "macos")]
fn max_files_per_proc() -> Option<libc::rlim_t> {
    let mut n: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    // SAFETY: the name is NUL-terminated and n and size describe a
    // buffer of the size the sysctl returns.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            (&mut n as *mut libc::c_int).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && n > 0).then_some(n as libc::rlim_t)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn max_files_per_proc() -> Option<libc::rlim_t> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn limits() -> libc::rlimit {
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: as in raise_open_files.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) }, 0);
        lim
    }

    /// From a soft limit of 256 (macOS's default), the limit is raised
    /// to the hard limit or the kernel's maximum.
    #[test]
    fn raises_soft_limit() {
        let mut lim = limits();
        if lim.rlim_max <= 256 {
            return;
        }
        lim.rlim_cur = 256;
        // SAFETY: as in raise_open_files.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) }, 0);
        raise_open_files();
        let want = max_files_per_proc().map_or(lim.rlim_max, |m| m.min(lim.rlim_max));
        assert_eq!(limits().rlim_cur, want);
    }
}

//! Go's wording of operating-system errors, for code that must fail with
//! the messages Go's does (e.g., "open /x: permission denied").
//!
//! Go formats a failed system call as a `*fs.PathError`, "op path: text",
//! where the text is Go's own for the errno (mostly the C library's
//! message with a lowercase first letter).  Rust's `io::Error` prints the
//! C library's message as is, with " (os error N)" appended, so it needs
//! rewording.
//!
//! (The `super` binary, `superdb-runtime` and `superdb-compiler` each have
//! a private copy of some of this from before this module existed.)

#[cfg(target_os = "linux")]
mod errnos;

use std::io;
use std::path::{Path, PathBuf};

/// Go's text for an errno (its `syscall.Errno.Error`), e.g., "no such
/// file or directory".  On Linux it comes from Go's own table (an errno Go
/// doesn't name is "errno N", as in Go); elsewhere, from the C library's
/// message with a lowercase first letter, except on Windows, where Go's
/// text is the system's message (FormatMessage), as Rust's is.
pub fn errno_text(e: &io::Error) -> String {
    let Some(code) = e.raw_os_error() else {
        // Rust refuses a path with a NUL byte itself, where the system
        // call Go makes fails with EINVAL.
        if e.kind() == io::ErrorKind::InvalidInput {
            return "invalid argument".into();
        }
        return e.to_string();
    };
    if let Some(text) = go_errno_text(code) {
        return text;
    }
    let s = e.to_string();
    let s = match s.rfind(" (os error ") {
        Some(i) => &s[..i],
        None => &s,
    };
    if cfg!(windows) {
        return s.to_string();
    }
    // Go's mkerrors.sh, which makes its tables from the C library's
    // messages, leaves a leading acronym alone ("RPC struct is bad").
    match s.as_bytes() {
        [b'A'..=b'Z', b'a'..=b'z', ..] => s[..1].to_ascii_lowercase() + &s[1..],
        _ => s.to_string(),
    }
}

/// Go's text for `code` from its table, on Linux.
#[cfg(target_os = "linux")]
fn go_errno_text(code: i32) -> Option<String> {
    // Go's x86_64 table lacks one entry of the arm64 table here.
    let missing = cfg!(target_arch = "x86_64") && code == 133;
    let text = errnos::ERRNOS
        .iter()
        .find(|(n, _)| *n == code && !missing)
        .map(|(_, t)| t.to_string());
    Some(text.unwrap_or_else(|| format!("errno {code}")))
}

#[cfg(not(target_os = "linux"))]
fn go_errno_text(_: i32) -> Option<String> {
    None
}

/// Go's `*fs.PathError` message, "op path: errno text".
pub fn path_error(op: &str, path: impl AsRef<Path>, e: &io::Error) -> String {
    format!("{op} {}: {}", path.as_ref().display(), errno_text(e))
}

/// The error of the C library's `errno`, e.g., `libc::ENOTDIR`, for an
/// error Go makes itself (its `syscall.ENOTDIR` and so on), printing
/// Go's text for it.
///
/// On Windows these aren't system error codes (1 to 199 are Win32's
/// there: ENOTDIR, 20, is ERROR_BAD_UNIT, "The system cannot find the
/// device specified."), so the error carries Go's text for the errno
/// instead (Go's Windows syscall package has its own errnos for these,
/// with the Unix texts).
pub fn errno(code: i32) -> io::Error {
    #[cfg(windows)]
    {
        let (kind, text) = match code {
            libc::ENOTDIR => (io::ErrorKind::NotADirectory, "not a directory"),
            libc::EINVAL => (io::ErrorKind::InvalidInput, "invalid argument"),
            libc::ENAMETOOLONG => (io::ErrorKind::Other, "file name too long"),
            libc::ELOOP => (io::ErrorKind::Other, "too many levels of symbolic links"),
            _ => return io::Error::other(format!("errno {code}")),
        };
        io::Error::new(kind, text)
    }
    #[cfg(not(windows))]
    io::Error::from_raw_os_error(code)
}

/// Go's `filepath.Dir` on Unix: the path without its last element, "."
/// for a bare name and "/" for the root.
pub fn dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(d) if d.as_os_str().is_empty() => ".".into(),
        Some(d) => d.to_path_buf(),
        None if path.has_root() => "/".into(),
        None => ".".into(),
    }
}

/// Go's `os.MkdirAll(path, perm)`: makes `path` and any missing parents,
/// with `perm` (less the umask), failing with Go's error for the first
/// directory it can't make (e.g., "mkdir /etc/passwd: not a directory").
/// The error is the I/O error, for its kind, and Go's message.
pub fn mkdir_all(path: &Path, perm: u32) -> Result<(), (io::Error, String)> {
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => return Ok(()),
        Ok(_) => {
            // Go's syscall.ENOTDIR (on Windows, Go's own errno with the
            // Unix text, as errno makes it).
            #[cfg(not(target_family = "wasm"))]
            let e = errno(libc::ENOTDIR);
            // wasm32-unknown-unknown's libc has no errnos.
            #[cfg(target_family = "wasm")]
            let e = io::Error::new(io::ErrorKind::NotADirectory, "not a directory");
            let msg = path_error("mkdir", path, &e);
            return Err((e, msg));
        }
        Err(_) => {}
    }
    // Go makes the parent first (ignoring trailing separators, as
    // `Path::parent` does), stopping at the root.
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && parent.parent().is_some()
    {
        mkdir_all(parent, perm)?;
    }
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut b = std::fs::DirBuilder::new();
        b.mode(perm);
        b
    };
    #[cfg(not(unix))]
    let builder = {
        let _ = perm;
        std::fs::DirBuilder::new()
    };
    match builder.create(path) {
        Ok(()) => Ok(()),
        // Another process may have made it meanwhile, as Go allows.
        Err(e) => match std::fs::metadata(path) {
            Ok(m) if m.is_dir() => Ok(()),
            _ => {
                let msg = path_error("mkdir", path, &e);
                Err((e, msg))
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Go 1.27's texts on darwin/arm64, which are the C library's but for
    /// the case of the first letter.
    #[cfg(target_os = "macos")]
    #[test]
    fn errnos_as_go_on_macos() {
        for (code, text) in [
            (6, "device not configured"),
            (35, "resource temporarily unavailable"),
            (59, "too many references: can't splice"),
            (72, "RPC struct is bad"),
            (95, "EMULTIHOP (Reserved)"),
            (101, "STREAM ioctl timeout"),
            (106, "interface output queue is full"),
        ] {
            assert_eq!(errno_text(&errno(code)), text, "{code}");
        }
    }

    /// The errors Go makes itself print Go's texts, on Windows too, where
    /// the C library's errnos would read as Win32 errors (ENOTDIR as
    /// ERROR_BAD_UNIT, "Bad unit").
    #[test]
    fn go_errnos_print_go_text() {
        for (code, text) in [
            (libc::ENOTDIR, "not a directory"),
            (libc::EINVAL, "invalid argument"),
            (libc::ENAMETOOLONG, "file name too long"),
            (libc::ELOOP, "too many levels of symbolic links"),
        ] {
            assert_eq!(errno_text(&errno(code)), text, "{code}");
            assert_eq!(
                path_error("mkdir", "f", &errno(code)),
                format!("mkdir f: {text}")
            );
        }
        assert_eq!(errno(libc::ENOTDIR).kind(), io::ErrorKind::NotADirectory);
        assert_eq!(errno(libc::EINVAL).kind(), io::ErrorKind::InvalidInput);
    }

    // Unix's errnos and texts.
    #[cfg(unix)]
    #[test]
    fn words_as_go() {
        let e = errno(libc::ENOENT);
        assert_eq!(errno_text(&e), "no such file or directory");
        assert_eq!(
            path_error("open", "/x", &errno(libc::EACCES)),
            "open /x: permission denied"
        );
        assert_eq!(dir(Path::new("a")), Path::new("."));
        assert_eq!(dir(Path::new("/a")), Path::new("/"));
        assert_eq!(dir(Path::new("/a/b")), Path::new("/a"));
    }

    #[test]
    fn mkdir_all_as_go() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("a/b/c");
        mkdir_all(&d, 0o755).unwrap();
        assert!(d.is_dir());
        mkdir_all(&d, 0o755).unwrap();
        let f = tmp.path().join("f");
        std::fs::write(&f, "").unwrap();
        let (e, msg) = mkdir_all(&f.join("x/y"), 0o755).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotADirectory);
        assert_eq!(msg, format!("mkdir {}: not a directory", f.display()));
    }
}

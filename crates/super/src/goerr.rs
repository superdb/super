//! Go's wording of operating-system errors, so `super` fails with the
//! messages Go's does (e.g., "open x: permission denied", or "file does
//! not exist" from Go's storage engine).

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

/// Go's text for an errno (its `syscall.Errno.Error`), which is the C
/// library's message with a lowercase first letter (e.g., "no such file
/// or directory").
pub fn errno_text(e: &io::Error) -> String {
    if e.raw_os_error().is_none() {
        // Rust refuses a path with a NUL byte itself, where the system
        // call Go makes fails with EINVAL.
        if e.kind() == io::ErrorKind::InvalidInput {
            return "invalid argument".into();
        }
        return e.to_string();
    }
    // Rust's message is the C library's with " (os error N)" appended.
    let s = e.to_string();
    let s = match s.rfind(" (os error ") {
        Some(i) => &s[..i],
        None => &s,
    };
    // On Windows, Go's text is the system's (FormatMessage), as Rust's is.
    if cfg!(windows) {
        return s.to_string();
    }
    lower_first(s)
}

fn lower_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_lowercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// Go's `*fs.PathError` message, "op path: errno text", for the path
/// opened (absolute for a bare path; see `superdb_sio::uri`).
pub fn path_error(op: &str, path: impl AsRef<Path>, e: &io::Error) -> String {
    format!("{op} {}: {}", path.as_ref().display(), errno_text(e))
}

/// Go's storage `fileErr` over a `*fs.PathError`: a missing file is
/// "file does not exist" (Go's `fs.ErrNotExist`), anything else the path
/// error.
pub fn file_error(op: &str, path: impl AsRef<Path>, e: &io::Error) -> String {
    if e.kind() == io::ErrorKind::NotFound {
        return "file does not exist".into();
    }
    path_error(op, path, e)
}

/// Go's `os.MkdirAll` with its errors.
pub fn mkdir_all(path: &Path) -> Result<(), String> {
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => return Ok(()),
        Ok(_) => {
            // Go's syscall.ENOTDIR, which on Windows is Go's own errno
            // with the Unix text.
            return Err(path_error(
                "mkdir",
                path,
                &superdb_sio::goerr::errno(libc::ENOTDIR),
            ));
        }
        Err(_) => {}
    }
    // Go strips trailing separators, then makes the parent first.
    let is_sep = |c: u8| c == b'/' || (cfg!(windows) && c == b'\\');
    let bytes = path.as_os_str().as_encoded_bytes();
    let mut end = bytes.len();
    while end > 0 && is_sep(bytes[end - 1]) {
        end -= 1;
    }
    if let Some(i) = bytes[..end].iter().rposition(|&c| is_sep(c))
        && i > 0
    {
        // SAFETY: the bytes are a prefix of an OsStr's encoded bytes that
        // ends just before an ASCII separator.
        let parent = unsafe { OsStr::from_encoded_bytes_unchecked(&bytes[..i]) };
        mkdir_all(Path::new(parent))?;
    }
    match std::fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(e) => match std::fs::metadata(path) {
            Ok(m) if m.is_dir() => Ok(()),
            _ => Err(path_error("mkdir", path, &e)),
        },
    }
}

/// Go's `filepath.Dir`.
pub fn dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(d) if d.as_os_str().is_empty() => ".".into(),
        Some(d) => d.to_path_buf(),
        None => {
            if path.has_root() {
                "/".into()
            } else {
                ".".into()
            }
        }
    }
}

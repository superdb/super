//! File system helpers whose errors are worded as Go's.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use superdb_sio::goerr;

use crate::Result;

/// Reports whether `p` is a clean, slash-separated relative path that stays
/// within its root.
pub fn local_slash_path(p: &str) -> bool {
    let elems = Path::new(p).components().map(|c| match c {
        Component::Normal(e) => e.to_str(),
        _ => None,
    });
    // Components omits the empty and "." elements of a path that isn't clean.
    p.split('/').map(Some).eq(elems)
        && !p.contains(['\\', '\0'])
        && !(cfg!(windows) && p.split('/').any(reserved_on_windows))
}

/// Reports whether Windows takes a path element as something other than
/// a file of that name: a drive, an alternate data stream, or a device.
fn reserved_on_windows(elem: &str) -> bool {
    if elem.contains(':') {
        return true;
    }
    let base = elem.split('.').next().unwrap_or_default();
    let base = base.trim_end_matches(' ').to_ascii_lowercase();
    let mut chars = base.chars();
    match base.as_str() {
        "con" | "prn" | "aux" | "nul" | "conin$" | "conout$" => true,
        _ if base.starts_with("com") || base.starts_with("lpt") => {
            matches!(chars.nth(3), Some('0'..='9' | '¹' | '²' | '³')) && chars.next().is_none()
        }
        _ => false,
    }
}

pub fn join_slash(dir: &Path, p: &str) -> PathBuf {
    let mut out = dir.to_path_buf();
    out.extend(p.split('/'));
    out
}

pub fn to_string(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Returns `p` with its symbolic links resolved or, if that fails, `p`.
pub fn eval_symlinks(p: &Path) -> PathBuf {
    let Ok(real) = std::fs::canonicalize(p) else {
        return p.to_path_buf();
    };
    // On Windows, canonicalize returns a verbatim path (e.g., \\?\C:\x).
    if cfg!(windows)
        && let Some(s) = real.to_str().and_then(|s| s.strip_prefix(r"\\?\"))
        && !s.starts_with(r"UNC\")
    {
        return s.into();
    }
    real
}

pub fn mkdir_all(dir: &Path) -> Result<()> {
    goerr::mkdir_all(dir, 0o755).map_err(|(_, msg)| msg)
}

/// Writes what `r` reads to the file at `p`, making its directory if needed.
pub fn write_file(p: &Path, r: &mut impl Read) -> Result<()> {
    if let Some(dir) = p.parent() {
        mkdir_all(dir)?;
    }
    let mut f = create(
        OpenOptions::new().write(true).create(true).truncate(true),
        p,
    )?;
    io::copy(r, &mut f).map_err(|e| goerr::path_error("write", p, &e))?;
    Ok(())
}

/// Opens `p` with `opts`, giving a file it creates mode 0644 less the umask.
pub fn create(opts: &mut OpenOptions, p: &Path) -> Result<File> {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(opts, 0o644);
    opts.open(p).map_err(|e| goerr::path_error("open", p, &e))
}

pub fn remove_all(p: &Path) -> Result<()> {
    match std::fs::remove_dir_all(p) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(goerr::path_error("remove", p, &e)),
        _ => Ok(()),
    }
}

pub fn rename(from: &Path, to: &Path) -> Result<()> {
    std::fs::rename(from, to).map_err(|e| {
        format!(
            "rename {} {}: {}",
            from.display(),
            to.display(),
            goerr::errno_text(&e)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_slash_paths() {
        for p in ["a", "a/b.spq", "..a"] {
            assert!(local_slash_path(p), "{p}");
        }
        for p in [
            "", "/a", "..", "../a", "a/../b", "a//b", "a/", ".", "./a", "a/./b", "a/..", r"a\b",
            "a\0",
        ] {
            assert!(!local_slash_path(p), "{p}");
        }
    }

    #[test]
    fn windows_reserved_names() {
        for p in ["c:x", "a:b", "NUL", "con.spq", "com1", "LPT9.x"] {
            assert!(reserved_on_windows(p), "{p}");
        }
        for p in ["com", "compile.spq", "com10", "null", "a"] {
            assert!(!reserved_on_windows(p), "{p}");
        }
    }
}

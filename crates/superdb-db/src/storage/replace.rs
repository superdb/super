//! Atomic file replacement (Go's `pkg/fs` `Replacer` and `ReplaceFile`).
//!
//! A [`FileReplacer`] writes a temporary file next to the target and, on
//! [`FileReplacer::close`], renames it over the target, so readers see
//! either the old content or the new, never a mix.  Go uses it for config
//! files (the service's portfile, the client's credentials); the file
//! engine's writer works the same way.
//!
//! The temporary file is made here, as Go's `os.CreateTemp` makes it,
//! rather than with the tempfile crate, whose errors hide the OS error
//! code that Go's wording of the error needs.

use std::fs::{File, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use superdb_sio::{goerr, uri};

use crate::error::{Error, Result};

/// A file being replaced atomically (Go's `fs.Replacer`).  Either
/// [`close`](FileReplacer::close) it, which renames the temporary file
/// over the target, or drop it (or [`abort`](FileReplacer::abort) it),
/// which removes the temporary file and leaves the target as it was.
pub struct FileReplacer {
    /// The temporary file, open until close renames it (on Windows, which
    /// refuses to rename a file that's open, it's closed first, as Go's
    /// `Replacer.Close` closes it).
    file: Option<File>,
    /// The temporary file, until it is renamed over the target.
    tmp: Option<PathBuf>,
    path: PathBuf,
    /// The path that write errors name: the temporary file, as in Go's
    /// `Replacer`, or the target, as in Go's file engine, which writes the
    /// target itself.
    write_name: PathBuf,
    perm: Option<u32>,
    /// The error of a failed write, which close returns again, as Go's
    /// does.
    failed: Option<String>,
    /// Whether close, if the rename is refused (EPERM or EACCES), copies
    /// the new content into the target in place instead (on Unix only).
    #[cfg_attr(not(unix), allow(dead_code))]
    copy_if_denied: bool,
}

impl FileReplacer {
    /// Starts replacing the file at `path` (made absolute and cleaned, as
    /// Go's `filepath.Abs` makes it) with a temporary file named
    /// `.tmp-<name>` and a random suffix in the same directory.  On close,
    /// the file gets the permissions `perm` exactly, regardless of the
    /// umask, as Go's `os.Chmod` gives it.
    pub fn new(path: impl AsRef<Path>, perm: u32) -> Result<FileReplacer> {
        let path = abs(path.as_ref())?;
        // Go's `os.CreateTemp` error names the temporary file it tried.
        let (file, tmp) = create_temp(&temp_prefix(&path), 0o600)
            .map_err(|(e, tmp)| Error::other(goerr::path_error("open", tmp, &e)))?;
        let mut r = FileReplacer::from_temp(file, tmp.clone(), &path);
        r.write_name = tmp;
        r.perm = Some(perm);
        Ok(r)
    }

    /// Starts a replacement of the file at `path`, which must be absolute
    /// and clean, whose temporary file is created with the permissions
    /// `mode` less the umask (as `open(2)` applies it), without a chmod on
    /// close.  The file engine's writer uses this with 0666, the mode Go's
    /// file engine opens its files with.  The error is the system call's,
    /// for the caller to word.
    pub(crate) fn create(path: &Path, mode: u32) -> io::Result<FileReplacer> {
        let (file, tmp) = create_temp(&temp_prefix(path), mode).map_err(|(e, _)| e)?;
        Ok(FileReplacer::from_temp(file, tmp, path))
    }

    /// A replacement of `path` by the temporary file `tmp`.
    fn from_temp(file: File, tmp: PathBuf, path: &Path) -> FileReplacer {
        FileReplacer {
            file: Some(file),
            tmp: Some(tmp),
            path: path.to_path_buf(),
            write_name: path.to_path_buf(),
            perm: None,
            failed: None,
            copy_if_denied: false,
        }
    }

    /// Gives the temporary file the permission bits (setuid, setgid and
    /// sticky included), owner and group of `old`, the file it replaces,
    /// as Go's write in place keeps them, and truncates it as Go's open
    /// does.  Returns false if it can't,
    /// e.g., when `old` belongs to another user, which only root can give
    /// a file; the caller should then write in place instead.
    #[cfg(unix)]
    pub(crate) fn keep_owner_and_mode(&self, old: &std::fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        let file = self.file();
        let Ok(new) = file.metadata() else {
            return false;
        };
        if (new.uid(), new.gid()) != (old.uid(), old.gid())
            && std::os::unix::fs::fchown(file, Some(old.uid()), Some(old.gid())).is_err()
        {
            return false;
        }
        // After the chown, which can clear setuid and setgid.  Then a
        // truncate, as Go's open with O_TRUNC does, which on some systems
        // (Linux) clears them too; writes then clear them as the kernel
        // clears them for Go's writes, so the file ends with the mode
        // Go's write in place leaves, whatever the system's rules.
        file.set_permissions(permissions(old.mode() & 0o7777))
            .is_ok()
            && file.set_len(0).is_ok()
    }

    #[cfg(not(unix))]
    pub(crate) fn keep_owner_and_mode(&self, _: &std::fs::Metadata) -> bool {
        true
    }

    /// Makes [`close`](FileReplacer::close) copy the new content into the
    /// target in place if the rename is refused with EPERM or EACCES (as
    /// in a sticky directory), where Go's write in place succeeds.  Unix
    /// only: Windows has no sticky directories.
    pub(crate) fn copy_if_rename_denied(&mut self) {
        self.copy_if_denied = true;
    }

    /// The temporary file, which is open until close.
    #[cfg(unix)]
    fn file(&self) -> &File {
        self.file.as_ref().expect("open temporary file")
    }

    /// The path of the file being replaced.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Finishes the replacement: renames the temporary file over the
    /// target.  If a write failed, the target is left as it was and the
    /// write's error is returned again, as Go's does.
    pub fn close(mut self) -> Result<()> {
        if let Some(msg) = self.failed.take() {
            // Dropping the replacer removes the temporary file.
            return Err(Error::other(msg));
        }
        let tmp = self.tmp.clone().expect("temporary file");
        #[cfg(unix)]
        if let Some(perm) = self.perm {
            std::fs::set_permissions(&tmp, permissions(perm))
                .map_err(|e| Error::other(goerr::path_error("chmod", &tmp, &e)))?;
        }
        #[cfg(windows)]
        drop(self.file.take());
        match retry_refused(|| rename_replacing(&tmp, &self.path)) {
            Ok(()) => {}
            // (Unix only: Windows refuses a rename for reasons, such as the
            // target being open, that a write in place doesn't get past,
            // and the temporary file is closed by now.)
            #[cfg(unix)]
            Err(e) if self.copy_if_denied && e.kind() == io::ErrorKind::PermissionDenied => {
                // Dropping the replacer then removes the temporary file.
                return self.copy_to_target();
            }
            Err(e) => {
                return Err(Error::other(format!(
                    "rename {} {}: {}",
                    tmp.display(),
                    self.path.display(),
                    goerr::errno_text(&e)
                )));
            }
        }
        self.tmp = None;
        Ok(())
    }

    /// Writes the temporary file's content into the target in place,
    /// truncating it first, with the errors Go's write in place has.
    #[cfg(unix)]
    fn copy_to_target(&mut self) -> Result<()> {
        let mut target = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&self.path)
            .map_err(|e| {
                if e.kind() == io::ErrorKind::NotFound {
                    Error::not_exist()
                } else {
                    Error::other(goerr::path_error("open", &self.path, &e))
                }
            })?;
        let path = &self.path;
        let werr = |e: io::Error| Error::other(goerr::path_error("write", path, &e));
        let file = self.file.as_mut().expect("open temporary file");
        io::Seek::seek(file, io::SeekFrom::Start(0)).map_err(werr)?;
        io::copy(file, &mut target).map_err(werr)?;
        Ok(())
    }

    /// Abandons the replacement, leaving the target as it was (Go's
    /// `Abort`).  Dropping the replacer does the same.
    pub fn abort(self) {}
}

impl Drop for FileReplacer {
    fn drop(&mut self) {
        if let Some(tmp) = &self.tmp {
            let _ = std::fs::remove_file(tmp);
        }
    }
}

impl Write for FileReplacer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let file = self.file.as_mut().expect("open temporary file");
        file.write(buf).map_err(|e| {
            let msg = goerr::path_error("write", &self.write_name, &e);
            self.failed = Some(msg.clone());
            io::Error::new(e.kind(), msg)
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.as_mut().expect("open temporary file").flush()
    }
}

/// Go's `filepath.Abs`: `path` joined to the working directory if it is
/// relative, then cleaned lexically.
fn abs(path: &Path) -> Result<PathBuf> {
    match path.to_str() {
        Some(s) => Ok(uri::go_abs(s).into()),
        // A path that isn't UTF-8 is made absolute without cleaning.
        None => std::path::absolute(path).map_err(|e| Error::other(e.to_string())),
    }
}

/// The temporary files' prefix for the target `path`: `.tmp-<name>` in the
/// same directory.
pub(super) fn temp_prefix(path: &Path) -> PathBuf {
    let mut name = std::ffi::OsString::from(".tmp-");
    if let Some(n) = path.file_name() {
        name.push(n);
    }
    goerr::dir(path).join(name)
}

/// Creates a new file named `prefix` and a random number, with the
/// permissions `mode` less the umask, as Go's `os.CreateTemp` does
/// (which uses 0600), trying other numbers while the name is taken.  The
/// error comes with the name last tried.
pub(super) fn create_temp(
    prefix: &Path,
    mode: u32,
) -> std::result::Result<(File, PathBuf), (io::Error, PathBuf)> {
    let mut tries = 0;
    loop {
        let mut name = prefix.as_os_str().to_owned();
        name.push(random().to_string());
        let path = PathBuf::from(name);
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = mode;
        match opts.open(&path) {
            Ok(f) => return Ok((f, path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tries < 10000 => tries += 1,
            Err(e) => return Err((e, path)),
        }
    }
}

/// A random 32-bit number, from the standard library's randomly seeded
/// hasher (enough for unique names; not for cryptography).
fn random() -> u32 {
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    h.finish() as u32
}

/// Unix permissions `mode`.  (Elsewhere, files get the system's
/// default permissions.)
#[cfg(unix)]
fn permissions(mode: u32) -> std::fs::Permissions {
    use std::os::unix::fs::PermissionsExt;
    std::fs::Permissions::from_mode(mode)
}

/// Replaces the file at `path` with what `f` writes, atomically, with the
/// permissions `perm` (Go's `fs.ReplaceFile`).  If `f` fails, the file is
/// left as it was and `f`'s error is returned.
pub fn replace_file<F>(path: impl AsRef<Path>, perm: u32, f: F) -> Result<()>
where
    F: FnOnce(&mut dyn Write) -> Result<()>,
{
    let mut r = FileReplacer::new(path, perm)?;
    f(&mut r)?;
    r.close()
}

/// Renames `from` over `to`, which a reader opening `to` meanwhile sees
/// as the old file or the new.
#[cfg(not(windows))]
fn rename_replacing(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)
}

/// Renames `from` over `to` with POSIX semantics (FileRenameInfoEx), which
/// a reader that has the old file open doesn't stop.  Unlike on Unix, a
/// reader opening `to` meanwhile can still find no file, rarely but for
/// up to about 100 ms on CI's runners, as with a rename without them
/// (MoveFileEx); see [`retry_missing`].  Where the file system lacks POSIX
/// semantics (FAT, some network shares), it renames as `std::fs::rename`
/// does.
#[cfg(windows)]
fn rename_replacing(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{
        ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FileRenameInfoEx, SetFileInformationByHandle,
    };
    // winbase.h's FILE_RENAME_FLAG_REPLACE_IF_EXISTS and
    // FILE_RENAME_FLAG_POSIX_SEMANTICS.
    const REPLACE_IF_EXISTS: u32 = 1;
    const POSIX_SEMANTICS: u32 = 2;
    let file = File::options()
        .access_mode(DELETE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(from)?;
    let name: Vec<u16> = to.as_os_str().encode_wide().collect();
    let name_offset = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let size = name_offset + (name.len() + 1) * 2;
    // u64s, for FILE_RENAME_INFO's alignment.
    let mut buf = vec![0u64; size.div_ceil(8)];
    let info = buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: `buf` is zeroed, aligned for FILE_RENAME_INFO and holds it
    // and the name after its FileName offset, with a NUL after the name.
    unsafe {
        (*info).Anonymous.Flags = REPLACE_IF_EXISTS | POSIX_SEMANTICS;
        (*info).FileNameLength = (name.len() * 2) as u32;
        let dst = info.cast::<u8>().add(name_offset).cast::<u16>();
        std::ptr::copy_nonoverlapping(name.as_ptr(), dst, name.len());
    }
    // SAFETY: the handle is open with DELETE access, and `info` is `size`
    // bytes of a FILE_RENAME_INFO.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileRenameInfoEx,
            info.cast(),
            size as u32,
        )
    };
    if ok != 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    drop(file);
    match e.raw_os_error() {
        Some(c)
            if c == ERROR_INVALID_PARAMETER as i32
                || c == ERROR_NOT_SUPPORTED as i32
                || c == ERROR_INVALID_FUNCTION as i32 =>
        {
            std::fs::rename(from, to)
        }
        _ => Err(e),
    }
}

/// Runs `f` once, or on Windows, again a few times (for about 60 ms in
/// all) while it fails with ERROR_ACCESS_DENIED or ERROR_SHARING_VIOLATION:
/// an open of a file a put renames over, where the rename can't be atomic
/// (see [`rename_replacing`]), or the rename while a reader has the old
/// file open, where it can't use POSIX semantics (as under wine).  Go's
/// file engine writes in place, so its opens don't meet a rename (its
/// open, pkg/fs, shares delete access, as Rust's does).  A file refused
/// for good (by its permissions) is refused with the same error after the
/// tries.
pub(super) fn retry_refused<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
        let mut wait = std::time::Duration::from_millis(1);
        loop {
            match f() {
                Err(e)
                    if wait.as_millis() <= 32
                        && matches!(
                            e.raw_os_error(),
                            Some(c) if c == ERROR_ACCESS_DENIED as i32
                                || c == ERROR_SHARING_VIOLATION as i32
                        ) =>
                {
                    std::thread::sleep(wait);
                    wait *= 2;
                }
                r => return r,
            }
        }
    }
    #[cfg(not(windows))]
    f()
}

/// Runs `open` again while it finds no file, for up to `limit`, for a
/// file that is there except while a put renames over it on Windows (see
/// [`rename_replacing`]).  A missing directory isn't waited for: on
/// Windows it's a different error (ERROR_PATH_NOT_FOUND).
pub(super) fn retry_missing<T>(
    limit: Duration,
    mut open: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    // Windows' ERROR_FILE_NOT_FOUND, and Unix's ENOENT.
    const FILE_NOT_FOUND: i32 = 2;
    let start = Instant::now();
    let mut wait = Duration::from_millis(1);
    loop {
        match open() {
            Err(e) if e.raw_os_error() == Some(FILE_NOT_FOUND) && start.elapsed() < limit => {
                std::thread::sleep(wait);
                wait = (wait * 2).min(Duration::from_millis(16));
            }
            r => return r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_missing_waits_for_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("HEAD");
        let mut tries = 0;
        let b = retry_missing(Duration::from_secs(60), || {
            tries += 1;
            if tries == 5 {
                std::fs::write(&p, "7").unwrap();
            }
            std::fs::read(&p)
        });
        assert_eq!((b.unwrap(), tries), (b"7".to_vec(), 5));
    }

    #[test]
    fn retry_missing_gives_up() {
        let dir = tempfile::tempdir().unwrap();
        let mut tries = 0;
        let e = retry_missing(Duration::from_millis(20), || {
            tries += 1;
            File::open(dir.path().join("HEAD"))
        });
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(tries > 1);
    }

    /// Any other error is returned at once, as is, on Windows, that of a
    /// missing directory.
    #[test]
    fn retry_missing_returns_other_errors() {
        let dir = tempfile::tempdir().unwrap();
        let mut tries = 0;
        let r = retry_missing(Duration::from_secs(60), || {
            tries += 1;
            if cfg!(windows) {
                File::open(dir.path().join("none").join("HEAD"))
            } else {
                Err(io::ErrorKind::PermissionDenied.into())
            }
        });
        assert!(r.is_err());
        assert_eq!(tries, 1);
    }

    // Go's TestReplaceFileAbort.
    #[test]
    fn abort_keeps_old_content() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("file1");
        std::fs::write(&p, "data1").unwrap();
        let err = replace_file(&p, 0o666, |w| {
            w.write_all(b"data2").unwrap();
            Err(Error::other("fake error"))
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "fake error");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "data1");
        // The temporary file is gone.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn replaces_with_perm() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("creds.json");
        std::fs::write(&p, "old").unwrap();
        replace_file(&p, 0o600, |w| {
            w.write_all(b"new").map_err(|e| Error::other(e.to_string()))
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // A dropped replacer leaves the file and no temporary file.
        let mut r = FileReplacer::new(&p, 0o600).unwrap();
        r.write_all(b"newer").unwrap();
        drop(r);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// The target is cleaned as Go's `filepath.Abs` cleans it, so a `..`
    /// after a missing directory is fine.
    #[test]
    fn cleans_path() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("nodir/../f");
        replace_file(&p, 0o644, |w| {
            w.write_all(b"x").map_err(|e| Error::other(e.to_string()))
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join("f")).unwrap(), "x");
    }

    /// Errors are Go's, with the OS error's text (not Rust's).
    #[test]
    // Unix's error texts (Go's on Windows are the system's).
    #[cfg(unix)]
    fn errors_as_go() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("nodir/x");
        let err = replace_file(&p, 0o644, |_| Ok(())).unwrap_err().to_string();
        let prefix = format!("open {}/nodir/.tmp-x", dir.path().display());
        assert!(err.starts_with(&prefix), "{err}");
        assert!(err.ends_with(": no such file or directory"), "{err}");
    }
}

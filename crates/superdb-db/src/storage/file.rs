//! The local file system engine (Go's `storage.FileSystem`).

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use superdb_sio::goerr;

use super::replace::FileReplacer;
use super::{Engine, Info, Reader, Uri, Writer};
use crate::error::{Error, ErrorKind, Result};

/// The mode Go's file engine creates files with (less the umask).
const FILE_MODE: u32 = 0o666;

/// The mode Go's file engine creates directories with (less the umask).
const DIR_MODE: u32 = 0o755;

/// How long [`FileSystem::get_replaced`] waits on Windows for a missing
/// file: about ten times the longest it was seen missing on CI's runners
/// while it was replaced.
const REPLACE_WAIT: Duration = Duration::from_secs(1);

/// The engine for local files: a URI's file path is the file.
///
/// Errors are Go's: a missing file is "file does not exist" (Go's
/// `fileErr` turns every not-exist error into the bare `fs.ErrNotExist`),
/// and any other failure is Go's `*fs.PathError` message, e.g., "open
/// /x: permission denied".
///
/// Go caches the directories it has made, to skip `MkdirAll` on later
/// puts; this engine doesn't, since a directory removed meanwhile (a
/// dropped table) would make a cached entry wrong, and checking costs
/// one `stat`.
#[derive(Debug, Default)]
pub struct FileSystem;

impl FileSystem {
    /// Returns the file engine (Go's `NewFileSystem`).
    pub fn new() -> FileSystem {
        FileSystem
    }
}

/// The local path of `uri`, which a router sends here only if it is a
/// file URI.
fn path_of(uri: &Uri) -> Result<&Path> {
    match uri {
        Uri::File(p) => Ok(p),
        _ => Err(Error::other(format!("not a file URI: {uri}"))),
    }
}

/// Opens the existing file at `path` with `opts`, waiting out a moment
/// when Windows refuses it while a put renames a new file over it (see
/// [`super::replace::retry_refused`]).
fn open_existing(opts: &OpenOptions, path: &Path) -> io::Result<File> {
    super::replace::retry_refused(|| opts.open(path))
}

/// Opens the existing file at `path` for reading (see [`open_existing`]).
fn open_read(path: &Path) -> io::Result<File> {
    open_existing(OpenOptions::new().read(true), path)
}

/// Locks `file` exclusively, waiting for another holder (`flock`).
#[cfg(unix)]
fn lock(file: &File) -> io::Result<()> {
    file.lock()
}

/// Locks `file` exclusively, waiting for another holder.  Windows' locks
/// are mandatory: `File::lock` locks every byte, which fails other
/// handles' reads (ERROR_LOCK_VIOLATION) until it's released.  So, as
/// SQLite does, this locks one byte far past the end, which no read
/// reaches.  Closing the handle releases it.
#[cfg(windows)]
fn lock(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LockFileEx};
    use windows_sys::Win32::System::IO::OVERLAPPED;
    // SAFETY: an all-zero OVERLAPPED is valid; its offset is set below.
    let mut at: OVERLAPPED = unsafe { std::mem::zeroed() };
    at.Anonymous.Anonymous.Offset = 0xffff_fffe;
    at.Anonymous.Anonymous.OffsetHigh = 0x7fff_ffff;
    // SAFETY: the handle is the open file's, and `at` outlives the call,
    // which (without LOCKFILE_FAIL_IMMEDIATELY, on a handle not opened for
    // overlapped I/O) returns once the lock is held.
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK,
            0,
            1,
            0,
            &mut at,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whether the file at `path` is still `file` (a waiter's lock may be of
/// a file another caller has since renamed a new one over).
#[cfg(unix)]
fn still_at(file: &File, path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let (a, b) = (file.metadata()?, std::fs::metadata(path)?);
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

/// Whether the file at `path` is still `file`, by volume serial number
/// and file index (stable Rust's metadata has no file ID on Windows).
#[cfg(windows)]
fn still_at(file: &File, path: &Path) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let id = |f: &File| -> io::Result<(u32, u32, u32)> {
        // SAFETY: an all-zero BY_HANDLE_FILE_INFORMATION is valid, and the
        // call fills it from the open file's handle.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ))
    };
    Ok(id(file)? == id(&open_read(path)?)?)
}

/// Go's `fileErr` over the path error of `op` on `path`.
fn file_error(op: &str, path: &Path, e: &io::Error) -> Error {
    if e.kind() == io::ErrorKind::NotFound {
        return Error::not_exist();
    }
    Error::other(goerr::path_error(op, path, e))
}

/// Makes the directory of `path` if it isn't there (Go's `checkPath`).
fn check_path(path: &Path) -> Result<()> {
    let dir = goerr::dir(path);
    if dir.as_os_str() == "." {
        return Ok(());
    }
    goerr::mkdir_all(&dir, DIR_MODE).map_err(|(e, msg)| {
        if e.kind() == io::ErrorKind::NotFound {
            Error::not_exist()
        } else {
            Error::other(msg)
        }
    })
}

impl Engine for FileSystem {
    /// Atomic with respect to other callers, in any local process: it
    /// takes an exclusive lock (`flock`) on the file, checks that the
    /// locked file is still the one at the path (a caller that waited
    /// while another replaced it locked the old one, and starts over),
    /// compares the content's version and then puts (a temporary file
    /// renamed over it, so a crash leaves the old or the new content).
    /// The lock goes with the old file.  Go's writes don't take it.
    fn replace_if(&self, uri: &Uri, data: &[u8], version: &super::Version) -> Result<()> {
        let path = path_of(uri)?;
        loop {
            // Writable, though it's only read: on Linux NFS, flock is an
            // fcntl lock, which takes a descriptor open for writing.
            let mut file = match open_existing(OpenOptions::new().read(true).write(true), path) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(super::changed(uri)),
                Err(e) => return Err(file_error("open", path, &e)),
            };
            lock(&file).map_err(|e| file_error("flock", path, &e))?;
            match still_at(&file, path) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return Err(super::changed(uri));
                }
                Err(e) => return Err(file_error("stat", path, &e)),
            }
            let mut b = Vec::new();
            file.read_to_end(&mut b)
                .map_err(|e| file_error("read", path, &e))?;
            if super::Version::of(&b) != *version {
                return Err(super::changed(uri));
            }
            return super::put(self, uri, data);
        }
    }

    fn get(&self, uri: &Uri) -> Result<Box<dyn Reader>> {
        let path = path_of(uri)?;
        let file = open_read(path).map_err(|e| file_error("open", path, &e))?;
        Ok(Box::new(FileReader {
            file,
            path: path.to_path_buf(),
        }))
    }

    fn get_replaced(&self, uri: &Uri) -> Result<Vec<u8>> {
        let path = path_of(uri)?;
        let open = || open_read(path);
        let file = if cfg!(windows) {
            super::replace::retry_missing(REPLACE_WAIT, open)
        } else {
            open()
        }
        .map_err(|e| file_error("open", path, &e))?;
        let mut r = FileReader {
            file,
            path: path.to_path_buf(),
        };
        let mut b = Vec::new();
        r.read_to_end(&mut b).map_err(super::io_error)?;
        Ok(b)
    }

    /// Unlike Go's, which truncates the file and writes it in place, this
    /// writes a regular file atomically: a temporary file renamed over it
    /// on close, so a failed or interrupted put leaves the old content
    /// (see port/DIVERGENCES.md).  Where a rename can't stand in for
    /// Go's write, it writes in place as Go does: a target that exists and
    /// isn't a regular file (a symbolic link, which is written through,
    /// or a device or FIFO), a file with several hard links (whose shared
    /// content Go writes), a writable file in a directory where no
    /// temporary file can be made, and a file whose owner or group a new
    /// file can't be given (another user's file), or whose rename is
    /// refused (as in a sticky directory).  A replaced file keeps the old
    /// one's permission bits, owner and group, as Go's write keeps them.
    fn put(&self, uri: &Uri) -> Result<Box<dyn Writer>> {
        let path = path_of(uri)?;
        if path.as_os_str().is_empty() {
            // Go's open of "" fails with ENOENT.
            return Err(Error::not_exist());
        }
        check_path(path)?;
        match std::fs::symlink_metadata(path) {
            Ok(m) if m.is_file() && !hard_linked(&m) => {
                // Go's open fails on a file it can't write, so check that
                // before replacing it.
                let file = open_for_put(path, false)?;
                let in_place = |file: File| -> Result<Box<dyn Writer>> {
                    file.set_len(0)
                        .map_err(|e| file_error("truncate", path, &e))?;
                    Ok(Box::new(FileWriter::in_place(file, path)))
                };
                match FileReplacer::create(path, FILE_MODE) {
                    // The new file keeps the old one's mode, owner and
                    // group, as Go's write in place does, or else the
                    // write is in place.
                    Ok(mut r) if r.keep_owner_and_mode(&m) => {
                        r.copy_if_rename_denied();
                        Ok(Box::new(FileWriter::Replace(r)))
                    }
                    Ok(_) => in_place(file),
                    Err(e) if e.kind() == io::ErrorKind::PermissionDenied => in_place(file),
                    Err(e) => Err(file_error("open", path, &e)),
                }
            }
            Ok(_) => Ok(Box::new(FileWriter::in_place(
                open_for_put(path, true)?,
                path,
            ))),
            Err(_) => match FileReplacer::create(path, FILE_MODE) {
                Ok(r) => Ok(Box::new(FileWriter::Replace(r))),
                Err(e) => Err(file_error("open", path, &e)),
            },
        }
    }

    fn put_if_not_exists(&self, uri: &Uri, data: &[u8]) -> Result<()> {
        let path = path_of(uri)?;
        check_path(path)?;
        put_exclusive(path, data, rename_noreplace, |from, to| {
            std::fs::hard_link(from, to)
        })
    }

    fn delete(&self, uri: &Uri) -> Result<()> {
        let path = path_of(uri)?;
        remove(path).map_err(|e| file_error("remove", path, &e))
    }

    fn delete_by_prefix(&self, uri: &Uri) -> Result<()> {
        remove_all(path_of(uri)?)
    }

    fn exists(&self, uri: &Uri) -> Result<bool> {
        let path = path_of(uri)?;
        match std::fs::metadata(path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(file_error("stat", path, &e)),
        }
    }

    fn size(&self, uri: &Uri) -> Result<u64> {
        let path = path_of(uri)?;
        let m = std::fs::metadata(path).map_err(|e| file_error("stat", path, &e))?;
        Ok(m.len())
    }

    fn list(&self, uri: &Uri) -> Result<Vec<Info>> {
        let path = path_of(uri)?;
        let entries = std::fs::read_dir(path).map_err(|e| file_error("open", path, &e))?;
        let mut infos = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| file_error("readdirent", path, &e))?;
            // Like Go's DirEntry.Info, this doesn't follow symbolic links.
            // An entry removed since it was read is skipped (Go fails).
            let m = match entry.metadata() {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(Error::other(goerr::path_error("lstat", entry.path(), &e))),
            };
            infos.push((entry.file_name(), m.len()));
        }
        // Go's os.ReadDir sorts by name, byte by byte.
        infos.sort_by(|a, b| a.0.as_encoded_bytes().cmp(b.0.as_encoded_bytes()));
        Ok(infos
            .into_iter()
            .map(|(name, size)| Info {
                name: name.to_string_lossy().into_owned(),
                size,
            })
            .collect())
    }
}

/// Go's `os.Remove`: unlinks a file or removes an empty directory, and
/// when both fail, returns the error that applies (rmdir's unless it says
/// the path isn't a directory).
fn remove(path: &Path) -> io::Result<()> {
    let e = match std::fs::remove_file(path) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    match std::fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(e1) if e1.kind() != io::ErrorKind::NotADirectory => Err(e1),
        Err(_) => Err(e),
    }
}

/// Go's `os.RemoveAll`: removes the file or directory tree at `path`,
/// succeeding if there is nothing there.  Its steps and errors are those
/// of Go's Unix version (removeall_at.go), with paths in place of
/// directory descriptors; an error names the entry that failed, e.g.,
/// "unlinkat /lake/dir/file: permission denied".
fn remove_all(path: &Path) -> Result<()> {
    let s = path.as_os_str().as_encoded_bytes();
    if s.is_empty() {
        // Go fails silently on the empty path.
        return Ok(());
    }
    // Go refuses a path whose last element is "." (e.g., "a/.").
    if s == b"." || s.ends_with(b"/.") || (cfg!(windows) && s.ends_with(b"\\.")) {
        return Err(Error::other(goerr::path_error(
            "RemoveAll",
            path,
            &goerr::errno(libc::EINVAL),
        )));
    }
    match remove(path) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => {}
    }
    remove_tree(path)
}

/// The rest of [`remove_all`] on Windows, where Go's os.RemoveAll works
/// by path (removeall_noat.go) and a directory can't be opened as a file
/// without backup semantics.
#[cfg(windows)]
fn remove_tree(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::other(goerr::path_error("remove", path, &e))),
    }
}

/// The rest of [`remove_all`] on Unix: Go's removeall_at.go.
#[cfg(unix)]
fn remove_tree(path: &Path) -> Result<()> {
    let (parent, base) = split_path(path);
    match File::open(&parent) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::other(goerr::path_error("open", &parent, &e))),
        Ok(_) => {}
    }
    remove_all_from(&parent, &base).map_err(|e| {
        let mut p = parent.into_os_string();
        p.push("/");
        p.push(&e.path);
        Error::other(goerr::path_error(e.op, p, &e.err))
    })
}

#[cfg(unix)]
/// A failure in [`remove_all_from`]: Go's `*PathError`, whose path is
/// relative to the directory the removal started in.
struct RemoveError {
    op: &'static str,
    path: std::ffi::OsString,
    err: io::Error,
}

#[cfg(unix)]
impl RemoveError {
    fn new(op: &'static str, path: &std::ffi::OsStr, err: io::Error) -> RemoveError {
        RemoveError {
            op,
            path: path.to_owned(),
            err,
        }
    }
}

#[cfg(unix)]
/// Go's `removeAllFrom`: removes the entry `base` of the directory `dir`,
/// and if it is a directory, everything in it first.
fn remove_all_from(dir: &Path, base: &std::ffi::OsStr) -> std::result::Result<(), RemoveError> {
    let path = dir.join(base);
    let u_err = match std::fs::remove_file(&path) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => e,
    };
    // EISDIR means a directory; EPERM or EACCES may be one too (macOS
    // unlink fails on a directory with EPERM).
    if !matches!(
        u_err.raw_os_error(),
        Some(libc::EISDIR) | Some(libc::EPERM) | Some(libc::EACCES)
    ) {
        return Err(RemoveError::new("unlinkat", base, u_err));
    }
    let mut recurse_err = None;
    // Go opens the directory without following a symbolic link, and a
    // link's error is unlink's.
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Ok(m) if m.is_symlink() => {
            recurse_err = Some(RemoveError::new("openfdat", base, u_err));
        }
        Ok(m) if !m.is_dir() => return Err(RemoveError::new("unlinkat", base, u_err)),
        _ => match std::fs::read_dir(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => {
                return Err(RemoveError::new("unlinkat", base, u_err));
            }
            Err(e) => recurse_err = Some(RemoveError::new("openfdat", base, e)),
            Ok(entries) => {
                for entry in entries {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                        Err(e) => return Err(RemoveError::new("readdirnames", base, e)),
                    };
                    if let Err(mut e) = remove_all_from(&path, &entry.file_name()) {
                        let mut p = base.to_owned();
                        p.push("/");
                        p.push(&e.path);
                        e.path = p;
                        recurse_err.get_or_insert(e);
                    }
                }
            }
        },
    }
    match std::fs::remove_dir(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(recurse_err.unwrap_or_else(|| RemoveError::new("unlinkat", base, e))),
    }
}

#[cfg(unix)]
/// Go's `splitPath` (in os): the parent directory and last element of
/// `path`, ignoring trailing slashes, with "." as the parent of a bare
/// name.
fn split_path(path: &Path) -> (PathBuf, std::ffi::OsString) {
    let mut p = path.as_os_str().as_encoded_bytes();
    while p.len() > 1 && p[0] == b'/' && p[1] == b'/' {
        p = &p[1..];
    }
    while p.len() > 1 && p[p.len() - 1] == b'/' {
        p = &p[..p.len() - 1];
    }
    let (dir, base) = match p.iter().rposition(|&c| c == b'/') {
        Some(0) => (&p[..1], &p[1..]),
        Some(i) => (&p[..i], &p[i + 1..]),
        None => (&b"."[..], p),
    };
    (PathBuf::from(os_str(dir)), os_str(base))
}

/// The OS string of bytes from `as_encoded_bytes` split at ASCII
/// characters.
#[cfg(unix)]
fn os_str(b: &[u8]) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(b).to_owned()
}

/// A local file open for reading, whose errors are Go's for its path.
struct FileReader {
    file: File,
    path: PathBuf,
}

impl FileReader {
    fn read_error(&self, e: io::Error) -> io::Error {
        io::Error::new(e.kind(), goerr::path_error("read", &self.path, &e))
    }
}

impl Read for FileReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf).map_err(|e| self.read_error(e))
    }
}

impl Reader for FileReader {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        #[cfg(unix)]
        let r = std::os::unix::fs::FileExt::read_at(&self.file, buf, offset);
        #[cfg(windows)]
        let r = std::os::windows::fs::FileExt::seek_read(&self.file, buf, offset);
        r.map_err(|e| self.read_error(e))
    }

    fn size(&self) -> Result<u64> {
        let m = self
            .file
            .metadata()
            .map_err(|e| file_error("stat", &self.path, &e))?;
        Ok(m.len())
    }
}

/// The file engine's writer: a [`FileReplacer`] whose file gets Go's file
/// engine's mode.
/// Whether a file has more than one hard link.
#[cfg(unix)]
fn hard_linked(m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    m.nlink() > 1
}

#[cfg(not(unix))]
fn hard_linked(_: &std::fs::Metadata) -> bool {
    false
}

/// Opens `path` for writing, with Go's `put` flags (O_RDWR|O_CREATE, and
/// O_TRUNC if `truncate`) and file mode.
fn open_for_put(path: &Path, truncate: bool) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(truncate);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(FILE_MODE);
    }
    opts.open(path).map_err(|e| file_error("open", path, &e))
}

/// The file engine's writer: an atomic replacement of a regular file, or
/// a write in place (see [`FileSystem::put`]).
enum FileWriter {
    Replace(FileReplacer),
    InPlace { file: File, path: PathBuf },
}

impl FileWriter {
    fn in_place(file: File, path: &Path) -> FileWriter {
        FileWriter::InPlace {
            file,
            path: path.to_path_buf(),
        }
    }
}

impl Write for FileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            FileWriter::Replace(r) => r.write(buf),
            FileWriter::InPlace { file, path } => file
                .write(buf)
                .map_err(|e| io::Error::new(e.kind(), goerr::path_error("write", &*path, &e))),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            FileWriter::Replace(r) => r.flush(),
            FileWriter::InPlace { file, .. } => file.flush(),
        }
    }
}

impl Writer for FileWriter {
    fn close(self: Box<Self>) -> Result<()> {
        match *self {
            FileWriter::Replace(r) => r.close(),
            // Dropping the file closes it.
            FileWriter::InPlace { .. } => Ok(()),
        }
    }
}

/// Writes `data` as the file `path` if it doesn't exist.
///
/// It's written whole to a temporary file in the same directory and then
/// moved into place by `rename`, a rename that fails if the name is taken
/// (or, where the file system has no such rename, linked into place by
/// `link`, which fails likewise), so one caller wins, and no reader sees a
/// partial file: Go's `O_EXCL` open and write shows one, which a journal
/// reader probing past `HEAD` would take for a commit
/// (port/DIVERGENCES.md).  On a file system with neither (exFAT, FAT,
/// some network file systems) it falls back to Go's way, whose partial
/// files the journal's probe skips.
fn put_exclusive(
    path: &Path,
    data: &[u8],
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
    link: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> Result<()> {
    let (mut file, tmp) =
        super::replace::create_temp(&super::replace::temp_prefix(path), FILE_MODE)
            .map_err(|(e, p)| file_error("open", &p, &e))?;
    let written = file
        .write_all(data)
        .map_err(|e| Error::other(goerr::path_error("write", path, &e)));
    drop(file);
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let placed = match rename(&tmp, path) {
        Ok(()) => return Ok(()),
        Err(e) if unsupported(&e) => {
            let linked = link(&tmp, path);
            let _ = std::fs::remove_file(&tmp);
            linked
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    };
    match placed {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(Error::new(
            ErrorKind::Exists,
            goerr::path_error("open", path, &e),
        )),
        Err(e) if unsupported(&e) => put_exclusive_in_place(path, data),
        Err(e) => Err(file_error("open", path, &e)),
    }
}

/// The system's error codes with which a rename or link says the file
/// system (or system) doesn't have it.  ENOTSUP and EOPNOTSUPP are one
/// value on Linux, two on macOS; a file system without hard links can
/// also say EPERM.
#[cfg(unix)]
const UNSUPPORTED: &[i32] = &[
    libc::ENOTSUP,
    libc::EOPNOTSUPP,
    libc::EINVAL,
    libc::EPERM,
    libc::EXDEV,
    libc::ENOSYS,
];

/// The Win32 error codes with which CreateHardLinkW says the file system
/// can't link the file: ERROR_INVALID_FUNCTION (FAT and exFAT, which have
/// no hard links), ERROR_NOT_SAME_DEVICE (a link to another volume) and
/// ERROR_NOT_SUPPORTED (e.g., some SMB shares).
#[cfg(windows)]
const UNSUPPORTED: &[i32] = &[
    ERROR_INVALID_FUNCTION,
    ERROR_NOT_SAME_DEVICE,
    ERROR_NOT_SUPPORTED,
];
#[cfg(windows)]
const ERROR_INVALID_FUNCTION: i32 = 1;
#[cfg(windows)]
const ERROR_NOT_SAME_DEVICE: i32 = 17;
#[cfg(windows)]
const ERROR_NOT_SUPPORTED: i32 = 50;

#[cfg(not(any(unix, windows)))]
const UNSUPPORTED: &[i32] = &[];

/// Whether a rename or link failed because the file system (or system)
/// doesn't have it.
fn unsupported(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::Unsupported
        || e.raw_os_error().is_some_and(|n| UNSUPPORTED.contains(&n))
}

/// Renames `from` to `to`, failing with EEXIST if `to` exists.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let cstr =
        |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(|_| goerr::errno(libc::EINVAL));
    let (from, to) = (cstr(from)?, cstr(to)?);
    // The system call rather than libc's renameat2, which musl (the static
    // release builds' C library) gained only in 1.2.6.
    // SAFETY: both are NUL-terminated paths that outlive the call.
    #[cfg(target_os = "linux")]
    let r = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    let r = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn rename_noreplace(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "rename without replacing",
    ))
}

/// Go's `PutIfNotExists`: an `O_EXCL` open, which fails if the file
/// exists, then the write.
fn put_exclusive_in_place(path: &Path, data: &[u8]) -> Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(FILE_MODE);
    }
    let mut file = opts.open(path).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            Error::new(ErrorKind::Exists, goerr::path_error("open", path, &e))
        } else {
            file_error("open", path, &e)
        }
    })?;
    if let Err(e) = file.write_all(data) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(Error::other(goerr::path_error("write", path, &e)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{get, put};

    fn uri(p: &Path) -> Uri {
        Uri::parse(p.to_str().unwrap()).unwrap()
    }

    #[test]
    fn put_get_creates_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileSystem::new();
        let u = uri(&tmp.path().join("a/b/c.bsup"));
        put(&fs, &u, b"hello").unwrap();
        assert_eq!(get(&fs, &u).unwrap(), b"hello");
        assert_eq!(fs.size(&u).unwrap(), 5);
        assert!(fs.exists(&u).unwrap());
        let r = fs.get(&u).unwrap();
        assert_eq!(r.size().unwrap(), 5);
        let mut buf = [0; 3];
        assert_eq!(r.read_at(&mut buf, 2).unwrap(), 3);
        assert_eq!(&buf, b"llo");
        // A put replaces.
        put(&fs, &u, b"bye").unwrap();
        assert_eq!(get(&fs, &u).unwrap(), b"bye");
    }

    /// Readers of a file that puts rename new versions over always read a
    /// whole version with get_replaced.  On Windows an open can be refused
    /// or find no file for a moment while the old file is replaced (as a
    /// reader of a journal's TAIL was during move_tail), and the rename can
    /// be refused while a reader has the old file open, which
    /// retry_missing and retry_refused wait out.
    #[test]
    fn reads_during_replaces() {
        use std::sync::atomic::{AtomicBool, Ordering};
        const PUTS: usize = 2000;
        let tmp = tempfile::tempdir().unwrap();
        let fs = std::sync::Arc::new(FileSystem::new());
        let u = uri(&tmp.path().join("TAIL"));
        let version = |i: usize| format!("version {i:08}").into_bytes();
        put(&*fs, &u, &version(0)).unwrap();
        let done = std::sync::Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (fs, u, done) = (fs.clone(), u.clone(), done.clone());
                std::thread::spawn(move || {
                    let mut reads = 0;
                    while !done.load(Ordering::SeqCst) {
                        let b = fs.get_replaced(&u).unwrap_or_else(|e| panic!("{e}"));
                        assert!(
                            b.len() == version(0).len() && b.starts_with(b"version "),
                            "{:?}",
                            String::from_utf8_lossy(&b)
                        );
                        reads += 1;
                    }
                    reads
                })
            })
            .collect();
        for i in 1..=PUTS {
            put(&*fs, &u, &version(i)).unwrap();
        }
        done.store(true, Ordering::SeqCst);
        for r in readers {
            r.join().unwrap();
        }
        assert_eq!(get(&*fs, &u).unwrap(), version(PUTS));
    }

    /// Files and directories get Go's modes, 0666 and 0755, less the
    /// umask.
    #[cfg(unix)]
    #[test]
    fn modes_as_go() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileSystem::new();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let reference = tmp.path().join("reference");
        File::create(&reference).unwrap();
        let p = tmp.path().join("d/x");
        put(&fs, &uri(&p), b"x").unwrap();
        assert_eq!(mode(&p), mode(&reference));
        let q = tmp.path().join("e/y");
        fs.put_if_not_exists(&uri(&q), b"y").unwrap();
        assert_eq!(mode(&q), mode(&reference));
        // The umask's read and write bits, from the file's mode.
        let umask = 0o666 & !mode(&reference);
        assert_eq!(mode(&tmp.path().join("d")), 0o755 & !umask);
    }

    /// A writer dropped without close leaves the old object and no
    /// temporary file.
    #[test]
    fn dropped_writer_aborts() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileSystem::new();
        let u = uri(&tmp.path().join("HEAD"));
        put(&fs, &u, b"1").unwrap();
        let mut w = fs.put(&u).unwrap();
        w.write_all(b"2").unwrap();
        drop(w);
        assert_eq!(get(&fs, &u).unwrap(), b"1");
        let mut w = fs.put(&u).unwrap();
        w.write_all(b"3").unwrap();
        w.abort();
        assert_eq!(get(&fs, &u).unwrap(), b"1");
        let names: Vec<_> = fs
            .list(&uri(tmp.path()))
            .unwrap()
            .into_iter()
            .map(|i| i.name)
            .collect();
        assert_eq!(names, ["HEAD"]);
        // Nothing appears for a new object either.
        let v = uri(&tmp.path().join("new"));
        drop(fs.put(&v).unwrap());
        assert!(!fs.exists(&v).unwrap());
    }

    #[test]
    fn put_if_not_exists_once() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileSystem::new();
        let p = tmp.path().join("j/1.bsup");
        let u = uri(&p);
        fs.put_if_not_exists(&u, b"first").unwrap();
        let e = fs.put_if_not_exists(&u, b"second").unwrap_err();
        assert!(e.is_exists());
        // Unix's error text (Go's on Windows is the system's).
        #[cfg(unix)]
        assert_eq!(e.to_string(), format!("open {}: file exists", p.display()));
        assert_eq!(get(&fs, &u).unwrap(), b"first");
    }

    /// A file a put-if-not-exists makes appears whole: a reader that sees
    /// it exist reads all of it (a journal reader probing past HEAD takes
    /// an entry it sees for a commit), and no temporary file is left.
    #[test]
    fn put_if_not_exists_appears_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let data: Vec<u8> = (0..4 << 20).map(|i| i as u8).collect();
        let len = data.len();
        let writer = {
            let dir = dir.clone();
            std::thread::spawn(move || {
                let fs = FileSystem::new();
                for n in 0..20 {
                    fs.put_if_not_exists(&uri(&dir.join(format!("{n}.bsup"))), &data)
                        .unwrap();
                }
            })
        };
        let fs = FileSystem::new();
        let mut partial = Vec::new();
        for n in 0..20 {
            let u = uri(&dir.join(format!("{n}.bsup")));
            while !fs.exists(&u).unwrap() {
                std::hint::spin_loop();
            }
            let got = get(&fs, &u).unwrap().len();
            if got != len {
                partial.push((n, got));
            }
        }
        writer.join().unwrap();
        assert!(partial.is_empty(), "partial reads: {partial:?}");
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names.len(), 20, "{names:?}");
    }

    /// Where the exclusive rename isn't there, a put-if-not-exists links
    /// the file into place; where neither is (a file system without hard
    /// links), it falls back to Go's `O_EXCL` write.  Each fails if the
    /// file exists, and other errors are errors.
    #[test]
    fn put_if_not_exists_fallbacks() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("1.bsup");
        let p = path.as_path();
        let refuse = |code| move |_: &Path, _: &Path| Err(io::Error::from_raw_os_error(code));
        let no_rename = |_: &Path, _: &Path| Err(io::Error::from(io::ErrorKind::Unsupported));
        let link = |from: &Path, to: &Path| std::fs::hard_link(from, to);
        type Put<'a> = Box<dyn Fn(&[u8]) -> Result<()> + 'a>;
        let mut cases: Vec<(&str, Put)> = vec![
            (
                "rename",
                Box::new(|d: &[u8]| super::put_exclusive(p, d, super::rename_noreplace, link)),
            ),
            (
                "link",
                Box::new(|d: &[u8]| {
                    super::put_exclusive(p, d, refuse(super::UNSUPPORTED[0]), link)
                }),
            ),
        ];
        for &code in super::UNSUPPORTED {
            cases.push((
                "in place",
                Box::new(move |d: &[u8]| super::put_exclusive(p, d, no_rename, refuse(code))),
            ));
        }
        for (what, put) in &cases {
            let _ = std::fs::remove_file(p);
            put(b"first").unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(std::fs::read(p).unwrap(), b"first", "{what}");
            let e = put(b"second").unwrap_err();
            assert!(e.is_exists(), "{what}: {e}");
            assert_eq!(std::fs::read(p).unwrap(), b"first", "{what}");
        }
        let _ = std::fs::remove_file(p);
        let e = super::put_exclusive(p, b"x", refuse(libc::EIO), link).unwrap_err();
        assert!(!e.is_exists(), "{e}");
        assert!(!p.exists());
        let names: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().collect();
        assert!(names.is_empty(), "{names:?}");
    }

    /// Of many writers racing for one entry, exactly one wins, and the
    /// entry holds its data.
    #[test]
    fn put_if_not_exists_races() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = std::sync::Arc::new(FileSystem::new());
        for n in 0..20 {
            let u = uri(&tmp.path().join(format!("journal/{n}.bsup")));
            let handles: Vec<_> = (0..8)
                .map(|i| {
                    let (fs, u) = (fs.clone(), u.clone());
                    std::thread::spawn(move || {
                        fs.put_if_not_exists(&u, format!("writer {i}").as_bytes())
                            .map(|_| i)
                    })
                })
                .collect();
            let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            let winners: Vec<_> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
            assert_eq!(winners.len(), 1, "{results:?}");
            for r in &results {
                if let Err(e) = r {
                    assert!(e.is_exists(), "{e}");
                }
            }
            assert_eq!(
                get(&*fs, &u).unwrap(),
                format!("writer {}", winners[0]).as_bytes()
            );
        }
    }

    #[test]
    // Unix's error texts (Go's on Windows are the system's).
    #[cfg(unix)]
    fn errors_as_go() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileSystem::new();
        let missing = uri(&tmp.path().join("missing"));
        for e in [
            fs.get(&missing).err().unwrap(),
            fs.delete(&missing).unwrap_err(),
            fs.size(&missing).unwrap_err(),
            fs.list(&missing).unwrap_err(),
        ] {
            assert!(e.is_not_exist());
            assert_eq!(e.to_string(), "file does not exist");
        }
        assert!(!fs.exists(&missing).unwrap());
        // A directory opens, but reading it fails.
        let d = tmp.path().join("dir");
        std::fs::create_dir(&d).unwrap();
        let err = get(&fs, &uri(&d)).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("read {}: is a directory", d.display())
        );
        let err = fs.put(&uri(&d)).err().unwrap();
        assert_eq!(
            err.to_string(),
            format!("open {}: is a directory", d.display())
        );
        // A file in the way of a directory.
        let f = tmp.path().join("file");
        std::fs::write(&f, "x").unwrap();
        let err = fs
            .put_if_not_exists(&uri(&f.join("lake/x")), b"")
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("mkdir {}: not a directory", f.display())
        );
    }

    #[test]
    fn deletes_as_go() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileSystem::new();
        let d = tmp.path().join("t");
        put(&fs, &uri(&d.join("data/1.bsup")), b"1").unwrap();
        put(&fs, &uri(&d.join("data/2.bsup")), b"2").unwrap();
        // Go's os.Remove fails on a directory that isn't empty...
        let err = fs.delete(&uri(&d.join("data"))).unwrap_err();
        // (Unix's error text: Go's on Windows is the system's.)
        #[cfg(unix)]
        assert_eq!(
            err.to_string(),
            format!("remove {}: directory not empty", d.join("data").display())
        );
        #[cfg(not(unix))]
        let _ = err;
        fs.delete(&uri(&d.join("data/1.bsup"))).unwrap();
        fs.delete(&uri(&d.join("data/2.bsup"))).unwrap();
        // ...and removes an empty one.
        fs.delete(&uri(&d.join("data"))).unwrap();
        put(&fs, &uri(&d.join("x/y/z")), b"z").unwrap();
        fs.delete_by_prefix(&uri(&d)).unwrap();
        assert!(!d.exists());
        // A missing prefix is fine, and a file is removed.
        fs.delete_by_prefix(&uri(&d)).unwrap();
        let f = tmp.path().join("f");
        put(&fs, &uri(&f), b"").unwrap();
        fs.delete_by_prefix(&uri(&f)).unwrap();
        assert!(!f.exists());
    }

    /// Entries come sorted by name, byte by byte, as Go's `os.ReadDir`
    /// sorts them, with their sizes; directories are included.
    #[test]
    fn lists_sorted() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileSystem::new();
        for name in ["b", "a", "Z", "10.bsup", "9.bsup", "_x", "é", "HEAD"] {
            put(&fs, &uri(&tmp.path().join(name)), name.as_bytes()).unwrap();
        }
        std::fs::create_dir(tmp.path().join("commits")).unwrap();
        let infos = fs.list(&uri(tmp.path())).unwrap();
        let names: Vec<_> = infos.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "10.bsup", "9.bsup", "HEAD", "Z", "_x", "a", "b", "commits", "é"
            ]
        );
        assert_eq!(infos[0].size, 7);
    }

    /// Where a rename can't stand in for Go's write in place, put writes
    /// in place as Go does: through a symbolic link, to a device, and to
    /// a writable file in a read-only directory.  A read-only file fails
    /// as Go's open does.
    #[cfg(unix)]
    #[test]
    fn puts_in_place_as_go() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileSystem::new();
        let t = tmp.path();
        let f = t.join("f");
        std::fs::write(&f, "old").unwrap();
        let link = t.join("link");
        std::os::unix::fs::symlink(&f, &link).unwrap();
        put(&fs, &uri(&link), b"new").unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "new");

        put(&fs, &uri(Path::new("/dev/null")), b"new").unwrap();

        let hard = t.join("hard");
        std::fs::hard_link(&f, &hard).unwrap();
        put(&fs, &uri(&hard), b"newer").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "newer");

        let ro = t.join("ro");
        std::fs::write(&ro, "old").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o444)).unwrap();
        let err = put(&fs, &uri(&ro), b"new").unwrap_err().to_string();
        assert_eq!(err, format!("open {}: permission denied", ro.display()));
        assert_eq!(std::fs::read_to_string(&ro).unwrap(), "old");

        let rod = t.join("rod");
        std::fs::create_dir(&rod).unwrap();
        std::fs::write(rod.join("file"), "old content").unwrap();
        std::fs::set_permissions(&rod, std::fs::Permissions::from_mode(0o555)).unwrap();
        put(&fs, &uri(&rod.join("file")), b"new").unwrap();
        assert_eq!(std::fs::read_to_string(rod.join("file")).unwrap(), "new");
        let new = rod.join("new");
        let err = put(&fs, &uri(&new), b"new").unwrap_err().to_string();
        assert_eq!(err, format!("open {}: permission denied", new.display()));
        std::fs::set_permissions(&rod, std::fs::Permissions::from_mode(0o755)).unwrap();

        // An empty file path fails as Go's open of "" does.
        let empty = Uri::File(PathBuf::new());
        assert_eq!(
            put(&fs, &empty, b"x").unwrap_err().to_string(),
            "file does not exist"
        );
    }

    /// delete_by_prefix names the entry that couldn't be removed and the
    /// system call, as Go's `os.RemoveAll` does.
    #[cfg(unix)]
    #[test]
    fn delete_errors_as_go() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileSystem::new();
        let rod = tmp.path().join("rod");
        std::fs::create_dir(&rod).unwrap();
        std::fs::write(rod.join("file"), "x").unwrap();
        std::fs::set_permissions(&rod, std::fs::Permissions::from_mode(0o555)).unwrap();
        let noexec = tmp.path().join("noexec");
        std::fs::create_dir_all(noexec.join("x")).unwrap();
        std::fs::set_permissions(&noexec, std::fs::Permissions::from_mode(0o000)).unwrap();
        let err1 = fs.delete_by_prefix(&uri(&rod)).unwrap_err().to_string();
        let err2 = fs.delete_by_prefix(&uri(&noexec)).unwrap_err().to_string();
        std::fs::set_permissions(&rod, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&noexec, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            err1,
            format!("unlinkat {}/file: permission denied", rod.display())
        );
        assert_eq!(
            err2,
            format!("openfdat {}: permission denied", noexec.display())
        );
    }

    /// A replaced file ends with the mode Go's write in place (O_TRUNC)
    /// leaves, whatever the umask: the old permission bits, less any
    /// setuid or setgid bits the kernel clears on a write (its rules for
    /// that differ between systems, so a control file written as Go
    /// writes gives the mode wanted).
    #[cfg(unix)]
    #[test]
    fn put_keeps_mode() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileSystem::new();
        let modes = [0o600, 0o640, 0o664, 0o2640, 0o2650, 0o4755, 0o1644];
        // An empty put writes nothing, so only the truncate can clear bits.
        for (mode, data) in modes
            .iter()
            .flat_map(|&m| [(m, &b"new"[..]), (m, &b""[..])])
        {
            let f = tmp.path().join(format!("f{mode:o}-{}", data.len()));
            std::fs::write(&f, "old").unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(mode)).unwrap();
            let control = tmp.path().join(format!("c{mode:o}-{}", data.len()));
            std::fs::write(&control, "old").unwrap();
            std::fs::set_permissions(&control, std::fs::Permissions::from_mode(mode)).unwrap();
            let mut w = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&control)
                .unwrap();
            w.write_all(data).unwrap();
            drop(w);
            let want = std::fs::metadata(&control).unwrap().permissions().mode();
            put(&fs, &uri(&f), data).unwrap();
            assert_eq!(std::fs::read(&f).unwrap(), data);
            let got = std::fs::metadata(&f).unwrap().permissions().mode();
            assert_eq!(got, want, "{mode:o} {data:?}");
        }
    }
}

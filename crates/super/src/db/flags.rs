//! The flags of `super db` and its subcommands (Go's `cli/dbflags`,
//! `cli/commitflags` and `cli/tableflags`), and the local state the
//! `attach` and `use` commands keep (Go's `tableflags/state.go`).

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use superdb_client::Connection;
use superdb_client::auth0::Store;
use superdb_compiler::parser::SharedResolver;
use superdb_db::api::{self, is_remote};
use superdb_db::database::{CommitMessage, Database};
use superdb_db::dbid::Committish;
use superdb_db::{ErrorKind, Root};
use superdb_sio::uri::Uri;

use crate::goflag::FlagSet;

/// Go's `dbflags.ErrNoHEAD`.
pub const ERR_NO_HEAD: &str = "HEAD not specified: indicate with -use or run the \"use\" command";
/// Go's `dbflags.ErrLocalDB`.
pub const ERR_LOCAL_DB: &str = "cannot open connection on local database";
/// Go's `dbflags.ErrNotAttached`.
pub const ERR_NOT_ATTACHED: &str =
    "no database attached (run \"super db attach <location>\" or use -attach)";

/// The flags of `super db` itself (Go's `dbflags.Flags`).
#[derive(Default)]
pub struct DbFlags {
    pub quiet: Rc<Cell<bool>>,
    pub config_dir: Rc<RefCell<String>>,
    attach: Rc<RefCell<String>>,
}

impl DbFlags {
    pub fn set_flags(&mut self, fs: &mut FlagSet) {
        self.quiet = fs.bool_var("q", false, "quiet mode");
        let dir = home_dir()
            .map(|h| h.join(".super").to_string_lossy().into_owned())
            .unwrap_or_default();
        self.config_dir =
            fs.string_var("configdir", &dir, "configuration and credentials directory");
        let attach = self.attach.clone();
        fs.func(
            "attach",
            "database for this command only (default: the attached database)",
            move |s| {
                *attach.borrow_mut() = s.to_string();
                if s.is_empty() {
                    return Err("please provide path of database or URI of service".into());
                }
                Ok(())
            },
        );
    }

    pub fn quiet(&self) -> bool {
        self.quiet.get()
    }

    /// Go's `URI`: the location of the database given by `-attach` or,
    /// without it, by the attach state that `super db attach` wrote.
    pub fn uri(&self) -> Result<Uri, String> {
        let mut s = self.attach.borrow().clone();
        if s.is_empty() {
            s = read_attach()?;
        }
        if s.is_empty() {
            return Err(ERR_NOT_ATTACHED.into());
        }
        Uri::parse(s.trim_end_matches('/'))
    }

    /// Go's `AuthStore`: the credentials file in the config directory.
    pub fn auth_store(&self) -> Store {
        Store::new(PathBuf::from(self.config_dir.borrow().as_str()).join("credentials.json"))
    }

    /// Go's `Connection`: a connection to the attached service.
    pub fn connection(&self) -> Result<Connection, String> {
        let uri = self.uri()?.to_string();
        if !is_remote(&uri) {
            return Err(ERR_LOCAL_DB.into());
        }
        let conn = Connection::new(&uri);
        conn.set_auth_store(self.auth_store())
            .map_err(|e| e.to_string())?;
        Ok(conn)
    }

    /// Go's `Open`: the attached database, local or remote.
    pub fn open(&self) -> Result<Box<dyn Database>, String> {
        self.open_with_resolver(None)
    }

    /// Opens the attached database so that its queries may import packages
    /// located by `resolver`, if any.
    pub fn open_with_resolver(
        &self,
        resolver: Option<SharedResolver>,
    ) -> Result<Box<dyn Database>, String> {
        let uri = self.uri()?.to_string();
        if is_remote(&uri) {
            let mut conn = self.connection()?;
            if let Some(r) = resolver {
                conn.set_resolver(r);
            }
            return Ok(Box::new(conn));
        }
        match api::open_local_db(&uri, &superdb_db::exec::new_compiler_for_db) {
            Ok(mut db) => {
                if let Some(r) = resolver {
                    db.set_resolver(r);
                }
                Ok(Box::new(db))
            }
            Err(e) => Err(init_hint(e, &uri)),
        }
    }

    /// Go's `OpenDirect`: the attached lake itself, which must be local.
    pub fn open_direct(&self) -> Result<Root, String> {
        let uri = self.uri()?.to_string();
        if is_remote(&uri) {
            return Err("cannot run on a remote database".into());
        }
        api::open_direct(&uri).map_err(|e| init_hint(e, &uri))
    }
}

/// Adds Go's hint to run `super db init` to a "database does not exist"
/// error.
pub(crate) fn init_hint(e: superdb_db::Error, uri: &str) -> String {
    if e.kind() == ErrorKind::DatabaseNotExist {
        return format!(
            "{e}\n(hint: run 'super db init {uri}' to initialize a database at this location)"
        );
    }
    e.to_string()
}

/// The user's home directory (Go's `os.UserHomeDir`).
pub use superdb_sio::home_dir;

/// Go's `commitflags.username`: `$SUPERDB_USER`, else the login name and
/// host name as `user@host`.
fn username() -> String {
    if let Ok(s) = std::env::var("SUPERDB_USER")
        && !s.is_empty()
    {
        return s;
    }
    let Some(mut s) = login_name() else {
        return String::new();
    };
    if let Some(h) = host_name() {
        s.push('@');
        s.push_str(&h);
    }
    s
}

/// The current user's login name as Go's `user.Current` gives it on
/// Windows, `DOMAIN\user`.
#[cfg(windows)]
fn login_name() -> Option<String> {
    let user = std::env::var("USERNAME").ok().filter(|s| !s.is_empty())?;
    Some(match std::env::var("USERDOMAIN") {
        Ok(d) if !d.is_empty() => format!("{d}\\{user}"),
        _ => user,
    })
}

/// The host name (Go's `os.Hostname`, the DNS host name on Windows).
#[cfg(windows)]
fn host_name() -> Option<String> {
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNamePhysicalDnsHostname, GetComputerNameExW,
    };
    let mut buf = [0u16; 256];
    let mut n = buf.len() as u32;
    // SAFETY: GetComputerNameExW writes at most n UTF-16 units into buf
    // and sets n to the number written.
    let ok =
        unsafe { GetComputerNameExW(ComputerNamePhysicalDnsHostname, buf.as_mut_ptr(), &mut n) };
    if ok == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..n as usize]))
}

/// The current user's login name, else their full name (Go's
/// `user.Current`'s `Username`, then `Name`).
#[cfg(unix)]
fn login_name() -> Option<String> {
    // SAFETY: getpwuid_r writes into the buffers given, whose sizes are
    // passed, and the strings read are NUL-terminated within buf.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0 as libc::c_char; 16384];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwuid_r(
            libc::getuid(),
            &mut pwd,
            buf.as_mut_ptr(),
            buf.len(),
            &mut result,
        );
        if rc != 0 || result.is_null() {
            return None;
        }
        let cstr = |p: *const libc::c_char| {
            if p.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        let mut name = cstr(pwd.pw_name);
        if name.is_empty() {
            // Go's Name is the GECOS field up to its first comma.
            name = cstr(pwd.pw_gecos)
                .split(',')
                .next()
                .unwrap_or_default()
                .to_string();
        }
        (!name.is_empty()).then_some(name)
    }
}

/// The host name (Go's `os.Hostname`).
#[cfg(unix)]
fn host_name() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most buf.len() bytes into buf.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let n = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Some(String::from_utf8_lossy(&buf[..n]).into_owned())
}

/// The flags of commands that commit (Go's `commitflags.Flags`).
#[derive(Default)]
pub struct CommitFlags {
    user: Rc<RefCell<String>>,
    message: Rc<RefCell<String>>,
    meta: Rc<RefCell<String>>,
}

impl CommitFlags {
    pub fn set_flags(&mut self, fs: &mut FlagSet) {
        self.user = fs.string_var("user", &username(), "user name for commit message");
        self.message = fs.string_var("message", "", "commit message");
        self.meta = fs.string_var("meta", "", "application metadata");
    }

    /// Go's `CommitMessage`.
    pub fn commit_message(&self) -> CommitMessage {
        CommitMessage {
            author: self.user.borrow().clone(),
            body: self.message.borrow().clone(),
            meta: self.meta.borrow().clone(),
        }
    }
}

/// The `-use` flag (Go's `tableflags.Flags`), whose default is the HEAD
/// that `super db use` saved.
#[derive(Default)]
pub struct TableFlags {
    default_head: Rc<RefCell<String>>,
}

impl TableFlags {
    pub fn set_flags(&mut self, fs: &mut FlagSet) {
        let head = read_head().unwrap_or_default();
        self.default_head = fs.string_var(
            "use",
            &head,
            "commit to use, i.e., table, table@branch, or table@commit",
        );
    }

    /// Go's `HEAD`: the table and branch to use (branch "main" if none is
    /// given).
    pub fn head(&self) -> Result<Committish, String> {
        let head = self.default_head.borrow();
        if head.is_empty() {
            return Err("table and branch are unspecified\n\
                 (specify with -use flag or \"super db use\" command)"
                .into());
        }
        let mut c = Committish::parse(&head).map_err(|e| e.to_string())?;
        if c.table.is_empty() {
            return Err("table unspecified".into());
        }
        if c.branch.is_empty() {
            c.branch = "main".into();
        }
        Ok(c)
    }
}

const HEAD_FILE: &str = ".super_head";
const ATTACH_FILE: &str = ".super_attach";

/// Go's `statePath`: `file` in `$SUPER_HEAD_DIR`, else the home
/// directory.  A directory of "." means the current directory.
fn state_path(file: &str) -> PathBuf {
    let dir = match std::env::var("SUPER_HEAD_DIR") {
        Ok(d) if !d.is_empty() => PathBuf::from(d),
        _ => home_dir().unwrap_or_default(),
    };
    if dir.as_os_str() == "." {
        return PathBuf::from(file);
    }
    dir.join(file)
}

fn read_state(file: &str) -> Result<String, String> {
    use std::io::Read;
    let path = state_path(file);
    // Go's os.ReadFile: an error opening says "open", one reading (e.g.,
    // of a directory) says "read".
    let mut f = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(crate::goerr::path_error("open", &path, &e)),
    };
    let mut b = Vec::new();
    f.read_to_end(&mut b)
        .map_err(|e| crate::goerr::path_error("read", &path, &e))?;
    Ok(String::from_utf8_lossy(&b).trim().to_string())
}

fn write_state(file: &str, s: &str) -> Result<(), String> {
    let path = state_path(file);
    std::fs::write(&path, s).map_err(|e| {
        format!(
            "{}: failed to write local state: {}",
            superdb_sio::go_quote(path.to_string_lossy().as_bytes()),
            crate::goerr::path_error("open", &path, &e)
        )
    })
}

fn remove_state(file: &str) -> Result<(), String> {
    let path = state_path(file);
    // Go's os.Remove: unlink, then rmdir (so an empty directory goes
    // too), with rmdir's error unless the path isn't a directory.
    let e = match std::fs::remove_file(&path) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    let e = match std::fs::remove_dir(&path) {
        Ok(()) => return Ok(()),
        Err(e1) if e1.kind() == std::io::ErrorKind::NotADirectory => e,
        Err(e1) => e1,
    };
    if e.kind() == std::io::ErrorKind::NotFound {
        return Ok(());
    }
    Err(crate::goerr::path_error("remove", &path, &e))
}

/// Go's `WriteHead`.
pub fn write_head(table: &str, branch: &str) -> Result<(), String> {
    write_state(HEAD_FILE, &format!("{table}@{branch}\n"))
}

fn read_head() -> Result<String, String> {
    read_state(HEAD_FILE)
}

/// Go's `ReadAttach`.
pub fn read_attach() -> Result<String, String> {
    read_state(ATTACH_FILE)
}

/// Go's `WriteAttach`.
pub fn write_attach(location: &str) -> Result<(), String> {
    write_state(ATTACH_FILE, &format!("{location}\n"))
}

/// Go's `RemoveAttach`.
pub fn remove_attach() -> Result<(), String> {
    remove_state(ATTACH_FILE)
}

/// Go's `ClearHead`.
pub fn clear_head() -> Result<(), String> {
    remove_state(HEAD_FILE)
}

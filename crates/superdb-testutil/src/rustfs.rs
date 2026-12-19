//! An S3 server for tests: rustfs, started as Go's `testdata/s3.sh`
//! starts it, but bound to 127.0.0.1.
//!
//! rustfs is a download (`make bin/rustfs` in Go's tree fetches the
//! release Go's CI uses), so tests that need it skip when it isn't found.
//! [`find`] looks for it in `$RUSTFS`, then on `PATH`, then at
//! `$SUPER_SRC/bin/rustfs` (`SUPER_SRC` defaults to `~/repo/super-pin`, as
//! for the other tests that use Go's tree).

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The credentials `s3.sh` gives rustfs and its clients.
pub const ACCESS_KEY: &str = "admin";
pub const SECRET_KEY: &str = "secret";
/// The region `s3.sh` sets; rustfs takes any.
pub const REGION: &str = "does-not-matter";

/// The rustfs binary, if there is one (see the module's doc).
pub fn find() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("RUSTFS").filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("rustfs");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let src = std::env::var_os("SUPER_SRC")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join("repo/super-pin")))?;
    let p = src.join("bin/rustfs");
    p.is_file().then_some(p)
}

/// A running rustfs with its own data directory.  Dropping it kills the
/// server and removes the directory.
pub struct Rustfs {
    child: Child,
    dir: PathBuf,
    port: u16,
}

impl Rustfs {
    /// Starts rustfs, or returns `None` if there's no rustfs to start.
    ///
    /// # Panics
    ///
    /// If rustfs is found but doesn't start.
    pub fn start() -> Option<Rustfs> {
        let bin = find()?;
        Some(Rustfs::start_bin(&bin))
    }

    /// Starts the rustfs at `bin`.
    ///
    /// # Panics
    ///
    /// If it doesn't start.
    pub fn start_bin(bin: &Path) -> Rustfs {
        let dir = unique_dir();
        let data = dir.join("s3");
        std::fs::create_dir_all(&data).expect("making rustfs's data directory");
        // Allocate a port, as s3.sh does.  Another process could take it
        // before rustfs binds it, but that's very unlikely.
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("allocating a port")
            .port();
        let log = std::fs::File::create(dir.join("rustfs.log")).expect("making rustfs's log");
        let child = Command::new(bin)
            .arg("server")
            .arg(&data)
            .arg("--address")
            .arg(format!("127.0.0.1:{port}"))
            .arg("--access-key")
            .arg(ACCESS_KEY)
            .arg("--secret-key")
            .arg(SECRET_KEY)
            .env("RUSTFS_OBS_LOG_DIRECTORY", "rustfs")
            // Its web console would listen on all interfaces at port 9001.
            .env("RUSTFS_CONSOLE_ENABLE", "false")
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(log.try_clone().expect("cloning rustfs's log"))
            .stderr(log)
            .spawn()
            .unwrap_or_else(|e| panic!("starting {}: {e}", bin.display()));
        let mut fs = Rustfs { child, dir, port };
        fs.wait_ready();
        fs
    }

    /// Waits for the server to accept connections, as s3.sh does, and then
    /// to answer requests (it answers 503 while it starts; the aws CLI in
    /// s3.sh's scripts retries those).  The limit only turns a server that
    /// never comes up into a failure.
    fn wait_ready(&mut self) {
        let start = Instant::now();
        loop {
            if TcpStream::connect(("127.0.0.1", self.port)).is_ok()
                && self.curl(&["-X", "GET"], "").is_ok()
            {
                return;
            }
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!("rustfs exited ({status}): {}", self.log());
            }
            if start.elapsed() > Duration::from_secs(60) {
                panic!("rustfs didn't start listening: {}", self.log());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("rustfs.log")).unwrap_or_default()
    }

    /// The server's port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The server's URL, for `AWS_ENDPOINT_URL_S3`.
    pub fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The environment s3.sh exports for the server's clients.
    pub fn env(&self) -> Vec<(&'static str, String)> {
        vec![
            ("AWS_ACCESS_KEY_ID", ACCESS_KEY.to_string()),
            ("AWS_SECRET_ACCESS_KEY", SECRET_KEY.to_string()),
            ("AWS_ENDPOINT_URL_S3", self.endpoint()),
            ("AWS_REGION", REGION.to_string()),
        ]
    }

    /// Makes a bucket (`aws s3api create-bucket`), with curl, which signs
    /// requests itself.
    ///
    /// # Panics
    ///
    /// If it fails.
    pub fn create_bucket(&self, name: &str) {
        if let Err(e) = self.curl(&["-X", "PUT"], name) {
            panic!("creating bucket {name}: {e}");
        }
    }

    /// Puts `data` as the object `key` of `bucket` (`aws s3 cp`).
    ///
    /// # Panics
    ///
    /// If it fails.
    pub fn put_object(&self, bucket: &str, key: &str, data: &[u8]) {
        let dir = unique_dir();
        let f = dir.join("data");
        std::fs::write(&f, data).expect("writing an object's data");
        let r = self.curl(
            &["-T", f.to_str().expect("a UTF-8 path")],
            &format!("{bucket}/{key}"),
        );
        let _ = std::fs::remove_dir_all(&dir);
        if let Err(e) = r {
            panic!("putting s3://{bucket}/{key}: {e}");
        }
    }

    /// Sends a signed request for `path` (e.g., `bucket?uploads`) with
    /// curl, with curl's `args` (e.g., `-X PUT`), returning the response's
    /// body or curl's error.
    pub fn curl(&self, args: &[&str], path: &str) -> Result<Vec<u8>, String> {
        let out = Command::new("curl")
            .args(["-sS", "-f"])
            .args(args)
            .arg("--aws-sigv4")
            .arg(format!("aws:amz:{REGION}:s3"))
            .arg("--user")
            .arg(format!("{ACCESS_KEY}:{SECRET_KEY}"))
            .arg(format!("{}/{path}", self.endpoint()))
            .output()
            .map_err(|e| format!("running curl: {e}"))?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(String::from_utf8_lossy(&out.stderr).into_owned())
        }
    }
}

impl Drop for Rustfs {
    fn drop(&mut self) {
        // s3.sh kills it with -9 too.
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A new directory under the system's temporary directory.
fn unique_dir() -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("superdb-rustfs-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("making a temporary directory");
    d
}

//! The connections of HTTP requests: the TCP dial and TLS handshake with
//! the timeouts of Go's `http.DefaultTransport` (30 s to dial, 10 s for
//! the handshake), and the roots TLS trusts, which are Go 1.27's
//! (`crypto/x509`'s `loadSystemRoots`):
//!
//! * With `SSL_CERT_FILE` or `SSL_CERT_DIR` set, on any system: the
//!   certificates of the file (else of the first of Go's bundle files for
//!   the system that reads) and of every file in the directories (else in
//!   Go's directories for the system), as Go's `loadOnDiskRoots` reads
//!   them.  macOS and Windows have no such files or directories.
//! * Else on Linux and the BSDs: the system's bundle at Go's paths, the
//!   same way.
//! * Else (macOS and Windows): the system's trust store and settings,
//!   through the platform's verifier (rustls-platform-verifier, which uses
//!   Security.framework on macOS), as Go verifies with the platform.
//!
//! The S3 engine uses these roots too.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ureq::tls::{Certificate, PemItem, RootCerts, TlsConfig};
use ureq::unversioned::transport::{
    ConnectionDetails, Connector, NextTimeout, RustlsConnector, TcpConnector, Transport,
};

/// Go's `net.Dialer.Timeout` in `http.DefaultTransport`.
const DIAL_TIMEOUT: Duration = Duration::from_secs(30);

/// Go's `TLSHandshakeTimeout` in `http.DefaultTransport`.
pub(super) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The TLS configuration of every request.
pub(super) fn config() -> TlsConfig {
    TlsConfig::builder().root_certs(roots()).build()
}

/// The roots TLS trusts, read once (as Go reads the system's roots once).
pub(super) fn roots() -> RootCerts {
    static ROOTS: OnceLock<RootCerts> = OnceLock::new();
    ROOTS
        .get_or_init(|| {
            roots_from(
                std::env::var_os("SSL_CERT_FILE").filter(|v| !v.is_empty()),
                std::env::var_os("SSL_CERT_DIR").filter(|v| !v.is_empty()),
            )
        })
        .clone()
}

/// Go's bundle files (`certFiles`), of which the first that reads is used.
#[cfg(not(any(
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
    target_os = "macos",
    target_os = "windows"
)))]
const CERT_FILES: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/pki/tls/cacert.pem",
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
    "/etc/ssl/cert.pem",
];

/// Go's directories of certificate files (`certDirectories`), all read.
#[cfg(not(any(
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
    target_os = "macos",
    target_os = "windows"
)))]
const CERT_DIRS: &[&str] = &["/etc/ssl/certs", "/etc/pki/tls/certs"];

/// Go's root_bsd.go.
#[cfg(any(
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const CERT_FILES: &[&str] = &[
    "/usr/local/etc/ssl/cert.pem",
    "/etc/ssl/cert.pem",
    "/usr/local/share/certs/ca-root-nss.crt",
    "/etc/openssl/certs/ca-certificates.crt",
];

#[cfg(any(
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const CERT_DIRS: &[&str] = &[
    "/etc/ssl/certs",
    "/usr/local/share/certs",
    "/etc/openssl/certs",
];

/// Go's root_darwin.go and root_windows.go: none.
#[cfg(any(target_os = "macos", target_os = "windows"))]
const CERT_FILES: &[&str] = &[];

#[cfg(any(target_os = "macos", target_os = "windows"))]
const CERT_DIRS: &[&str] = &[];

/// Go's `loadSystemRoots` for the values of `SSL_CERT_FILE` and
/// `SSL_CERT_DIR`.
fn roots_from(file: Option<std::ffi::OsString>, dirs: Option<std::ffi::OsString>) -> RootCerts {
    if file.is_none() && dirs.is_none() && platform_roots() {
        return platform_verifier();
    }
    let files: Vec<PathBuf> = match file {
        Some(f) => vec![f.into()],
        None => CERT_FILES.iter().map(PathBuf::from).collect(),
    };
    let dirs: Vec<PathBuf> = match dirs {
        Some(d) => std::env::split_paths(&d).collect(),
        None => CERT_DIRS.iter().map(PathBuf::from).collect(),
    };
    on_disk_roots(&files, &dirs)
}

/// Go's `loadOnDiskRoots`: the certificates of the first of `files` that
/// reads, and of every file in `dirs`.  With none, nothing is trusted (as
/// Go's empty pool trusts nothing).
fn on_disk_roots(files: &[PathBuf], dirs: &[PathBuf]) -> RootCerts {
    let mut certs = Vec::new();
    for f in files {
        if let Ok(b) = std::fs::read(f) {
            add_pem(&mut certs, &b);
            break;
        }
    }
    for d in dirs {
        let Ok(entries) = std::fs::read_dir(d) else {
            continue;
        };
        for e in entries.flatten() {
            if is_same_dir_symlink(&e, d) {
                continue;
            }
            if let Ok(b) = std::fs::read(e.path()) {
                add_pem(&mut certs, &b);
            }
        }
    }
    RootCerts::Specific(Arc::new(certs))
}

/// Go's `isSameDirSymlink`: a symlink whose target has no slash (the
/// hashed names of `c_rehash` directories, which name files that are read
/// anyway).
fn is_same_dir_symlink(e: &std::fs::DirEntry, _dir: &Path) -> bool {
    e.file_type().is_ok_and(|t| t.is_symlink())
        && std::fs::read_link(e.path()).is_ok_and(|t| !t.to_string_lossy().contains('/'))
}

/// Go's `AppendCertsFromPEM`: the certificates of PEM data.
fn add_pem(certs: &mut Vec<Certificate<'static>>, b: &[u8]) {
    certs.extend(ureq::tls::parse_pem(b).filter_map(|item| match item {
        Ok(PemItem::Certificate(c)) => Some(c),
        _ => None,
    }));
}

/// Whether Go verifies with the platform (without `SSL_CERT_FILE` and
/// `SSL_CERT_DIR`).
fn platform_roots() -> bool {
    cfg!(any(target_os = "macos", target_os = "windows"))
}

/// The roots where Go verifies with the platform: the platform's
/// verifier.  (It links Security.framework and CoreFoundation on macOS,
/// which load at every start of `super`; see port/RUST-DEV-PLAN.md.)
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn platform_verifier() -> RootCerts {
    RootCerts::PlatformVerifier
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn platform_verifier() -> RootCerts {
    unreachable!("the platform's verifier is for macOS and Windows")
}

/// Dials TCP and shakes hands for TLS with Go's timeouts and errors.  A
/// connection through a CONNECT proxy comes chained; the handshake is
/// then made over it.
#[derive(Debug, Default)]
pub(super) struct GoConnector {
    tcp: TcpConnector,
    tls: RustlsConnector,
}

/// `d` with `timeout` from now.
fn with_timeout<'a>(d: &ConnectionDetails<'a>, timeout: Duration) -> ConnectionDetails<'a> {
    ConnectionDetails {
        uri: d.uri,
        addrs: d.addrs.clone(),
        config: d.config,
        request_level: d.request_level,
        resolver: d.resolver,
        now: (d.current_time)(),
        timeout: NextTimeout {
            after: timeout.into(),
            reason: ureq::Timeout::Connect,
            per_read: None,
            per_write: None,
        },
        current_time: d.current_time.clone(),
        run_connector: d.run_connector.clone(),
        register_shutdown: d.register_shutdown.clone(),
    }
}

impl<In: Transport> Connector<In> for GoConnector {
    type Out = Box<dyn Transport>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        let tcp = self
            .tcp
            .connect(&with_timeout(details, DIAL_TIMEOUT), chained)
            .map_err(|e| match e {
                ureq::Error::Timeout(_) => {
                    let addr = details
                        .addrs
                        .first()
                        .map_or_else(String::new, |a| a.to_string());
                    io_error(format!("dial tcp {addr}: i/o timeout"))
                }
                e => e,
            })?;
        let Some(tcp) = tcp else {
            return Ok(None);
        };
        if !details.needs_tls() {
            return Ok(Some(Box::new(tcp)));
        }
        let tls = self
            .tls
            .connect(&with_timeout(details, HANDSHAKE_TIMEOUT), Some(tcp))
            .map_err(|e| match e {
                ureq::Error::Timeout(_) => io_error("net/http: TLS handshake timeout".into()),
                e => e,
            })?;
        Ok(tls.map(|t| Box::new(t) as Box<dyn Transport>))
    }
}

fn io_error(msg: String) -> ureq::Error {
    ureq::Error::Io(io::Error::other(GoError(msg)))
}

/// An error in Go's words, shown as it is.
#[derive(Debug)]
pub(super) struct GoError(String);

impl std::fmt::Display for GoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GoError {}

#[cfg(test)]
mod tests {
    use super::*;

    const CERT: &str = "-----BEGIN CERTIFICATE-----
MIIBejCCAR+gAwIBAgIUAgfkdEvDCD/FSQMEgncPXCGFD1YwCgYIKoZIzj0EAwIw
ETEPMA0GA1UEAwwGdGVzdGNhMCAXDTI2MTIxOTAwNDIyNVoYDzIxMjYxMTI1MDA0
MjI1WjARMQ8wDQYDVQQDDAZ0ZXN0Y2EwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNC
AAQVz7g+cWNM5syIJhp+qdcZQ9yRgdwgUgWBhzzI2BS31ITalTSbj6t7lpepwlIY
LTcg6hxTtad4ryZAQiGVFtj+o1MwUTAdBgNVHQ4EFgQU5vdjCGKB8CR/arDx4zOh
gWfj9YkwHwYDVR0jBBgwFoAU5vdjCGKB8CR/arDx4zOhgWfj9YkwDwYDVR0TAQH/
BAUwAwEB/zAKBggqhkjOPQQDAgNJADBGAiEAvh4+laytUIng9StNjEJVIO5qH4rW
Ae0Qbq2NvXZ7SJsCIQCqD30wH3ao7njVhyf2CTxuJJQKBeXLcpL5gFulCoEsNQ==
-----END CERTIFICATE-----
";

    fn count(r: &RootCerts) -> usize {
        match r {
            RootCerts::Specific(c) => c.len(),
            _ => panic!("not specific roots"),
        }
    }

    #[test]
    fn on_disk_roots_as_go_reads_them() {
        let dir = tempfile::tempdir().unwrap();
        let p = |n: &str| dir.path().join(n);
        std::fs::write(p("a.pem"), CERT.repeat(2)).unwrap();
        std::fs::write(p("b.pem"), CERT).unwrap();
        std::fs::create_dir(p("d")).unwrap();
        std::fs::write(p("d/c.pem"), CERT).unwrap();
        std::fs::write(p("d/junk"), "not a cert").unwrap();
        // A same-directory symlink, as c_rehash makes (Unix only).
        #[cfg(unix)]
        std::os::unix::fs::symlink("c.pem", p("d/1234.0")).unwrap();
        // The first file that reads, then every file of the directories
        // (but not a same-directory symlink).
        let r = on_disk_roots(
            &[p("missing"), p("a.pem"), p("b.pem")],
            &[p("d"), p("none")],
        );
        assert_eq!(count(&r), 3);
        assert_eq!(count(&on_disk_roots(&[], &[])), 0);
        let r = roots_from(Some(p("b.pem").into()), Some(p("d").into()));
        assert_eq!(count(&r), 2);
        // A file alone still reads Go's directories, which may hold the
        // system's certificates, so count at least the file's.
        assert!(count(&roots_from(Some(p("a.pem").into()), None)) >= 2);
        let r = roots_from(Some(p("missing").into()), Some(p("d").into()));
        assert_eq!(count(&r), 1);
    }
}

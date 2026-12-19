//! The S3 engine's HTTP client: object_store's requests made with ureq on
//! tokio's blocking threads.
//!
//! object_store's own client is reqwest, whose TLS (rustls with
//! rustls-platform-verifier) links Security.framework and CoreFoundation on
//! macOS, which dyld then loads at every start of `super`, S3 or not
//! (≈1.6 ms of a 4.6 ms start).  ureq, which the client crate uses
//! already, verifies with roots it's given: see [`roots`] and
//! port/DIVERGENCES.md.

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::BodyExt;
use object_store::client::{
    ClientConfigKey, ClientOptions, HttpClient, HttpConnector, HttpError, HttpErrorKind,
    HttpRequest, HttpResponse, HttpResponseBody, HttpService,
};
use ureq::tls::{Certificate, PemItem, RootCerts, TlsConfig};

use super::s3_proxy::Proxies;

/// How much of a response body a blocking read hands over at once.
const CHUNK: usize = 64 * 1024;

/// Makes [`Client`]s from object_store's options.
#[derive(Debug, Default)]
pub(crate) struct Connector;

impl HttpConnector for Connector {
    fn connect(&self, options: &ClientOptions) -> object_store::Result<HttpClient> {
        let get = |k| options.get_config_value(&k);
        let flag = |k| get(k).is_some_and(|v| v == "true");
        let duration = |k| -> object_store::Result<Option<Duration>> {
            get(k)
                .map(|v| {
                    humantime::parse_duration(&v).map_err(|e| object_store::Error::Generic {
                        store: "S3",
                        source: Box::new(e),
                    })
                })
                .transpose()
        };
        let generic = |e: ureq::Error| object_store::Error::Generic {
            store: "S3",
            source: Box::new(e),
        };
        // Go's choice of proxy (by the request's scheme, never for
        // loopback, NO_PROXY); object_store's proxy_url, if set, is the
        // proxy for both schemes, with proxy_excludes as NO_PROXY.
        let proxies = match get(ClientConfigKey::ProxyUrl) {
            Some(url) => Proxies::new(
                Some(url.clone()),
                Some(url),
                &get(ClientConfigKey::ProxyExcludes).unwrap_or_default(),
            ),
            None => Proxies::from_env(),
        };
        let tls = TlsConfig::builder()
            .root_certs(roots())
            .disable_verification(flag(ClientConfigKey::AllowInvalidCertificates))
            .build();
        let timeout = duration(ClientConfigKey::Timeout)?;
        let connect_timeout = duration(ClientConfigKey::ConnectTimeout)?;
        let https_only = !flag(ClientConfigKey::AllowHttp);
        let agent = |proxy: Option<ureq::Proxy>| {
            ureq::Agent::config_builder()
                .http_status_as_error(false)
                .https_only(https_only)
                .timeout_global(timeout)
                .timeout_connect(connect_timeout)
                .tls_config(tls.clone())
                .proxy(proxy)
                // object_store follows no redirects of its own and S3
                // sends none a client should follow (reqwest's default,
                // 10, is the same here).
                .max_idle_connections(256)
                .max_idle_connections_per_host(64)
                .build()
                .new_agent()
        };
        let mut agents = std::collections::HashMap::new();
        for p in proxies.all() {
            let proxy = ureq::Proxy::new(p).map_err(generic)?;
            agents.insert(p.to_string(), agent(Some(proxy)));
        }
        Ok(HttpClient::new(Client {
            direct: agent(None),
            proxies,
            agents,
        }))
    }
}

/// An HTTP client for object_store: an agent with no proxy, and one for
/// each proxy.
#[derive(Debug)]
struct Client {
    direct: ureq::Agent,
    proxies: Proxies,
    agents: std::collections::HashMap<String, ureq::Agent>,
}

#[async_trait::async_trait]
impl HttpService for Client {
    async fn call(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
        let (parts, body) = req.into_parts();
        let body = match body.as_bytes() {
            Some(b) => b.clone(),
            None => body
                .collect()
                .await
                .map_err(|e| HttpError::new(HttpErrorKind::InvalidRequest, e))?
                .to_bytes(),
        };
        let agent = match self.proxies.for_uri(&parts.uri) {
            Some(p) => self.agents[p].clone(),
            None => self.direct.clone(),
        };
        let (head_tx, head_rx) = tokio::sync::oneshot::channel();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Bytes, HttpError>>(4);
        tokio::task::spawn_blocking(move || {
            let res = if parts.method == http::Method::GET
                || parts.method == http::Method::HEAD
                || parts.method == http::Method::DELETE && body.is_empty()
            {
                agent.run(http::Request::from_parts(parts, ()))
            } else {
                agent.run(http::Request::from_parts(parts, &body[..]))
            };
            let (head, body) = match res {
                Ok(res) => res.into_parts(),
                Err(e) => {
                    let _ = head_tx.send(Err(error(e)));
                    return;
                }
            };
            if head_tx.send(Ok(head)).is_err() {
                return;
            }
            let mut reader = body.into_reader();
            loop {
                let mut buf = vec![0; CHUNK];
                match reader.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => {
                        buf.truncate(n);
                        if tx.blocking_send(Ok(buf.into())).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        let _ = tx.blocking_send(Err(io_error(e)));
                        return;
                    }
                }
            }
        });
        let head = head_rx
            .await
            .map_err(|e| HttpError::new(HttpErrorKind::Unknown, e))??;
        let stream = futures::stream::poll_fn(move |cx| rx.poll_recv(cx));
        let body = http_body_util::StreamBody::new(futures::StreamExt::map(stream, |r| {
            r.map(http_body::Frame::data)
        }));
        Ok(HttpResponse::from_parts(head, HttpResponseBody::new(body)))
    }
}

/// An error of ureq's as object_store's, whose kind says whether object_store
/// retries.  The kinds are reqwest's for the same failures.
fn error(e: ureq::Error) -> HttpError {
    let kind = match &e {
        ureq::Error::Timeout(_) => HttpErrorKind::Timeout,
        ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => HttpErrorKind::Connect,
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) => HttpErrorKind::Connect,
        // A connection lost before the response's head is hyper's closed
        // or incomplete message, which reqwest reports as a failed
        // request, retried even when the request isn't idempotent (a
        // conditional put is then retried, and its precondition tells).
        // A lookup that failed for now (EAI_AGAIN) is a failed connect,
        // retried, as reqwest's.  (Other lookup errors, a name that
        // doesn't exist, aren't.)
        ureq::Error::Io(e) if lookup_failed_for_now(e) => HttpErrorKind::Connect,
        ureq::Error::Io(e) => match io_kind(e) {
            HttpErrorKind::Interrupted => HttpErrorKind::Request,
            kind => kind,
        },
        ureq::Error::Protocol(_) => HttpErrorKind::Request,
        ureq::Error::BadUri(_) | ureq::Error::Http(_) | ureq::Error::RequireHttpsOnly(_) => {
            HttpErrorKind::InvalidRequest
        }
        _ => HttpErrorKind::Unknown,
    };
    HttpError::new(kind, e)
}

/// An error reading a response body.
fn io_error(e: std::io::Error) -> HttpError {
    let kind = match e.get_ref().and_then(|e| e.downcast_ref::<ureq::Error>()) {
        Some(ureq::Error::Timeout(_)) => HttpErrorKind::Timeout,
        Some(ureq::Error::Io(e)) => io_kind(e),
        _ => io_kind(&e),
    };
    HttpError::new(kind, e)
}

/// Whether `e` is getaddrinfo's EAI_AGAIN, which Rust's lookup reports
/// only in its message ("failed to lookup address information:
/// Temporary failure in name resolution", gai_strerror's text on Linux
/// and macOS).
fn lookup_failed_for_now(e: &std::io::Error) -> bool {
    e.to_string()
        .to_ascii_lowercase()
        .contains("temporary failure in name resolution")
}

fn io_kind(e: &std::io::Error) -> HttpErrorKind {
    use std::io::ErrorKind::*;
    match e.kind() {
        TimedOut => HttpErrorKind::Timeout,
        ConnectionRefused => HttpErrorKind::Connect,
        ConnectionAborted | ConnectionReset | BrokenPipe | UnexpectedEof => {
            HttpErrorKind::Interrupted
        }
        _ => HttpErrorKind::Unknown,
    }
}

/// The roots TLS verifies with: the certificates of `SSL_CERT_FILE` and
/// `SSL_CERT_DIR` if either is set, as Go and OpenSSL read them; else, off
/// macOS, the system's bundle at Go's paths; else (on macOS, or with no
/// bundle) Mozilla's, built in.  Go's on macOS are the system's trust
/// settings, which this doesn't read: see port/DIVERGENCES.md.
fn roots() -> RootCerts {
    roots_from(
        std::env::var_os("SSL_CERT_FILE"),
        std::env::var_os("SSL_CERT_DIR"),
        !cfg!(target_os = "macos"),
    )
}

/// [`roots`] from the values of `SSL_CERT_FILE` and `SSL_CERT_DIR`, and
/// whether to look for the system's bundle.
fn roots_from(
    file: Option<std::ffi::OsString>,
    dirs: Option<std::ffi::OsString>,
    system: bool,
) -> RootCerts {
    let mut certs = Vec::new();
    if file.is_some() || dirs.is_some() {
        if let Some(f) = file {
            add_pem(&mut certs, &f.into());
        }
        if let Some(dirs) = dirs {
            for d in std::env::split_paths(&dirs) {
                add_dir(&mut certs, &d);
            }
        }
    } else if system {
        // Go's crypto/x509 root_linux.go and root_bsd.go.
        const FILES: &[&str] = &[
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/tls/certs/ca-bundle.crt",
            "/etc/ssl/ca-bundle.pem",
            "/etc/pki/tls/cacert.pem",
            "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
            "/etc/ssl/cert.pem",
            "/usr/local/etc/ssl/cert.pem",
            "/usr/local/share/certs/ca-root-nss.crt",
        ];
        for f in FILES {
            add_pem(&mut certs, &f.into());
            if !certs.is_empty() {
                break;
            }
        }
        if certs.is_empty() {
            for d in ["/etc/ssl/certs", "/etc/pki/tls/certs"] {
                add_dir(&mut certs, &d.into());
            }
        }
    }
    if certs.is_empty() {
        RootCerts::WebPki
    } else {
        RootCerts::Specific(Arc::new(certs))
    }
}

/// Adds the certificates of the PEM files in `dir`.
fn add_dir(certs: &mut Vec<Certificate<'static>>, dir: &std::path::PathBuf) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            add_pem(certs, &e.path());
        }
    }
}

/// Adds the certificates of the PEM file `path`, if it reads.
fn add_pem(certs: &mut Vec<Certificate<'static>>, path: &std::path::PathBuf) {
    if let Ok(b) = std::fs::read(path) {
        certs.extend(ureq::tls::parse_pem(&b).filter_map(|item| match item {
            Ok(PemItem::Certificate(c)) => Some(c),
            _ => None,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(r: &RootCerts) -> Option<usize> {
        match r {
            RootCerts::Specific(c) => Some(c.len()),
            _ => None,
        }
    }

    #[test]
    fn lookup_errors() {
        let kind =
            |msg: &str| error(ureq::Error::Io(std::io::Error::other(msg.to_string()))).kind();
        assert_eq!(
            kind("failed to lookup address information: Temporary failure in name resolution"),
            HttpErrorKind::Connect
        );
        assert_eq!(
            kind("failed to lookup address information: Name or service not known"),
            HttpErrorKind::Unknown
        );
        assert_eq!(
            error(ureq::Error::HostNotFound).kind(),
            HttpErrorKind::Connect
        );
    }

    #[test]
    fn roots_from_env_and_system() {
        let dir = tempfile::tempdir().unwrap();
        let system = [
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/tls/certs/ca-bundle.crt",
        ]
        .into_iter()
        .find(|f| std::path::Path::new(f).exists());
        let Some(system) = system else {
            eprintln!("skipping: no system bundle");
            return;
        };
        let all = count(&roots_from(Some(system.into()), None, false)).unwrap();
        assert!(all > 10, "{all}");
        // The system's bundle, found without the variables.
        assert_eq!(count(&roots_from(None, None, true)), Some(all));
        // Not looked for (macOS): Mozilla's.
        assert!(matches!(roots_from(None, None, false), RootCerts::WebPki));
        // A directory of PEM files, one per certificate.
        let pem = std::fs::read_to_string(system).unwrap();
        let end = "-----END CERTIFICATE-----";
        for (i, c) in pem.split_inclusive(end).take(3).enumerate() {
            std::fs::write(dir.path().join(format!("{i}.pem")), c).unwrap();
        }
        std::fs::write(dir.path().join("junk"), "not a certificate").unwrap();
        let dirs = std::env::join_paths([dir.path(), "/nonexistent".as_ref()]).unwrap();
        assert_eq!(count(&roots_from(None, Some(dirs.clone()), true)), Some(3));
        assert_eq!(
            count(&roots_from(Some(system.into()), Some(dirs), true)),
            Some(all + 3)
        );
        // Set but empty or unreadable: Mozilla's, not the system's.
        assert!(matches!(
            roots_from(Some("/nonexistent".into()), None, true),
            RootCerts::WebPki
        ));
    }
}

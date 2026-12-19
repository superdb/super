//! The S3 storage engine (Go's `pkg/storage/s3.go` and `pkg/s3io`), on
//! the `object_store` crate (P4-PLAN.md, decision 3).
//!
//! # Configuration
//!
//! From the variables Go's SDK (v1) and `s3io` read, and no others:
//! `AWS_ACCESS_KEY_ID` (or `AWS_ACCESS_KEY`), `AWS_SECRET_ACCESS_KEY` (or
//! `AWS_SECRET_KEY`), `AWS_SESSION_TOKEN`, `AWS_REGION` (or
//! `AWS_DEFAULT_REGION`), `AWS_ENDPOINT_URL_S3` (a server other than AWS,
//! such as rustfs or MinIO, addressed path-style), the container and web
//! identity credential variables, and otherwise the shared AWS files:
//! credentials from `~/.aws/credentials` and the region from
//! `~/.aws/config` (`AWS_SHARED_CREDENTIALS_FILE`, `AWS_CONFIG_FILE` and
//! `AWS_PROFILE` move them), and then the instance's credentials.  (The
//! other `AWS_*` variables `object_store` knows, such as
//! `AWS_ENDPOINT_URL`, are ignored, as Go ignores them.)  Go's SDK reads
//! a few more settings from the shared files (SSO, `credential_process`,
//! assumed roles), which this doesn't (port/DIVERGENCES.md).
//!
//! # Concurrency
//!
//! [`Engine`] calls are synchronous; `object_store` is async.  The engine
//! runs its requests on a small tokio runtime of its own and waits for
//! them, so it works the same from a plain thread, a query's thread or a
//! task of the service's runtime.
//!
//! # Differences from Go
//!
//! * `put_if_not_exists` is a conditional write (`If-None-Match: *`), so
//!   two writers racing for one journal entry can't both win (Go returns
//!   `ErrNotSupported` and its journal falls back to a plain put that
//!   loses commits: Go issues #2686 and #2546).
//! * A [`Writer`] that is dropped without being closed aborts its
//!   multipart upload, so no parts are left behind, and publishes
//!   nothing.  Go's `s3io.Writer` completes whatever it was given when it
//!   is closed, and leaves the upload open if it never is.
//! * `list` returns names sorted, as the [`Engine`] trait asks (S3 lists
//!   keys in order, then common prefixes; Go appends the prefixes last).
//! * `object_store` can't address every key: keys with an empty, `.` or
//!   `..` segment (`a//b`, `a/./b`), a trailing `/`, or a control
//!   character are refused (Go passes any key through).
//! * A read whose connection fails mid-object resumes from where it got
//!   to, as Go's does on a connection reset, but only from the same
//!   version of the object (`If-Match` its ETag): an object replaced
//!   meanwhile fails the read.

use std::collections::HashMap;
use std::future::Future;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use bytes::Bytes;
use futures::StreamExt;
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::path::Path;
use object_store::{
    GetOptions, GetRange, MultipartUpload, ObjectStore, ObjectStoreExt, PutMode, PutOptions,
    PutPayload,
};
use tokio::task::JoinHandle;

use super::{Engine, Info, Reader, Uri, Writer};
use crate::error::{Error, ErrorKind, Result};

/// The size of the parts of a multipart upload, and the most a [`Writer`]
/// buffers before it starts one (Go's `s3manager.DefaultUploadPartSize`;
/// S3's smallest part but the last).
const PART_SIZE: usize = 5 << 20;

/// How many parts of one upload may be in flight at once (Go's
/// `s3manager.DefaultUploadConcurrency`).
const UPLOAD_CONCURRENCY: usize = 5;

/// How many chunks of a streaming read are buffered ahead of the reader.
const READ_AHEAD: usize = 8;

/// The S3 storage engine (Go's `S3Engine`).  It's cheap to make: it
/// connects to a bucket the first time it's used.
#[derive(Default)]
pub struct S3Engine {
    config: S3Config,
    stores: Mutex<HashMap<String, Arc<AmazonS3>>>,
}

/// Settings of an [`S3Engine`] that override the environment's (for tests,
/// which talk to their own server without changing the process's
/// environment).
#[derive(Clone, Debug, Default)]
pub struct S3Config {
    /// The server's URL, as `AWS_ENDPOINT_URL_S3`.
    pub endpoint: Option<String>,
    /// `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`.
    pub access_key: Option<(String, String)>,
    /// `AWS_REGION`.
    pub region: Option<String>,
    /// How `object_store` retries requests (for tests).
    pub retry: Option<object_store::RetryConfig>,
}

impl S3Engine {
    /// Returns an engine configured from the environment (Go's `NewS3`).
    pub fn new() -> S3Engine {
        S3Engine::default()
    }

    /// Returns an engine configured from the environment and `config`.
    pub fn with_config(config: S3Config) -> S3Engine {
        S3Engine {
            config,
            stores: Mutex::default(),
        }
    }

    /// The store for `uri`'s bucket and the path of the object `uri` names
    /// in it.  `op` is the S3 operation Go's SDK would name in its error
    /// for an empty key.
    fn locate(&self, uri: &Uri, op: &str) -> Result<(Arc<AmazonS3>, Path)> {
        let (store, key) = self.bucket(uri)?;
        if key.is_empty() {
            // Go's SDK refuses the request.
            return Err(Error::other(format!(
                "InvalidParameter: 1 validation error(s) found.\n- minimum field size of 1, {op}Input.Key.\n"
            )));
        }
        Ok((store, object_path(uri, &key)?))
    }

    /// The store for `uri`'s bucket and the path of the prefix `uri`
    /// names in it, which may be the bucket's root.
    fn locate_prefix(&self, uri: &Uri) -> Result<(Arc<AmazonS3>, Path)> {
        let (store, key) = self.bucket(uri)?;
        Ok((store, object_path(uri, key.trim_end_matches('/'))?))
    }

    /// The store for `uri`'s bucket and `uri`'s key in it, as Go's
    /// `parsePath` takes it: the path without its leading slash.
    fn bucket(&self, uri: &Uri) -> Result<(Arc<AmazonS3>, String)> {
        let Uri::Remote(r) = uri else {
            return Err(Error::other(format!(
                "{uri}: path is not a valid s3 location"
            )));
        };
        if r.scheme != "s3" {
            return Err(Error::other(format!(
                "{uri}: path is not a valid s3 location"
            )));
        }
        let bucket = r.host();
        if bucket.is_empty() {
            // Go's SDK refuses the request ("minimum field size of 1,
            // HeadObjectInput.Bucket").
            return Err(Error::other("missing bucket name"));
        }
        let mut stores = self.stores.lock().unwrap_or_else(|e| e.into_inner());
        let store = match stores.get(&bucket) {
            Some(s) => s.clone(),
            None => {
                let s = Arc::new(builder(&bucket, &self.config).build().map_err(s3_error)?);
                stores.insert(bucket, s.clone());
                s
            }
        };
        let path = r.path();
        let key = path.strip_prefix('/').unwrap_or(&path);
        Ok((store, key.to_string()))
    }
}

/// The object_store path of the S3 key `key`, which must be one
/// object_store can address as it is.
fn object_path(uri: &Uri, key: &str) -> Result<Path> {
    match Path::parse(key) {
        Ok(p) if p.as_ref() == key => Ok(p),
        _ => Err(Error::other(format!(
            "{uri}: S3 key not supported: a key with an empty, \".\" or \"..\" segment, a trailing \"/\" or a control character"
        ))),
    }
}

/// The builder of the store for `bucket`, from `config`, the environment
/// and the shared AWS files.
fn builder(bucket: &str, config: &S3Config) -> AmazonS3Builder {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    // Go's SDK's variables (aws/session/env_config.go, with shared config
    // enabled as s3io enables it), not object_store's from_env, which
    // takes every AWS_* variable it knows (AWS_ENDPOINT_URL, AWS_ALLOW_HTTP
    // and so on).
    use object_store::aws::AmazonS3ConfigKey as Key;
    let mut b = AmazonS3Builder::new()
        .with_bucket_name(bucket)
        .with_http_connector(super::s3_http::Connector);
    for (key, vars) in [
        (
            Key::AccessKeyId,
            &["AWS_ACCESS_KEY_ID", "AWS_ACCESS_KEY"][..],
        ),
        (
            Key::SecretAccessKey,
            &["AWS_SECRET_ACCESS_KEY", "AWS_SECRET_KEY"],
        ),
        (Key::Token, &["AWS_SESSION_TOKEN"]),
        (Key::Region, &["AWS_REGION", "AWS_DEFAULT_REGION"]),
        (Key::S3Endpoint, &["AWS_ENDPOINT_URL_S3"]),
        (
            Key::ContainerCredentialsRelativeUri,
            &["AWS_CONTAINER_CREDENTIALS_RELATIVE_URI"],
        ),
        (
            Key::ContainerCredentialsFullUri,
            &["AWS_CONTAINER_CREDENTIALS_FULL_URI"],
        ),
        (Key::WebIdentityTokenFile, &["AWS_WEB_IDENTITY_TOKEN_FILE"]),
        (Key::RoleArn, &["AWS_ROLE_ARN"]),
        (Key::RoleSessionName, &["AWS_ROLE_SESSION_NAME"]),
    ] {
        if let Some(v) = vars.iter().find_map(|v| env(v)) {
            b = b.with_config(key, v);
        }
    }
    let profile = env("AWS_PROFILE")
        .or_else(|| env("AWS_DEFAULT_PROFILE"))
        .unwrap_or_else(|| "default".to_string());
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    if env("AWS_ACCESS_KEY_ID").is_none() && env("AWS_ACCESS_KEY").is_none() {
        let file = env("AWS_SHARED_CREDENTIALS_FILE")
            .map(PathBuf::from)
            .or_else(|| home().map(|h| h.join(".aws/credentials")));
        if let Some(s) = file.and_then(|f| ini_section(&f, &profile))
            && let (Some(id), Some(secret)) =
                (s.get("aws_access_key_id"), s.get("aws_secret_access_key"))
        {
            b = b.with_access_key_id(id).with_secret_access_key(secret);
            if let Some(t) = s.get("aws_session_token") {
                b = b.with_token(t);
            }
        }
    }
    if env("AWS_REGION").is_none() && env("AWS_DEFAULT_REGION").is_none() {
        let file = env("AWS_CONFIG_FILE")
            .map(PathBuf::from)
            .or_else(|| home().map(|h| h.join(".aws/config")));
        let section = if profile == "default" {
            profile.clone()
        } else {
            format!("profile {profile}")
        };
        if let Some(region) = file
            .and_then(|f| ini_section(&f, &section))
            .and_then(|s| s.get("region").cloned())
        {
            b = b.with_region(region);
        }
    }
    // Go's s3io sends requests to AWS_ENDPOINT_URL_S3 path-style (which
    // object_store does for an endpoint by default) and allows plain HTTP
    // there.
    if let Some(e) = &config.endpoint {
        b = b.with_config(object_store::aws::AmazonS3ConfigKey::S3Endpoint, e);
    }
    if let Some((id, secret)) = &config.access_key {
        b = b.with_access_key_id(id).with_secret_access_key(secret);
    }
    if let Some(r) = &config.region {
        b = b.with_region(r);
    }
    if let Some(r) = &config.retry {
        b = b.with_retry(r.clone());
    }
    let endpoint = config
        .endpoint
        .clone()
        .or_else(|| env("AWS_ENDPOINT_URL_S3"));
    if endpoint.is_some_and(|e| e.starts_with("http://")) {
        b = b.with_allow_http(true);
    }
    b
}

/// The keys and values of section `name` of the INI file at `path` (the
/// format of the shared AWS files).
fn ini_section(path: &std::path::Path, name: &str) -> Option<HashMap<String, String>> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut found = None;
    let mut cur: Option<HashMap<String, String>> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            if let Some(c) = cur.take() {
                found = Some(c);
                break;
            }
            if sec.trim() == name {
                cur = Some(HashMap::new());
            }
            continue;
        }
        if let Some(c) = cur.as_mut()
            && let Some((k, v)) = line.split_once('=')
        {
            c.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    found.or(cur)
}

/// The engine's tokio runtime.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("superdb-s3")
            .enable_all()
            .build()
            .expect("starting the S3 engine's runtime")
    })
}

/// Runs `f` on the engine's runtime and waits for it.  Spawning, rather
/// than the runtime's `block_on`, works from inside another tokio runtime
/// too (a task of the service).
fn run<F>(f: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    wait(runtime().spawn(f))
}

/// Waits for a task of the engine's runtime, resuming its panic if it
/// panicked.
fn wait<T: Send + 'static>(h: JoinHandle<T>) -> T {
    match futures::executor::block_on(h) {
        Ok(v) => v,
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(e) => panic!("the S3 engine's runtime stopped: {e}"),
    }
}

/// The [`Error`] of an object_store error: Go's `fs.ErrNotExist` for a
/// missing object (Go's `s3Err`), [`ErrorKind::Exists`] for a lost
/// conditional write.
fn s3_error(e: object_store::Error) -> Error {
    match e {
        // A missing bucket is reported only when there's a response body
        // to say so (not for HEAD): Go passes the SDK's error through for
        // writes, which are where this shows.
        object_store::Error::NotFound { source, .. }
            if source.to_string().contains("NoSuchBucket") =>
        {
            Error::other("NoSuchBucket: The specified bucket does not exist")
        }
        object_store::Error::NotFound { .. } => Error::not_exist(),
        object_store::Error::AlreadyExists { .. } | object_store::Error::Precondition { .. } => {
            Error::new(ErrorKind::Exists, "file exists")
        }
        // The instance's credentials are the last place object_store looks,
        // as Go's SDK does; failing there is having none.
        e if e.to_string().contains(IMDS) => Error::other(NO_CREDENTIALS),
        e => Error::other(e.to_string()),
    }
}

/// The address of the instance metadata service, whose failure in an
/// error means no credentials were found.
const IMDS: &str = "169.254.169.254";

/// Go's SDK's error when it finds no credentials.
const NO_CREDENTIALS: &str = "NoCredentialProviders: no valid providers in chain. Deprecated.\n\tFor verbose messaging see aws.Config.CredentialsChainVerboseErrors";

fn io_err(e: Error) -> io::Error {
    let kind = match e.kind() {
        ErrorKind::NotExist => io::ErrorKind::NotFound,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, e.message().to_string())
}

impl Engine for S3Engine {
    fn get(&self, uri: &Uri) -> Result<Box<dyn Reader>> {
        let (store, path) = self.locate(uri, "HeadObject")?;
        // Go's NewReader stats the object first, so a missing object fails
        // here rather than on the first read.
        let meta = {
            let (store, path) = (store.clone(), path.clone());
            run(async move { store.head(&path).await }).map_err(s3_error)?
        };
        Ok(Box::new(S3Reader {
            store,
            path,
            size: meta.size,
            etag: Mutex::new(None),
            pos: 0,
            resumed_at: None,
            body: None,
            chunk: Bytes::new(),
        }))
    }

    /// One GET, where [`S3Engine::get`] stats first.  A body that breaks
    /// is read again through [`S3Engine::get`], which resumes it.
    fn get_all(&self, uri: &Uri) -> Result<Vec<u8>> {
        let (store, path) = self.locate(uri, "HeadObject")?;
        let got = run(async move {
            match store.get(&path).await {
                Ok(r) => Ok(r.bytes().await.ok()),
                Err(e) => Err(e),
            }
        })
        .map_err(|e| match e {
            // As from get's stat, where there's no body to name a
            // missing bucket.
            object_store::Error::NotFound { .. } => Error::not_exist(),
            e => s3_error(e),
        })?;
        match got {
            Some(b) => Ok(b.to_vec()),
            None => {
                let mut r = self.get(uri)?;
                let mut b = Vec::new();
                r.read_to_end(&mut b).map_err(super::io_error)?;
                Ok(b)
            }
        }
    }

    fn put(&self, uri: &Uri) -> Result<Box<dyn Writer>> {
        let (store, path) = self.locate(uri, "PutObject")?;
        Ok(Box::new(S3Writer {
            store,
            path,
            buf: Vec::new(),
            upload: None,
            parts: Vec::new(),
            uri: uri.to_string(),
        }))
    }

    fn put_if_not_exists(&self, uri: &Uri, data: &[u8]) -> Result<()> {
        let (store, path) = self.locate(uri, "PutObject")?;
        let payload = PutPayload::from(Bytes::copy_from_slice(data));
        let opts = PutOptions::from(PutMode::Create);
        run(async move { store.put_opts(&path, payload, opts).await })
            .map(|_| ())
            .map_err(|e| match e {
                // What object_store doesn't classify: a request that failed
                // after its retries (a lost connection, a timeout, a 5xx),
                // which may have been written.  (The others are answers:
                // 404, 412, 401, 403 and the like.)
                object_store::Error::Generic { .. } => Error::new(
                    ErrorKind::Uncertain,
                    format!("{uri}: write outcome unknown: {e}"),
                ),
                e => s3_error(e),
            })
    }

    /// One GET, with the object's ETag as its version.
    fn get_versioned(&self, uri: &Uri) -> Result<(Vec<u8>, super::Version)> {
        let (store, path) = self.locate(uri, "HeadObject")?;
        let (b, etag) = run(async move {
            let r = store.get(&path).await?;
            let etag = r.meta.e_tag.clone();
            Ok::<_, object_store::Error>((r.bytes().await?, etag))
        })
        .map_err(|e| match e {
            object_store::Error::NotFound { .. } => Error::not_exist(),
            e => s3_error(e),
        })?;
        let etag = etag.ok_or_else(|| Error::other(format!("{uri}: no ETag")))?;
        Ok((b.to_vec(), super::Version(etag)))
    }

    /// A PUT with `If-Match` on the ETag.  object_store doesn't retry it
    /// on a timeout (it isn't idempotent), but does on a 5xx, a 409 or a
    /// connection lost before the response: a retry of a request that
    /// landed then fails with `Changed`, which the caller checks by
    /// reading the object back.  A request that lands late can only land
    /// on that version.
    fn replace_if(&self, uri: &Uri, data: &[u8], version: &super::Version) -> Result<()> {
        let (store, path) = self.locate(uri, "PutObject")?;
        let payload = PutPayload::from(Bytes::copy_from_slice(data));
        let opts = PutOptions::from(PutMode::Update(object_store::UpdateVersion {
            e_tag: Some(version.0.clone()),
            version: None,
        }));
        run(async move { store.put_opts(&path, payload, opts).await })
            .map(|_| ())
            .map_err(|e| match e {
                object_store::Error::Precondition { .. } => super::changed(uri),
                object_store::Error::Generic { .. } => Error::new(
                    ErrorKind::Uncertain,
                    format!("{uri}: write outcome unknown: {e}"),
                ),
                e => s3_error(e),
            })
    }

    fn delete(&self, uri: &Uri) -> Result<()> {
        let (store, path) = self.locate(uri, "HeadObject")?;
        run(async move {
            // S3 deletes a missing key without complaint; Go heads it
            // first to report it missing.
            store.head(&path).await?;
            store.delete(&path).await
        })
        .map_err(s3_error)
    }

    fn delete_by_prefix(&self, uri: &Uri) -> Result<()> {
        let (store, path) = self.locate_prefix(uri)?;
        run(async move {
            // The key itself, as the file engine removes a file, and then
            // every key under it (every key in the bucket, at its root, as
            // Go's).
            if !path.as_ref().is_empty() {
                match store.delete(&path).await {
                    Ok(()) | Err(object_store::Error::NotFound { .. }) => {}
                    Err(e) => return Err(e),
                }
            }
            let prefix = (!path.as_ref().is_empty()).then_some(&path);
            let locations = store.list(prefix).map(|m| m.map(|m| m.location)).boxed();
            let mut deleted = store.delete_stream(locations);
            while let Some(r) = deleted.next().await {
                match r {
                    Ok(_) | Err(object_store::Error::NotFound { .. }) => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        })
        .map_err(s3_error)
    }

    fn exists(&self, uri: &Uri) -> Result<bool> {
        let (store, path) = self.locate(uri, "HeadObject")?;
        match run(async move { store.head(&path).await }) {
            Ok(_) => Ok(true),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(s3_error(e)),
        }
    }

    fn size(&self, uri: &Uri) -> Result<u64> {
        let (store, path) = self.locate(uri, "HeadObject")?;
        run(async move { store.head(&path).await })
            .map(|m| m.size)
            .map_err(s3_error)
    }

    fn list(&self, uri: &Uri) -> Result<Vec<Info>> {
        let (store, path) = self.locate_prefix(uri)?;
        let res = run(async move {
            let prefix = (!path.as_ref().is_empty()).then_some(&path);
            store.list_with_delimiter(prefix).await
        })
        .map_err(s3_error)?;
        let name = |p: &Path| p.filename().unwrap_or_default().to_string();
        let mut infos: Vec<Info> = res
            .objects
            .iter()
            .map(|m| Info {
                name: name(&m.location),
                size: m.size,
            })
            .chain(res.common_prefixes.iter().map(|p| Info {
                name: name(p),
                size: 0,
            }))
            .collect();
        infos.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(infos)
    }
}

/// An object open for reading (Go's `s3io.Reader`).  Reads stream the
/// object from the read position with one request, which a seek ends;
/// `read_at` makes a ranged request of its own.  Once a response has
/// named the object's version (its ETag), every later request is for that
/// version (`If-Match`).  (Not `get`'s HEAD's: a small object such as a
/// journal's `HEAD` is rewritten all the time, and a reader takes the
/// version its first read finds, as Go's.)
struct S3Reader {
    store: Arc<AmazonS3>,
    path: Path,
    size: u64,
    /// The version read, once a response has named it.
    etag: Mutex<Option<String>>,
    pos: u64,
    /// The position the streaming request last resumed from, after its
    /// connection failed.
    resumed_at: Option<u64>,
    /// The chunks of the streaming request, if one is open.
    body: Option<tokio::sync::mpsc::Receiver<Chunk>>,
    /// What's left of the chunk being read.
    chunk: Bytes,
}

/// What a streaming request delivers.
enum Chunk {
    /// The object's ETag, first, if the response has one.
    Version(String),
    Data(Bytes),
    /// The request failed.
    Refused(object_store::Error),
    /// The response failed partway (after object_store's own retries).
    Broken(object_store::Error),
}

impl S3Reader {
    fn options(&self, range: GetRange) -> GetOptions {
        GetOptions {
            range: Some(range),
            if_match: self.etag.lock().unwrap().clone(),
            ..Default::default()
        }
    }

    /// Starts streaming the object from the read position.  A task pumps
    /// the response into a bounded channel; dropping the channel's
    /// receiver ends the task and the request.
    fn start(&mut self) -> tokio::sync::mpsc::Receiver<Chunk> {
        let (tx, rx) = tokio::sync::mpsc::channel(READ_AHEAD);
        let (store, path) = (self.store.clone(), self.path.clone());
        let opts = self.options(GetRange::Offset(self.pos));
        runtime().spawn(async move {
            let mut stream = match store.get_opts(&path, opts).await {
                Ok(r) => {
                    if let Some(etag) = r.meta.e_tag.clone()
                        && tx.send(Chunk::Version(etag)).await.is_err()
                    {
                        return;
                    }
                    r.into_stream()
                }
                Err(e) => {
                    let _ = tx.send(Chunk::Refused(e)).await;
                    return;
                }
            };
            while let Some(chunk) = stream.next().await {
                let (chunk, more) = match chunk {
                    Ok(b) => (Chunk::Data(b), true),
                    Err(e) => (Chunk::Broken(e), false),
                };
                if tx.send(chunk).await.is_err() || !more {
                    return;
                }
            }
        });
        rx
    }

    /// The error of a failed request: a changed object, or the request's.
    fn refused(&self, e: object_store::Error) -> io::Error {
        match e {
            object_store::Error::Precondition { .. } => {
                io::Error::other(format!("{}: object changed while it was read", self.path))
            }
            e => io_err(s3_error(e)),
        }
    }
}

impl Read for S3Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.chunk.is_empty() {
            if self.pos >= self.size {
                return Ok(0);
            }
            if self.body.is_none() {
                self.body = Some(self.start());
            }
            let rx = self.body.as_mut().expect("body was just started");
            // Not the receiver's blocking_recv, which panics on a thread
            // of another runtime (a task of the service).
            let broken = match futures::executor::block_on(rx.recv()) {
                Some(Chunk::Version(etag)) => {
                    *self.etag.lock().unwrap() = Some(etag);
                    continue;
                }
                Some(Chunk::Data(c)) => {
                    self.chunk = c;
                    continue;
                }
                Some(Chunk::Refused(e)) => {
                    self.body = None;
                    return Err(self.refused(e));
                }
                Some(Chunk::Broken(e)) => io_err(s3_error(e)),
                None => io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("{}: unexpected end of object", self.path),
                ),
            };
            // The response ended before the object did.  Ask again from
            // here, as Go's reader does after a connection reset, unless
            // the last try made no progress.
            self.body = None;
            if self.resumed_at == Some(self.pos) {
                return Err(broken);
            }
            self.resumed_at = Some(self.pos);
        }
        let n = buf.len().min(self.chunk.len());
        buf[..n].copy_from_slice(&self.chunk[..n]);
        self.chunk = self.chunk.slice(n..);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Reader for S3Reader {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if buf.is_empty() || offset >= self.size {
            return Ok(0);
        }
        let end = self.size.min(offset + buf.len() as u64);
        let (store, path) = (self.store.clone(), self.path.clone());
        let opts = self.options(GetRange::Bounded(offset..end));
        let (etag, b) = run(async move {
            let r = store.get_opts(&path, opts).await?;
            let etag = r.meta.e_tag.clone();
            Ok::<_, object_store::Error>((etag, r.bytes().await?))
        })
        .map_err(|e| self.refused(e))?;
        if let Some(etag) = etag {
            self.etag.lock().unwrap().get_or_insert(etag);
        }
        let n = b.len().min(buf.len());
        buf[..n].copy_from_slice(&b[..n]);
        Ok(n)
    }

    fn size(&self) -> Result<u64> {
        Ok(self.size)
    }

    fn seek_to(&mut self, offset: u64) -> io::Result<()> {
        if offset != self.pos {
            self.pos = offset;
            self.body = None;
            self.chunk = Bytes::new();
        }
        Ok(())
    }
}

/// An object being written (Go's `s3io.Writer`): a single put if it's
/// small, else a multipart upload whose parts go up as they fill.  It
/// publishes the object only on [`Writer::close`]; dropped unclosed, it
/// aborts the upload.
struct S3Writer {
    store: Arc<AmazonS3>,
    path: Path,
    buf: Vec<u8>,
    upload: Option<Box<dyn MultipartUpload>>,
    /// The parts in flight, oldest first.
    parts: Vec<JoinHandle<object_store::Result<()>>>,
    uri: String,
}

impl S3Writer {
    /// Sends the buffer as the upload's next part, starting the upload if
    /// need be, and waits while too many parts are in flight.
    fn send_part(&mut self) -> Result<()> {
        if self.upload.is_none() {
            let (store, path) = (self.store.clone(), self.path.clone());
            let up = run(async move { store.put_multipart(&path).await }).map_err(s3_error)?;
            self.upload = Some(up);
        }
        let data = std::mem::take(&mut self.buf);
        let part = self
            .upload
            .as_mut()
            .expect("upload was just started")
            .put_part(PutPayload::from(data));
        self.parts.push(runtime().spawn(part));
        while self.parts.len() >= UPLOAD_CONCURRENCY {
            let h = self.parts.remove(0);
            wait(h).map_err(s3_error)?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        let Some(mut upload) = self.upload.take() else {
            let (store, path) = (self.store.clone(), self.path.clone());
            let data = PutPayload::from(std::mem::take(&mut self.buf));
            return run(async move { store.put(&path, data).await })
                .map(|_| ())
                .map_err(s3_error);
        };
        let mut res = Ok(());
        if !self.buf.is_empty() {
            let data = std::mem::take(&mut self.buf);
            self.parts
                .push(runtime().spawn(upload.put_part(PutPayload::from(data))));
        }
        for h in std::mem::take(&mut self.parts) {
            if let Err(e) = wait(h).map_err(s3_error)
                && res.is_ok()
            {
                res = Err(e);
            }
        }
        if res.is_ok() {
            res = run(async move {
                let r = upload.complete().await;
                if r.is_err() {
                    let _ = upload.abort().await;
                }
                r
            })
            .map(|_| ())
            .map_err(s3_error);
        } else {
            run(async move { upload.abort().await }).ok();
        }
        res
    }

    /// Abandons the write: waits for the parts in flight and aborts the
    /// upload, so S3 keeps none of them.
    fn abandon(&mut self) {
        for h in std::mem::take(&mut self.parts) {
            let _ = wait(h);
        }
        if let Some(mut upload) = self.upload.take() {
            let _ = run(async move { upload.abort().await });
        }
        self.buf.clear();
    }
}

impl Write for S3Writer {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = b.len().min(PART_SIZE - self.buf.len());
        self.buf.extend_from_slice(&b[..n]);
        if self.buf.len() >= PART_SIZE {
            self.send_part()
                .map_err(|e| io::Error::other(format!("{}: {}", self.uri, e.message())))?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Writer for S3Writer {
    fn close(mut self: Box<Self>) -> Result<()> {
        let r = self.finish();
        if r.is_err() {
            self.abandon();
        }
        r
    }
}

impl Drop for S3Writer {
    fn drop(&mut self) {
        self.abandon();
    }
}

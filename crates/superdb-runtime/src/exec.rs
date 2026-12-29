//! Running a query (Go's `runtime/exec`): the environment a query reads
//! its inputs from, and [`Query`], which builds a compiled DAG and pulls
//! its outputs.
//!
//! The environment opens inputs through `superdb_sio::anyio`, which
//! detects the format of an input when it isn't given.  An input is read
//! a batch of values at a time, as the query pulls them, except BSUP,
//! which is read a frame at a time (see [`crate::bsupio`]).

use std::collections::HashMap;
use std::sync::Arc;

use superdb::bsup::ReadAt;
use superdb_dag::Main;
use superdb_sio::anyio::{self, Input, ReadSeek, ReaderOpts};
use superdb_vector::{Any, DynamicValueBuilder};

use crate::bsupio::Pushdown;

use crate::context::{Context, unsupported_error};
use crate::error::{Error, Result};
use crate::op::{Mux, Outputs};
use crate::rungen::{Builder, QueryState};
use crate::vio::{BoxPuller, Puller};
use std::path::Path;
pub use superdb_sio::uri::{Uri, go_abs};

/// The number of values in a batch read from an input (Go's
/// `sbuf.PullerBatchValues`).
const BATCH_VALUES: usize = 100;

/// Where a query's inputs come from (Go's `exec.Environment`).  An input
/// is either a source added with [`Environment::add_source`] (e.g.,
/// "stdio:stdin"), a local file, or an HTTP or HTTPS URL (see
/// [`crate::http`]).
#[derive(Default)]
pub struct Environment {
    sources: HashMap<String, Arc<[u8]>>,
    /// The options of the readers of inputs (Go's `ReaderOpts`), whose
    /// format and delimiter a file scan may override.
    pub reader_opts: ReaderOpts,
    /// Report an input that can't be opened and go on to the next (Go's
    /// `IgnoreOpenErrors`, `super -e=false`).
    pub ignore_open_errors: bool,
    /// Read "stdio:stdin" (and "-"), when no source was added for it,
    /// from this process's standard input, as a stream (as the `super`
    /// command does).  Otherwise it is a file of that name.
    pub stream_stdin: bool,
    /// Refuse local files and standard input that weren't added as
    /// sources, as Go's remote storage engine does (`NewRemoteEngine`,
    /// which Go's compiler for an attached database uses so that a query
    /// can't read the files of the process running it).
    pub remote_only: bool,
    /// The attached database, which builds the operators and functions of
    /// a DAG that read or write it (see [`crate::rungen::Database`]).
    pub db: Option<Arc<dyn crate::rungen::Database>>,
    /// Inputs read into memory by something else that reads them first
    /// (the `super` command's typing of inputs, which may read standard
    /// input to type it while the query compiles), by path.  They're
    /// looked up when an input is opened, after the added sources (Go's
    /// `anyio.Sources`, which the compiler and runtime share).
    pub buffers: Option<Buffers>,
    /// Opens inputs with remote URIs, such as `s3://bucket/key` (Go's
    /// storage engine for those schemes).  Without it they aren't
    /// supported.
    pub remote: Option<Arc<dyn RemoteInputs>>,
    /// Opens inputs that its owner holds, by path, before any other way
    /// but the added sources and buffers (Go's storage engine with files
    /// added by `AddOpenFunc`): the WebAssembly build's inputs, which its
    /// JavaScript caller reads.  It returns `None` for a path it doesn't
    /// have.
    pub opener: Option<Arc<dyn Opener>>,
    /// How to evaluate correlated subqueries, for tests.
    #[doc(hidden)]
    pub subquery_mode: SubqueryMode,
}

/// How correlated subqueries are evaluated.  The results are the same.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SubqueryMode {
    /// A vector at a time where possible.
    #[default]
    Vector,
    /// As [`SubqueryMode::Vector`] but with vectors of one value.
    OneRow,
    /// By running the body's operators for each value.
    Serial,
}

/// The error for an HTTP input in a build without HTTP (the runtime's
/// `http` feature), such as the WebAssembly build for browsers.
#[cfg(not(feature = "http"))]
fn no_http() -> Error {
    Error::new("HTTP inputs are not available in this build of super")
}

/// Opens the inputs an [`Environment`]'s owner holds (see
/// [`Environment::opener`]).
pub trait Opener: Send + Sync {
    /// Opens `path` (as the query gives it, with "-" as "stdio:stdin"),
    /// or returns `None` if it isn't one of the owner's.
    fn open(&self, path: &str) -> Option<Result<Input>>;
}

/// Inputs read into memory, by path, shared by whatever reads them first
/// and the environments that later open them (see
/// [`Environment::buffers`]).
pub type Buffers = Arc<std::sync::Mutex<HashMap<String, Buffer>>>;

/// An input read into memory (see [`Buffers`]).  It's held in chunks of
/// a fixed size, so none is copied as it grows: the copies a growing
/// `Vec` leaves behind stay resident for a while under mimalloc, which
/// raised `super -static`'s peak memory over 91 MB of standard input by
/// about 30 MB.
#[derive(Clone)]
pub struct Buffer(Arc<Vec<Vec<u8>>>);

/// The size of a [`Buffer`]'s chunks.  All but the last are full.
const BUFFER_CHUNK: usize = 1 << 20;

impl Buffer {
    /// Reads `r` to its end.
    pub fn read_from(mut r: impl std::io::Read) -> std::io::Result<Buffer> {
        use std::io::Read as _;
        let mut chunks = Vec::new();
        loop {
            let mut c = Vec::with_capacity(BUFFER_CHUNK);
            (&mut r).take(BUFFER_CHUNK as u64).read_to_end(&mut c)?;
            let full = c.len() == BUFFER_CHUNK;
            if !c.is_empty() {
                chunks.push(c);
            }
            if !full {
                return Ok(Buffer(Arc::new(chunks)));
            }
        }
    }

    /// The number of bytes.
    pub fn len(&self) -> u64 {
        self.0.iter().map(|c| c.len() as u64).sum()
    }

    /// Whether there are no bytes.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether the bytes start with `prefix`.
    pub fn starts_with(&self, prefix: &[u8]) -> bool {
        let mut b = Vec::with_capacity(prefix.len());
        let _ = std::io::Read::read_to_end(
            &mut std::io::Read::take(self.reader(), prefix.len() as u64),
            &mut b,
        );
        b == prefix
    }

    /// A reader of the bytes, from the start.
    pub fn reader(&self) -> BufferReader {
        BufferReader {
            buf: self.clone(),
            len: self.len(),
            pos: 0,
        }
    }
}

/// A [`Buffer`]'s bytes as a seekable reader (as a `Cursor` is).
pub struct BufferReader {
    buf: Buffer,
    len: u64,
    pos: u64,
}

impl std::io::Read for BufferReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.len {
            return Ok(0);
        }
        let chunk = &self.buf.0[(self.pos / BUFFER_CHUNK as u64) as usize];
        let rest = &chunk[(self.pos % BUFFER_CHUNK as u64) as usize..];
        let n = rest.len().min(out.len());
        out[..n].copy_from_slice(&rest[..n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl std::io::Seek for BufferReader {
    fn seek(&mut self, from: std::io::SeekFrom) -> std::io::Result<u64> {
        let (base, off) = match from {
            std::io::SeekFrom::Start(n) => {
                self.pos = n;
                return Ok(n);
            }
            std::io::SeekFrom::End(off) => (self.len, off),
            std::io::SeekFrom::Current(off) => (self.pos, off),
        };
        match base.checked_add_signed(off) {
            Some(pos) => {
                self.pos = pos;
                Ok(pos)
            }
            None => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid seek to a negative or overflowing position",
            )),
        }
    }
}

/// Opens remote inputs for an [`Environment`].  The storage engines that
/// reach them (S3) live in superdb-db, above the runtime.
pub trait RemoteInputs: Send + Sync {
    /// Opens the object `uri` names.  A missing object is the error "file
    /// does not exist", as Go's engines report it; the environment puts
    /// the path in front.
    fn open(&self, uri: &Uri) -> Result<Input>;
}

impl Environment {
    /// Returns an environment with no sources but local files.
    pub fn new() -> Environment {
        Environment::default()
    }

    /// Makes `path` read `bytes` (as Go's in-memory `storage` sources do
    /// for "stdio:stdin" in the ztests).
    pub fn add_source(&mut self, path: &str, bytes: Vec<u8>) {
        self.sources.insert(path.to_string(), bytes.into());
    }

    /// Opens `path` as a reader of `format` (Go's `Environment.Open`),
    /// with `delim`, if it isn't empty, as the CSV delimiter.  Errors,
    /// whether from opening or later from reading, are prefixed with the
    /// path.
    pub fn open(
        &self,
        rctx: &Arc<Context>,
        path: &str,
        format: &str,
        delim: &str,
    ) -> Result<BoxPuller> {
        self.open_pushdown(rctx, path, format, delim, &Pushdown::default())
    }

    /// [`Environment::open`] for a scan with `pushdown`, which a BSUP input
    /// applies as it loads its column frames (see [`crate::bsupio`]).
    /// Other formats read all of their data and leave filtering to the
    /// query.
    pub fn open_pushdown(
        &self,
        rctx: &Arc<Context>,
        path: &str,
        format: &str,
        delim: &str,
        pushdown: &Pushdown,
    ) -> Result<BoxPuller> {
        let path = superdb_sio::uri::input_path(path);
        self.open_reader(rctx, path, format, delim, pushdown)
            .map(|r| Box::new(ErrorPrefix::new(r, path)) as BoxPuller)
            .map_err(|e| e.prefixed(path))
    }

    /// [`Environment::open`] without the path in front of its errors, as
    /// Go's `anyio.Open` reports them (`super db load` prints the path in
    /// front of an open error itself, and none in front of a read error).
    pub fn open_unprefixed(
        &self,
        rctx: &Arc<Context>,
        path: &str,
        format: &str,
    ) -> Result<BoxPuller> {
        let path = superdb_sio::uri::input_path(path);
        self.open_reader(rctx, path, format, "", &Pushdown::default())
    }

    fn open_reader(
        &self,
        rctx: &Arc<Context>,
        path: &str,
        format: &str,
        delim: &str,
        pushdown: &Pushdown,
    ) -> Result<BoxPuller> {
        let buffered = || {
            let b = self.buffers.as_ref()?;
            b.lock().unwrap().get(path).cloned()
        };
        let source = self.sources.get(path).cloned();
        let input = match source
            .map(|b| Ok(Input::from_bytes(b)))
            .or_else(|| buffered().map(|b| Ok(Input::from_seekable(b.reader()))))
            .or_else(|| self.opener.as_ref()?.open(path))
        {
            Some(input) => input?,
            None => match Uri::parse(path).map_err(Error::new)? {
                Uri::File(_) if self.remote_only => {
                    return Err(Error::new("scheme \"file\" not allowed"));
                }
                Uri::Stdio { .. } if self.remote_only => {
                    return Err(Error::new("scheme \"stdio\" not allowed"));
                }
                // HTTP inputs go through the query's HTTP client, which
                // its cancellation stops; other remote inputs (S3) through
                // the storage engines.
                #[cfg(feature = "http")]
                Uri::Remote(r) if r.scheme == "http" || r.scheme == "https" => {
                    Input::from_reader(crate::http::get(Some(rctx), path).map_err(Error::new)?)
                }
                #[cfg(not(feature = "http"))]
                Uri::Remote(r) if r.scheme == "http" || r.scheme == "https" => {
                    return Err(no_http());
                }
                Uri::Remote(r) => match &self.remote {
                    Some(remote) => remote.open(&Uri::Remote(r))?,
                    None => return Err(unsupported_error(&format!("{} input", r.scheme))),
                },
                Uri::Stdio { path, uri } if self.stream_stdin => {
                    Uri::stdio_input(&path, &uri).map_err(Error::new)?;
                    stdin_input()
                }
                Uri::Stdio { .. } => {
                    // Without streaming (as in tests), standard input has
                    // only the bytes given as its source.
                    return Err(Error::new("file does not exist"));
                }
                Uri::File(file) => {
                    let f = std::fs::File::open(&file).map_err(|e| open_error(&file, &e))?;
                    Input::from_seekable(GoFile::new(f, &file))
                }
            },
        };
        self.open_input(rctx, input, format, delim, pushdown)
    }

    /// Opens the reader of `input` in `format` (the environment's if
    /// empty), with `delim`, if it isn't empty, as the CSV delimiter.
    fn open_input(
        &self,
        rctx: &Arc<Context>,
        input: Input,
        format: &str,
        delim: &str,
        pushdown: &Pushdown,
    ) -> Result<BoxPuller> {
        let mut opts = self.reader_opts.clone();
        if !format.is_empty() {
            opts.format = format.to_string();
        }
        // Go's setDelim takes the delimiter's first byte as a rune.
        if let Some(&c) = delim.as_bytes().first() {
            opts.csv.delim = char::from(c);
        }
        // The Parquet reader reads only the columns the query needs, on
        // several threads (its own count: concurrent_readers is BSUP's).
        opts.projection = pushdown.projection.clone();
        opts.parquet_readers = parquet_readers();
        let input = anyio::gunzip(input).map_err(sio_error)?;
        // Go's anyio.NewReader sets the batch size of value readers
        // (sbuf.PullerBatchValues) to -inputcap when it detects the
        // format.
        let batch = if opts.format == "auto" && opts.input_cap != 0 {
            opts.input_cap
        } else {
            BATCH_VALUES
        };
        match anyio::open(&rctx.sctx, input, &opts).map_err(sio_error)? {
            anyio::Opened::Values(reader) => Ok(Box::new(ValuesReader::new(rctx, reader, batch))),
            anyio::Opened::Vectors(reader) => Ok(Box::new(VectorsReader {
                reader: Some(reader),
            })),
            anyio::Opened::Bsup(input) => Ok(Box::new(crate::bsupio::Reader::new(
                rctx,
                input,
                pushdown.clone(),
            )?)),
            anyio::Opened::Json(input) => Ok(Box::new(crate::jsonio::Reader::new(
                rctx,
                input,
                opts.input_cap,
                &opts.json,
                &pushdown.projection,
            ))),
        }
    }
}

impl Environment {
    /// Go's `Environment.OpenHTTP`: sends a request for `url` with
    /// `method`, `headers` and `body` and opens its response, which must
    /// have a 2xx status, as a reader of `format` (the environment's if
    /// empty) with `delim`, if it isn't empty, as the CSV delimiter.  As
    /// in Go, the error of a request that got no response isn't prefixed
    /// with the URL (it has it), and neither are errors reading the
    /// response.
    #[allow(clippy::too_many_arguments)]
    pub fn open_http(
        &self,
        rctx: &Arc<Context>,
        url: &str,
        format: &str,
        delim: &str,
        method: &str,
        headers: Option<&superdb_sio::httpopts::Headers>,
        body: Option<&[u8]>,
        pushdown: &Pushdown,
    ) -> Result<BoxPuller> {
        #[cfg(not(feature = "http"))]
        {
            let _ = (rctx, url, format, delim, method, headers, body, pushdown);
            Err(no_http())
        }
        #[cfg(feature = "http")]
        {
            let resp = crate::http::send(
                Some(rctx),
                &crate::http::Request {
                    url,
                    method,
                    headers,
                    body,
                },
            )
            .map_err(Error::new)?;
            if !(200..=299).contains(&resp.status) {
                return Err(Error::new(format!("{url}: {}", resp.status_text)));
            }
            self.open_input(rctx, Input::from_reader(resp.body), format, delim, pushdown)
                .map_err(|e| e.prefixed(url))
        }
    }
}

/// Go's error for a file that can't be opened, from its local storage
/// engine: "file does not exist" for a missing file (Go's
/// `fs.ErrNotExist`), else Go's `*fs.PathError` ("open path: reason",
/// with the system's reason in Go's lowercase wording), for the path
/// opened (see [`Uri`]).
fn open_error(path: &Path, e: &std::io::Error) -> Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        return Error::new("file does not exist");
    }
    Error::new(format!("open {}: {}", path.display(), go_reason(e)))
}

/// The system's reason for `e` in Go's wording: the C library's message
/// with its first letter in lower case, without the " (os error N)" Rust
/// appends.
fn go_reason(e: &std::io::Error) -> String {
    // Rust refuses a path with a NUL byte itself, where the system call
    // Go makes fails with EINVAL.
    if e.raw_os_error().is_none() && e.kind() == std::io::ErrorKind::InvalidInput {
        return "invalid argument".into();
    }
    let reason = e.to_string();
    let reason = match reason.rfind(" (os error ") {
        Some(i) => &reason[..i],
        None => &reason,
    };
    let mut c = reason.chars();
    match c.next() {
        Some(f) => f.to_lowercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// A local file whose read and seek errors read as Go's `*fs.PathError`
/// for the path it was opened by (e.g., "read /a/b: is a directory"),
/// as Go's local storage engine reports them.
struct GoFile {
    file: std::fs::File,
    name: String,
}

impl GoFile {
    fn new(file: std::fs::File, path: &Path) -> GoFile {
        GoFile {
            file,
            name: path.display().to_string(),
        }
    }

    fn error(&self, op: &str, e: std::io::Error) -> std::io::Error {
        std::io::Error::new(e.kind(), format!("{op} {}: {}", self.name, go_reason(&e)))
    }
}

impl std::io::Read for GoFile {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        self.file.read(b).map_err(|e| self.error("read", e))
    }
}

impl std::io::Seek for GoFile {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.file.seek(pos).map_err(|e| self.error("seek", e))
    }
}

/// Whether `r` is a local file that isn't a regular file, such as a
/// device (e.g., /dev/zero), whose size reads as 0 however much it holds.
pub(crate) fn is_special_file(r: &dyn ReadSeek) -> bool {
    use std::any::Any;
    let any: &dyn Any = r;
    any.downcast_ref::<GoFile>()
        .and_then(|f| f.file.metadata().ok())
        .is_some_and(|m| !m.is_file())
}

/// A seekable input, from its current position, as bytes the BSUP reader
/// reads at offsets.  A local file is read with positional reads (as Go
/// reads it with `ReadAt`), so the reader's threads don't take turns, and
/// bytes in memory are read in place, an input made from a [`ReadAt`]
/// (a remote object: [`superdb::bsup::ReadAtReader`]) is read through
/// it; any other input seeks and reads under a lock.
pub(crate) fn read_at(r: Box<dyn ReadSeek>) -> std::io::Result<Arc<dyn ReadAt>> {
    use std::any::Any;
    use std::io::{Cursor, Seek, SeekFrom};
    let any: &dyn Any = &*r;
    if any.is::<GoFile>() {
        let r: Box<dyn Any> = r;
        let mut f = *r.downcast::<GoFile>().expect("a GoFile");
        let start = f.stream_position()?;
        let end = f.seek(SeekFrom::End(0))?;
        return Ok(Arc::new(GoFileAt {
            size: end.saturating_sub(start),
            start,
            f,
        }));
    }
    if any.is::<Cursor<Arc<[u8]>>>() {
        let r: Box<dyn Any> = r;
        let c = *r.downcast::<Cursor<Arc<[u8]>>>().expect("a Cursor");
        let start = (c.position() as usize).min(c.get_ref().len());
        return Ok(Arc::new(BytesAt {
            start,
            bytes: c.into_inner(),
        }));
    }
    if any.is::<superdb::bsup::ReadAtReader>() {
        let r: Box<dyn Any> = r;
        let (r, start) = r
            .downcast::<superdb::bsup::ReadAtReader>()
            .expect("a ReadAtReader")
            .into_parts();
        if start == 0 {
            return Ok(r);
        }
        let size = r.size()?.saturating_sub(start);
        return Ok(Arc::new(superdb::bsup::Section::new(r, start, size)));
    }
    if any.is::<BufferReader>() {
        let r: Box<dyn Any> = r;
        let r = *r.downcast::<BufferReader>().expect("a BufferReader");
        return Ok(Arc::new(BufferAt {
            start: r.pos.min(r.len),
            size: r.len.saturating_sub(r.pos),
            buf: r.buf,
        }));
    }
    Ok(Arc::new(superdb::bsup::SeekReadAt::new(r)?))
}

/// A [`Buffer`] read at offsets from `start`, for `size` bytes.
struct BufferAt {
    buf: Buffer,
    start: u64,
    size: u64,
}

impl ReadAt for BufferAt {
    fn read_exact_at(&self, mut out: &mut [u8], off: u64) -> std::io::Result<()> {
        if off
            .checked_add(out.len() as u64)
            .is_none_or(|end| end > self.size)
        {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        let mut pos = self.start + off;
        while !out.is_empty() {
            let chunk = &self.buf.0[(pos / BUFFER_CHUNK as u64) as usize];
            let rest = &chunk[(pos % BUFFER_CHUNK as u64) as usize..];
            let n = rest.len().min(out.len());
            out[..n].copy_from_slice(&rest[..n]);
            out = &mut out[n..];
            pos += n as u64;
        }
        Ok(())
    }

    fn size(&self) -> std::io::Result<u64> {
        Ok(self.size)
    }
}

/// A [`GoFile`] read at offsets from `start`, for `size` bytes.
struct GoFileAt {
    f: GoFile,
    start: u64,
    size: u64,
}

impl ReadAt for GoFileAt {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> std::io::Result<()> {
        if off
            .checked_add(buf.len() as u64)
            .is_none_or(|end| end > self.size)
        {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        ReadAt::read_exact_at(&self.f.file, buf, self.start + off).map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                e
            } else {
                self.f.error("read", e)
            }
        })
    }

    fn size(&self) -> std::io::Result<u64> {
        Ok(self.size)
    }
}

/// Bytes in memory from `start`.
struct BytesAt {
    bytes: Arc<[u8]>,
    start: usize,
}

impl ReadAt for BytesAt {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> std::io::Result<()> {
        self.bytes[self.start..].read_exact_at(buf, off)
    }

    fn size(&self) -> std::io::Result<u64> {
        Ok((self.bytes.len() - self.start) as u64)
    }
}

/// The runtime's error for an error of `superdb_sio`.
pub fn sio_error(e: superdb_sio::Error) -> Error {
    if e.is_unsupported() {
        // The message of an unsupported error is what isn't supported.
        let what = e.to_string();
        let what = what
            .strip_prefix("not yet supported by the Rust port: ")
            .unwrap_or(&what);
        return unsupported_error(what);
    }
    Error::new(e.to_string())
}

/// A puller of the values of a reader in batches, which reads them as
/// they're pulled (Go's `sbuf.Dematerializer` over a reader).  Unlike
/// Go's, it returns the values before an error, then the error, rather
/// than dropping the batch they're in.  The values are built in the
/// query's context.
struct ValuesReader {
    rctx: Arc<Context>,
    /// The context of the values' types.
    sctx: superdb::Context,
    /// The reader, until it's read to its end or failed.
    reader: Option<anyio::BoxReader>,
    /// The error that ended the input, to return after the values before
    /// it.
    err: Option<Error>,
    /// The number of values in a batch.
    batch: usize,
}

impl ValuesReader {
    fn new(rctx: &Arc<Context>, reader: anyio::BoxReader, batch: usize) -> ValuesReader {
        ValuesReader {
            rctx: rctx.clone(),
            sctx: rctx.sctx.clone(),
            reader: Some(reader),
            err: None,
            batch,
        }
    }
}

impl Puller for ValuesReader {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.reader = None;
            self.err = None;
            return Ok(None);
        }
        if let Some(err) = self.err.take() {
            return Err(err);
        }
        let Some(reader) = &mut self.reader else {
            return Ok(None);
        };
        let mut b = DynamicValueBuilder::new();
        let mut n = 0;
        while n < self.batch {
            match reader.read() {
                Ok(Some(v)) => {
                    // write_value translates types from self.sctx.
                    b.write_value(&self.sctx, &v);
                    n += 1;
                }
                Ok(None) => {
                    self.reader = None;
                    break;
                }
                Err(e) => {
                    self.reader = None;
                    self.err = Some(sio_error(e));
                    break;
                }
            }
        }
        if n == 0 {
            return match self.err.take() {
                Some(err) => Err(err),
                None => Ok(None),
            };
        }
        Ok(Some(b.build(&self.rctx.sctx)))
    }
}

/// Standard input: seekable if it's a regular file (as Go's `os.Stdin`
/// is, so `-i parquet < f.parquet` reads), else a stream.
fn stdin_input() -> Input {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        // A duplicate of descriptor 0 shares its offset, from which the
        // reader starts.
        if let Ok(fd) = std::io::stdin().as_fd().try_clone_to_owned() {
            let f = std::fs::File::from(fd);
            if f.metadata().is_ok_and(|m| m.is_file()) {
                return Input::from_seekable(f);
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsHandle, AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, GetFileType};
        // A duplicate of the standard input handle shares its file
        // object, so its position, from which the reader starts.  Go's
        // os.File seeks unless GetFileType says a pipe (ESPIPE).
        if let Ok(h) = std::io::stdin().as_handle().try_clone_to_owned() {
            // SAFETY: the handle is open, owned by `h`.
            if unsafe { GetFileType(h.as_raw_handle()) } == FILE_TYPE_DISK {
                return Input::from_seekable(std::fs::File::from(h));
            }
        }
    }
    Input::from_reader(std::io::stdin())
}

/// The threads a Parquet reader decodes row groups on: the CPUs, up to 8.
/// (Go decodes a row group's columns concurrently and, under the
/// optimizer's parallel paths, several row groups at once.)
fn parquet_readers() -> usize {
    // Single-threaded, the Parquet reader reads on its puller's thread.
    if cfg!(feature = "single-thread") {
        return 1;
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8)
}

/// A puller of the vectors of a reader of vectors (the Parquet and Arrow
/// readers), built in the query's context.
struct VectorsReader {
    /// The reader, until it's read to its end or failed.
    reader: Option<anyio::BoxVecReader>,
}

impl Puller for VectorsReader {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.reader = None;
            return Ok(None);
        }
        let Some(reader) = &mut self.reader else {
            return Ok(None);
        };
        match reader.read_vec() {
            Ok(Some(v)) => Ok(Some(v)),
            Ok(None) => {
                self.reader = None;
                Ok(None)
            }
            Err(e) => {
                self.reader = None;
                Err(sio_error(e))
            }
        }
    }
}

/// Prefixes a puller's errors with a path (Go's
/// `errorPrefixConcurrentPuller`).
struct ErrorPrefix {
    puller: BoxPuller,
    prefix: String,
}

impl ErrorPrefix {
    fn new(puller: BoxPuller, prefix: &str) -> ErrorPrefix {
        ErrorPrefix {
            puller,
            prefix: prefix.to_string(),
        }
    }
}

impl Puller for ErrorPrefix {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        self.puller.pull(done).map_err(|e| e.prefixed(&self.prefix))
    }
}

/// A running query (Go's `exec.Query`): it builds a compiled DAG and
/// returns the query's outputs from its mux, each a labeled vector or a
/// labeled end of channel (see [`Mux`]).
pub struct Query {
    rctx: Arc<Context>,
    mux: Mux,
    /// The data objects a delete-where query's deleter matched.
    deletes: Arc<Deletes>,
    /// What the query's functions and materialized queries build, which
    /// they refer to weakly (see [`QueryState`]).
    _state: Option<QueryState>,
    /// What the query's scans have read and skipped.
    progress: Arc<superdb::progress::Meter>,
}

impl Query {
    /// Builds `main` to run in `rctx`, reading inputs from `env`.
    pub fn new(rctx: &Arc<Context>, env: Arc<Environment>, main: &Main) -> Result<Query> {
        let outputs = Arc::new(Outputs::new());
        let mut b = Builder::new(rctx, env, outputs.clone());
        let leaves = b.build(main)?;
        Ok(Query {
            rctx: rctx.clone(),
            mux: Mux::new(rctx, outputs, leaves),
            deletes: b.deletes().clone(),
            _state: b.take_state(),
            progress: b.progress().clone(),
        })
    }

    /// What the query's scans have read and skipped so far (Go's
    /// `Meter.Progress`).
    pub fn progress(&self) -> superdb::progress::Progress {
        self.progress.progress()
    }

    /// The data objects that the query's deleters matched (Go's
    /// `Builder.Deletes`), complete once the query has been pulled to its
    /// end.
    pub fn deletes(&self) -> &Arc<Deletes> {
        &self.deletes
    }
}

/// The IDs of the data objects that the deleters of a delete-where query
/// matched (Go's `sync.Map` of deletes in `rungen.Builder`), which a
/// deleter adds to as it scans and the commit reads at the end.
#[derive(Debug, Default)]
pub struct Deletes(std::sync::Mutex<Vec<superdb_dag::Uuid>>);

impl Deletes {
    /// Adds `id`, unless it's already there.
    pub fn add(&self, id: superdb_dag::Uuid) {
        let mut ids = self.0.lock().unwrap();
        if !ids.contains(&id) {
            ids.push(id);
        }
    }

    /// The IDs added, in the order they were first added.
    pub fn ids(&self) -> Vec<superdb_dag::Uuid> {
        self.0.lock().unwrap().clone()
    }
}

impl Puller for Query {
    /// Returns the next output.  `pull(true)` stops the query by canceling
    /// it, as Go's `Query.Pull` does.  A query that reached a part of the
    /// runtime not ported yet fails (see [`Context::unsupported`]) and is
    /// canceled, so its threads stop.
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.rctx.cancel();
        }
        let res = self.mux.pull(done);
        if let Err(err) = self.rctx.check_unsupported() {
            self.rctx.cancel();
            return Err(err);
        }
        if matches!(res, Ok(None)) && !done {
            // The query is done, so write any changes it hasn't written.
            self.rctx.flush()?;
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A buffer read at offsets, from where its reader was, reads what a
    /// slice of its bytes does, across chunks.
    #[test]
    fn buffer_read_at() {
        use std::io::Seek;
        let bytes: Vec<u8> = (0..(3 * BUFFER_CHUNK + 17))
            .map(|i| (i % 251) as u8)
            .collect();
        let buf = Buffer::read_from(&bytes[..]).unwrap();
        let mut r = buf.reader();
        let start = BUFFER_CHUNK - 3;
        r.seek(std::io::SeekFrom::Start(start as u64)).unwrap();
        let at = read_at(Box::new(r)).unwrap();
        let want = &bytes[start..];
        assert_eq!(at.size().unwrap(), want.len() as u64);
        for (off, n) in [
            (0, 10),
            (0, 2 * BUFFER_CHUNK + 5),
            (BUFFER_CHUNK - 1, 2),
            (want.len() - 4, 4),
            (want.len(), 0),
        ] {
            let mut got = vec![0; n];
            at.read_exact_at(&mut got, off as u64).unwrap();
            assert!(got == want[off..off + n], "{n} bytes at {off}");
        }
        let mut got = [0; 2];
        let err = at.read_exact_at(&mut got, want.len() as u64 - 1);
        assert_eq!(err.unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
    }
}

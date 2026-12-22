//! Output destinations (Go's `sio/emitter` over the local storage
//! engine): standard output or a file, or files split by type or size.

use std::collections::HashMap;
use std::io::{self, BufWriter, Write};
use std::sync::{Arc, Mutex};

use superdb::{Context, Value};
use superdb_sio::anyio::{self, BoxWriter, WriterOpts};
use superdb_sio::uri::Uri;
use superdb_vector::Any;

use crate::goerr;

/// A destination for a query's output values (Go's `vio.PushCloser`).
pub trait Output {
    /// Writes a value.
    fn write(&mut self, val: &Value) -> Result<(), String>;
    /// Writes the values of one batch (a vector, in Go).
    fn write_batch(&mut self, vals: &[Value]) -> Result<(), String> {
        for v in vals {
            self.write(v)?;
        }
        Ok(())
    }
    /// Writes the values of a vector (Go's `Push`).
    fn push(&mut self, vec: &Any) -> Result<(), String>;
    /// Flushes and ends the output.  Called once, after the last write.
    fn close(&mut self) -> Result<(), String>;
}

/// The error of a writer, as the runtime reports it.
fn sio_err(e: superdb_sio::Error) -> String {
    superdb_runtime::exec::sio_error(e).to_string()
}

/// A writer of `opts.format` to a byte stream.
struct WriterOutput {
    writer: BoxWriter<'static>,
}

impl Output for WriterOutput {
    fn write(&mut self, val: &Value) -> Result<(), String> {
        self.writer.write(val).map_err(sio_err)
    }

    fn write_batch(&mut self, vals: &[Value]) -> Result<(), String> {
        self.writer.write_batch(vals).map_err(sio_err)
    }

    fn push(&mut self, vec: &Any) -> Result<(), String> {
        self.writer.push(vec).map_err(sio_err)
    }

    fn close(&mut self) -> Result<(), String> {
        self.writer.close().map_err(sio_err)
    }
}

/// The stream under a writer, shared so that closing the writer can
/// flush it (Go's writers close, and so flush, their output on close;
/// superdb-sio's writers needn't flush the stream under them).
#[derive(Clone)]
struct Shared(Arc<Mutex<Box<dyn Write + Send>>>);

impl Write for Shared {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.lock().unwrap().flush()
    }
}

/// A writer that flushes the stream under it when closed, and then
/// finishes it, if it must be finished (an S3 upload).
struct FlushingOutput {
    inner: WriterOutput,
    stream: Shared,
    finish: Option<Finish>,
}

/// Publishes a stream's output, once it's flushed (Go's `Close` of an
/// S3 writer, which completes the upload), or given false abandons it.
type Finish = Box<dyn FnOnce(bool) -> Result<(), String> + Send>;

/// An output stream opened by [`open_uri`].
struct Opened {
    stream: Box<dyn Write + Send>,
    /// Whether it's standard output on a terminal.
    is_tty: bool,
    /// How to publish what was written, for a stream that must be
    /// finished.  Dropped unfinished, such a stream publishes nothing.
    finish: Option<Finish>,
}

impl Opened {
    fn plain(stream: Box<dyn Write + Send>, is_tty: bool) -> Opened {
        Opened {
            stream,
            is_tty,
            finish: None,
        }
    }
}

/// An object being written by a storage engine (S3), as a stream.  The
/// object is published by the [`Finish`] that [`RemoteStream::new`]
/// returns; dropping both without finishing abandons the write.
struct RemoteStream {
    writer: Arc<Mutex<Option<Box<dyn superdb_db::storage::Writer>>>>,
}

impl RemoteStream {
    fn new(w: Box<dyn superdb_db::storage::Writer>) -> (RemoteStream, Finish) {
        let writer = Arc::new(Mutex::new(Some(w)));
        let shared = writer.clone();
        let finish: Finish = Box::new(move |publish| {
            let w = shared.lock().unwrap().take();
            match w {
                // Go's error from closing an S3 writer has no path.
                Some(w) if publish => w.close().map_err(|e| e.to_string()),
                // Dropping the writer abandons its upload.
                _ => Ok(()),
            }
        });
        (RemoteStream { writer }, finish)
    }
}

impl Write for RemoteStream {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        match self.writer.lock().unwrap().as_mut() {
            Some(w) => w.write(b),
            None => Err(io::Error::other("write after close")),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Output for FlushingOutput {
    fn write(&mut self, val: &Value) -> Result<(), String> {
        self.inner.write(val)
    }

    fn write_batch(&mut self, vals: &[Value]) -> Result<(), String> {
        self.inner.write_batch(vals)
    }

    fn push(&mut self, vec: &Any) -> Result<(), String> {
        self.inner.push(vec)
    }

    fn close(&mut self) -> Result<(), String> {
        let res = self.inner.close().and_then(|()| {
            self.stream
                .flush()
                .map_err(|e| format!("write: {}", goerr::errno_text(&e)))
        });
        let Some(f) = self.finish.take() else {
            return res;
        };
        if let Err(e) = res {
            f(false)?;
            return Err(e);
        }
        if crate::signals::signaled() {
            // A signal canceled the query: abandon the upload, leaving any
            // object already at the key as it was.  (Go's S3 upload runs
            // under the canceled context and fails.)  A local file, as
            // Go's, keeps what was written.
            f(false)?;
            return Err("context canceled".to_string());
        }
        f(true)
    }
}

/// Opens the output `path` names (standard output if it's empty) for
/// writing, as Go's storage engines do, with their errors.
fn open_stream(path: &str) -> Result<Opened, String> {
    if path.is_empty() {
        return open_stdio(false);
    }
    open_uri(&Uri::parse(path)?)
}

/// Opens an output by its URI (see `superdb_runtime::uri`): a local file,
/// standard output or error, or an object in S3.
fn open_uri(uri: &Uri) -> Result<Opened, String> {
    let path = match uri {
        Uri::Remote(r) if r.scheme == "s3" => {
            use superdb_db::storage::{Engine, S3Engine};
            // One engine (and so one client per bucket) for every output,
            // as -split opens many.
            static S3: std::sync::OnceLock<S3Engine> = std::sync::OnceLock::new();
            let w = S3
                .get_or_init(S3Engine::new)
                .put(uri)
                .map_err(|e| e.to_string())?;
            let (stream, finish) = RemoteStream::new(w);
            return Ok(Opened {
                stream: Box::new(stream),
                is_tty: false,
                finish: Some(finish),
            });
        }
        Uri::Remote(r) => return Err(crate::unsupported(&format!("{} output", r.scheme))),
        Uri::Stdio { path, .. } => return open_stdio(Uri::stdio_output(path)?),
        Uri::File(p) => p,
    };
    // Go's checkPath: make the file's directory.
    let dir = goerr::dir(path);
    if dir.as_os_str() != "." {
        goerr::mkdir_all(&dir)?;
    }
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(|e| goerr::file_error("open", path, &e))?;
    Ok(Opened::plain(Box::new(f), false))
}

/// Opens standard error (if `stderr`) or standard output, and says
/// whether it's standard output on a terminal.
fn open_stdio(stderr: bool) -> Result<Opened, String> {
    // A duplicate of the descriptor (a handle on Windows), so the file
    // can own it.
    #[cfg(unix)]
    let fd = {
        use std::os::fd::AsFd;
        if stderr {
            io::stderr().as_fd().try_clone_to_owned()
        } else {
            io::stdout().as_fd().try_clone_to_owned()
        }
    };
    #[cfg(windows)]
    let fd = {
        use std::os::windows::io::AsHandle;
        if stderr {
            io::stderr().as_handle().try_clone_to_owned()
        } else {
            io::stdout().as_handle().try_clone_to_owned()
        }
    };
    let fd = fd.map_err(|e| e.to_string())?;
    let is_tty = !stderr && crate::terminal::stdout_is_terminal();
    Ok(Opened::plain(Box::new(std::fs::File::from(fd)), is_tty))
}

/// Go's `NewFileFromPath`: a writer to standard output (`path` empty) or
/// the output `path` names, buffered unless `unbuffered` or the output is
/// a terminal.
pub fn open_file(
    sctx: &Context,
    path: &str,
    unbuffered: bool,
    opts: &WriterOpts,
) -> Result<Box<dyn Output>, String> {
    buffered_writer(sctx, open_stream(path)?, unbuffered, opts)
}

/// A writer to `stream`, buffered unless `unbuffered` or it's a
/// terminal.
fn buffered_writer(
    sctx: &Context,
    opened: Opened,
    unbuffered: bool,
    opts: &WriterOpts,
) -> Result<Box<dyn Output>, String> {
    let Opened {
        stream,
        is_tty,
        finish,
    } = opened;
    let stream: Box<dyn Write + Send> = if !unbuffered && !is_tty {
        Box::new(BufWriter::with_capacity(64 * 1024, stream))
    } else {
        stream
    };
    open_writer(sctx, stream, finish, opts)
}

fn open_writer(
    sctx: &Context,
    stream: Box<dyn Write + Send>,
    finish: Option<Finish>,
    opts: &WriterOpts,
) -> Result<Box<dyn Output>, String> {
    let shared = Shared(Arc::new(Mutex::new(stream)));
    let writer = anyio::new_writer(sctx, shared.clone(), opts).map_err(sio_err)?;
    Ok(Box::new(FlushingOutput {
        inner: WriterOutput { writer },
        stream: shared,
        finish,
    }))
}

/// Go's `NewFileFromPath` for the `db` format (Go's `sio/dbio`, which
/// `anyio` can't name since superdb-client depends on superdb-sio): the
/// database's values in lines for people, others as SUP.
pub fn open_db_file(
    sctx: &Context,
    path: &str,
    unbuffered: bool,
    opts: superdb_client::dbio::WriterOpts,
) -> Result<Box<dyn Output>, String> {
    let Opened {
        stream,
        is_tty,
        finish,
    } = open_stream(path)?;
    let stream: Box<dyn Write + Send> = if !unbuffered && !is_tty {
        Box::new(BufWriter::with_capacity(64 * 1024, stream))
    } else {
        stream
    };
    let shared = Shared(Arc::new(Mutex::new(stream)));
    let writer: BoxWriter<'static> = Box::new(DbWriter {
        sctx: sctx.clone(),
        writer: superdb_client::dbio::Writer::new(shared.clone(), opts),
    });
    Ok(Box::new(FlushingOutput {
        inner: WriterOutput { writer },
        stream: shared,
        finish,
    }))
}

/// Go's `defuser` around a `dbio.Writer`.
struct DbWriter {
    sctx: Context,
    writer: superdb_client::dbio::Writer<Shared>,
}

impl superdb_sio::Writer for DbWriter {
    fn write(&mut self, val: &Value) -> Result<(), superdb_sio::Error> {
        let val = val
            .defuse(&self.sctx)
            .map_err(|e| superdb_sio::Error::new(e.to_string()))?;
        superdb_sio::Writer::write(&mut self.writer, &val)
    }

    fn close(&mut self) -> Result<(), superdb_sio::Error> {
        superdb_sio::Writer::close(&mut self.writer)
    }
}

/// Go's `sio.Extension`: the file extension of an output format, or ""
/// for a format `-split` can't write.
fn extension(format: &str) -> &'static str {
    match format {
        "bsup" => ".bsup",
        "csv" => ".csv",
        "json" => ".json",
        "parquet" => ".parquet",
        "sup" => ".sup",
        "zeek" => ".log",
        _ => "",
    }
}

/// The `-split` directory, resolved as Go's `storage.ParseURI` does.
fn split_dir(dir: &str) -> Result<Uri, String> {
    Uri::parse(dir).map_err(|e| format!("-split option: {e}"))
}

/// Go's `emitter.Split`: one file per type in a directory, named by the
/// order in which types first appear (`0.sup`, `1.sup`, ..., after
/// `prefix-` if a prefix is given).
pub struct Split {
    sctx: Context,
    /// The directory, resolved as Go's `storage.ParseURI` does.
    dir: Uri,
    prefix: String,
    unbuffered: bool,
    ext: &'static str,
    opts: WriterOpts,
    /// Writers by type (keyed by the type's SUP text).
    writers: HashMap<String, Box<dyn Output>>,
}

impl Split {
    /// Go's `NewSplit`.
    pub fn new(
        sctx: &Context,
        dir: &str,
        prefix: &str,
        unbuffered: bool,
        opts: WriterOpts,
    ) -> Result<Split, String> {
        let dir = split_dir(dir)?;
        let ext = extension(&opts.format);
        if ext.is_empty() {
            return Err(format!("unknown format: {}", opts.format));
        }
        Ok(Split {
            sctx: sctx.clone(),
            dir,
            prefix: if prefix.is_empty() {
                String::new()
            } else {
                format!("{prefix}-")
            },
            unbuffered,
            ext,
            opts,
            writers: HashMap::new(),
        })
    }
}

impl Output for Split {
    fn write(&mut self, val: &Value) -> Result<(), String> {
        self.write_batch(std::slice::from_ref(val))
    }

    /// Go pushes each type's values in a vector to that type's file, the
    /// types in the order they first appear (a dynamic vector's order).
    fn write_batch(&mut self, vals: &[Value]) -> Result<(), String> {
        let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
        for val in vals {
            let typ = val.try_typ(&self.sctx).map_err(|e| e.to_string())?;
            let key = superdb::sup::format_type(&typ);
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some((_, g)) => g.push(val.clone()),
                None => groups.push((key, vec![val.clone()])),
            }
        }
        for (key, group) in groups {
            self.output(key)?.write_batch(&group)?;
        }
        Ok(())
    }

    /// Go's `Split.Push`: each vector of a dynamic vector goes to the file
    /// of its type.
    fn push(&mut self, vec: &Any) -> Result<(), String> {
        match vec {
            Any::Dynamic(d) => {
                for v in &d.values {
                    self.push(v)?;
                }
                Ok(())
            }
            // A dynamic vector under a view or other wrapper, which Go
            // pushes down: its values go to their types' files in batches.
            _ if superdb_vector::type_at_is_dynamic(vec) => {
                self.write_batch(&superdb_vector::to_values(vec).map_err(|e| e.to_string())?)
            }
            _ => self.lookup_output(&vec.typ())?.push(vec),
        }
    }

    fn close(&mut self) -> Result<(), String> {
        let mut err = Ok(());
        for w in self.writers.values_mut() {
            if let Err(e) = w.close() {
                err = Err(e);
            }
        }
        err
    }
}

impl Split {
    /// Go's `lookupOutput`: the writer of values of type `typ`.
    fn lookup_output(
        &mut self,
        typ: &superdb_vector::types::Type,
    ) -> Result<&mut Box<dyn Output>, String> {
        self.output(superdb_vector::types::format_type(typ))
    }

    /// The writer of values whose type's SUP text is `key`, made for the
    /// first value of its type.
    fn output(&mut self, key: String) -> Result<&mut Box<dyn Output>, String> {
        if !self.writers.contains_key(&key) {
            let name = format!("{}{}{}", self.prefix, self.writers.len(), self.ext);
            let stream = open_uri(&self.dir.join(&name))?;
            let w = buffered_writer(&self.sctx, stream, self.unbuffered, &self.opts)?;
            self.writers.insert(key.clone(), w);
        }
        Ok(self.writers.get_mut(&key).expect("writer made"))
    }
}

/// A count of bytes written, shared with the writer that counts them.
type ByteCount = Arc<Mutex<u64>>;

/// Counts the bytes written through it (Go's `countingWriteCloser`).
struct Counting {
    inner: Box<dyn Write + Send>,
    n: Arc<Mutex<u64>>,
}

impl Write for Counting {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(b)?;
        *self.n.lock().unwrap() += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Go's `emitter.sizeSplitter`: sequentially numbered files, starting a
/// new one once the current one has at least `size` bytes.
pub struct SizeSplitter {
    sctx: Context,
    /// The directory, resolved as Go's `storage.ParseURI` does.
    dir: Uri,
    prefix: String,
    opts: WriterOpts,
    size: u64,
    ext: &'static str,
    seq: usize,
    /// The current file's writer and its byte count.
    current: Option<(Box<dyn Output>, ByteCount)>,
}

impl SizeSplitter {
    /// Go's `NewSizeSplitter`.
    pub fn new(
        sctx: &Context,
        dir: &str,
        prefix: &str,
        opts: WriterOpts,
        size: u64,
    ) -> Result<SizeSplitter, String> {
        let dir = split_dir(dir)?;
        let ext = extension(&opts.format);
        if ext.is_empty() {
            return Err(format!("unknown format: {}", opts.format));
        }
        Ok(SizeSplitter {
            sctx: sctx.clone(),
            dir,
            prefix: if prefix.is_empty() {
                String::new()
            } else {
                format!("{prefix}-")
            },
            opts,
            size,
            ext,
            seq: 0,
            current: None,
        })
    }

    fn next_file(&mut self) -> Result<(), String> {
        let name = format!("{}{}{}", self.prefix, self.seq, self.ext);
        self.seq += 1;
        let opened = open_uri(&self.dir.join(&name))?;
        let n = Arc::new(Mutex::new(0));
        let counting = Counting {
            inner: opened.stream,
            n: n.clone(),
        };
        let w = open_writer(&self.sctx, Box::new(counting), opened.finish, &self.opts)?;
        self.current = Some((w, n));
        Ok(())
    }
}

impl Output for SizeSplitter {
    fn write(&mut self, val: &Value) -> Result<(), String> {
        self.write_batch(std::slice::from_ref(val))
    }

    /// Go checks the size after each pushed vector, so a batch goes to
    /// one file.
    fn write_batch(&mut self, vals: &[Value]) -> Result<(), String> {
        if self.current.is_none() {
            self.next_file()?;
        }
        let (w, n) = self.current.as_mut().expect("file open");
        w.write_batch(vals)?;
        if *n.lock().unwrap() >= self.size {
            w.close()?;
            self.current = None;
        }
        Ok(())
    }

    /// Go's `sizeSplitter.Push`.
    fn push(&mut self, vec: &Any) -> Result<(), String> {
        if self.current.is_none() {
            self.next_file()?;
        }
        let (w, n) = self.current.as_mut().expect("file open");
        w.push(vec)?;
        if *n.lock().unwrap() >= self.size {
            w.close()?;
            self.current = None;
        }
        Ok(())
    }

    fn close(&mut self) -> Result<(), String> {
        match self.current.take() {
            Some((mut w, _)) => w.close(),
            None => Ok(()),
        }
    }
}

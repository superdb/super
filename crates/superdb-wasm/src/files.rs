//! A query's inputs: bytes in memory, or files that JavaScript reads for
//! the engine a piece at a time (Go's `storage.InternalEngine`, with
//! inputs added by `AddBytes` and `AddOpenFunc`).

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;

use js_sys::{Function, Promise, Uint8Array};
use superdb_runtime::exec::Opener;
use superdb_sio::anyio::Input;
use wasm_bindgen::{JsCast, JsValue};

/// Bytes in memory, shared.  (A `Vec` behind an `Arc` rather than an
/// `Arc<[u8]>`, which would copy a file read into a `Vec`.)
#[derive(Clone)]
pub struct Bytes(pub Arc<Vec<u8>>);

impl From<Vec<u8>> for Bytes {
    fn from(v: Vec<u8>) -> Bytes {
        Bytes(Arc::new(v))
    }
}

impl AsRef<[u8]> for Bytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl std::ops::Deref for Bytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

/// A JavaScript value that Rust may treat as `Send` and `Sync`.  The
/// module is built without threads (no `atomics` target feature), so
/// every value lives and dies on the one thread there is.
pub struct Local<T>(pub T);

// SAFETY: there is only one thread (see the check below).
unsafe impl<T> Send for Local<T> {}
// SAFETY: as for Send.
unsafe impl<T> Sync for Local<T> {}

#[cfg(target_feature = "atomics")]
compile_error!("superdb-wasm assumes one thread: JavaScript values are shared as if Send");

/// A file that JavaScript reads with `read(offset, length)`, which
/// returns a `Uint8Array` of the file's bytes from `offset` (fewer only at
/// the end of the file), as `FileReaderSync` does in a worker.
pub struct JsFile {
    pub size: u64,
    read: Local<Function>,
    /// Its read function is known to return bytes (not a promise).
    sync: std::sync::atomic::AtomicBool,
    /// The whole file, once read into memory (for a read function that
    /// returns a promise).  It belongs to the file, so every run that
    /// has the file (setInputs's, and each run's own copy of them)
    /// shares it.
    buffered: std::sync::OnceLock<Bytes>,
    /// The read into memory under way, which a run that needs the file
    /// while another reads it waits for rather than reading it again.
    pub loading: Local<std::cell::RefCell<Option<Promise>>>,
}

/// What a read function returned: bytes, or a promise of them.
pub enum Read0 {
    Bytes(Uint8Array),
    Promise(Promise),
}

impl JsFile {
    pub fn new(size: u64, read: Function) -> JsFile {
        JsFile {
            size,
            read: Local(read),
            sync: std::sync::atomic::AtomicBool::new(false),
            buffered: std::sync::OnceLock::new(),
            loading: Local(std::cell::RefCell::new(None)),
        }
    }

    /// The file's bytes, if it has been read into memory.
    pub fn buffered(&self) -> Option<&Bytes> {
        self.buffered.get()
    }

    /// Keeps the file's bytes, read into memory.
    pub fn set_buffered(&self, b: Bytes) {
        let _ = self.buffered.set(b);
    }

    /// Whether the read function is known to return bytes.
    pub fn is_sync(&self) -> bool {
        self.sync.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_sync(&self) {
        self.sync.store(true, std::sync::atomic::Ordering::Relaxed)
    }

    /// Calls the read function.
    pub fn call(&self, off: u64, len: usize) -> Result<Read0, String> {
        let v = self
            .read
            .0
            .call2(
                &JsValue::NULL,
                &JsValue::from_f64(off as f64),
                &JsValue::from_f64(len as f64),
            )
            .map_err(read_error)?;
        if let Some(p) = v.dyn_ref::<Promise>() {
            return Ok(Read0::Promise(p.clone()));
        }
        // A thenable that isn't a Promise of this realm.
        if v.is_object()
            && js_sys::Reflect::get(&v, &"then".into())
                .map(|t| t.is_function())
                .unwrap_or(false)
        {
            return Ok(Read0::Promise(Promise::resolve(&v)));
        }
        match v.dyn_into::<Uint8Array>() {
            Ok(b) => Ok(Read0::Bytes(b)),
            Err(_) => Err(
                "couldn't read this file: read returned neither a Uint8Array nor a Promise".into(),
            ),
        }
    }

    /// Reads `buf.len()` bytes at `off` (fewer at the end of the file)
    /// with a read function that returns bytes.
    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<usize> {
        if off >= self.size {
            return Ok(0);
        }
        // In u64: on wasm32 a usize can't hold the size of a file over
        // 4 GiB.
        let want = (buf.len() as u64).min(self.size - off) as usize;
        let b = match self.call(off, want).map_err(io::Error::other)? {
            Read0::Bytes(b) => b,
            Read0::Promise(_) => {
                return Err(io::Error::other(
                    "internal error: an input whose read function returns a promise wasn't read into memory",
                ));
            }
        };
        let n = (b.length() as usize).min(want);
        if n < want {
            return Err(io::Error::other(
                "the browser returned less of this file than it should have; if it has changed since it was opened, open it again",
            ));
        }
        b.subarray(0, n as u32).copy_to(&mut buf[..n]);
        Ok(n)
    }
}

/// The error for an exception thrown by a read function, as SuperLens's
/// Go engine words it.
pub fn read_error(e: JsValue) -> String {
    let get = |k: &str| {
        js_sys::Reflect::get(&e, &k.into())
            .ok()
            .and_then(|v| v.as_string())
    };
    match (get("name"), get("message")) {
        // The browser throws a NotReadableError when the file has changed
        // since it was opened.
        (Some(n), _) if n == "NotReadableError" => {
            "the browser can no longer read this file; if it has changed since it was opened, open it again".into()
        }
        (_, Some(m)) => format!("the browser couldn't read this file: {m}"),
        _ => format!(
            "couldn't read this file: {}",
            e.as_string().unwrap_or_else(|| format!("{e:?}"))
        ),
    }
}

/// A [`JsFile`] as a reader that seeks.  Formats read from start to end
/// ask for a few KB at a time, so it reads ahead (each call into
/// JavaScript has a cost).  Parquet and BSUP seek.
pub struct JsReader {
    file: Arc<JsFile>,
    /// The position of the next read.
    off: u64,
    ahead: Vec<u8>,
    /// The unread part of `ahead`, which starts at `off`.
    start: usize,
    end: usize,
}

const READ_AHEAD: usize = 1 << 20;

impl JsReader {
    pub fn new(file: Arc<JsFile>) -> JsReader {
        JsReader {
            file,
            off: 0,
            ahead: Vec::new(),
            start: 0,
            end: 0,
        }
    }
}

impl Read for JsReader {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        if self.start == self.end {
            // A read as large as the read-ahead goes straight to the file.
            if b.len() >= READ_AHEAD {
                // What was read ahead no longer starts at off.
                self.start = 0;
                self.end = 0;
                let n = self.file.read_at(b, self.off)?;
                self.off += n as u64;
                return Ok(n);
            }
            if self.ahead.is_empty() {
                let n = (READ_AHEAD as u64).min(self.file.size).max(1) as usize;
                self.ahead = vec![0; n];
            }
            let mut ahead = std::mem::take(&mut self.ahead);
            let n = self.file.read_at(&mut ahead, self.off);
            self.ahead = ahead;
            self.start = 0;
            // On an error, keep nothing (start == end == 0).
            self.end = 0;
            self.end = n?;
            if self.end == 0 {
                return Ok(0);
            }
        }
        let n = b.len().min(self.end - self.start);
        b[..n].copy_from_slice(&self.ahead[self.start..self.start + n]);
        self.start += n;
        self.off += n as u64;
        Ok(n)
    }
}

impl Seek for JsReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let off = match pos {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => self.off.checked_add_signed(d),
            SeekFrom::End(d) => self.file.size.checked_add_signed(d),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "negative position"))?;
        // Keep what was read ahead if the new position is in it.
        let ahead_start = self.off - self.start as u64;
        if off >= ahead_start && off < ahead_start + self.end as u64 && self.end > 0 {
            self.start = (off - ahead_start) as usize;
        } else {
            self.start = 0;
            self.end = 0;
        }
        self.off = off;
        Ok(off)
    }
}

/// An input's data.
#[derive(Clone)]
pub enum Data {
    Bytes(Bytes),
    Js(Arc<JsFile>),
}

impl Data {
    /// The data in memory if a file was read into it.
    fn resolved(&self) -> Data {
        match self {
            Data::Js(f) => match f.buffered() {
                Some(b) => Data::Bytes(b.clone()),
                None => self.clone(),
            },
            Data::Bytes(_) => self.clone(),
        }
    }

    /// The input, from its start.
    pub fn input(&self) -> Input {
        match &self.resolved() {
            Data::Bytes(b) => Input::from_bytes(b.clone()),
            Data::Js(f) => Input::from_seekable(JsReader::new(f.clone())),
        }
    }

    /// Reads `buf.len()` bytes at `off`.
    pub fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        match &self.resolved() {
            Data::Bytes(b) => {
                let end = off
                    .checked_add(buf.len() as u64)
                    .filter(|&e| e <= b.len() as u64)
                    .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
                buf.copy_from_slice(&b[off as usize..end as usize]);
                Ok(())
            }
            Data::Js(f) => {
                if f.read_at(buf, off)? < buf.len() {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                Ok(())
            }
        }
    }

    pub fn size(&self) -> u64 {
        match self {
            Data::Bytes(b) => b.len() as u64,
            Data::Js(f) => f.size,
        }
    }
}

/// A query's inputs, by path.  Inputs that a query names (`from
/// 'data.json'`) are found by name, with or without a leading slash or
/// `file://`, as Go's engine finds them under the root directory, the
/// working directory of SuperLens's engine.
#[derive(Clone, Default)]
pub struct Files {
    /// The inputs in the order given, under their unique names.
    pub files: Vec<(String, Data)>,
    /// Standard input ("stdio:stdin"), for the book's playground.
    pub stdin: Option<Bytes>,
}

/// The key of a path among the inputs.
pub fn key(path: &str) -> &str {
    let p = path.strip_prefix("file://").unwrap_or(path);
    let p = p.trim_start_matches('/');
    p.strip_prefix("./").unwrap_or(p)
}

/// Whether `path` names something other than a file (a URL with a
/// scheme, or standard input).
pub(crate) fn is_remote(path: &str) -> bool {
    if path == "-" || path.starts_with("stdio:") {
        return true;
    }
    match path.find("://") {
        Some(i) => &path[..i] != "file",
        None => false,
    }
}

impl Files {
    pub fn get(&self, path: &str) -> Option<&Data> {
        let k = key(path);
        self.files.iter().find(|(n, _)| key(n) == k).map(|(_, d)| d)
    }

    /// The paths of the inputs, for the scan a query without a from
    /// starts with: absolute, as Go's SuperLens engine registers them (its
    /// storage layer resolves a name against the root), so errors name
    /// "/data.json" as Go's do.
    pub fn paths(&self) -> Vec<String> {
        self.files.iter().map(|(n, _)| format!("/{n}")).collect()
    }

    /// Adds `data` under `name` made unique among the inputs (Go's
    /// SuperLens `uniquePath`): "data.json", then "data (2).json", ....
    pub fn add(&mut self, name: &str, data: Data) -> String {
        let name = name.replace('\\', "/");
        let name = name.trim_start_matches('/');
        let name = if name.is_empty() { "input" } else { name };
        let mut k = 1;
        loop {
            let candidate = if k == 1 {
                name.to_string()
            } else {
                // Number the name before its extension, which decides
                // its format (e.g., "data (2).json.gz").
                let stem = name.strip_suffix(".gz").unwrap_or(name);
                let base = stem.rsplit('/').next().unwrap_or(stem);
                let ext_len = base
                    .rfind('.')
                    .filter(|&i| i > 0)
                    .map_or(0, |i| base.len() - i)
                    + (name.len() - stem.len());
                let (head, ext) = name.split_at(name.len() - ext_len);
                format!("{head} ({k}){ext}")
            };
            if self.get(&candidate).is_none() {
                self.files.push((candidate.clone(), data));
                return candidate;
            }
            k += 1;
        }
    }
}

impl Opener for Local<Files> {
    fn open(&self, path: &str) -> Option<superdb_runtime::Result<Input>> {
        if path == "stdio:stdin" || path == "-" {
            return self
                .0
                .stdin
                .as_ref()
                .map(|b| Ok(Input::from_bytes(b.clone())));
        }
        if is_remote(path) {
            return None;
        }
        Some(match self.0.get(path) {
            Some(d) => Ok(d.input()),
            None => Err(superdb_runtime::Error::new("file does not exist")),
        })
    }
}

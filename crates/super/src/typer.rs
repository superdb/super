//! Typing inputs at compile time (Go's `anyio.Sources` and
//! `Source.Type`), which the compiler asks for through its
//! [`FileTyper`] hook.
//!
//! Without `-static`, an input has a type only if it's a regular local
//! file in a format that knows its type: BSUP, from the fused types in
//! its super footers, SUP, by reading its values, and Parquet and Arrow,
//! from their schemas.  Other inputs are dynamically typed.  With `-static`, every input is typed, if
//! necessary by reading all of its values, and an input that can be read
//! only once (standard input, a pipe) is first read into memory, which
//! the runtime then reads instead (see [`Sources::buffers`]).

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};

use std::path::Path;
use superdb::{Context, Fuser, Type};
use superdb_compiler::compiler::FileTyper;
use superdb_runtime::exec::{Buffer, Buffers};
use superdb_sio::anyio::{self, Input, ReaderOpts};
use superdb_sio::uri::Uri;

/// The inputs of a query, shared by the compiler, which types them, and
/// the runtime, which reads what typing read into memory.
pub struct Sources {
    reader_opts: ReaderOpts,
    static_: bool,
    /// Inputs read into memory to type them, by path, which the
    /// runtime's environments read in their place.
    buffers: Buffers,
}

impl Sources {
    /// Returns the sources of a query read with `reader_opts`, typed
    /// statically if `static_`.
    pub fn new(reader_opts: ReaderOpts, static_: bool) -> Arc<Sources> {
        Arc::new(Sources {
            reader_opts,
            static_,
            buffers: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// The inputs read into memory, which a runtime environment must
    /// read in place of their source (see `Environment::buffers`).  The
    /// map is shared: inputs typed later show up in it.
    pub fn buffers(&self) -> Buffers {
        self.buffers.clone()
    }
}

/// Go's `isSeekable`: whether the input is a regular local file (or
/// doesn't exist, so that the error comes when it's opened).  The empty
/// path has no scheme in Go, so it isn't a file here.
fn is_seekable(uri: &Uri) -> bool {
    let Uri::File(path) = uri else {
        return false;
    };
    if path.as_os_str().is_empty() {
        return false;
    }
    if path == Path::new("/dev/stdin") || path == Path::new("/dev/fd/0") {
        return false;
    }
    match std::fs::metadata(path) {
        Ok(m) => m.is_file(),
        Err(_) => true,
    }
}

/// The error of a reader or of the runtime, as Go reports it.
fn sio_err(e: superdb_sio::Error) -> String {
    superdb_runtime::exec::sio_error(e).to_string()
}

impl Sources {
    /// Go's `Source.Type`.
    fn source_type(
        &self,
        sctx: &Context,
        path: &str,
        format: &str,
        delim: &str,
    ) -> Result<Option<Type>, String> {
        // The runtime looks inputs up by their paths as given (with "-"
        // as "stdio:stdin"), so buffers are keyed by them.
        let path = superdb_sio::uri::input_path(path);
        let uri = Uri::parse(path)?;
        let seekable = is_seekable(&uri);
        if !seekable {
            if !self.static_ {
                return Ok(None);
            }
            self.buffer(path, &uri)?;
        }
        let mut opts = self.reader_opts.clone();
        opts.format = format.to_string();
        if let Some(&c) = delim.as_bytes().first() {
            opts.csv.delim = char::from(c);
        }
        let (input, gzipped) = self.open(path, &uri)?;
        let rctx = Context::new();
        let (mut reader, read_format) =
            anyio::new_reader_with_format(&rctx, input, &opts).map_err(sio_err)?;
        // Go's sio.Typer: BSUP from a seekable, uncompressed file knows
        // its type from its super footers, and SUP reads its values.
        match read_format.as_str() {
            "bsup" if seekable && !gzipped => {
                let Uri::File(file) = &uri else {
                    unreachable!("seekable inputs are files")
                };
                let typ = bsup_fused_type(sctx, file)?;
                if typ.is_some() || !self.static_ {
                    return Ok(typ);
                }
            }
            "sup" => return fuse_values(sctx, &rctx, &mut reader),
            // Parquet and Arrow know their type from their schemas.
            "parquet" | "arrows" => {
                if let Some(t) = reader.schema_type() {
                    return sctx.translate_type(&t).map(Some).map_err(|e| e.to_string());
                }
            }
            _ => {}
        }
        if !self.static_ {
            return Ok(None);
        }
        fuse_values(sctx, &rctx, &mut reader)
    }

    /// Opens the input at `path` (which `uri` resolves), from memory if
    /// it was read into memory.  Also returns whether it's gzipped (so
    /// not seekable as BSUP).
    fn open(&self, path: &str, uri: &Uri) -> Result<(Input, bool), String> {
        let buffered = self.buffers.lock().unwrap().get(path).cloned();
        if let Some(b) = buffered {
            let gz = b.starts_with(&[0x1f, 0x8b]);
            let input = anyio::gunzip(Input::from_seekable(b.reader())).map_err(sio_err)?;
            return Ok((input, gz));
        }
        let Uri::File(file) = uri else {
            unreachable!("only files are read in place")
        };
        let mut f = open_file(file)?;
        let mut magic = [0u8; 2];
        let gz = f.read_exact(&mut magic).is_ok() && magic == [0x1f, 0x8b];
        f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        let input = anyio::gunzip(Input::from_seekable(f)).map_err(sio_err)?;
        Ok((input, gz))
    }

    /// Go's `Source.buffer`: reads a source that can be read only once
    /// into memory.
    fn buffer(&self, path: &str, uri: &Uri) -> Result<(), String> {
        // The lock is held while the input is read, so the input is read
        // once even if inputs were typed on several threads.
        let mut buffers = self.buffers.lock().unwrap();
        if buffers.contains_key(path) {
            return Ok(());
        }
        let b = match uri {
            Uri::Stdio { path, uri } => {
                Uri::stdio_input(path, uri)?;
                Buffer::read_from(std::io::stdin().lock()).map_err(|e| e.to_string())
            }
            Uri::File(file) => Buffer::read_from(open_file(file)?).map_err(|e| e.to_string()),
            // Go's HTTP engine, through the port's HTTP client.
            Uri::Remote(r) if r.scheme == "http" || r.scheme == "https" => {
                Buffer::read_from(superdb_runtime::http::get(None, path)?)
                    .map_err(|e| e.to_string())
            }
            // Go's Source.buffer returns the engine's errors as they are.
            Uri::Remote(_) => {
                use superdb_db::storage::Engine;
                let r = superdb_db::storage::new_remote_engine()
                    .get(uri)
                    .map_err(|e| e.to_string())?;
                Buffer::read_from(r).map_err(|e| e.to_string())
            }
        };
        buffers.insert(path.to_string(), b?);
        Ok(())
    }
}

/// Opens a local file with Go's storage engine's errors.
fn open_file(file: &Path) -> Result<std::fs::File, String> {
    std::fs::File::open(file).map_err(|e| crate::goerr::file_error("open", file, &e))
}

/// Fuses the types of the values of `reader` (created in `rctx`) into a
/// type of `sctx`.
fn fuse_values(
    sctx: &Context,
    rctx: &Context,
    reader: &mut anyio::BoxReader,
) -> Result<Option<Type>, String> {
    let mut fuser = Fuser::new(sctx);
    loop {
        match reader.read() {
            Ok(Some(v)) => {
                let t = v.try_typ(rctx).map_err(|e| e.to_string())?;
                fuser.fuse(&t).map_err(|e| e.to_string())?;
            }
            Ok(None) => return Ok(fuser.fused_type()),
            Err(e) => return Err(sio_err(e)),
        }
    }
}

/// The most bytes of BSUP metadata (Go's `bsup.MaxMetaSize`).
const MAX_META_SIZE: u64 = 100 * 1024 * 1024;
/// The most bytes of a BSUP super frame (Go's `bsup.MaxSuperFrameSize`).
const MAX_SUPER_FRAME_SIZE: u64 = 256 * 2 * 1024 * 1024 * 1024;
/// The size of a super footer's fixed part (Go's `SuperFooterSize`).
const SUPER_FOOTER_SIZE: usize = 38;

/// Go's `bsup.checkSize`: an error for a size read from a file that's
/// larger than `max`.  Go converts the unsigned size to an int, so it
/// prints a size of 2^63 or more as negative; this prints the size read
/// (see port/DIVERGENCES.md).
fn check_size(what: &str, size: u64, max: u64) -> Result<(), String> {
    if size > max {
        return Err(format!(
            "out-of-range value: {what}: found {size}, max {max}"
        ));
    }
    Ok(())
}

/// Go's `bsup.checkVersion` on a version as BSUP encodes it (the major
/// version in the top 6 bits, the minor in the low 10).
fn check_version(v: u16) -> Result<(), String> {
    let (major, minor) = (v >> 10, v & 0x3ff);
    let (cur_major, cur_minor) = (
        u16::from(superdb::bsup::VERSION_MAJOR),
        superdb::bsup::VERSION_MINOR,
    );
    if major != cur_major || (cur_major == 0 && minor != cur_minor) {
        return Err(format!(
            "version mismatch: expected {cur_major}.{cur_minor}, found {major}.{minor}"
        ));
    }
    Ok(())
}

/// Go's `bsup.Seekable.FusedType`: fuses the fused types of a BSUP
/// file's super footers, read backward from the end of the file.
fn bsup_fused_type(sctx: &Context, path: &Path) -> Result<Option<Type>, String> {
    let mut f = open_file(path)?;
    let mut off = f.metadata().map_err(|e| e.to_string())?.len();
    let mut fuser = Fuser::new(sctx);
    // Go's readHeaderBytes: a read that ends early is "unexpected EOF"
    // (its io.ErrUnexpectedEOF), and any other error is Go's
    // *fs.PathError.
    let read_at = |f: &mut std::fs::File, at: u64, buf: &mut [u8]| {
        f.seek(SeekFrom::Start(at))
            .and_then(|_| f.read_exact(buf))
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::UnexpectedEof => "unexpected EOF".to_string(),
                _ => crate::goerr::file_error("read", path, &e),
            })
    };
    while off > 0 {
        if off < 8 {
            return Err(format!("short super footer: {off} bytes"));
        }
        let mut size = [0u8; 8];
        read_at(&mut f, off - 8, &mut size)?;
        let footer_size = u64::from_le_bytes(size);
        check_size("super footer", footer_size, MAX_META_SIZE)?;
        if footer_size == 0 {
            return Err("super footer illegal size 0".into());
        }
        if footer_size > off {
            return Err(format!(
                "super footer size {footer_size} bytes, larger than buffer {off} bytes"
            ));
        }
        let footer_off = off - footer_size;
        let mut h = [0u8; SUPER_FOOTER_SIZE];
        read_at(&mut f, footer_off, &mut h)?;
        if &h[..4] != b"SUPS" {
            return Err(format!("invalid super footer ending at offset {off} bytes"));
        }
        let le = |b: &[u8]| u64::from_le_bytes(b.try_into().expect("8 bytes"));
        let (fsize, fused_size, zone_map_size, super_frame_size) = (
            le(&h[6..14]),
            le(&h[14..22]),
            le(&h[22..30]),
            le(&h[30..38]),
        );
        if fsize != footer_size {
            return Err(format!(
                "super footer size mismatch: {footer_size} vs {fsize} (ending at offset {off})"
            ));
        }
        // Go's SuperFooter.check.
        check_version(u16::from_le_bytes([h[4], h[5]]))?;
        check_size("super footer", fsize, MAX_META_SIZE)?;
        check_size("footer fused types", fused_size, MAX_META_SIZE)?;
        check_size("footer zone maps", zone_map_size, MAX_META_SIZE)?;
        check_size("super frame", super_frame_size, MAX_SUPER_FRAME_SIZE)?;
        if fused_size != 0 {
            let mut tv = vec![0u8; fused_size as usize];
            read_at(&mut f, footer_off + SUPER_FOOTER_SIZE as u64, &mut tv)?;
            // Go's LookupByValue reports any failure to decode as "bad
            // type value encoding" (and ignores bytes after the type).
            let typ = sctx
                .lookup_by_value(&tv)
                .map_err(|_| "super footer fused type: bad type value encoding".to_string())?;
            fuser.fuse(&typ).map_err(|e| e.to_string())?;
        }
        off = footer_off
            .checked_sub(super_frame_size)
            .ok_or("super footer back pointer overflow")?;
    }
    Ok(fuser.fused_type())
}

/// The compiler's file typer over a query's [`Sources`].
pub struct Typer(pub Arc<Sources>);

impl FileTyper for Typer {
    fn file_type(
        &self,
        sctx: &Context,
        path: &str,
        format: &str,
        delim: &str,
    ) -> Result<Option<Type>, String> {
        self.0.source_type(sctx, path, format, delim)
    }
}

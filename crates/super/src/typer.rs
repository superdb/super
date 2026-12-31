//! Typing inputs at compile time (Go's `anyio.Sources` and
//! `Source.Type`), which the compiler asks for through its
//! [`FileTyper`] hook.
//!
//! Without `-static`, an input has a type only if it's a regular local
//! file and either its format knows its type or SQL names it.  The formats
//! that do are BSUP, from the fused types in its super footers, SUP, by
//! reading its values, and Parquet and Arrow, from their schemas.  In SQL, a
//! JSON file has the fused type of its values, unless it's too big or their
//! types are too complex (see [`ScanLimits`]), and a CSV or TSV file has the
//! columns in its header.  Any other input is dynamically typed, with an
//! [`Untyped`] that says why.
//!
//! With `-static`, every input is typed, if necessary by reading all of its
//! values, and an input that can be read only once (standard input, a pipe)
//! is first read into memory, which the runtime then reads instead (see
//! [`Sources::buffers`]).

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};

use std::path::Path;
use superdb::{Context, Fuser, Type};
use superdb_compiler::compiler::FileTyper;
use superdb_compiler::filetype::{
    Budget, FileType, ScanLimits, Untyped, csv_type, fuse_values, json_type,
};
use superdb_runtime::exec::{Buffer, Buffers};
use superdb_sio::anyio::{self, Input, ReaderOpts};
use superdb_sio::uri::Uri;

/// The inputs of a query, shared by the compiler, which types them, and
/// the runtime, which reads what typing read into memory.
pub struct Sources {
    reader_opts: ReaderOpts,
    static_: bool,
    /// The limits on the scan of a JSON file that SQL names.
    scan_limits: ScanLimits,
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
            scan_limits: ScanLimits::default(),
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
        sql: Option<&mut Budget>,
    ) -> Result<FileType, String> {
        // The runtime looks inputs up by their paths as given (with "-"
        // as "stdio:stdin"), so buffers are keyed by them.
        let path = superdb_sio::uri::input_path(path);
        let uri = Uri::parse(path)?;
        let seekable = is_seekable(&uri);
        if !seekable {
            if !self.static_ {
                return Ok(FileType::Unknown(Untyped::Once));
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
        let budget = sql.filter(|_| !self.static_);
        match read_format.as_str() {
            "bsup" if seekable && !gzipped => {
                let Uri::File(file) = &uri else {
                    unreachable!("seekable inputs are files")
                };
                let typ = bsup_fused_type(sctx, file)?;
                if typ.is_some() || !self.static_ {
                    return Ok(values_type(typ));
                }
            }
            "sup" => return Ok(values_type(fuse_values(sctx, &rctx, &mut reader)?)),
            // Parquet and Arrow know their type from their schemas.
            "parquet" | "arrows" => {
                if let Some(t) = reader.schema_type() {
                    return sctx
                        .translate_type(&t)
                        .map(FileType::Known)
                        .map_err(|e| e.to_string());
                }
            }
            "csv" | "tsv" if budget.is_some() => return Ok(csv_type(sctx, &mut reader)),
            "json" if budget.is_some() => {
                return json_type(
                    sctx,
                    &opts,
                    file_size(&uri),
                    gzipped,
                    budget.expect("a budget"),
                    || self.open(path, &uri).map(|(input, _)| input),
                );
            }
            "csv" | "tsv" | "json" if !self.static_ => {
                let size = file_size(&uri);
                if read_format == "json" && !gzipped && size > self.scan_limits.bytes {
                    return Ok(FileType::Unknown(Untyped::Big { size, gzipped }));
                }
                let sql = read_format != "json" || !gzipped;
                return Ok(FileType::Unknown(Untyped::Pipe { sql }));
            }
            "bsup" if gzipped && !self.static_ => {
                return Ok(FileType::Unknown(Untyped::GzippedBsup));
            }
            _ => {}
        }
        if !self.static_ {
            return Ok(FileType::Unknown(Untyped::Format(read_format)));
        }
        Ok(values_type(fuse_values(sctx, &rctx, &mut reader)?))
    }

    /// See [`FileTyper::bsup_path`].
    fn bsup_path(&self, path: &str) -> Option<String> {
        let opts = &self.reader_opts;
        let default = matches!(opts.format.as_str(), "" | "auto")
            && opts.csv.delim == ReaderOpts::default().csv.delim
            && !opts.json.maps;
        let is_file =
            |path: &str| matches!(Uri::parse(path), Ok(Uri::File(_))) && !path.starts_with("file:");
        let special = path.starts_with("/dev/") || path.starts_with("/proc/");
        if !default
            || !is_file(path)
            || special
            || !std::fs::metadata(path).is_ok_and(|m| m.is_file())
        {
            return None;
        }
        let stem = path.strip_suffix(".gz").unwrap_or(path);
        let name = stem.rfind(std::path::is_separator).map_or(0, |i| i + 1);
        let stem = match stem[name..].rfind('.') {
            Some(i) if i > 0 => &stem[..name + i],
            _ => stem,
        };
        let out = format!("{stem}.bsup");
        let new = std::fs::symlink_metadata(&out)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        (new && is_file(&out)).then_some(out)
    }

    /// See [`FileTyper::typed_with_json_maps`].
    fn typed_with_json_maps(&self, path: &str, format: &str, delim: &str) -> bool {
        if self.reader_opts.json.maps {
            return false;
        }
        let mut reader_opts = self.reader_opts.clone();
        reader_opts.json.maps = true;
        let sources = Sources {
            reader_opts,
            static_: self.static_,
            scan_limits: self.scan_limits,
            buffers: self.buffers.clone(),
        };
        matches!(
            sources.source_type(&Context::new(), path, format, delim, Some(&mut Budget::new(self.scan_limits))),
            Ok(FileType::Scanned(t)) if matches!(t.under(), Type::Record(_))
        )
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

/// The size of the file at `uri`, or zero if it can't be read, whose
/// error comes when it's read.
fn file_size(uri: &Uri) -> u64 {
    match uri {
        Uri::File(path) => std::fs::metadata(path).map_or(0, |m| m.len()),
        _ => 0,
    }
}

/// The file type of an input whose values have the fused type `typ`, or
/// none if it has no values.
fn values_type(typ: Option<Type>) -> FileType {
    typ.map_or(FileType::Unknown(Untyped::Empty), FileType::Known)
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
            let typ = sctx.lookup_fused_type(&tv).map_err(|e| match e {
                superdb::Error::Redefined(_) => e.to_string(),
                _ => format!("super footer fused type: {e}"),
            })?;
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
        sql: Option<&mut Budget>,
    ) -> Result<FileType, String> {
        self.0.source_type(sctx, path, format, delim, sql)
    }

    fn bsup_path(&self, path: &str) -> Option<String> {
        self.0.bsup_path(path)
    }

    fn typed_with_json_maps(&self, path: &str, format: &str, delim: &str) -> bool {
        self.0.typed_with_json_maps(path, format, delim)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    const JSON: &str = "{\"a\":1}\n{\"b\":\"x\"}\n";

    fn typ(path: &Path, limit: u64, sql: bool) -> FileType {
        let sources = Sources {
            reader_opts: ReaderOpts::default(),
            static_: false,
            scan_limits: ScanLimits {
                bytes: limit,
                ..ScanLimits::default()
            },
            buffers: Buffers::default(),
        };
        let mut budget = sql.then(|| Budget::new(sources.scan_limits));
        let path = path.to_str().unwrap();
        let format = anyio::read_format_from_path(path);
        sources
            .source_type(&Context::new(), path, format, "", budget.as_mut())
            .unwrap()
    }

    fn write(dir: &Path, name: &str, text: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    fn write_gz(dir: &Path, name: &str, text: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        let file = std::fs::File::create(&path).unwrap();
        let mut w = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        w.write_all(text.as_bytes()).unwrap();
        w.finish().unwrap();
        path
    }

    #[test]
    fn json_limit() {
        let dir = tempfile::tempdir().unwrap();
        let size = JSON.len() as u64;
        let plain = write(dir.path(), "a.json", JSON);
        let gz = write_gz(dir.path(), "b.json.gz", JSON);
        for path in [&plain, &gz] {
            let FileType::Scanned(t) = typ(path, size, true) else {
                panic!("{path:?} at the limit has no type");
            };
            assert_eq!(
                superdb::sup::format_type(&t),
                "{a:super(int64|missing),b:super(string|missing)}"
            );
        }
        let big = |size, gzipped| FileType::Unknown(Untyped::Big { size, gzipped });
        assert_eq!(typ(&plain, size - 1, true), big(size, false));
        assert_eq!(typ(&gz, size - 1, true), big(size - 1, true));
    }

    /// The limit is on decompressed bytes, whatever the file's size.
    #[test]
    fn gzipped_file_smaller_than_limit() {
        let dir = tempfile::tempdir().unwrap();
        let text = JSON.repeat(10_000);
        let gz = write_gz(dir.path(), "a.json.gz", &text);
        let limit = text.len() as u64 / 2;
        assert!(std::fs::metadata(&gz).unwrap().len() < limit);
        assert!(matches!(
            typ(&gz, limit, true),
            FileType::Unknown(Untyped::Big { gzipped: true, .. })
        ));
    }

    /// A file that has an error past what format detection reads isn't
    /// scanned if a pipe names it, or the typer would find the error.
    #[test]
    fn pipe_doesnt_scan() {
        let dir = tempfile::tempdir().unwrap();
        let bad = JSON.repeat(100) + "{";
        let plain = write(dir.path(), "a.json", &bad);
        let gz = write_gz(dir.path(), "b.json.gz", &bad);
        let pipe = |sql| FileType::Unknown(Untyped::Pipe { sql });
        for (path, want) in [(&plain, pipe(true)), (&gz, pipe(false))] {
            assert_eq!(typ(path, u64::MAX, false), want);
            assert!(matches!(
                typ(path, u64::MAX, true),
                FileType::Unknown(Untyped::Invalid(_))
            ));
        }
        let csv = write(dir.path(), "a.csv", "a,b\n1,2\n");
        assert_eq!(typ(&csv, 0, false), pipe(true));
    }

    /// A conversion is suggested only if it reads the file as the query does
    /// and writes over nothing.
    #[test]
    fn conversions() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let out = |opts: ReaderOpts, path: &str| Sources::new(opts, false).bsup_path(path);
        let default = |path: &str| out(ReaderOpts::default(), path);
        for name in [
            "a.json",
            "b.json.gz",
            "noext",
            ".c",
            "d.bsup",
            "e.json",
            "e.bsup",
        ] {
            write(dir.path(), name, JSON);
        }
        #[cfg(unix)] // Making a symbolic link on Windows takes a privilege.
        {
            write(dir.path(), "f.json", JSON);
            std::os::unix::fs::symlink("nowhere", path("f.bsup")).unwrap();
            assert_eq!(default(&path("f.json")), None);
        }
        std::fs::create_dir(path("g.json")).unwrap();
        for (name, want) in [
            ("a.json", Some("a.bsup")),
            ("b.json.gz", Some("b.bsup")),
            ("noext", Some("noext.bsup")),
            (".c", Some(".c.bsup")),
            // The output is the input or another file.
            ("d.bsup", None),
            ("e.json", None),
            // The input is a directory or doesn't exist.
            ("g.json", None),
            ("h.json", None),
        ] {
            assert_eq!(default(&path(name)), want.map(path), "{name}");
        }
        for path in [
            "/dev/stdin",
            "/dev/null",
            "-",
            "stdio:stdin",
            "http://x.com/a.json",
        ] {
            assert_eq!(default(path), None, "{path}");
        }
        assert_eq!(default(&format!("file://{}", path("a.json"))), None);
        let mut opts = [(); 3].map(|_| ReaderOpts::default());
        opts[0].format = "json".into();
        opts[1].csv.delim = ';';
        opts[2].json.maps = true;
        for opts in opts {
            assert_eq!(out(opts.clone(), &path("a.json")), None, "{opts:?}");
        }
    }

    /// Only a CSV file's header is read, so its type has no size limit.
    #[test]
    fn csv_header() {
        let dir = tempfile::tempdir().unwrap();
        let text = "a,\"b c\"\n1,2\n1\n";
        for path in [
            write(dir.path(), "a.csv", text),
            write_gz(dir.path(), "b.csv.gz", text),
        ] {
            let FileType::Known(t) = typ(&path, 0, true) else {
                panic!("{path:?} has no type");
            };
            assert_eq!(superdb::sup::format_type(&t), "{a:any,\"b c\":any}");
        }
    }
}

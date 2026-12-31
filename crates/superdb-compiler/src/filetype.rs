//! The types of JSON and CSV files that SQL names, which the file typers
//! of the `super` command and of the WebAssembly build share.
//!
//! SQL needs the columns of its tables to bind names and to expand `*`.
//! Go types these files only with `-static` (see port/DIVERGENCES.md).

use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use superdb::{Context, Field, Fuser, Type};
use superdb_sio::anyio::{self, BoxReader, Input, ReaderOpts, Source};

/// The most bytes of a JSON file, decompressed, that are read to find its
/// type when SQL names it.
pub const MAX_JSON_SCAN: u64 = 100_000_000;

/// What a file typer knows of the type of an input's values.
#[derive(Clone, Debug, PartialEq)]
pub enum FileType {
    Known(Type),
    Unknown(Untyped),
}

/// Why an input's type isn't known.
#[derive(Clone, Debug, PartialEq)]
pub enum Untyped {
    /// A JSON file larger than the limit: its size or, if it's gzipped,
    /// the limit that its decompressed size is over.
    Big { size: u64, gzipped: bool },
    /// An input that's typed only by reading all of it into memory:
    /// standard input, a named pipe, a URL or a cloud object.
    Once,
    /// A file that a pipe `from` names, and whether a SQL FROM that named
    /// it would find its type.
    Pipe { sql: bool },
    /// As `Pipe`, for a file given as a command-line argument.
    Argument { sql: bool },
    /// As `Pipe`, for a file named by an expression.
    Expr { sql: bool },
    /// One of the files that match the glob pattern.
    Glob(String),
    /// A file in a format whose type isn't looked for.
    Format,
    /// `-dynamic` was given.
    Dynamic,
    /// The input has no values.
    Empty,
    /// The input has this error, which the query reports when it reads
    /// the input.
    Invalid(String),
}

/// The type of a CSV or TSV file from its header.  A column's type isn't
/// known without reading all of its values.
pub fn csv_type(sctx: &Context, reader: &mut BoxReader) -> FileType {
    let typ = reader
        .header()
        .map_err(|e| e.to_string())
        .and_then(|names| {
            let fields = names.unwrap_or_default().into_iter();
            sctx.lookup_type_record(fields.map(|n| Field::new(n, Type::ANY)).collect())
                .map_err(|e| e.to_string())
        });
    match typ {
        Ok(typ) => FileType::Known(typ),
        Err(e) => FileType::Unknown(Untyped::Invalid(e)),
    }
}

/// The fused type of the values of a JSON file if it's no larger than
/// `limit`.  `size` is the file's size, and `open` opens it, decompressed.
pub fn json_type(
    sctx: &Context,
    opts: &ReaderOpts,
    size: u64,
    gzipped: bool,
    limit: u64,
    open: impl FnOnce() -> Result<Input, String>,
) -> Result<FileType, String> {
    if !gzipped && size > limit {
        return Ok(FileType::Unknown(Untyped::Big { size, gzipped }));
    }
    let over = Arc::new(AtomicBool::new(false));
    let r: Box<dyn Read + Send> = match open()?.into_source() {
        Source::Seek(r) => Box::new(r),
        Source::Stream(r) => r,
    };
    let input = Input::from_reader(Limited {
        r,
        left: limit,
        over: over.clone(),
    });
    let mut opts = opts.clone();
    opts.format = "json".into();
    let rctx = Context::new();
    let typ = anyio::new_reader(&rctx, input, &opts)
        .map_err(|e| e.to_string())
        .and_then(|mut r| fuse_values(sctx, &rctx, &mut r));
    if over.load(Ordering::Relaxed) {
        let size = if gzipped { limit } else { size };
        return Ok(FileType::Unknown(Untyped::Big { size, gzipped }));
    }
    Ok(match typ {
        Ok(Some(typ)) => FileType::Known(typ),
        Ok(None) => FileType::Unknown(Untyped::Empty),
        Err(e) => FileType::Unknown(Untyped::Invalid(e)),
    })
}

/// Fuses the types of the values of `reader` (created in `rctx`) into a
/// type of `sctx`.
pub fn fuse_values(
    sctx: &Context,
    rctx: &Context,
    reader: &mut BoxReader,
) -> Result<Option<Type>, String> {
    let mut fuser = Fuser::new(sctx);
    loop {
        match reader.read() {
            Ok(Some(v)) => {
                let t = v.try_typ(rctx).map_err(|e| e.to_string())?;
                fuser.fuse(&t).map_err(|e| e.to_string())?;
            }
            Ok(None) => return Ok(fuser.fused_type()),
            Err(e) => return Err(superdb_runtime::exec::sio_error(e).to_string()),
        }
    }
}

/// A reader that fails, and sets `over`, after more than `left` bytes.
struct Limited<R> {
    r: R,
    left: u64,
    over: Arc<AtomicBool>,
}

impl<R: Read> Read for Limited<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.r.read(buf)?;
        match self.left.checked_sub(n as u64) {
            Some(left) => self.left = left,
            None => {
                self.over.store(true, Ordering::Relaxed);
                return Err(std::io::Error::other("over the limit"));
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use superdb_sio::anyio::Input;

    use super::*;

    const JSON: &str = "{\"a\":1}\n{\"b\":\"x\"}\n";

    fn typ(text: &str, gzipped: bool, limit: u64) -> FileType {
        let sctx = Context::new();
        let opts = ReaderOpts::default();
        json_type(&sctx, &opts, text.len() as u64, gzipped, limit, || {
            Ok(Input::from_bytes(text.as_bytes().to_vec()))
        })
        .unwrap()
    }

    #[test]
    fn limit() {
        let size = JSON.len() as u64;
        for gzipped in [false, true] {
            assert!(matches!(typ(JSON, gzipped, size), FileType::Known(_)));
            let size = if gzipped { size - 1 } else { size };
            assert_eq!(
                typ(JSON, gzipped, JSON.len() as u64 - 1),
                FileType::Unknown(Untyped::Big { size, gzipped })
            );
        }
    }

    #[test]
    fn big_file_isnt_opened() {
        let opts = ReaderOpts::default();
        let t = json_type(&Context::new(), &opts, 11, false, 10, || {
            panic!("opened a file over the limit")
        });
        let want = Untyped::Big {
            size: 11,
            gzipped: false,
        };
        assert_eq!(t.unwrap(), FileType::Unknown(want));
    }

    /// A file that grows past the limit after its size is checked.
    #[test]
    fn growing_file() {
        let t = json_type(
            &Context::new(),
            &ReaderOpts::default(),
            5,
            false,
            10,
            || Ok(Input::from_bytes(JSON.as_bytes().to_vec())),
        );
        assert!(matches!(t.unwrap(), FileType::Unknown(Untyped::Big { .. })));
    }

    #[test]
    fn empty_and_invalid() {
        assert_eq!(typ("", false, 100), FileType::Unknown(Untyped::Empty));
        let FileType::Unknown(Untyped::Invalid(e)) = typ("{\"a\":1}\n{\"a\"", false, 100) else {
            panic!("not invalid");
        };
        assert_eq!(e, "line 2: invalid JSON value");
    }
}

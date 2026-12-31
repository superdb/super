//! Typing inputs at compile time for the compiler's [`FileTyper`] hook,
//! as the `super` command types them (its `typer.rs`, Go's
//! `anyio.Sources`), over the inputs in memory or in JavaScript.
//!
//! The inputs a query names are seekable files, typed as `super` types
//! regular local files: BSUP from the fused types in its super footers,
//! SUP by reading its values, Parquet and Arrow from their schemas, and,
//! when SQL names them, JSON by reading its values, within limits, and CSV
//! and TSV from their headers.  With `-static`, any format is typed by
//! reading its values.  Standard input (the book playground's input) is
//! typed only with `-static`.

use std::sync::Arc;

use superdb::{Context, Fuser, Type};
use superdb_compiler::compiler::FileTyper;
use superdb_compiler::filetype::{
    Budget, FileType, ScanLimits, Untyped, csv_type, fuse_values, json_type,
};
use superdb_sio::anyio::{self, ReaderOpts};

use crate::files::{Data, Files, Local};

/// The compiler's file typer over a query's inputs.
pub struct Typer {
    pub files: Arc<Local<Files>>,
    pub reader_opts: ReaderOpts,
    pub static_: bool,
}

fn sio_err(e: superdb_sio::Error) -> String {
    superdb_runtime::exec::sio_error(e).to_string()
}

impl FileTyper for Typer {
    fn file_type(
        &self,
        sctx: &Context,
        path: &str,
        format: &str,
        delim: &str,
        sql: Option<&mut Budget>,
    ) -> Result<FileType, String> {
        let path = superdb_sio::uri::input_path(path);
        let files = &self.files.0;
        let (data, seekable) = if path == "stdio:stdin" || path == "-" {
            match &files.stdin {
                Some(b) => (Data::Bytes(b.clone()), false),
                None => return Ok(FileType::Unknown(Untyped::Once)),
            }
        } else {
            match files.get(path) {
                Some(d) => (d.clone(), true),
                // A URL's error comes when the query opens it.
                None if crate::files::is_remote(path) => {
                    return Ok(FileType::Unknown(Untyped::Once));
                }
                // As the super command's typer, which stats the file.
                None => return Err("file does not exist".into()),
            }
        };
        if !seekable && !self.static_ {
            return Ok(FileType::Unknown(Untyped::Once));
        }
        let mut opts = self.reader_opts.clone();
        opts.format = format.to_string();
        if let Some(&c) = delim.as_bytes().first() {
            opts.csv.delim = char::from(c);
        }
        let mut magic = [0u8; 2];
        let gzipped =
            data.size() >= 2 && data.read_exact_at(&mut magic, 0).is_ok() && magic == [0x1f, 0x8b];
        let input = anyio::gunzip(data.input()).map_err(sio_err)?;
        let rctx = Context::new();
        let (mut reader, read_format) =
            anyio::new_reader_with_format(&rctx, input, &opts).map_err(sio_err)?;
        let budget = sql.filter(|_| !self.static_);
        match read_format.as_str() {
            "bsup" if seekable && !gzipped => {
                match bsup_fused_type(sctx, &data)? {
                    // Too deep for the browser: no static type, since
                    // fusing the values' types would give the same type.
                    None => return Ok(FileType::Unknown(Untyped::Complex)),
                    Some(typ) if typ.is_some() || !self.static_ => return Ok(values_type(typ)),
                    Some(_) => {}
                }
            }
            "sup" => return Ok(values_type(fuse_values(sctx, &rctx, &mut reader)?)),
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
                    data.size(),
                    gzipped,
                    budget.expect("a budget"),
                    || anyio::gunzip(data.input()).map_err(sio_err),
                );
            }
            "csv" | "tsv" | "json" if !self.static_ => {
                let size = data.size();
                if read_format == "json" && !gzipped && size > ScanLimits::default().bytes {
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
}

/// The file type of an input whose values have the fused type `typ`, or
/// none if it has no values.
fn values_type(typ: Option<Type>) -> FileType {
    typ.map_or(FileType::Unknown(Untyped::Empty), FileType::Known)
}

const MAX_META_SIZE: u64 = 100 * 1024 * 1024;
const MAX_SUPER_FRAME_SIZE: u64 = 256 * 2 * 1024 * 1024 * 1024;
const SUPER_FOOTER_SIZE: usize = 38;

fn check_size(what: &str, size: u64, max: u64) -> Result<(), String> {
    if size > max {
        return Err(format!(
            "out-of-range value: {what}: found {size}, max {max}"
        ));
    }
    Ok(())
}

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
/// input's super footers, read backward from its end (the `super`
/// command's, over an input here).  None means a fused type is nested
/// too deeply for the browser.
fn bsup_fused_type(sctx: &Context, data: &Data) -> Result<Option<Option<Type>>, String> {
    let mut off = data.size();
    let mut fuser = Fuser::new(sctx);
    let read_at = |at: u64, buf: &mut [u8]| {
        data.read_exact_at(buf, at).map_err(|e| match e.kind() {
            std::io::ErrorKind::UnexpectedEof => "unexpected EOF".to_string(),
            _ => e.to_string(),
        })
    };
    while off > 0 {
        if off < 8 {
            return Err(format!("short super footer: {off} bytes"));
        }
        let mut size = [0u8; 8];
        read_at(off - 8, &mut size)?;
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
        read_at(footer_off, &mut h)?;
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
        check_version(u16::from_le_bytes([h[4], h[5]]))?;
        check_size("super footer", fsize, MAX_META_SIZE)?;
        check_size("footer fused types", fused_size, MAX_META_SIZE)?;
        check_size("footer zone maps", zone_map_size, MAX_META_SIZE)?;
        check_size("super frame", super_frame_size, MAX_SUPER_FRAME_SIZE)?;
        if fused_size != 0 {
            let mut tv = vec![0u8; fused_size as usize];
            read_at(footer_off + SUPER_FOOTER_SIZE as u64, &mut tv)?;
            let typ = match sctx.lookup_fused_type(&tv) {
                Ok(t) => t,
                // A fused type deeper than the browser allows (one with a
                // union for each level of nesting is twice as deep as the
                // values) doesn't fail the input: it has no static type,
                // as one that isn't BSUP doesn't.
                Err(e) if e.to_string().contains(superdb::TYPE_TOO_DEEP) => {
                    return Ok(None);
                }
                Err(e @ superdb::Error::Redefined(_)) => return Err(e.to_string()),
                Err(e) => return Err(format!("super footer fused type: {e}")),
            };
            fuser.fuse(&typ).map_err(|e| e.to_string())?;
        }
        off = footer_off
            .checked_sub(super_frame_size)
            .ok_or("super footer back pointer overflow")?;
    }
    Ok(Some(fuser.fused_type()))
}

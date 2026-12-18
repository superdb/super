//! A reader of the Arrow IPC stream format (Go's `arrowio.Reader`).

use std::io::{BufReader, Cursor, Read};

use arrow_ipc::reader::StreamReader;
use superdb::{Context, Type};
use superdb_vector::Any;

use super::tovec::VecBuilder;
use super::types::{Mapping, Types};
use crate::{Error, VecReader};

/// A reader of an Arrow IPC stream, a vector per record batch.
pub struct Reader {
    sctx: Context,
    reader: StreamReader<BufReader<Box<dyn Read + Send>>>,
    /// The type of the stream's records (Go's `topLevelType`).
    typ: Type,
    /// The error that ended the stream: later reads give it again rather
    /// than resume a reader that may be inconsistent (after a panic).
    failed: Option<Error>,
}

/// An error of arrow-rs.
pub(crate) fn arrow_error(e: arrow_schema::ArrowError) -> Error {
    Error::new(e.to_string())
}

/// arrow-go's framing of the stream's first message (`messageReader.
/// Message`), so that a stream cut short or not Arrow at all fails with
/// Go's error: the bytes of the framing and metadata, read from `r`.
fn schema_frame(r: &mut impl Read) -> Result<Vec<u8>, String> {
    let err = |msg: String| format!("arrow/ipc: could not read message schema: {msg}");
    // io.ReadFull's error: EOF if nothing was read, else unexpected EOF.
    let read_full = |r: &mut dyn Read, n: usize, out: &mut Vec<u8>| -> Result<(), &'static str> {
        let got = r
            .take(n as u64)
            .read_to_end(out)
            .map_err(|_| "unexpected EOF")?;
        match got {
            _ if got == n => Ok(()),
            0 => Err("EOF"),
            _ => Err("unexpected EOF"),
        }
    };
    let mut buf = Vec::new();
    if let Err(e) = read_full(r, 4, &mut buf) {
        return Err(err(format!(
            "arrow/ipc: could not read continuation indicator: {e}"
        )));
    }
    let cid = u32::from_le_bytes(buf[0..4].try_into().unwrap());
    let len = match cid {
        0 => return Err(err("EOF".into())),
        0xffff_ffff => {
            if read_full(r, 4, &mut buf).is_err() {
                return Err(err(
                    "arrow/ipc: could not read message length: unexpected EOF".into(),
                ));
            }
            let len = i32::from_le_bytes(buf[4..8].try_into().unwrap());
            if len == 0 {
                return Err(err("EOF".into()));
            }
            len
        }
        cid => cid as i32,
    };
    if len < 4 {
        return Err(err(format!(
            "arrow/ipc: invalid message metadata length {len}"
        )));
    }
    if read_full(r, len as usize, &mut buf).is_err() {
        return Err(err(
            "arrow/ipc: could not read message metadata: unexpected EOF".into(),
        ));
    }
    Ok(buf)
}

/// The stream of `r`, from its start, once its first message's framing is
/// checked as Go checks it.
fn framed<R: Read>(mut r: R) -> Result<std::io::Chain<Cursor<Vec<u8>>, R>, String> {
    let head = schema_frame(&mut r)?;
    Ok(Cursor::new(head).chain(r))
}

/// The error of reading the schema: Go's for metadata that isn't a
/// flatbuffer message (whose detail, a Go panic's, differs).
fn schema_error(e: arrow_schema::ArrowError) -> String {
    let msg = e.to_string();
    match msg.strip_prefix("Parser error: Unable to get root as message: ") {
        Some(detail) => format!(
            "arrow/ipc: could not read message schema: arrow/ipc: invalid message metadata: {detail}"
        ),
        None => msg,
    }
}

impl Reader {
    /// Go's `arrowio.NewReader`: reads the stream's schema.
    pub fn new(sctx: &Context, r: Box<dyn Read + Send>) -> Result<Reader, Error> {
        let r: Box<dyn Read + Send> = Box::new(framed(r).map_err(Error::new)?);
        // arrow-rs can panic on corrupt input.
        let reader = crate::catch_panic(|| StreamReader::try_new_buffered(r, None))
            .map_err(|msg| Error::new(format!("arrow/ipc: {msg}")))?
            .map_err(|e| Error::new(schema_error(e)))?;
        let types = Types {
            sctx,
            mapping: Mapping::Arrows,
        };
        let typ = types.record(reader.schema().fields())?;
        Ok(Reader {
            sctx: sctx.clone(),
            reader,
            typ,
            failed: None,
        })
    }
}

impl VecReader for Reader {
    fn read_vec(&mut self) -> Result<Option<Any>, Error> {
        if let Some(e) = &self.failed {
            return Err(e.clone());
        }
        let r = self.next_vec();
        if let Err(e) = &r {
            self.failed = Some(e.clone());
        }
        r
    }

    fn schema_type(&self) -> Option<Type> {
        Some(self.typ.clone())
    }
}

impl Reader {
    fn next_vec(&mut self) -> Result<Option<Any>, Error> {
        loop {
            // arrow-rs can panic on corrupt input.
            let next = crate::catch_panic(|| self.reader.next())
                .map_err(|msg| Error::new(format!("arrow/ipc: {msg}")))?;
            let Some(batch) = next else {
                return Ok(None);
            };
            let batch = batch.map_err(arrow_error)?;
            // Go skips empty batches.
            if batch.num_rows() == 0 {
                continue;
            }
            let b = VecBuilder {
                sctx: &self.sctx,
                mapping: Mapping::Arrows,
            };
            return b.batch(&batch, &self.typ).map(Some);
        }
    }
}

/// Go's `isArrowStream` after its check of the schema length: whether the
/// stream's schema and first record batch read.
pub(crate) fn probe(r: impl Read) -> Result<(), String> {
    let r = framed(r)?;
    let mut reader = crate::catch_panic(|| StreamReader::try_new_buffered(r, None))
        .map_err(|msg| format!("arrow/ipc: {msg}"))?
        .map_err(schema_error)?;
    Types {
        sctx: &Context::new(),
        mapping: Mapping::Arrows,
    }
    .record(reader.schema().fields())
    .map_err(|e| e.to_string())?;
    match crate::catch_panic(|| reader.next()).map_err(|msg| format!("arrow/ipc: {msg}"))? {
        Some(Err(e)) => Err(e.to_string()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_array::{ArrayRef, Int64Array, RecordBatch, StringArray};
    use arrow_ipc::CompressionType;
    use arrow_ipc::writer::{IpcWriteOptions, StreamWriter};
    use arrow_schema::{DataType, Field, Schema};
    use superdb::Context;

    use super::Reader;
    use crate::{Reader as _, VecValues};

    /// Streams with zstd and LZ4 frame body compression read, as in Go.
    #[test]
    fn compressed_streams() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("x", DataType::Int64, false),
            Field::new("s", DataType::Utf8, false),
        ]));
        let x: ArrayRef = Arc::new(Int64Array::from_iter_values(0..1000));
        let s: ArrayRef = Arc::new(StringArray::from_iter_values(
            (0..1000).map(|i| format!("s{}", i % 10)),
        ));
        let batch = RecordBatch::try_new(schema.clone(), vec![x, s]).unwrap();
        for c in [CompressionType::ZSTD, CompressionType::LZ4_FRAME] {
            let opts = IpcWriteOptions::default()
                .try_with_compression(Some(c))
                .unwrap();
            let mut file = Vec::new();
            let mut w = StreamWriter::try_new_with_options(&mut file, &schema, opts).unwrap();
            w.write(&batch).unwrap();
            w.finish().unwrap();
            drop(w);
            let sctx = Context::new();
            let r = Reader::new(&sctx, Box::new(std::io::Cursor::new(file))).unwrap();
            let mut vals = VecValues::new(r);
            let mut n = 0;
            while let Some(v) = vals.read().unwrap() {
                assert_eq!(
                    superdb::sup::format_value(&v),
                    format!("{{x:{n},s:\"s{}\"}}", n % 10)
                );
                n += 1;
            }
            assert_eq!(n, 1000, "{c:?}");
        }
    }
}

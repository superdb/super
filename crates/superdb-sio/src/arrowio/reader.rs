//! A reader of the Arrow IPC stream format (Go's `arrowio.Reader`).

use std::io::{BufReader, Cursor, Read};
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::{
    Array, ArrayRef, FixedSizeListArray, GenericListArray, MapArray, RecordBatch, StructArray,
    UnionArray,
};
use arrow_ipc::convert::try_schema_from_flatbuffer_bytes;
use arrow_ipc::reader::StreamReader;
use arrow_ipc::writer::{DictionaryTracker, IpcDataGenerator, IpcWriteOptions, write_message};
use arrow_schema::{DataType, FieldRef, Fields, Schema, SchemaRef, UnionFields};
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
    /// The stream's own schema, if it's decoded with another (see
    /// [`relax_unions`]).
    schema: Option<SchemaRef>,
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
/// checked as Go checks it, and the stream's own schema if the stream's
/// schema message is replaced (see [`relax_unions`]).
type Framed<R> = (std::io::Chain<Cursor<Vec<u8>>, R>, Option<Schema>);

fn framed<R: Read>(mut r: R) -> Result<Framed<R>, String> {
    let head = schema_frame(&mut r)?;
    let (head, schema) = match relax_unions(&head) {
        Some((head, schema)) => (head, Some(schema)),
        None => (head, None),
    };
    Ok((Cursor::new(head).chain(r), schema))
}

/// For a stream whose schema has a union, the stream's schema message
/// `head` replaced by one whose union fields are all nullable, and the
/// stream's schema.
///
/// A dense union's nulls are those of its children, and arrow-go writes
/// unions with nulls in fields that aren't nullable (as Go's and Rust's
/// writers do for `bool|null|{y:string}`).  arrow-rs fails to decode a
/// struct with such a field ("Found unmasked nulls for non-nullable
/// StructArray field"), so the stream is decoded with the union fields
/// nullable, which changes no buffer of a record batch, and super types
/// are taken from the stream's own schema.  Streams with dictionaries
/// are left alone (re-encoding could renumber them), as are schema
/// messages that don't decode, so their errors are arrow-rs's.
fn relax_unions(head: &[u8]) -> Option<(Vec<u8>, Schema)> {
    let msg = match head.get(..4)? {
        [0xff, 0xff, 0xff, 0xff] => head.get(8..)?,
        _ => head.get(4..)?,
    };
    let schema = crate::catch_panic(|| try_schema_from_flatbuffer_bytes(msg))
        .ok()?
        .ok()?;
    let fields = schema.fields();
    if !fields.iter().any(|f| has_union(f.data_type()))
        || fields.iter().any(|f| has_dict(f.data_type()))
    {
        return None;
    }
    let relaxed = Schema::new_with_metadata(
        fields.iter().map(relax).collect::<Vec<_>>(),
        schema.metadata().clone(),
    );
    let opts = IpcWriteOptions::default();
    let encoded = IpcDataGenerator::default().schema_to_bytes_with_dictionary_tracker(
        &relaxed,
        &mut DictionaryTracker::new(false),
        &opts,
    );
    let mut out = Vec::new();
    write_message(&mut out, encoded, &opts).ok()?;
    Some((out, schema))
}

/// `f` with every union field in it nullable.
fn relax(f: &FieldRef) -> FieldRef {
    use DataType as D;
    let dt = match f.data_type() {
        D::Struct(fs) => D::Struct(fs.iter().map(relax).collect()),
        D::List(e) => D::List(relax(e)),
        D::LargeList(e) => D::LargeList(relax(e)),
        D::FixedSizeList(e, n) => D::FixedSizeList(relax(e), *n),
        D::Map(e, sorted) => D::Map(relax_entries(e), *sorted),
        D::Union(fs, mode) => {
            let relaxed = fs.iter().map(|(_, f)| relax(f)).collect::<Vec<_>>();
            // The type IDs are those of a valid union, so this can't fail.
            let fs = UnionFields::try_new(fs.iter().map(|(id, _)| id), relaxed)
                .unwrap_or_else(|_| fs.clone());
            D::Union(fs, *mode)
        }
        dt => dt.clone(),
    };
    let nullable = f.is_nullable() || matches!(dt, D::Union(..));
    Arc::new(
        f.as_ref()
            .clone()
            .with_data_type(dt)
            .with_nullable(nullable),
    )
}

/// A map's entries field relaxed but for its key field, which a map
/// requires be non-nullable (a union key's children are relaxed).
fn relax_entries(e: &FieldRef) -> FieldRef {
    let DataType::Struct(fs) = e.data_type() else {
        return relax(e);
    };
    let kv = fs
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let r = relax(f);
            if i == 0 {
                Arc::new(r.as_ref().clone().with_nullable(f.is_nullable()))
            } else {
                r
            }
        })
        .collect::<Fields>();
    Arc::new(e.as_ref().clone().with_data_type(DataType::Struct(kv)))
}

/// `batch`, decoded with the relaxed schema of [`relax_unions`], with the
/// stream's own `schema`.
fn restore(batch: RecordBatch, schema: &SchemaRef) -> Result<RecordBatch, Error> {
    let cols = batch
        .columns()
        .iter()
        .zip(schema.fields())
        .map(|(c, f)| retype(c, f.data_type()))
        .collect();
    RecordBatch::try_new(schema.clone(), cols).map_err(arrow_error)
}

/// `arr` with type `dt`, which differs from its own only in the
/// nullability of fields.
fn retype(arr: &ArrayRef, dt: &DataType) -> ArrayRef {
    use DataType as D;
    let nulls = arr.nulls().cloned();
    // SAFETY (each): the array's buffers and children are as they were
    // decoded and checked; only fields' nullability changes, so the one
    // check skipped is of nulls in a field that isn't nullable (see
    // relax_unions).
    match dt {
        D::Struct(fs) => {
            let a = arr.as_struct();
            let cols = a
                .columns()
                .iter()
                .zip(fs)
                .map(|(c, f)| retype(c, f.data_type()))
                .collect();
            Arc::new(unsafe {
                StructArray::new_unchecked_with_length(fs.clone(), cols, nulls, a.len())
            })
        }
        D::List(e) => {
            let a = arr.as_list::<i32>();
            let values = retype(a.values(), e.data_type());
            Arc::new(unsafe {
                GenericListArray::<i32>::new_unchecked(
                    e.clone(),
                    a.offsets().clone(),
                    values,
                    nulls,
                )
            })
        }
        D::LargeList(e) => {
            let a = arr.as_list::<i64>();
            let values = retype(a.values(), e.data_type());
            Arc::new(unsafe {
                GenericListArray::<i64>::new_unchecked(
                    e.clone(),
                    a.offsets().clone(),
                    values,
                    nulls,
                )
            })
        }
        D::FixedSizeList(e, n) => {
            let a = arr.as_fixed_size_list();
            let values = retype(a.values(), e.data_type());
            Arc::new(unsafe {
                FixedSizeListArray::new_unchecked(e.clone(), *n, values, nulls, a.len())
            })
        }
        D::Map(e, sorted) => {
            let a = arr.as_map();
            let entries: ArrayRef = Arc::new(a.entries().clone());
            let entries = retype(&entries, e.data_type());
            Arc::new(unsafe {
                MapArray::new_unchecked(
                    e.clone(),
                    a.offsets().clone(),
                    entries.as_struct().clone(),
                    nulls,
                    *sorted,
                )
            })
        }
        D::Union(fs, _) => {
            let a = arr.as_union();
            let children = fs
                .iter()
                .map(|(id, f)| retype(a.child(id), f.data_type()))
                .collect();
            Arc::new(unsafe {
                UnionArray::new_unchecked(
                    fs.clone(),
                    a.type_ids().clone(),
                    a.offsets().cloned(),
                    children,
                )
            })
        }
        _ => arr.clone(),
    }
}

fn has_union(dt: &DataType) -> bool {
    match dt {
        DataType::Union(..) => true,
        dt => children(dt).any(|f| has_union(f.data_type())),
    }
}

fn has_dict(dt: &DataType) -> bool {
    match dt {
        DataType::Dictionary(..) => true,
        dt => children(dt).any(|f| has_dict(f.data_type())),
    }
}

fn children(dt: &DataType) -> Box<dyn Iterator<Item = &FieldRef> + '_> {
    use DataType as D;
    match dt {
        D::Struct(fs) => Box::new(fs.iter()),
        D::List(e) | D::LargeList(e) | D::FixedSizeList(e, _) | D::Map(e, _) => {
            Box::new(std::iter::once(e))
        }
        D::Union(fs, _) => Box::new(fs.iter().map(|(_, f)| f)),
        _ => Box::new(std::iter::empty()),
    }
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
        let (r, schema) = framed(r).map_err(Error::new)?;
        let r: Box<dyn Read + Send> = Box::new(r);
        // arrow-rs can panic on corrupt input.
        let reader = crate::catch_panic(|| StreamReader::try_new_buffered(r, None))
            .map_err(|msg| Error::new(format!("arrow/ipc: {msg}")))?
            .map_err(|e| Error::new(schema_error(e)))?;
        let types = Types {
            sctx,
            mapping: Mapping::Arrows,
        };
        let schema = schema.map(Arc::new);
        let typ = types.record(schema.clone().unwrap_or_else(|| reader.schema()).fields())?;
        Ok(Reader {
            sctx: sctx.clone(),
            reader,
            typ,
            schema,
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
            let mut batch = batch.map_err(arrow_error)?;
            if let Some(schema) = &self.schema {
                batch = restore(batch, schema)?;
            }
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
    let (r, schema) = framed(r)?;
    let mut reader = crate::catch_panic(|| StreamReader::try_new_buffered(r, None))
        .map_err(|msg| format!("arrow/ipc: {msg}"))?
        .map_err(schema_error)?;
    Types {
        sctx: &Context::new(),
        mapping: Mapping::Arrows,
    }
    .record(schema.map_or_else(|| reader.schema(), Arc::new).fields())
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

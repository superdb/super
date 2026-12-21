//! A writer of record batches (Go's `arrowio.Writer`), for the Arrow IPC
//! stream format and, with another sink, Parquet.

use std::io::Write;
use std::sync::Arc;

use arrow_array::{Array, ArrayRef, RecordBatch, StructArray};
use arrow_ipc::writer::{IpcWriteOptions, StreamWriter};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use superdb::{Context, Type, Value};
use superdb_vector::{self as vector, Any};

use super::fromvec::{arrow_data_type, build_field, is_recursive};
use super::gather::{Pick, gather};
use crate::Error;

/// Go's `recordBatchSize`: the values in each record batch but the last.
const RECORD_BATCH_SIZE: usize = 1024;

/// Where a [`Writer`] writes its record batches (Go's
/// `arrowio.WriteCloser`).
pub(crate) trait Sink {
    fn write(&mut self, batch: &RecordBatch) -> Result<(), Error>;
    /// Ends the output.
    fn close(&mut self) -> Result<(), Error>;
}

/// Makes the sink of a schema (Go's `NewWriterFunc`).  An error is the
/// detail of Go's "unsupported type" error.
pub(crate) type NewSink<'w, W> = fn(W, SchemaRef) -> Result<Box<dyn Sink + Send + 'w>, String>;

/// A writer of records of one type as Arrow record batches of 1024 records
/// (and a last of fewer).  The sink is made for the type of the first
/// record, and a record of another type is an error.
pub struct Writer<'w, W: Write + Send + 'w> {
    /// The output, until the sink takes it.
    out: Option<W>,
    new_sink: NewSink<'w, W>,
    sink: Option<Box<dyn Sink + Send + 'w>>,
    /// The prefix of errors: "arrowio" or "parquetio".
    prefix: &'static str,
    /// The record type, from the first record (Go's `typ`).
    typ: Option<Type>,
    /// The field of the struct array of the records.
    field: Option<Field>,
    schema: Option<SchemaRef>,
    /// Records not yet written, in order.
    pending: Vec<ArrayRef>,
    pending_len: usize,
    /// The context of vectors of values written one at a time.
    sctx: Context,
}

impl<'w, W: Write + Send + 'w> Writer<'w, W> {
    /// Go's `arrowio.NewWriter`: a writer of the Arrow IPC stream format.
    pub fn new(w: W) -> Writer<'w, W> {
        Writer::with_sink(w, "arrowio", new_ipc_sink)
    }

    pub(crate) fn with_sink(w: W, prefix: &'static str, new_sink: NewSink<'w, W>) -> Writer<'w, W> {
        Writer {
            out: Some(w),
            new_sink,
            sink: None,
            prefix,
            typ: None,
            field: None,
            schema: None,
            pending: Vec::new(),
            pending_len: 0,
            sctx: Context::new(),
        }
    }

    fn error(&self, msg: impl std::fmt::Display) -> Error {
        Error::new(format!("{}: {msg}", self.prefix))
    }

    /// Writes the values of `vec`, all of type `typ`.
    fn push_typed(&mut self, typ: &Type, vec: &Any) -> Result<(), Error> {
        if vec.is_empty() {
            return Ok(());
        }
        self.check_type(typ, vec, 0)?;
        let field = self.field.as_ref().unwrap();
        let arr = build_field(field, typ.under(), vec).map_err(|e| self.error(e))?;
        self.push_array(arr)
    }

    /// Writes the values of a dynamic vector: each run of values of one
    /// type at a time, as Go writes them, but each of the vector's
    /// vectors made an array only once (a vector per run, a view of a few
    /// of a vector's values, would make its whole array each time).
    fn push_dynamic(&mut self, d: &vector::Dynamic) -> Result<(), Error> {
        let forward = d.forward_tag_map();
        let types: Vec<Type> = d.values.iter().map(|v| v.typ()).collect();
        let mut built: Vec<Option<ArrayRef>> = vec![None; d.values.len()];
        let mut i = 0;
        while i < d.tags.len() {
            let typ = &types[d.tags[i] as usize];
            let mut j = i + 1;
            while j < d.tags.len() && types[d.tags[j] as usize] == *typ {
                j += 1;
            }
            self.check_type(typ, &d.values[d.tags[i] as usize], forward[i])?;
            let field = self.field.clone().unwrap();
            // The vectors of the run, in order of first use, and the
            // (vector, slot) of each value.
            let mut srcs: Vec<usize> = Vec::new();
            let mut picks: Vec<Pick> = Vec::with_capacity(j - i);
            for k in i..j {
                let t = d.tags[k] as usize;
                if built[t].is_none() {
                    let arr = build_field(&field, typ.under(), &d.values[t])
                        .map_err(|e| self.error(e))?;
                    built[t] = Some(arr);
                }
                let s = match srcs.iter().position(|&x| x == t) {
                    Some(s) => s,
                    None => {
                        srcs.push(t);
                        srcs.len() - 1
                    }
                };
                picks.push(Some((s, forward[k] as usize)));
            }
            let refs: Vec<&dyn Array> = srcs
                .iter()
                .map(|&t| built[t].as_ref().unwrap().as_ref())
                .collect();
            let arr = gather(field.data_type(), &refs, &picks).map_err(|e| self.error(e))?;
            self.push_array(arr)?;
            i = j;
        }
        Ok(())
    }

    /// Checks that values of type `typ` (the first of which is `slot` of
    /// `vec`) can be written: Go's errors for a value that isn't a record
    /// and a change of type.  The first type makes the schema.
    fn check_type(&mut self, typ: &Type, vec: &Any, slot: u32) -> Result<(), Error> {
        let rec = typ.under();
        if rec.fields().is_none() {
            let v = vector::to_value(vec, slot)?;
            return Err(self.error(format!("not a record: {}", superdb::sup::format_value(&v))));
        }
        match &self.typ {
            None => self.start(typ),
            Some(t) if t != rec => Err(self.error(format!(
                "encountered multiple types (consider 'fuse'): {} and {}",
                superdb::sup::format_type(t),
                superdb::sup::format_type(rec)
            ))),
            Some(_) => Ok(()),
        }
    }

    /// Adds `arr`, records of the schema's type, to those pending, and
    /// writes record batches of them.
    fn push_array(&mut self, arr: ArrayRef) -> Result<(), Error> {
        self.pending_len += arr.len();
        self.pending.push(arr);
        // Go's Parquet writer prefixes the errors of its Write, including
        // those of the batches it writes, but not those of its Close.
        self.flush(RECORD_BATCH_SIZE).map_err(|e| {
            let msg = e.to_string();
            if self.prefix == "parquetio" && !msg.starts_with("parquetio: ") {
                Error::new(format!("parquetio: {msg}"))
            } else {
                e
            }
        })
    }

    /// Makes the schema and sink for records of type `typ`.
    fn start(&mut self, typ: &Type) -> Result<(), Error> {
        if is_recursive(typ, &mut Vec::new()) {
            return Err(self.error(format!(
                "unsupported type: {}",
                superdb::sup::format_type(typ)
            )));
        }
        let rec = typ.under().clone();
        let dt =
            arrow_data_type(&rec).map_err(|e| self.error(format!("unsupported type: {}", e.0)))?;
        let DataType::Struct(fields) = &dt else {
            unreachable!("record type")
        };
        let schema = Arc::new(Schema::new(fields.clone()));
        let out = self.out.take().expect("output");
        let sink = (self.new_sink)(out, schema.clone())
            .map_err(|e| self.error(format!("unsupported type: {e}")))?;
        self.sink = Some(sink);
        self.field = Some(Field::new("", dt, false));
        self.schema = Some(schema);
        self.typ = Some(rec);
        Ok(())
    }

    /// Writes record batches of `RECORD_BATCH_SIZE` records while at least
    /// `min` are pending (Go's `flush`).
    fn flush(&mut self, min: usize) -> Result<(), Error> {
        while self.pending_len >= min && self.pending_len > 0 {
            let n = self.pending_len.min(RECORD_BATCH_SIZE);
            let batch = self.take_batch(n).map_err(|e| self.error(e))?;
            let schema = self.schema.clone().unwrap();
            let s = batch.as_any().downcast_ref::<StructArray>().unwrap();
            let rb =
                RecordBatch::try_new(schema, s.columns().to_vec()).map_err(|e| self.error(e))?;
            self.sink.as_mut().unwrap().write(&rb)?;
        }
        Ok(())
    }

    /// Takes the first `n` pending records as one array.
    fn take_batch(&mut self, n: usize) -> Result<ArrayRef, Error> {
        let mut parts: Vec<ArrayRef> = Vec::new();
        let mut need = n;
        let mut rest = Vec::new();
        for arr in self.pending.drain(..) {
            if need == 0 {
                rest.push(arr);
            } else if arr.len() <= need {
                need -= arr.len();
                parts.push(arr);
            } else {
                parts.push(arr.slice(0, need));
                rest.push(arr.slice(need, arr.len() - need));
                need = 0;
            }
        }
        self.pending = rest;
        self.pending_len -= n;
        if parts.len() == 1 {
            return Ok(parts.pop().unwrap());
        }
        // Not arrow-rs's concat, which checks nulls gather doesn't (see
        // gather.rs).
        let refs: Vec<&dyn Array> = parts.iter().map(|a| a.as_ref()).collect();
        let picks: Vec<Pick> = parts
            .iter()
            .enumerate()
            .flat_map(|(s, a)| (0..a.len()).map(move |i| Some((s, i))))
            .collect();
        gather(parts[0].data_type(), &refs, &picks)
    }
}

impl<'w, W: Write + Send + 'w> crate::Writer for Writer<'w, W> {
    fn write(&mut self, val: &Value) -> Result<(), Error> {
        match vector::from_values(&self.sctx, std::slice::from_ref(val)) {
            Some(vec) => self.push(&vec),
            None => Ok(()),
        }
    }

    fn push(&mut self, vec: &Any) -> Result<(), Error> {
        match vector::under(vec) {
            // Vectors of one type (as fuse gives, many short ones) are
            // merged first: one array each, rather than a gather of
            // values from many.
            Any::Dynamic(d) => match vector::vbuild::merge_same_types_in_dynamic(d) {
                Any::Dynamic(d) => self.push_dynamic(&d),
                vec => self.push_typed(&vec.typ(), &vec),
            },
            Any::View(_) | Any::Const(_) | Any::Dict(_) if vector::type_at_is_dynamic(vec) => {
                crate::write_vec(self, vec)
            }
            _ => self.push_typed(&vec.typ(), vec),
        }
    }

    fn close(&mut self) -> Result<(), Error> {
        if self.sink.is_some() {
            let r = self.flush(1);
            let r2 = self.sink.as_mut().unwrap().close();
            self.sink = None;
            r?;
            r2?;
        } else if let Some(mut out) = self.out.take() {
            out.flush()?;
        }
        Ok(())
    }
}

/// The Arrow IPC stream writer of a schema.
fn new_ipc_sink<'w, W: Write + Send + 'w>(
    w: W,
    schema: SchemaRef,
) -> Result<Box<dyn Sink + Send + 'w>, String> {
    let opts = IpcWriteOptions::try_new(8, false, arrow_ipc::MetadataVersion::V5)
        .map_err(|e| e.to_string())?;
    let writer = StreamWriter::try_new_with_options(w, &schema, opts).map_err(|e| e.to_string())?;
    Ok(Box::new(IpcSink(writer)))
}

struct IpcSink<W: Write>(StreamWriter<W>);

impl<W: Write> Sink for IpcSink<W> {
    fn write(&mut self, batch: &RecordBatch) -> Result<(), Error> {
        self.0.write(batch).map_err(|e| Error::new(e.to_string()))
    }

    fn close(&mut self) -> Result<(), Error> {
        self.0.finish().map_err(|e| Error::new(e.to_string()))?;
        self.0.get_mut().flush()?;
        Ok(())
    }
}

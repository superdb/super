//! A reader of Parquet (Go's `parquetio.Reader`), which builds vectors
//! from the Arrow arrays arrow-rs decodes, a row group at a time.
//!
//! As in Go, the scan's projection picks the columns read, and a query
//! that needs no data (e.g., `count()`) gets null vectors of each row
//! group's length without reading any.  Row groups are decoded on up to
//! `concurrent_readers` threads and delivered in order (see
//! [`Pipeline`]).  A row group's column chunks that are read are read
//! whole before it's decoded ([`Prefetched`]), as Go's reader reads a
//! chunk, so an object in remote storage is read a chunk (or a run of
//! adjacent chunks) a request.  Go's reader also skips row groups by their
//! statistics with the scan's meta filter, which isn't ported.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::sync::{Arc, Condvar, Mutex};

use arrow_array::{ArrayRef, RecordBatch};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use bytes::Bytes;
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::{
    ArrowReaderMetadata, ArrowReaderOptions, ParquetRecordBatchReader,
    ParquetRecordBatchReaderBuilder,
};
use parquet::column::reader::ColumnReaderImpl;
use parquet::data_type::FixedLenByteArrayType;
use parquet::file::reader::{ChunkReader, Length};
use parquet::file::serialized_reader::SerializedPageReader;
use superdb::{Context, Type};
use superdb_vector::Any;
use superdb_vector::projection::Projection;

use crate::anyio::{Input, ReadSeek, Source};
use crate::arrowio::tovec::VecBuilder;
use crate::arrowio::types::{Mapping, Types};
use crate::{Error, VecReader};

/// Go's `ArrowReadProperties.BatchSize`.
const BATCH_SIZE: usize = 16184;

/// Go's `errNotSeekable`.
const NOT_SEEKABLE: &str = "Parquet format requires seekable input";

/// The bytes of a seekable input, shared by the threads that read it.
pub(crate) struct SeekSource {
    r: Mutex<Box<dyn ReadSeek>>,
    /// The input's bytes read at offsets, if it can be (an object in
    /// remote storage), so that the threads don't take turns.
    at: Option<Arc<dyn superdb::bsup::ReadAt>>,
    start: u64,
    len: u64,
}

impl SeekSource {
    pub(crate) fn new(mut r: Box<dyn ReadSeek>) -> io::Result<SeekSource> {
        let start = r.stream_position()?;
        let end = r.seek(SeekFrom::End(0))?;
        let any: &dyn std::any::Any = &*r;
        let at = any
            .downcast_ref::<superdb::bsup::ReadAtReader>()
            .map(|r| r.parts().0);
        Ok(SeekSource {
            r: Mutex::new(r),
            at,
            start,
            len: end - start,
        })
    }

    fn read_at(&self, off: u64, b: &mut [u8]) -> io::Result<usize> {
        if let Some(at) = &self.at {
            let n = (b.len() as u64).min(self.len.saturating_sub(off)) as usize;
            at.read_exact_at(&mut b[..n], self.start + off)?;
            return Ok(n);
        }
        let mut r = self.r.lock().unwrap_or_else(|e| e.into_inner());
        r.seek(SeekFrom::Start(self.start + off))?;
        let mut n = 0;
        while n < b.len() {
            match r.read(&mut b[n..])? {
                0 => break,
                k => n += k,
            }
        }
        Ok(n)
    }
}

impl Length for SeekSource {
    fn len(&self) -> u64 {
        self.len
    }
}

/// A reader of a [`SeekSource`] from an offset.
pub(crate) struct OffsetReader {
    src: Arc<SeekSource>,
    off: u64,
}

impl Read for OffsetReader {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let n = self.src.read_at(self.off, b)?;
        self.off += n as u64;
        Ok(n)
    }
}

/// A [`SeekSource`] that can be cloned for each reader of it.
#[derive(Clone)]
pub(crate) struct Shared(Arc<SeekSource>);

impl Length for Shared {
    fn len(&self) -> u64 {
        self.0.len
    }
}

impl ChunkReader for Shared {
    type T = BufReader<OffsetReader>;

    fn get_read(&self, start: u64) -> parquet::errors::Result<Self::T> {
        Ok(BufReader::with_capacity(
            64 * 1024,
            OffsetReader {
                src: self.0.clone(),
                off: start,
            },
        ))
    }

    fn get_bytes(&self, start: u64, length: usize) -> parquet::errors::Result<Bytes> {
        let mut b = vec![0u8; length];
        let n = self.0.read_at(start, &mut b)?;
        if n < length {
            return Err(parquet::errors::ParquetError::EOF(format!(
                "expected {length} bytes at offset {start}, found {n}"
            )));
        }
        Ok(b.into())
    }
}

/// The most bytes of adjacent column chunks [`Prefetched`] reads at once:
/// larger ones are read a page at a time, as they're decoded.
const PREFETCH_MAX: u64 = 64 << 20;

/// A row group's column chunks that the reader reads, read before it's
/// decoded, each run of adjacent chunks in one read (as arrow-rs's async
/// reader reads them, and as Go's reader reads a chunk), rather than a
/// page header and then a page at a time: on S3, a request each.  Reads
/// elsewhere go to the file.
#[derive(Clone)]
struct Prefetched {
    file: Shared,
    chunks: Arc<Vec<(u64, Bytes)>>,
}

impl Prefetched {
    /// Reads the chunks of `ranges` (offsets and lengths) of `file`.
    fn read(file: &Shared, mut ranges: Vec<(u64, u64)>) -> parquet::errors::Result<Prefetched> {
        ranges.retain(|&(start, len)| {
            len > 0 && start.checked_add(len).is_some_and(|e| e <= file.len())
        });
        ranges.sort_unstable();
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for (start, len) in ranges {
            match runs.last_mut() {
                Some((s, l))
                    if start <= *s + *l && (start + len).max(*s + *l) - *s <= PREFETCH_MAX =>
                {
                    *l = (start + len).max(*s + *l) - *s;
                }
                _ => runs.push((start, len)),
            }
        }
        let chunks = runs
            .into_iter()
            .filter(|&(_, len)| len <= PREFETCH_MAX)
            .map(|(start, len)| Ok((start, file.get_bytes(start, len as usize)?)))
            .collect::<parquet::errors::Result<_>>()?;
        Ok(Prefetched {
            file: file.clone(),
            chunks: Arc::new(chunks),
        })
    }

    /// The chunk `start` is in, and where in it.
    fn chunk(&self, start: u64) -> Option<(&u64, &Bytes, usize)> {
        self.chunks.iter().find_map(|(s, b)| {
            (start >= *s && start - s < b.len() as u64).then(|| (s, b, (start - s) as usize))
        })
    }
}

impl Length for Prefetched {
    fn len(&self) -> u64 {
        self.file.len()
    }
}

impl ChunkReader for Prefetched {
    type T = PageReader;

    fn get_read(&self, start: u64) -> parquet::errors::Result<PageReader> {
        Ok(match self.chunk(start) {
            Some((s, b, at)) => PageReader {
                mem: io::Cursor::new(b.slice(at..)),
                rest: None,
                file: self.file.clone(),
                end: s + b.len() as u64,
            },
            None => PageReader {
                mem: io::Cursor::new(Bytes::new()),
                rest: Some(self.file.get_read(start)?),
                file: self.file.clone(),
                end: start,
            },
        })
    }

    fn get_bytes(&self, start: u64, length: usize) -> parquet::errors::Result<Bytes> {
        match self.chunk(start) {
            Some((_, b, at)) if at + length <= b.len() => Ok(b.slice(at..at + length)),
            _ => self.file.get_bytes(start, length),
        }
    }
}

/// A reader from an offset of a [`Prefetched`]: its chunk's bytes, and
/// then (only for a page that runs past its chunk, which a file that's
/// whole has none of) the file's.
struct PageReader {
    mem: io::Cursor<Bytes>,
    rest: Option<BufReader<OffsetReader>>,
    file: Shared,
    /// Where the file's bytes start.
    end: u64,
}

impl Read for PageReader {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let n = self.mem.read(b)?;
        if n > 0 || b.is_empty() {
            return Ok(n);
        }
        if self.rest.is_none() {
            let r = self.file.get_read(self.end).map_err(io::Error::other)?;
            self.rest = Some(r);
        }
        self.rest.as_mut().expect("just set").read(b)
    }
}

fn parquet_error(e: parquet::errors::ParquetError) -> Error {
    Error::new(e.to_string())
}

/// The deepest Parquet schema read.  Converting a schema to Arrow's
/// recurses for each level (in the parquet crate), so deeper schemas are
/// an error rather than a stack overflow in a browser, whose stack is
/// small (see [`superdb::MAX_DEPTH`]).
const MAX_SCHEMA_DEPTH: usize = superdb::MAX_DEPTH;

/// [`ArrowReaderMetadata::load`], failing on a schema nested deeper than
/// [`MAX_SCHEMA_DEPTH`] before converting it.
fn load_metadata(source: &Shared, opts: ArrowReaderOptions) -> Result<ArrowReaderMetadata, Error> {
    let md = parquet::file::metadata::ParquetMetaDataReader::new()
        .parse_and_finish(source)
        .map_err(parquet_error)?;
    // Each leaf's path names the groups above it.
    let depth = md
        .file_metadata()
        .schema_descr()
        .columns()
        .iter()
        .map(|c| c.path().parts().len())
        .max()
        .unwrap_or(0);
    if depth > MAX_SCHEMA_DEPTH {
        return Err(Error::new(format!(
            "Parquet schema nested too deeply ({depth} levels; the limit is {MAX_SCHEMA_DEPTH})"
        )));
    }
    ArrowReaderMetadata::try_new(Arc::new(md), opts).map_err(parquet_error)
}

/// A panic in arrow-rs or parquet as an error (as corrupt input can make
/// them panic).
fn guarded<T>(f: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
    crate::catch_panic(f).unwrap_or_else(|msg| Err(Error::new(format!("parquet: {msg}"))))
}

/// A top-level column of Parquet's INTERVAL type, which pqarrow reads as
/// 12-byte fixed-size binary (bytes in Go) and arrow-rs as an Arrow
/// interval, losing bytes: the reader reads it itself.
struct IntervalColumn {
    /// Its field in the file's schema.
    root: usize,
    /// Its leaf column.
    leaf: usize,
}

/// What the reader reads of each row group.
struct Plan {
    source: Shared,
    meta: ArrowReaderMetadata,
    /// The file's schema, with INTERVAL columns as FixedSizeBinary(12).
    schema: SchemaRef,
    /// The fields read, in the file's order.
    roots: Vec<usize>,
    /// The leaf columns arrow-rs reads (all but INTERVAL columns), if any.
    mask: Option<ProjectionMask>,
    /// The INTERVAL columns read.
    intervals: Vec<IntervalColumn>,
    /// The order of the columns of the batches read, as Go's pqarrow gives
    /// them (in the order of the projection), if not the file's.
    order: Option<Vec<usize>>,
    /// Whether the query needs none of the data.
    empty: bool,
    /// For `empty`, whether the rows are empty records (not nulls).
    shells: bool,
}

impl Plan {
    /// Whether the reader reads leaf column `c`.
    fn reads(&self, c: usize) -> bool {
        self.mask.as_ref().is_some_and(|m| m.leaf_included(c))
            || self.intervals.iter().any(|i| i.leaf == c)
    }

    /// The uncompressed bytes of the columns read of row group `rg`.
    fn row_group_bytes(&self, rg: usize) -> usize {
        let md = self.meta.metadata().row_group(rg);
        (0..md.num_columns())
            .filter(|&c| self.reads(c))
            .map(|c| md.column(c).uncompressed_size().max(0) as usize)
            .sum()
    }
}

/// The batches of a row group, read as they're needed.
enum Batches {
    /// The row group's length, for a query that needs no data.
    Nulls(Option<u32>),
    Rows {
        arrow: Option<ParquetRecordBatchReader>,
        intervals: Vec<ColumnReaderImpl<FixedLenByteArrayType>>,
        /// The rows not yet read.
        left: usize,
        typ: Option<Type>,
    },
}

impl Plan {
    /// The batches of row group `rg`.
    fn open(&self, rg: usize) -> Result<Batches, Error> {
        let md = self.meta.metadata().row_group(rg);
        let rows = md.num_rows() as usize;
        if self.empty {
            return Ok(Batches::Nulls(Some(rows as u32)));
        }
        guarded(|| {
            let ranges = (0..md.num_columns())
                .filter(|&c| self.reads(c))
                .map(|c| {
                    let (start, len) = md.column(c).byte_range();
                    (start, len)
                })
                .collect();
            let source = Prefetched::read(&self.source, ranges).map_err(parquet_error)?;
            let arrow = match &self.mask {
                Some(mask) => Some(
                    ParquetRecordBatchReaderBuilder::new_with_metadata(
                        source.clone(),
                        self.meta.clone(),
                    )
                    .with_row_groups(vec![rg])
                    .with_batch_size(BATCH_SIZE)
                    .with_projection(mask.clone())
                    .build()
                    .map_err(parquet_error)?,
                ),
                None => None,
            };
            let descr = self.meta.metadata().file_metadata().schema_descr_ptr();
            let mut intervals = Vec::new();
            for c in &self.intervals {
                let pages = SerializedPageReader::new(
                    Arc::new(source.clone()),
                    md.column(c.leaf),
                    rows,
                    None,
                )
                .map_err(parquet_error)?;
                intervals.push(ColumnReaderImpl::new(descr.column(c.leaf), Box::new(pages)));
            }
            Ok(Batches::Rows {
                arrow,
                intervals,
                left: rows,
                typ: None,
            })
        })
    }

    /// The next vector of `batches` and the bytes of the Arrow batch it
    /// came from.
    fn next(&self, sctx: &Context, batches: &mut Batches) -> Result<Option<(Any, usize)>, Error> {
        let (arrow, intervals, left, typ) = match batches {
            Batches::Nulls(n) => {
                let Some(n) = n.take().filter(|&n| n > 0) else {
                    return Ok(None);
                };
                if self.shells {
                    let typ = sctx
                        .lookup_type_record(Vec::new())
                        .map_err(|e| Error::new(e.to_string()))?;
                    let vec = superdb_vector::Record::new(typ, Vec::new(), n);
                    return Ok(Some((vec.into(), 0)));
                }
                return Ok(Some((superdb_vector::Null::new(n).into(), 0)));
            }
            Batches::Rows {
                arrow,
                intervals,
                left,
                typ,
            } => (arrow, intervals, left, typ),
        };
        loop {
            let (batch, rows) = match arrow {
                // arrow-rs can panic on corrupt input.
                Some(r) => match guarded(|| Ok(r.next()))? {
                    None => return Ok(None),
                    Some(b) => {
                        let b = b.map_err(|e| Error::new(e.to_string()))?;
                        let n = b.num_rows();
                        (Some(b), n)
                    }
                },
                None => (None, (*left).min(BATCH_SIZE)),
            };
            if rows == 0 {
                if batch.is_none() {
                    return Ok(None);
                }
                continue;
            }
            *left = left.saturating_sub(rows);
            let batch = self.assemble(batch, intervals, rows)?;
            let bytes = batch.get_array_memory_size();
            let t = match typ {
                Some(t) => t.clone(),
                None => {
                    let types = Types {
                        sctx,
                        mapping: Mapping::Parquet,
                    };
                    let t = types.record(batch.schema().fields())?;
                    *typ = Some(t.clone());
                    t
                }
            };
            let builder = VecBuilder {
                sctx,
                mapping: Mapping::Parquet,
            };
            return Ok(Some((builder.batch(&batch, &t)?, bytes)));
        }
    }

    /// The batch of `rows` rows of the fields read: those arrow-rs read, in
    /// `batch`, and the INTERVAL columns, read here, in the projection's
    /// order.
    fn assemble(
        &self,
        batch: Option<RecordBatch>,
        intervals: &mut [ColumnReaderImpl<FixedLenByteArrayType>],
        rows: usize,
    ) -> Result<RecordBatch, Error> {
        let batch = if self.intervals.is_empty() {
            batch.expect("arrow-rs reads every column")
        } else {
            let mut from_arrow = batch
                .map(|b| b.columns().to_vec())
                .unwrap_or_default()
                .into_iter();
            let mut readers = intervals.iter_mut();
            let mut fields = Vec::with_capacity(self.roots.len());
            let mut columns = Vec::with_capacity(self.roots.len());
            for &root in &self.roots {
                let field = self.schema.field(root).clone();
                let col = if self.intervals.iter().any(|c| c.root == root) {
                    read_interval(readers.next().unwrap(), &field, rows)?
                } else {
                    from_arrow.next().expect("a column per field")
                };
                fields.push(field.with_data_type(col.data_type().clone()));
                columns.push(col);
            }
            let opts = arrow_array::RecordBatchOptions::new().with_row_count(Some(rows));
            RecordBatch::try_new_with_options(Arc::new(Schema::new(fields)), columns, &opts)
                .map_err(|e| Error::new(e.to_string()))?
        };
        match &self.order {
            Some(order) => batch.project(order).map_err(|e| Error::new(e.to_string())),
            None => Ok(batch),
        }
    }
}

/// The next `rows` values of an INTERVAL column, as 12-byte binary.
fn read_interval(
    r: &mut ColumnReaderImpl<FixedLenByteArrayType>,
    field: &Field,
    rows: usize,
) -> Result<ArrayRef, Error> {
    let mut defs = Vec::with_capacity(rows);
    let mut values = Vec::with_capacity(rows);
    let mut got = 0;
    while got < rows {
        // parquet can panic on corrupt input.
        let (records, _, _) = guarded(|| {
            r.read_records(
                rows - got,
                field.is_nullable().then_some(&mut defs),
                None,
                &mut values,
            )
            .map_err(parquet_error)
        })?;
        if records == 0 {
            return Err(Error::new("parquet: INTERVAL column ended early"));
        }
        got += records;
    }
    let mut bytes = Vec::with_capacity(rows * 12);
    let mut nulls = Vec::with_capacity(rows);
    let mut vals = values.iter();
    for i in 0..rows {
        // A required column has no definition levels.
        let valid = defs.get(i).is_none_or(|&d| d > 0);
        nulls.push(valid);
        match valid.then(|| vals.next()).flatten() {
            Some(v) if v.data().len() == 12 => bytes.extend_from_slice(v.data()),
            Some(_) => return Err(Error::new("parquet: INTERVAL value isn't 12 bytes")),
            None => bytes.extend_from_slice(&[0; 12]),
        }
    }
    let nulls = field
        .is_nullable()
        .then(|| arrow_buffer::NullBuffer::from(nulls));
    let arr = arrow_array::FixedSizeBinaryArray::try_new(12, bytes.into(), nulls)
        .map_err(|e| Error::new(e.to_string()))?;
    Ok(Arc::new(arr))
}

/// A reader of a Parquet input, a vector per batch of a row group.
pub struct Reader {
    sctx: Context,
    plan: Arc<Plan>,
    num_row_groups: usize,
    /// On one thread: the next row group and the batches of the current.
    next_row_group: usize,
    current: Option<Batches>,
    concurrent: usize,
    pipeline: Option<Pipeline>,
    /// The error that ended the input, which later reads give again.
    failed: Option<Error>,
}

impl Reader {
    /// Go's `parquetio.NewReader`: a reader of `input`, which must be
    /// seekable, reading the data `projection` needs on up to `concurrent`
    /// threads.
    pub fn new(
        sctx: &Context,
        input: Input,
        projection: &Projection,
        concurrent: usize,
    ) -> Result<Reader, Error> {
        Reader::open(sctx, input, projection, concurrent).map_err(|(e, _)| e)
    }

    /// [`Reader::new`], returning the input, from its start, if it isn't
    /// Parquet (for format detection, which then tries other formats).
    pub fn open(
        sctx: &Context,
        input: Input,
        projection: &Projection,
        concurrent: usize,
    ) -> Result<Reader, (Error, Input)> {
        let r = match input.into_source() {
            Source::Seek(r) => r,
            Source::Stream(r) => return Err((Error::new(NOT_SEEKABLE), Input::from_reader(r))),
        };
        let src = match SeekSource::new(r) {
            Ok(s) => Arc::new(s),
            Err(e) => {
                return Err((Error::from(e), Input::from_bytes(Vec::<u8>::new())));
            }
        };
        let source = Shared(src);
        // The types are the Parquet schema's, never those of an Arrow
        // schema a writer stored in the file.  This is not what pqarrow
        // does: it applies parts of a stored schema by default
        // (applyOriginalStorageMetadata), and Go then fails on some of
        // the types it restores (large binaries and lists, dictionaries,
        // durations, fixed-size lists of size 0, extension types on the
        // wrong storage), all of which Rust reads.  See DIVERGENCES
        // "Parquet reader: a stored Arrow schema".
        let opts = ArrowReaderOptions::new().with_skip_arrow_metadata(true);
        let meta = match guarded(|| load_metadata(&source, opts)) {
            Ok(m) => m,
            Err(e) => {
                let Shared(src) = source;
                let s = Arc::try_unwrap(src).ok().expect("no other references");
                let mut r = s.r.into_inner().unwrap_or_else(|e| e.into_inner());
                let input = match r.seek(SeekFrom::Start(s.start)) {
                    Ok(_) => Input::from_seekable(r),
                    Err(_) => Input::from_bytes(Vec::<u8>::new()),
                };
                return Err((e, input));
            }
        };
        let (schema, all_intervals) = interval_columns(&meta);
        // The rows are records, so a guard at the top (see
        // Projection::resolve_guard) is resolved for their type.  A guard
        // below the top needs all of the data of its column here.
        let proj = match projection.guard() {
            Some(_) => Types {
                sctx,
                mapping: Mapping::ParquetSchema,
            }
            .record(schema.fields())
            .ok()
            .and_then(|typ| projection.resolve_guard(&typ))
            .unwrap_or_else(Projection::all),
            None => projection.clone(),
        };
        // A guard that needs no data needs the rows to be records.
        let shells = projection.guard().is_some() && proj.is_empty();
        // Type-only projections aren't supported, so the data for those
        // paths is read.
        let proj = proj.no_types();
        let empty = proj.is_empty();
        let (leaves, roots) = column_mask(&meta, &proj.paths());
        let descr = meta.metadata().file_metadata().schema_descr();
        let (leaves, roots) = if leaves.is_empty() {
            (
                (0..descr.num_columns()).collect::<Vec<_>>(),
                (0..schema.fields().len()).collect::<Vec<_>>(),
            )
        } else {
            (leaves, roots)
        };
        let intervals: Vec<IntervalColumn> = all_intervals
            .into_iter()
            .filter(|c| roots.contains(&c.root))
            .collect();
        let arrow_leaves: Vec<usize> = leaves
            .into_iter()
            .filter(|l| !intervals.iter().any(|c| c.leaf == *l))
            .collect();
        let mask = (!arrow_leaves.is_empty()).then(|| ProjectionMask::leaves(descr, arrow_leaves));
        // The batches hold the roots in the file's order.
        let mut sorted = roots.clone();
        sorted.sort();
        let order: Vec<usize> = roots
            .iter()
            .map(|r| sorted.iter().position(|s| s == r).unwrap())
            .collect();
        let identity = order.iter().enumerate().all(|(i, &o)| i == o);
        let num_row_groups = meta.metadata().num_row_groups();
        Ok(Reader {
            sctx: sctx.clone(),
            plan: Arc::new(Plan {
                source,
                meta,
                schema,
                roots: sorted,
                mask,
                intervals,
                order: (!identity).then_some(order),
                empty,
                shells,
            }),
            num_row_groups,
            next_row_group: 0,
            current: None,
            concurrent: concurrent.max(1),
            pipeline: None,
            failed: None,
        })
    }

    /// Go's `Reader.Type`: the type of the file's records.  Decimals have
    /// the reader's float64 type; other types are those of the Arrow
    /// reader (as Go's `arrowio.NewTypeFromSchema` gives them).
    pub fn typ(&self) -> Result<Type, Error> {
        let types = Types {
            sctx: &self.sctx,
            mapping: Mapping::ParquetSchema,
        };
        types.record(self.plan.schema.fields())
    }
}

/// The file's Arrow schema with its top-level INTERVAL columns as
/// FixedSizeBinary(12), as pqarrow reads them, and those columns.
fn interval_columns(meta: &ArrowReaderMetadata) -> (SchemaRef, Vec<IntervalColumn>) {
    let descr = meta.metadata().file_metadata().schema_descr();
    let schema = meta.schema();
    let mut cols = Vec::new();
    let mut fields: Vec<Field> = schema.fields().iter().map(|f| f.as_ref().clone()).collect();
    for leaf in 0..descr.num_columns() {
        let col = descr.column(leaf);
        let root = descr.get_column_root_idx(leaf);
        if col.path().parts().len() == 1
            && col.converted_type() == parquet::basic::ConvertedType::INTERVAL
            && root < fields.len()
            && matches!(fields[root].data_type(), DataType::Interval(_))
        {
            fields[root] = fields[root]
                .clone()
                .with_data_type(DataType::FixedSizeBinary(12));
            cols.push(IntervalColumn { root, leaf });
        }
    }
    if cols.is_empty() {
        return (schema.clone(), cols);
    }
    let schema = Schema::new_with_metadata(fields, schema.metadata().clone());
    (Arc::new(schema), cols)
}

/// Go's `columnIndexes` and pqarrow's `GetFieldIndices`: the leaf columns
/// under `paths`, and the top-level fields they belong to, by first
/// occurrence.  None means every column, as in Go.  A leaf on a path
/// (e.g., a scalar column `x` for the path `x.y`) is the value there, so
/// it's read too; Go doesn't read it, and its field is then missing (see
/// port/DIVERGENCES.md).
fn column_mask(meta: &ArrowReaderMetadata, paths: &[Vec<String>]) -> (Vec<usize>, Vec<usize>) {
    let descr = meta.metadata().file_metadata().schema_descr();
    let mut leaves = Vec::new();
    let mut roots: Vec<usize> = Vec::new();
    let mut add = |i: usize, leaves: &mut Vec<usize>| {
        if !leaves.contains(&i) {
            leaves.push(i);
        }
        let root = descr.get_column_root_idx(i);
        if !roots.contains(&root) {
            roots.push(root);
        }
    };
    for path in paths {
        let mut found = false;
        for i in 0..descr.num_columns() {
            let col = descr.column(i);
            let parts = col.path().parts();
            let n = parts.len().min(path.len());
            if parts[..n] == path[..n] {
                add(i, &mut leaves);
                found = true;
            }
        }
        if !found {
            // The path goes through a list (whose leaves are under
            // wrapper groups, e.g., `y.list.element` for `y.t`), or
            // isn't there: read all of its top-level field, if any.
            // (Go reads nothing for it, so the field is missing.)
            for i in 0..descr.num_columns() {
                if descr.column(i).path().parts().first() == path.first() {
                    add(i, &mut leaves);
                }
            }
        }
    }
    (leaves, roots)
}

impl VecReader for Reader {
    fn read_vec(&mut self) -> Result<Option<Any>, Error> {
        if let Some(e) = &self.failed {
            return Err(e.clone());
        }
        // pqarrow reads no columns of a file that has none (whatever its
        // rows).
        if self
            .plan
            .meta
            .metadata()
            .file_metadata()
            .schema_descr()
            .num_columns()
            == 0
        {
            let e = Error::new("no leaf column readers matched col indices");
            self.failed = Some(e.clone());
            return Err(e);
        }
        let r = if self.concurrent > 1 && self.num_row_groups > 1 {
            let (sctx, plan, n, k) = (&self.sctx, &self.plan, self.num_row_groups, self.concurrent);
            self.pipeline
                .get_or_insert_with(|| Pipeline::start(sctx, plan.clone(), n, k))
                .next()
        } else {
            self.next_serial()
        };
        if let Err(e) = &r {
            self.failed = Some(e.clone());
        }
        r
    }

    fn schema_type(&self) -> Option<Type> {
        self.typ().ok()
    }
}

impl Reader {
    /// The next vector, reading the row groups on this thread.
    fn next_serial(&mut self) -> Result<Option<Any>, Error> {
        loop {
            if let Some(b) = &mut self.current {
                match self.plan.next(&self.sctx, b)? {
                    Some((v, _)) if v.is_empty() => continue,
                    Some((v, _)) => return Ok(Some(v)),
                    None => self.current = None,
                }
            }
            if self.next_row_group >= self.num_row_groups {
                return Ok(None);
            }
            self.current = Some(self.plan.open(self.next_row_group)?);
            self.next_row_group += 1;
        }
    }
}

/// The most bytes of decoded batches that threads hold for row groups
/// after the one being delivered before they wait.
const READ_AHEAD_BYTES: usize = 4 << 20;

/// The most uncompressed bytes (of the columns read) of the row groups
/// being decoded at once, beyond the one being delivered: a thread takes
/// another row group only while they fit, so large row groups are
/// decoded on fewer threads.
const IN_FLIGHT_BYTES: usize = 16 << 20;

/// Row groups decoded on several threads and delivered in order, a batch
/// at a time as it's decoded.  Each thread takes the next row group; no
/// more than one row group per thread is read ahead of the one delivered,
/// and threads ahead of it stop while their batches hold more than
/// [`READ_AHEAD_BYTES`].  A failure (a panic in arrow-rs or parquet
/// included) is its row group's last batch, and row groups after it
/// aren't read.
struct Pipeline {
    shared: Arc<(Mutex<State>, Condvar)>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct Group {
    batches: VecDeque<(Result<Any, Error>, usize)>,
    done: bool,
    /// [`Plan::row_group_bytes`].
    bytes: usize,
    /// The panic of the thread that read it, which ends it.
    panic: Option<Box<dyn std::any::Any + Send>>,
}

struct State {
    /// The next row group a thread takes.
    take: usize,
    /// The batches of the row groups taken and not yet delivered.
    groups: BTreeMap<usize, Group>,
    /// The row group being delivered.
    deliver: usize,
    /// The bytes of the batches in `groups`.
    bytes: usize,
    /// The bytes ([`Plan::row_group_bytes`]) of the row groups in `groups`.
    in_flight: usize,
    /// The row group that failed: none after it is read.
    failed: Option<usize>,
    stopped: bool,
    num_row_groups: usize,
    threads: usize,
}

impl State {
    /// Whether the thread reading row group `rg` should stop.
    fn stop(&self, rg: usize) -> bool {
        self.stopped || self.failed.is_some_and(|f| rg > f)
    }
}

impl Pipeline {
    fn start(sctx: &Context, plan: Arc<Plan>, num_row_groups: usize, n: usize) -> Pipeline {
        // No more threads than IN_FLIGHT_BYTES keeps busy, beside the one
        // reading the row group delivered: each thread's allocator keeps
        // memory it freed, so idle threads would only hold memory.
        let total: usize = (0..num_row_groups).map(|rg| plan.row_group_bytes(rg)).sum();
        let average = (total / num_row_groups).max(1);
        let n = n.min(num_row_groups).min(1 + IN_FLIGHT_BYTES / average);
        let shared = Arc::new((
            Mutex::new(State {
                take: 0,
                groups: BTreeMap::new(),
                deliver: 0,
                bytes: 0,
                in_flight: 0,
                failed: None,
                stopped: false,
                num_row_groups,
                threads: n,
            }),
            Condvar::new(),
        ));
        let threads = (0..n)
            .map(|_| {
                let shared = shared.clone();
                let plan = plan.clone();
                let sctx = sctx.clone();
                std::thread::spawn(move || worker(&sctx, &plan, &shared))
            })
            .collect();
        Pipeline { shared, threads }
    }

    fn next(&mut self) -> Result<Option<Any>, Error> {
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.deliver >= st.num_row_groups {
                return Ok(None);
            }
            let deliver = st.deliver;
            if let Some(g) = st.groups.get_mut(&deliver) {
                if let Some((r, bytes)) = g.batches.pop_front() {
                    st.bytes -= bytes;
                    cv.notify_all();
                    match r {
                        Ok(v) if v.is_empty() => continue,
                        r => return r.map(Some),
                    }
                }
                if g.done {
                    let g = st.groups.remove(&deliver).unwrap();
                    if let Some(panic) = g.panic {
                        drop(st);
                        std::panic::resume_unwind(panic);
                    }
                    st.in_flight -= g.bytes;
                    st.deliver += 1;
                    cv.notify_all();
                    continue;
                }
            }
            st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }
}

fn worker(sctx: &Context, plan: &Plan, shared: &(Mutex<State>, Condvar)) {
    let (lock, cv) = shared;
    loop {
        let rg = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            // Read ahead no more than a row group per thread, and only
            // while the row groups in flight fit IN_FLIGHT_BYTES (the one
            // delivered always goes).
            let wait = |st: &State| {
                st.take < st.num_row_groups
                    && (st.take >= st.deliver + st.threads
                        || (!st.groups.is_empty()
                            && st.in_flight + plan.row_group_bytes(st.take) > IN_FLIGHT_BYTES))
            };
            while !st.stop(st.take) && wait(&st) {
                st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if st.stop(st.take) || st.take >= st.num_row_groups {
                return;
            }
            st.take += 1;
            let rg = st.take - 1;
            let bytes = plan.row_group_bytes(rg);
            st.in_flight += bytes;
            st.groups.insert(
                rg,
                Group {
                    bytes,
                    ..Group::default()
                },
            );
            rg
        };
        // A panic outside the library calls `guarded` covers is a bug of
        // ours: the panic hook reports it as usual, and the reader
        // resumes it when it reaches this row group (as the BSUP reader
        // does), so it never waits for the row group.
        let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            read_group(sctx, plan, shared, rg)
        }));
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(panic) = read {
            if let Some(g) = st.groups.get_mut(&rg) {
                g.panic = Some(panic);
            }
            st.failed = Some(st.failed.map_or(rg, |f| f.min(rg)));
        }
        if let Some(g) = st.groups.get_mut(&rg) {
            g.done = true;
        }
        cv.notify_all();
    }
}

/// Reads the batches of row group `rg` into its group.
fn read_group(sctx: &Context, plan: &Plan, shared: &(Mutex<State>, Condvar), rg: usize) {
    let (lock, cv) = shared;
    let mut batches = match plan.open(rg) {
        Ok(b) => Some(b),
        Err(e) => {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            fail(&mut st, rg, e);
            return;
        }
    };
    while let Some(b) = &mut batches {
        let r = plan.next(sctx, b);
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        match r {
            Ok(None) => batches = None,
            Ok(Some((v, bytes))) => {
                // A thread waits while the batches waiting to be delivered
                // hold too much memory: for the row group delivered, its
                // own (which the reader takes), for the others, all.
                let full = |st: &State| {
                    if rg == st.deliver {
                        st.groups.get(&rg).is_some_and(|g| {
                            g.batches.iter().map(|b| b.1).sum::<usize>() >= READ_AHEAD_BYTES
                        })
                    } else {
                        st.bytes >= READ_AHEAD_BYTES
                    }
                };
                while !st.stop(rg) && full(&st) {
                    st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                }
                if st.stop(rg) {
                    return;
                }
                st.bytes += bytes;
                if let Some(g) = st.groups.get_mut(&rg) {
                    g.batches.push_back((Ok(v), bytes));
                }
            }
            Err(e) => {
                fail(&mut st, rg, e);
                batches = None;
            }
        }
        cv.notify_all();
    }
}

/// Ends row group `rg` with `e`; row groups after it aren't read.
fn fail(st: &mut State, rg: usize, e: Error) {
    if let Some(g) = st.groups.get_mut(&rg) {
        g.batches.push_back((Err(e), 0));
    }
    st.failed = Some(st.failed.map_or(rg, |f| f.min(rg)));
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.stopped = true;
            cv.notify_all();
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_array::{ArrayRef, RecordBatch, StringArray};
    use arrow_schema::{Field, Schema};
    use parquet::arrow::ArrowWriter;
    use superdb::Context;
    use superdb_vector::projection::Projection;

    use super::Reader;
    use crate::anyio::Input;
    use crate::{Reader as _, VecValues};

    /// pqarrow reads a column of Parquet's JSON logical type as binary,
    /// where arrow-rs reads it as strings, so it's bytes, as in Go.
    #[test]
    fn json_is_bytes() {
        let field = Field::new("j", arrow_schema::DataType::Utf8, false)
            .with_extension_type(arrow_schema::extension::Json::default());
        let schema = Arc::new(Schema::new(vec![field]));
        let col: ArrayRef = Arc::new(StringArray::from(vec!["{\"a\":1}"]));
        let batch = RecordBatch::try_new(schema.clone(), vec![col]).unwrap();
        let mut file = Vec::new();
        let mut w = ArrowWriter::try_new(&mut file, schema, None).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();

        let sctx = Context::new();
        let r = Reader::new(&sctx, Input::from_bytes(file), &Projection::default(), 1).unwrap();
        assert_eq!(superdb::sup::format_type(&r.typ().unwrap()), "{j:bytes}");
        let mut vals = VecValues::new(r);
        let v = vals.read().unwrap().unwrap();
        assert_eq!(superdb::sup::format_value(&v), "{j:0x7b2261223a317d}");
    }

    fn read_all(file: Vec<u8>, proj: &Projection, threads: usize) -> (String, Vec<String>) {
        let sctx = Context::new();
        let r = Reader::new(&sctx, Input::from_bytes(file), proj, threads).unwrap();
        let typ = superdb::sup::format_type(&r.typ().unwrap());
        let mut vals = VecValues::new(r);
        let mut out = Vec::new();
        while let Some(v) = vals.read().unwrap() {
            out.push(superdb::sup::format_value(&v));
        }
        (typ, out)
    }

    /// A file with a column of Parquet's INTERVAL type (12 bytes: months,
    /// days and milliseconds), every third value null, and an int64
    /// column, in two row groups of 2,000 rows.
    fn interval_file() -> Vec<u8> {
        use parquet::data_type::{FixedLenByteArray, FixedLenByteArrayType, Int64Type};
        use parquet::file::writer::SerializedFileWriter;
        use parquet::schema::parser::parse_message_type;
        let schema = Arc::new(
            parse_message_type(
                "message schema { optional fixed_len_byte_array(12) iv (INTERVAL); required int64 x; }",
            )
            .unwrap(),
        );
        let mut file = Vec::new();
        let mut w = SerializedFileWriter::new(&mut file, schema, Default::default()).unwrap();
        let n = 2000;
        for g in 0..2 {
            let mut rg = w.next_row_group().unwrap();
            let mut c = rg.next_column().unwrap().unwrap();
            let (mut vals, mut defs) = (Vec::new(), Vec::new());
            for k in g * n..(g + 1) * n {
                if k % 3 == 1 {
                    defs.push(0);
                    continue;
                }
                defs.push(1);
                let b: Vec<u8> = [k as u32, k as u32 % 31, k as u32 * 1000]
                    .iter()
                    .flat_map(|v| v.to_le_bytes())
                    .collect();
                vals.push(FixedLenByteArray::from(b));
            }
            c.typed::<FixedLenByteArrayType>()
                .write_batch(&vals, Some(&defs), None)
                .unwrap();
            c.close().unwrap();
            let mut c = rg.next_column().unwrap().unwrap();
            let xs: Vec<i64> = (g * n..(g + 1) * n).map(|k| k as i64).collect();
            c.typed::<Int64Type>().write_batch(&xs, None, None).unwrap();
            c.close().unwrap();
            rg.close().unwrap();
        }
        w.close().unwrap();
        file
    }

    /// pqarrow reads INTERVAL columns as 12-byte fixed-size binary (bytes),
    /// which arrow-rs can't, so the reader reads them itself: on one
    /// thread and several, alone, first or second in a projection.
    #[test]
    fn interval_is_bytes() {
        let file = interval_file();
        let iv = |k: u32| {
            if k % 3 == 1 {
                "null::(bytes|null)".to_string()
            } else {
                let b: Vec<u8> = [k, k % 31, k * 1000]
                    .iter()
                    .flat_map(|v| v.to_le_bytes())
                    .collect();
                let hex: String = b.iter().map(|b| format!("{b:02x}")).collect();
                format!("0x{hex}::(bytes|null)")
            }
        };
        for threads in [1, 4] {
            let (typ, vals) = read_all(file.clone(), &Projection::default(), threads);
            // Go's type for a 12-byte fixed-size binary column.
            assert_eq!(typ, "{iv:arrow_fixed_size_binary_12|null,x:int64}");
            assert_eq!(vals.len(), 4000);
            for k in [0u32, 1, 2, 1999, 2000, 2001, 3999] {
                assert_eq!(
                    vals[k as usize],
                    format!("{{iv:{},x:{k}}}", iv(k)),
                    "{threads} threads"
                );
            }
            let only = Projection::new(&[vec!["iv".to_string()]]);
            let (_, vals) = read_all(file.clone(), &only, threads);
            assert_eq!(vals[2002], format!("{{iv:{}}}", iv(2002)));
            let both = Projection::new(&[vec!["x".to_string()], vec!["iv".to_string()]]);
            let (_, vals) = read_all(file.clone(), &both, threads);
            assert_eq!(vals[3998], format!("{{x:3998,iv:{}}}", iv(3998)));
        }
    }

    /// A file with no columns fails as in Go, whatever its rows.
    #[test]
    fn no_columns() {
        use arrow_array::RecordBatchOptions;
        let schema = Arc::new(Schema::empty());
        let mut file = Vec::new();
        let mut w = ArrowWriter::try_new(&mut file, schema.clone(), None).unwrap();
        let opts = RecordBatchOptions::new().with_row_count(Some(3));
        w.write(&RecordBatch::try_new_with_options(schema, vec![], &opts).unwrap())
            .unwrap();
        w.close().unwrap();
        let sctx = Context::new();
        let r = Reader::new(&sctx, Input::from_bytes(file), &Projection::default(), 1).unwrap();
        let mut vals = VecValues::new(r);
        assert_eq!(
            vals.read().unwrap_err().to_string(),
            "no leaf column readers matched col indices"
        );
    }

    /// The types are the Parquet schema's, as pqarrow gives them, not
    /// those of the Arrow schema arrow-rs stores in a file.
    #[test]
    fn stored_arrow_schema_is_ignored() {
        use arrow_array::{
            BinaryViewArray, Date64Array, Decimal32Array, Decimal64Array, FixedSizeBinaryArray,
            StringViewArray, Time32SecondArray, TimestampSecondArray,
        };
        use arrow_schema::DataType as D;
        let uuid = Field::new("uuid", D::FixedSizeBinary(16), false)
            .with_extension_type(arrow_schema::extension::Uuid);
        let fields = vec![
            Field::new(
                "ts",
                D::Timestamp(arrow_schema::TimeUnit::Second, None),
                false,
            ),
            Field::new("t32", D::Time32(arrow_schema::TimeUnit::Second), false),
            Field::new("d64", D::Date64, false),
            Field::new("sv", D::Utf8View, false),
            Field::new("bv", D::BinaryView, false),
            Field::new("d32", D::Decimal32(9, 2), false),
            Field::new("d64x", D::Decimal64(18, 3), false),
            uuid,
        ];
        let cols: Vec<ArrayRef> = vec![
            Arc::new(TimestampSecondArray::from(vec![1])),
            Arc::new(Time32SecondArray::from(vec![2])),
            Arc::new(Date64Array::from(vec![86_400_000])),
            Arc::new(StringViewArray::from(vec!["s"])),
            Arc::new(BinaryViewArray::from(vec![&b"b"[..]])),
            Arc::new(
                Decimal32Array::from(vec![12345])
                    .with_precision_and_scale(9, 2)
                    .unwrap(),
            ),
            Arc::new(
                Decimal64Array::from(vec![12345])
                    .with_precision_and_scale(18, 3)
                    .unwrap(),
            ),
            Arc::new(FixedSizeBinaryArray::try_from_iter(std::iter::once([7u8; 16])).unwrap()),
        ];
        let schema = Arc::new(Schema::new(fields));
        let batch = RecordBatch::try_new(schema.clone(), cols).unwrap();
        let mut file = Vec::new();
        let mut w = ArrowWriter::try_new(&mut file, schema, None).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
        let (typ, vals) = read_all(file, &Projection::default(), 1);
        // As Go reads the same file.
        assert_eq!(
            typ,
            "{ts:int64,t32:int32,d64:int64,sv:string,bv:bytes,d32:decimal_9_2,d64x:decimal_18_3,uuid:uuid}"
        );
        assert_eq!(
            vals,
            [
                "{ts:1,t32:2::int32,d64:86400000,sv:\"s\",bv:0x62,d32:123.45::decimal_9_2,d64x:12.345::decimal_18_3,uuid:07070707-0707-0707-0707-070707070707}"
            ]
        );
    }
}

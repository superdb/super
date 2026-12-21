//! A writer of Parquet (Go's `parquetio.Writer`): the Arrow writer's
//! record batches written by arrow-rs's Parquet writer, a row group per
//! batch, as pqarrow's `FileWriter.Write` gives.
//!
//! The file is as pqarrow writes it with its default properties: no
//! compression, dictionaries and statistics on, no stored Arrow schema
//! (so readers see the Parquet types, as they do Go's files), lists of
//! "element" and maps of "key_value", Arrow's seconds written as
//! milliseconds and its 64-bit dates as 32-bit ones.  The differences
//! that remain are in port/DIVERGENCES.md.

use std::io::Write;
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::types::{Time32SecondType, TimestampSecondType};
use arrow_array::{Array, ArrayRef, RecordBatch, make_array};
use arrow_schema::{DataType, Field, Fields, IntervalUnit, Schema, SchemaRef, TimeUnit};
use parquet::arrow::ArrowSchemaConverter;
use parquet::arrow::arrow_writer::{ArrowRowGroupWriterFactory, compute_leaves};
use parquet::file::properties::WriterProperties;
use parquet::file::writer::SerializedFileWriter;

use crate::Error;
use crate::arrowio::writer::{Sink, Writer as ArrowWriterBase};

/// A writer of Parquet.
pub type Writer<'w, W> = ArrowWriterBase<'w, W>;

/// Go's `parquetio.NewWriter`.
pub fn new_writer<'w, W: Write + Send + 'w>(w: W) -> Writer<'w, W> {
    ArrowWriterBase::with_sink(w, "parquetio", new_sink)
}

fn new_sink<'w, W: Write + Send + 'w>(
    w: W,
    schema: SchemaRef,
) -> Result<Box<dyn Sink + Send + 'w>, String> {
    for f in schema.fields() {
        check_field(f)?;
    }
    let fields: Fields = schema.fields().iter().map(coerce_field).collect();
    let schema = Arc::new(Schema::new(fields));
    let parquet_schema = ArrowSchemaConverter::new()
        .with_coerce_types(true)
        .schema_root("schema")
        .convert(&schema)
        .map_err(|e| e.to_string())?;
    let root = parquet_schema.root_schema_ptr();
    // pqarrow's defaults: no compression, dictionaries and statistics.
    let props = |dictionary: bool| {
        Arc::new(
            WriterProperties::builder()
                .set_coerce_types(true)
                .set_dictionary_enabled(dictionary)
                .build(),
        )
    };
    let writer =
        SerializedFileWriter::new(w, root.clone(), props(true)).map_err(|e| e.to_string())?;
    // Column writers without dictionaries come from a file writer that's
    // never written, as arrow-rs takes the properties of column writers
    // from their file writer.
    let plain_writer = SerializedFileWriter::new(std::io::sink(), root, props(false))
        .map_err(|e| e.to_string())?;
    let dict =
        ArrowRowGroupWriterFactory::try_new(&writer, schema.clone()).map_err(|e| e.to_string())?;
    let plain = ArrowRowGroupWriterFactory::try_new(&plain_writer, schema.clone())
        .map_err(|e| e.to_string())?;
    Ok(Box::new(ParquetSink {
        writer: Some(writer),
        _plain_writer: plain_writer,
        dict,
        plain,
        schema,
        row_groups: 0,
    }))
}

/// `f` with Arrow's seconds as milliseconds, which Parquet can annotate
/// as times (as pqarrow writes them).
fn coerce_field(f: &Arc<Field>) -> Arc<Field> {
    let dt = coerce_type(f.data_type());
    if dt == *f.data_type() {
        return f.clone();
    }
    Arc::new(f.as_ref().clone().with_data_type(dt))
}

fn coerce_type(dt: &DataType) -> DataType {
    use DataType as D;
    match dt {
        D::Timestamp(TimeUnit::Second, tz) => D::Timestamp(TimeUnit::Millisecond, tz.clone()),
        D::Time32(TimeUnit::Second) => D::Time32(TimeUnit::Millisecond),
        D::List(f) => D::List(coerce_field(f)),
        D::LargeList(f) => D::LargeList(coerce_field(f)),
        D::FixedSizeList(f, n) => D::FixedSizeList(coerce_field(f), *n),
        D::Map(f, sorted) => D::Map(coerce_field(f), *sorted),
        D::Struct(fields) => D::Struct(fields.iter().map(coerce_field).collect()),
        dt => dt.clone(),
    }
}

/// `arr` with the type [`coerce_type`] gives, its seconds multiplied (and
/// wrapped, as in Go) to milliseconds.
fn coerce_array(arr: &ArrayRef) -> ArrayRef {
    let dt = coerce_type(arr.data_type());
    if dt == *arr.data_type() {
        return arr.clone();
    }
    match arr.data_type() {
        DataType::Timestamp(TimeUnit::Second, tz) => Arc::new(
            arr.as_primitive::<TimestampSecondType>()
                .unary::<_, arrow_array::types::TimestampMillisecondType>(|v| v.wrapping_mul(1000))
                .with_timezone_opt(tz.clone()),
        ),
        DataType::Time32(TimeUnit::Second) => Arc::new(
            arr.as_primitive::<Time32SecondType>()
                .unary::<_, arrow_array::types::Time32MillisecondType>(|v| v.wrapping_mul(1000)),
        ),
        _ => {
            // A nested array: the same layout, with coerced children.
            let data = arr.to_data();
            let children = data
                .child_data()
                .iter()
                .map(|c| coerce_array(&make_array(c.clone())).to_data())
                .collect();
            let data = data.into_builder().data_type(dt).child_data(children);
            // SAFETY: only the types of leaves change, to types of the
            // same width (Timestamp and Time32 seconds to milliseconds),
            // so the layout `data` was valid for is still valid.
            make_array(unsafe { data.build_unchecked() })
        }
    }
}

/// pqarrow's error for a batch whose list values it would have to write
/// with gaps: the values under a list that is null, or under a null,
/// have non-zero length (as only a fixed-size list's do) and lie between
/// values it writes.  Like pqarrow, it looks at the values under the
/// innermost list on the way to each leaf.
fn check_list_gaps(arr: &ArrayRef) -> Result<(), String> {
    gaps(arr, &[(0, arr.len())])
}

/// [`check_list_gaps`] for `arr`, of which the slots in `ranges` are
/// visited.
fn gaps(arr: &ArrayRef, ranges: &[(usize, usize)]) -> Result<(), String> {
    use DataType as D;
    // The visited slots that aren't null.
    let valid = match arr.logical_nulls() {
        None => ranges.to_vec(),
        Some(nulls) => {
            let mut out = Vec::new();
            for &(s, e) in ranges {
                let mut i = s;
                while i < e {
                    while i < e && nulls.is_null(i) {
                        i += 1;
                    }
                    let start = i;
                    while i < e && nulls.is_valid(i) {
                        i += 1;
                    }
                    if i > start {
                        out.push((start, i));
                    }
                }
            }
            out
        }
    };
    // The visited values of a list whose values are `child` and whose
    // slot `i` has the values in `bounds(i)`.
    let list_child = |child: &ArrayRef, bounds: &dyn Fn(usize) -> (usize, usize)| {
        let mut out: Vec<(usize, usize)> = Vec::new();
        for &(s, e) in &valid {
            for i in s..e {
                let (cs, ce) = bounds(i);
                if cs == ce {
                    continue;
                }
                match out.last_mut() {
                    Some(last) if last.1 == cs => last.1 = ce,
                    _ => out.push((cs, ce)),
                }
            }
        }
        if out.len() > 1 && has_direct_leaf(child.data_type()) {
            return Err("lists with non-zero length null components are not supported".to_string());
        }
        gaps(child, &out)
    };
    match arr.data_type() {
        D::Struct(_) => {
            for c in arr.as_struct().columns() {
                gaps(c, &valid)?;
            }
            Ok(())
        }
        D::List(_) => {
            let a = arr.as_list::<i32>();
            let o = a.value_offsets();
            list_child(a.values(), &|i| (o[i] as usize, o[i + 1] as usize))
        }
        D::LargeList(_) => {
            let a = arr.as_list::<i64>();
            let o = a.value_offsets();
            list_child(a.values(), &|i| (o[i] as usize, o[i + 1] as usize))
        }
        D::Map(..) => {
            let a = arr.as_map();
            let o = a.value_offsets();
            let entries: ArrayRef = Arc::new(a.entries().clone());
            list_child(&entries, &|i| (o[i] as usize, o[i + 1] as usize))
        }
        D::FixedSizeList(_, n) => {
            let a = arr.as_fixed_size_list();
            let n = *n as usize;
            list_child(a.values(), &|i| {
                let s = a.value_offset_at(i);
                (s, s + n)
            })
        }
        _ => Ok(()),
    }
}

/// Whether a leaf of `dt` has no list between it and `dt`.
fn has_direct_leaf(dt: &DataType) -> bool {
    match dt {
        DataType::Struct(fields) => fields.iter().any(|f| has_direct_leaf(f.data_type())),
        DataType::List(_)
        | DataType::LargeList(_)
        | DataType::FixedSizeList(..)
        | DataType::Map(..) => false,
        _ => true,
    }
}

/// pqarrow's `fieldToNode` checks: the error for a field Go's Parquet
/// writer rejects.
fn check_field(f: &Field) -> Result<(), String> {
    use DataType as D;
    match f.data_type() {
        D::Struct(fields) => {
            if fields.is_empty() {
                return Err(format!(
                    "cannot write struct type '{}' with no children field to parquet. Consider adding a dummy child",
                    f.name()
                ));
            }
            fields.iter().try_for_each(|f| check_field(f))
        }
        D::Null if !f.is_nullable() => Err("nulltype arrow field must be nullable".into()),
        D::List(e) | D::LargeList(e) | D::FixedSizeList(e, _) => check_field(e),
        D::Map(entries, _) => match entries.data_type() {
            D::Struct(kv) => kv.iter().try_for_each(|f| check_field(f)),
            _ => Ok(()),
        },
        D::Decimal128(p, _) | D::Decimal256(p, _) if *p < 1 => {
            // Go panics here (port/DIVERGENCES.md).
            Err(
                "parquet: precision must be greater than or equal to 1 for decimal logical type"
                    .into(),
            )
        }
        dt => match go_unsupported(dt) {
            Some(name) => Err(format!("not implemented: support for {name}")),
            None => Ok(()),
        },
    }
}

/// arrow-go's `Type.String()` of an Arrow type pqarrow can't write.
fn go_unsupported(dt: &DataType) -> Option<&'static str> {
    use DataType as D;
    Some(match dt {
        D::Duration(_) => "DURATION",
        D::Interval(IntervalUnit::YearMonth) => "INTERVAL_MONTHS",
        D::Interval(IntervalUnit::DayTime) => "INTERVAL_DAY_TIME",
        D::Interval(IntervalUnit::MonthDayNano) => "INTERVAL_MONTH_DAY_NANO",
        D::Union(_, arrow_schema::UnionMode::Dense) => "DENSE_UNION",
        D::Union(_, arrow_schema::UnionMode::Sparse) => "SPARSE_UNION",
        _ => return None,
    })
}

struct ParquetSink<W: Write + Send> {
    writer: Option<SerializedFileWriter<W>>,
    _plain_writer: SerializedFileWriter<std::io::Sink>,
    /// Column writers with and without dictionaries.
    dict: ArrowRowGroupWriterFactory,
    plain: ArrowRowGroupWriterFactory,
    /// The schema written, from [`coerce_field`].
    schema: SchemaRef,
    row_groups: usize,
}

fn parquet_error(e: parquet::errors::ParquetError) -> Error {
    Error::new(e.to_string())
}

impl<W: Write + Send> Sink for ParquetSink<W> {
    /// Writes `batch` as a row group (as pqarrow's `FileWriter.Write`
    /// does), each column chunk with a dictionary or not as pqarrow
    /// decides (see [`go_uses_dictionary`]).
    fn write(&mut self, batch: &RecordBatch) -> Result<(), Error> {
        let mut columns = Vec::with_capacity(batch.num_columns());
        for col in batch.columns() {
            check_list_gaps(col).map_err(Error::new)?;
            columns.push(coerce_array(col));
        }
        let rg = self.row_groups;
        self.row_groups += 1;
        let dict = self.dict.create_column_writers(rg).map_err(parquet_error)?;
        let plain = self
            .plain
            .create_column_writers(rg)
            .map_err(parquet_error)?;
        let mut chunks = Vec::with_capacity(dict.len());
        let mut writers = dict.into_iter().zip(plain);
        for (field, col) in self.schema.fields().iter().zip(&columns) {
            let mut values = Vec::new();
            leaf_values(col, &mut values);
            let leaves = compute_leaves(field, col).map_err(parquet_error)?;
            debug_assert_eq!(values.len(), leaves.len());
            for (leaf, values) in leaves.iter().zip(&values) {
                let (d, p) = writers.next().expect("a writer per leaf");
                let mut w = if go_uses_dictionary(values) { d } else { p };
                w.write(leaf).map_err(parquet_error)?;
                chunks.push(w.close().map_err(parquet_error)?);
            }
        }
        let writer = self.writer.as_mut().expect("open writer");
        let mut rgw = writer.next_row_group().map_err(parquet_error)?;
        for chunk in chunks {
            chunk.append_to_row_group(&mut rgw).map_err(parquet_error)?;
        }
        rgw.close().map_err(parquet_error)?;
        Ok(())
    }

    fn close(&mut self) -> Result<(), Error> {
        if let Some(w) = self.writer.take() {
            let mut out = w.into_inner().map_err(parquet_error)?;
            out.flush()?;
        }
        Ok(())
    }
}

/// The arrays of the leaf values of `arr`, in the order of its Parquet
/// columns: those under each list in the range its offsets span.
fn leaf_values(arr: &ArrayRef, out: &mut Vec<ArrayRef>) {
    use DataType as D;
    let list = |values: &ArrayRef, start: usize, end: usize, out: &mut Vec<ArrayRef>| {
        leaf_values(&values.slice(start, end - start), out)
    };
    match arr.data_type() {
        D::Struct(_) => {
            for c in arr.as_struct().columns() {
                leaf_values(c, out);
            }
        }
        D::List(_) => {
            let a = arr.as_list::<i32>();
            let o = a.value_offsets();
            list(a.values(), o[0] as usize, o[o.len() - 1] as usize, out);
        }
        D::LargeList(_) => {
            let a = arr.as_list::<i64>();
            let o = a.value_offsets();
            list(a.values(), o[0] as usize, o[o.len() - 1] as usize, out);
        }
        D::Map(..) => {
            let a = arr.as_map();
            let o = a.value_offsets();
            let entries: ArrayRef = Arc::new(a.entries().clone());
            list(&entries, o[0] as usize, o[o.len() - 1] as usize, out);
        }
        D::FixedSizeList(_, n) => {
            let a = arr.as_fixed_size_list();
            let n = *n as usize;
            let start = if a.is_empty() {
                0
            } else {
                a.value_offset_at(0)
            };
            list(a.values(), start, start + a.len() * n, out);
        }
        _ => out.push(arr.clone()),
    }
}

/// Whether pqarrow writes a column chunk of `values` with a dictionary.
/// arrow-go's column writer falls back to plain encoding, before it cuts
/// its first page, when the dictionary and its estimate of the indices'
/// size take as many bytes as the plain values (`checkDictionarySizeLimit`),
/// which it checks after each write batch of 1,024 values; arrow-rs keeps
/// the dictionary.
fn go_uses_dictionary(values: &ArrayRef) -> bool {
    use DataType as D;
    use arrow_array::types::*;
    let a = values;
    // Fixed-width values: their plain width and their bits.
    fn prim<T: arrow_array::ArrowPrimitiveType>(
        a: &ArrayRef,
        width: usize,
        key: impl Fn(T::Native) -> u64,
    ) -> bool {
        let p = a.as_primitive::<T>();
        let vals = p.values();
        decide(a.len(), |i| p.is_valid(i).then(|| (key(vals[i]), width)))
    }
    match a.data_type() {
        // Neither arrow-go nor arrow-rs has dictionaries of booleans.
        D::Boolean => true,
        D::Int8 => prim::<Int8Type>(a, 4, |v| v as u64),
        D::Int16 => prim::<Int16Type>(a, 4, |v| v as u64),
        D::Int32 => prim::<Int32Type>(a, 4, |v| v as u64),
        D::UInt8 => prim::<UInt8Type>(a, 4, |v| v as u64),
        D::UInt16 => prim::<UInt16Type>(a, 4, |v| v as u64),
        D::UInt32 => prim::<UInt32Type>(a, 4, |v| v as u64),
        D::Date32 => prim::<Date32Type>(a, 4, |v| v as u64),
        // Written as Date32.
        D::Date64 => prim::<Date64Type>(a, 4, |v| (v / 86_400_000) as u64),
        D::Time32(TimeUnit::Millisecond) => prim::<Time32MillisecondType>(a, 4, |v| v as u64),
        D::Int64 => prim::<Int64Type>(a, 8, |v| v as u64),
        D::UInt64 => prim::<UInt64Type>(a, 8, |v| v),
        D::Timestamp(TimeUnit::Millisecond, _) => {
            prim::<TimestampMillisecondType>(a, 8, |v| v as u64)
        }
        D::Timestamp(TimeUnit::Microsecond, _) => {
            prim::<TimestampMicrosecondType>(a, 8, |v| v as u64)
        }
        D::Timestamp(TimeUnit::Nanosecond, _) => {
            prim::<TimestampNanosecondType>(a, 8, |v| v as u64)
        }
        D::Time64(TimeUnit::Microsecond) => prim::<Time64MicrosecondType>(a, 8, |v| v as u64),
        D::Time64(TimeUnit::Nanosecond) => prim::<Time64NanosecondType>(a, 8, |v| v as u64),
        D::Float16 => prim::<Float16Type>(a, 2, |v| v.to_bits() as u64),
        D::Float32 => prim::<Float32Type>(a, 4, |v| v.to_bits() as u64),
        D::Float64 => prim::<Float64Type>(a, 8, |v| v.to_bits()),
        D::Utf8 | D::Binary | D::LargeUtf8 | D::LargeBinary => {
            let (offsets, data): (Vec<usize>, &[u8]) = match a.data_type() {
                D::Utf8 => {
                    let s = a.as_string::<i32>();
                    (
                        s.value_offsets().iter().map(|&o| o as usize).collect(),
                        s.value_data(),
                    )
                }
                D::Binary => {
                    let s = a.as_binary::<i32>();
                    (
                        s.value_offsets().iter().map(|&o| o as usize).collect(),
                        s.value_data(),
                    )
                }
                D::LargeUtf8 => {
                    let s = a.as_string::<i64>();
                    (
                        s.value_offsets().iter().map(|&o| o as usize).collect(),
                        s.value_data(),
                    )
                }
                _ => {
                    let s = a.as_binary::<i64>();
                    (
                        s.value_offsets().iter().map(|&o| o as usize).collect(),
                        s.value_data(),
                    )
                }
            };
            decide(a.len(), |i| {
                a.is_valid(i).then(|| {
                    let b = &data[offsets[i]..offsets[i + 1]];
                    (b, b.len() + 4)
                })
            })
        }
        D::FixedSizeBinary(w) => {
            let f = a.as_fixed_size_binary();
            decide(a.len(), |i| {
                f.is_valid(i).then(|| (f.value(i), *w as usize))
            })
        }
        // All nulls: arrow-go's sizes are all 0 and it falls back.
        D::Null => false,
        _ => true,
    }
}

/// [`go_uses_dictionary`] for `n` values, of which `value(i)` gives the
/// dictionary key and plain size of each that isn't null.
fn decide<K: std::hash::Hash + Eq>(n: usize, value: impl Fn(usize) -> Option<(K, usize)>) -> bool {
    let mut seen = std::collections::HashSet::with_capacity_and_hasher(
        n.min(1024),
        std::hash::BuildHasherDefault::<FxHasher>::default(),
    );
    let (mut raw, mut dict, mut indices) = (0usize, 0usize, 0usize);
    if n == 0 {
        // A batch of levels without values: all sizes but the indices'
        // estimate are 0.
        return false;
    }
    for i in 0..n {
        if let Some((k, size)) = value(i) {
            raw += size;
            indices += 1;
            if seen.insert(k) {
                dict += size;
            }
        }
        if ((i + 1) % 1024 == 0 || i + 1 == n) && dict + indices_size(seen.len(), indices) >= raw {
            return false;
        }
    }
    true
}

/// arrow-go's `dictEncoder.EstimatedDataEncodedSize`: the most bytes the
/// RLE of `n` indices into `entries` entries takes.
fn indices_size(entries: usize, n: usize) -> usize {
    let width = match entries {
        0 => 0,
        1 => 1,
        e => (usize::BITS - (e - 1).leading_zeros()) as usize,
    };
    let bytes = |bits: usize| bits.div_ceil(8);
    // utils.MaxRLEBufferSize
    let runs = bytes(n);
    let max_rle = (runs + runs * width).max(bytes(n) * (1 + bytes(width)));
    // utils.MinRLEBufferSize, with MaxValuesPerLiteralRun 512.
    let min_rle = (1 + bytes(512 * width)).max(5 + bytes(width));
    1 + max_rle + min_rle
}

/// The Fx hash (of rustc and Firefox): fast, and good enough for the keys
/// of [`decide`].
#[derive(Default)]
struct FxHasher(u64);

impl std::hash::Hasher for FxHasher {
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut b = [0u8; 8];
            b[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(b));
        }
    }

    fn write_u64(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

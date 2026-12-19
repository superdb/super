//! The super types of Arrow data types, as Go's Arrow reader
//! (`sio/arrowio/reader.go`, `newTypeFromDataType`) and Parquet reader
//! (`sio/parquetio/reader.go`, `vectorBuilder.build`) give them.
//!
//! The two readers disagree: the Arrow reader keeps an Arrow type's
//! details in a named type (`arrow_date32`, `arrow_timestamp_ms`, ...),
//! while the Parquet reader reads dates, times and timestamps as plain
//! timestamps, fixed-size binary as bytes, and decimals as float64 values
//! of a type named for their precision and scale, and rejects the Arrow
//! types Parquet doesn't produce.  [`Mapping`] picks one or the other.

use arrow_schema::{DataType, Field, IntervalUnit, TimeUnit};
use superdb::{Context, Type};

use crate::Error;

/// Which of Go's readers' type mappings to use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mapping {
    /// Go's Arrow reader.
    Arrows,
    /// Go's `arrowio.NewTypeFromSchema`, the type Go's Parquet reader
    /// reports to the type checker: the Arrow reader's, except that a
    /// decimal is the Parquet reader's named float64.
    ParquetSchema,
    /// The types of the vectors Go's Parquet reader builds.
    Parquet,
}

/// The extension name of Arrow's canonical UUID type, as arrow-rs puts it
/// in a field's metadata.
const UUID_EXTENSION: &str = "arrow.uuid";

/// The extension name arrow-rs gives a column of Parquet's JSON logical
/// type.
const JSON_EXTENSION: &str = "arrow.json";

/// Whether `f` is a column of Parquet's JSON logical type, which arrow-rs
/// reads as strings but pqarrow reads as binary.
fn is_json(f: &Field) -> bool {
    f.extension_type_name() == Some(JSON_EXTENSION)
        && matches!(f.data_type(), DataType::Utf8 | DataType::LargeUtf8)
}

/// Whether `f` is of Arrow's UUID extension type.
pub(crate) fn is_uuid(f: &Field) -> bool {
    f.extension_type_name() == Some(UUID_EXTENSION)
        && matches!(f.data_type(), DataType::FixedSizeBinary(16))
}

/// Go's `arrowio.UniquifyFieldNames`: a name that has occurred before gets
/// the number of earlier occurrences appended.
pub(crate) fn uniquify_field_names(fields: &mut [superdb::Field]) {
    let mut names = std::collections::HashMap::<String, usize>::new();
    for f in fields.iter_mut() {
        let n = names.entry(f.name.clone()).or_insert(0);
        let orig = f.name.clone();
        if *n > 0 {
            f.name = format!("{}{}", f.name, n);
        }
        *names.get_mut(&orig).unwrap() += 1;
    }
}

/// arrow-go's `DataType.Name()`, which Go's errors show.
pub(crate) fn go_type_name(dt: &DataType) -> &'static str {
    use DataType as D;
    match dt {
        D::Null => "null",
        D::Boolean => "bool",
        D::Int8 => "int8",
        D::Int16 => "int16",
        D::Int32 => "int32",
        D::Int64 => "int64",
        D::UInt8 => "uint8",
        D::UInt16 => "uint16",
        D::UInt32 => "uint32",
        D::UInt64 => "uint64",
        D::Float16 => "float16",
        D::Float32 => "float32",
        D::Float64 => "float64",
        D::Timestamp(..) => "timestamp",
        D::Date32 => "date32",
        D::Date64 => "date64",
        D::Time32(_) => "time32",
        D::Time64(_) => "time64",
        D::Duration(_) => "duration",
        D::Interval(IntervalUnit::YearMonth) => "month_interval",
        D::Interval(IntervalUnit::DayTime) => "day_time_interval",
        D::Interval(IntervalUnit::MonthDayNano) => "month_day_nano_interval",
        D::Binary => "binary",
        D::FixedSizeBinary(_) => "fixed_size_binary",
        D::LargeBinary => "large_binary",
        D::BinaryView => "binary_view",
        D::Utf8 => "utf8",
        D::LargeUtf8 => "large_utf8",
        D::Utf8View => "string_view",
        D::List(_) => "list",
        D::ListView(_) => "list_view",
        D::FixedSizeList(..) => "fixed_size_list",
        D::LargeList(_) => "large_list",
        D::LargeListView(_) => "large_list_view",
        D::Struct(_) => "struct",
        D::Union(_, arrow_schema::UnionMode::Sparse) => "sparse_union",
        D::Union(_, arrow_schema::UnionMode::Dense) => "dense_union",
        D::Dictionary(..) => "dictionary",
        D::Decimal32(..) => "decimal32",
        D::Decimal64(..) => "decimal64",
        D::Decimal128(..) => "decimal",
        D::Decimal256(..) => "decimal256",
        D::Map(..) => "map",
        D::RunEndEncoded(..) => "run_end_encoded",
    }
}

/// arrow-go's `TimeUnit.String()`.
pub(crate) fn go_unit(u: &TimeUnit) -> &'static str {
    match u {
        TimeUnit::Second => "s",
        TimeUnit::Millisecond => "ms",
        TimeUnit::Microsecond => "us",
        TimeUnit::Nanosecond => "ns",
    }
}

/// The nanoseconds in a `u` (arrow-go's `TimeUnit.Multiplier()`).
pub(crate) fn multiplier(u: &TimeUnit) -> i64 {
    match u {
        TimeUnit::Second => 1_000_000_000,
        TimeUnit::Millisecond => 1_000_000,
        TimeUnit::Microsecond => 1_000,
        TimeUnit::Nanosecond => 1,
    }
}

/// The record fields of Go's `arrow_day_time_interval`.
pub(crate) fn day_time_interval_fields() -> Vec<superdb::Field> {
    vec![
        superdb::Field::new("days", Type::INT32),
        superdb::Field::new("milliseconds", Type::UINT32),
    ]
}

/// The record fields of Go's `arrow_decimal128`.
pub(crate) fn decimal128_fields() -> Vec<superdb::Field> {
    vec![
        superdb::Field::new("high", Type::INT64),
        superdb::Field::new("low", Type::UINT64),
    ]
}

/// The record fields of Go's `arrow_month_day_nano_interval`.
pub(crate) fn month_day_nano_interval_fields() -> Vec<superdb::Field> {
    vec![
        superdb::Field::new("month", Type::INT32),
        superdb::Field::new("day", Type::INT32),
        superdb::Field::new("nanoseconds", Type::INT64),
    ]
}

/// Maps Arrow types to super types in a context.
pub(crate) struct Types<'a> {
    pub sctx: &'a Context,
    pub mapping: Mapping,
}

impl Types<'_> {
    /// The type of the records of a batch with `fields` (Go's
    /// `newTypeFromDataType(arrow.StructOf(fields...))`).
    pub fn record(&self, fields: &[arrow_schema::FieldRef]) -> Result<Type, Error> {
        let mut out = Vec::with_capacity(fields.len());
        for f in fields {
            out.push(superdb::Field::new(f.name().clone(), self.field(f)?));
        }
        uniquify_field_names(&mut out);
        Ok(self.sctx.lookup_type_record(out)?)
    }

    /// Go's `newTypeFromField`: the type of `f`'s values, a union with null
    /// if `f` is nullable.
    pub fn field(&self, f: &Field) -> Result<Type, Error> {
        let t = self.of_field(f)?;
        Ok(if f.is_nullable() && t != Type::NULL {
            self.sctx.nullable(&t)
        } else {
            t
        })
    }

    /// The type of the values of `f`, ignoring its nullability.
    pub fn of_field(&self, f: &Field) -> Result<Type, Error> {
        if is_uuid(f) {
            return Ok(Type::UUID);
        }
        if self.mapping != Mapping::Arrows && is_json(f) {
            return Ok(Type::BYTES);
        }
        self.data_type(f.data_type())
    }

    fn named(&self, name: &str, t: &Type) -> Result<Type, Error> {
        Ok(self.sctx.lookup_type_named(name, t)?)
    }

    fn unimplemented(&self, dt: &DataType) -> Error {
        match self.mapping {
            Mapping::Parquet => Error::new(format!(
                "unimplemented Parquet type \"{}\"",
                go_type_name(dt)
            )),
            _ => Error::new(format!("unimplemented Arrow type: {}", go_type_name(dt))),
        }
    }

    /// Go's `DecimalFloat64Type`.
    pub fn decimal_float64(&self, precision: u8, scale: i8) -> Result<Type, Error> {
        self.named(&format!("decimal_{precision}_{scale}"), &Type::FLOAT64)
    }

    /// The type of the values of `dt`.
    pub fn data_type(&self, dt: &DataType) -> Result<Type, Error> {
        if self.mapping == Mapping::Parquet {
            return self.parquet_type(dt);
        }
        use DataType as D;
        Ok(match dt {
            D::Null => Type::NULL,
            D::Boolean => Type::BOOL,
            D::UInt8 => Type::UINT8,
            D::Int8 => Type::INT8,
            D::UInt16 => Type::UINT16,
            D::Int16 => Type::INT16,
            D::UInt32 => Type::UINT32,
            D::Int32 => Type::INT32,
            D::UInt64 => Type::UINT64,
            D::Int64 => Type::INT64,
            D::Float16 => Type::FLOAT16,
            D::Float32 => Type::FLOAT32,
            D::Float64 => Type::FLOAT64,
            D::Utf8 => Type::STRING,
            D::Binary => Type::BYTES,
            D::FixedSizeBinary(w) => {
                self.named(&format!("arrow_fixed_size_binary_{w}"), &Type::BYTES)?
            }
            D::Date32 => self.named("arrow_date32", &Type::TIMESTAMP)?,
            D::Date64 => self.named("arrow_date64", &Type::TIMESTAMP)?,
            D::Timestamp(TimeUnit::Nanosecond, _) => Type::TIMESTAMP,
            D::Timestamp(u, _) => {
                self.named(&format!("arrow_timestamp_{}", go_unit(u)), &Type::TIMESTAMP)?
            }
            D::Time32(u) => {
                self.named(&format!("arrow_time32_{}", go_unit(u)), &Type::TIMESTAMP)?
            }
            D::Time64(u) => {
                self.named(&format!("arrow_time64_{}", go_unit(u)), &Type::TIMESTAMP)?
            }
            D::Interval(IntervalUnit::YearMonth) => {
                self.named("arrow_month_interval", &Type::INT32)?
            }
            D::Interval(IntervalUnit::DayTime) => {
                let t = self.sctx.lookup_type_record(day_time_interval_fields())?;
                self.named("arrow_day_time_interval", &t)?
            }
            D::Decimal128(p, s) | D::Decimal256(p, s) if self.mapping == Mapping::ParquetSchema => {
                self.decimal_float64(*p, *s)?
            }
            D::Decimal128(..) => {
                let t = self.sctx.lookup_type_record(decimal128_fields())?;
                self.named("arrow_decimal128", &t)?
            }
            D::Decimal256(..) => {
                let t = self.sctx.lookup_type_array(&Type::UINT64);
                self.named("arrow_decimal256", &t)?
            }
            D::List(f) => self.sctx.lookup_type_array(&self.field(f)?),
            D::Struct(fields) => self.record(fields)?,
            D::Union(fields, _) => {
                let mut types = Vec::with_capacity(fields.len());
                for (_, f) in fields.iter() {
                    // A child that's a union (Go and Rust write one for
                    // an option of a union in a union) adds its members:
                    // Go panics here (port/DIVERGENCES.md).
                    match self.of_field(f)? {
                        Type::Union(u) => types.extend(u.iter().cloned()),
                        t => types.push(t),
                    }
                }
                // Children of one type (or one child) make that type, not
                // a union of one type, which Go reads and super can't
                // (port/DIVERGENCES.md).
                match superdb::unique_types(types).as_slice() {
                    [t] => t.clone(),
                    types => self.sctx.must_lookup_type_union(types),
                }
            }
            D::Dictionary(_, v) => self.data_type(v)?,
            D::Map(entries, _) => {
                let (k, v) = map_fields(entries)?;
                self.sctx.lookup_type_map(&self.field(k)?, &self.field(v)?)
            }
            // arrow-go's FixedSizeListOf panics on a size that isn't
            // positive, which its IPC reader gives as an error.
            D::FixedSizeList(_, n) if *n <= 0 => {
                return Err(Error::new(
                    "arrow/ipc: unknown error while reading: arrow: invalid size",
                ));
            }
            D::FixedSizeList(f, n) => {
                let t = self.sctx.lookup_type_array(&self.field(f)?);
                self.named(&format!("arrow_fixed_size_list_{n}"), &t)?
            }
            D::Duration(TimeUnit::Nanosecond) => Type::DURATION,
            D::Duration(u) => {
                self.named(&format!("arrow_duration_{}", go_unit(u)), &Type::DURATION)?
            }
            D::LargeUtf8 => self.named("arrow_large_string", &Type::STRING)?,
            D::LargeBinary => self.named("arrow_large_binary", &Type::BYTES)?,
            D::LargeList(f) => {
                let t = self.sctx.lookup_type_array(&self.field(f)?);
                self.named("arrow_large_list", &t)?
            }
            D::Interval(IntervalUnit::MonthDayNano) => {
                let t = self
                    .sctx
                    .lookup_type_record(month_day_nano_interval_fields())?;
                self.named("arrow_month_day_nano_interval", &t)?
            }
            dt => return Err(self.unimplemented(dt)),
        })
    }

    /// The type of the vectors Go's Parquet reader builds for `dt`.
    fn parquet_type(&self, dt: &DataType) -> Result<Type, Error> {
        use DataType as D;
        Ok(match dt {
            D::Null => Type::NULL,
            D::Boolean => Type::BOOL,
            D::UInt8 => Type::UINT8,
            D::Int8 => Type::INT8,
            D::UInt16 => Type::UINT16,
            D::Int16 => Type::INT16,
            D::UInt32 => Type::UINT32,
            D::Int32 => Type::INT32,
            D::UInt64 => Type::UINT64,
            D::Int64 => Type::INT64,
            D::Float16 => Type::FLOAT16,
            D::Float32 => Type::FLOAT32,
            D::Float64 => Type::FLOAT64,
            D::Utf8 | D::LargeUtf8 => Type::STRING,
            D::Binary | D::FixedSizeBinary(_) => Type::BYTES,
            // pqarrow doesn't restore Date64 or LargeList from a file's
            // Arrow schema, as arrow-rs does, so they read as Go reads them.
            D::Date32 | D::Date64 | D::Timestamp(..) | D::Time32(_) | D::Time64(_) => {
                Type::TIMESTAMP
            }
            D::Decimal128(p, s) | D::Decimal256(p, s) => self.decimal_float64(*p, *s)?,
            D::List(f) | D::LargeList(f) | D::FixedSizeList(f, _) => {
                self.sctx.lookup_type_array(&self.field(f)?)
            }
            D::Struct(fields) => self.record(fields)?,
            D::Map(entries, _) => {
                let (k, v) = map_fields(entries)?;
                self.sctx.lookup_type_map(&self.field(k)?, &self.field(v)?)
            }
            dt => return Err(self.unimplemented(dt)),
        })
    }
}

/// The key and value fields of a map's entries field (which a corrupt
/// schema can lack).
pub(crate) fn map_fields(entries: &Field) -> Result<(&Field, &Field), Error> {
    match entries.data_type() {
        DataType::Struct(f) if f.len() == 2 => Ok((&f[0], &f[1])),
        dt => Err(Error::new(format!("arrow: invalid map entries type {dt}"))),
    }
}

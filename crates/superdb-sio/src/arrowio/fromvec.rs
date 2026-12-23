//! Arrow types and arrays from super types and vectors (Go's
//! `sio/arrowio/writer.go`, `newArrowDataType` and `buildArrowValue`).
//!
//! Go's writer appends a value at a time to arrow-go's array builders.
//! Here a vector becomes an array at once, with the values Go's builders
//! would hold, nulls included: a null in a nullable field has the zero
//! value beneath it, and a null struct has nulls in its fields, as
//! arrow-go's `AppendNull` gives.  Views, dicts and constants become
//! arrays through Arrow's `take`.

use std::sync::Arc;

use arrow_array::types::*;
use arrow_array::{
    Array, ArrayRef, BooleanArray, FixedSizeBinaryArray, FixedSizeListArray, GenericBinaryArray,
    GenericListArray, GenericStringArray, MapArray, NullArray, PrimitiveArray, StructArray,
    UnionArray, new_null_array,
};
use arrow_buffer::{
    IntervalDayTime, IntervalMonthDayNano, NullBuffer, OffsetBuffer, ScalarBuffer, i256,
};
use arrow_schema::{DataType, Field, FieldRef, Fields, IntervalUnit, TimeUnit, UnionFields};
use superdb::Type;
use superdb_vector::types::{OPTION_SOME_TAG, TypeView, view};
use superdb_vector::{self as vector, Any};

use super::gather::{Pick, gather, offset};
use super::types::{
    day_time_interval_fields, decimal128_fields, month_day_nano_interval_fields, multiplier,
};
use crate::Error;

/// An error making an Arrow type: the detail after Go's "unsupported type: ".
pub(crate) struct Unsupported(pub String);

/// Go's `nullableUnion`: for a union representing a nullable Arrow type,
/// the index of the type to build the Arrow type from (the only one that
/// isn't null, missing, none or an option, or 0 if each is null, missing
/// or none).
pub(crate) fn nullable_union(typ: &Type) -> Option<usize> {
    let Type::Union(u) = typ else {
        return None;
    };
    let mut which = None;
    for (k, t) in u.iter().enumerate() {
        if is_nullish(t) || t.is_option_type() {
            continue;
        }
        if which.is_some() {
            return None;
        }
        which = Some(k);
    }
    if which.is_none() && !u.iter().any(|t| t.is_option_type()) {
        which = Some(0);
    }
    // Go writes a value of an option member as one of the member it
    // picked, which is garbage or a panic (port/DIVERGENCES.md).  Here an
    // option of a type with the member's Arrow type holds values of it; a
    // union with an option of another Arrow type is no nullable union.
    // Only nones of an option of super(all) can be written (see build_field).
    if let Some(k) = which
        && u.iter().any(|t| {
            option_inner(t)
                .is_some_and(|inner| !inner.is_super_all() && !same_arrow_type(inner, &u[k]))
        })
    {
        return None;
    }
    which
}

/// Whether a value of `t` can be written as a null: a null type, an
/// option, or a union with such a member.
fn can_be_null(t: &Type) -> bool {
    let t = t.under();
    is_nullish(t)
        || t.is_option_type()
        || matches!(view(t), TypeView::Union(ms) if ms.iter().any(can_be_null))
}

/// Whether values of `a` and `b` make the same Arrow field.
fn same_arrow_type(a: &Type, b: &Type) -> bool {
    a == b
        || matches!(
            (arrow_field("", a), arrow_field("", b)),
            (Ok(fa), Ok(fb)) if fa == fb
        )
}

/// The type of the values of an option type.
fn option_inner(t: &Type) -> Option<&Type> {
    match view(t.under()) {
        TypeView::Option(inner) => Some(inner),
        _ => None,
    }
}

fn is_nullish(t: &Type) -> bool {
    *t == Type::NULL || *t == Type::MISSING || *t == Type::NONE
}

/// The Arrow field `name` of type `typ` (Go's `newArrowField`).
pub(crate) fn arrow_field(name: &str, typ: &Type) -> Result<Field, Unsupported> {
    let mut typ = typ;
    let mut opt = false;
    if let TypeView::Option(inner) = view(typ.under()) {
        opt = true;
        typ = inner;
        if typ.is_super_all() {
            // Only nones can be written (see build_field).
            typ = &Type::NONE;
        }
    }
    let nullable;
    if let Some(which) = nullable_union(typ) {
        nullable = true;
        let Type::Union(u) = typ else { unreachable!() };
        typ = &u[which];
    } else {
        // pqarrow requires that a null field be nullable.
        nullable = is_nullish(typ) || opt;
    }
    let mut dt = arrow_data_type(typ)?;
    if (opt || nullable)
        && let DataType::Union(fs, mode) = &dt
    {
        // An option's none, and a nullable union's null, missing or none
        // when its other member is a union, is a null, which a dense
        // union holds only as a value of a Null child (Go writes a zero
        // of its first child).
        let mut fields: Vec<Field> = fs.iter().map(|(_, f)| f.as_ref().clone()).collect();
        if !fields.iter().any(|f| *f.data_type() == DataType::Null) {
            fields.push(Field::new("", DataType::Null, true));
            dt = DataType::Union(union_fields(fields)?, *mode);
        }
    }
    let mut f = Field::new(name, dt, nullable);
    if *typ.under() == Type::UUID {
        f = f.with_extension_type(arrow_schema::extension::Uuid);
    }
    Ok(f)
}

/// The Arrow type of `typ` (Go's `newArrowDataType`).  A type's name picks
/// among the Arrow types of its underlying type.
pub(crate) fn arrow_data_type(typ: &Type) -> Result<DataType, Unsupported> {
    let mut name = "";
    let mut typ = typ;
    if let Type::Named(n) = typ {
        name = n.name();
        typ = typ.under();
    }
    if let Type::Ref(_) = typ {
        // A ref is written as its key.
        typ = typ.under();
    }
    use superdb::Primitive as P;
    let ts = |u| DataType::Timestamp(u, Some("UTC".into()));
    Ok(match view(typ) {
        TypeView::Primitive(p) => match p {
            P::Uint8 => DataType::UInt8,
            P::Uint16 => DataType::UInt16,
            P::Uint32 => DataType::UInt32,
            P::Uint64 => DataType::UInt64,
            P::Int8 => DataType::Int8,
            P::Int16 => DataType::Int16,
            P::Int32 if name == "arrow_month_interval" => {
                DataType::Interval(IntervalUnit::YearMonth)
            }
            P::Int32 => DataType::Int32,
            P::Int64 => DataType::Int64,
            P::Duration => match name {
                "arrow_duration_s" => DataType::Duration(TimeUnit::Second),
                "arrow_duration_ms" => DataType::Duration(TimeUnit::Millisecond),
                "arrow_duration_us" => DataType::Duration(TimeUnit::Microsecond),
                "arrow_day_time_interval" => DataType::Interval(IntervalUnit::DayTime),
                _ => DataType::Duration(TimeUnit::Nanosecond),
            },
            P::Timestamp => match name {
                "arrow_date32" => DataType::Date32,
                "arrow_date64" => DataType::Date64,
                "arrow_timestamp_s" => ts(TimeUnit::Second),
                "arrow_timestamp_ms" => ts(TimeUnit::Millisecond),
                "arrow_timestamp_us" => ts(TimeUnit::Microsecond),
                "arrow_time32_s" => DataType::Time32(TimeUnit::Second),
                "arrow_time32_ms" => DataType::Time32(TimeUnit::Millisecond),
                "arrow_time64_us" => DataType::Time64(TimeUnit::Microsecond),
                "arrow_time64_ns" => DataType::Time64(TimeUnit::Nanosecond),
                _ => ts(TimeUnit::Nanosecond),
            },
            P::Float16 => DataType::Float16,
            P::Float32 => DataType::Float32,
            P::Float64 => DataType::Float64,
            P::Bool => DataType::Boolean,
            P::Bytes => {
                if let Some(w) = name.strip_prefix("arrow_fixed_size_binary_")
                    && let Ok(w) = w.parse::<i32>()
                {
                    DataType::FixedSizeBinary(w)
                } else if name == "arrow_large_binary" {
                    DataType::LargeBinary
                } else {
                    DataType::Binary
                }
            }
            P::String if name == "arrow_large_string" => DataType::LargeUtf8,
            P::String | P::Ip | P::Net | P::Type => DataType::Utf8,
            P::Uuid => DataType::FixedSizeBinary(16),
            P::Null | P::Missing | P::None => DataType::Null,
            _ => return Err(Unsupported(superdb::sup::format_type(typ))),
        },
        TypeView::Record(fields) => {
            if fields.is_empty() {
                return Err(Unsupported("empty record".into()));
            }
            match name {
                "arrow_day_time_interval" if fields == day_time_interval_fields() => {
                    return Ok(DataType::Interval(IntervalUnit::DayTime));
                }
                "arrow_decimal128" if fields == decimal128_fields() => {
                    // Go's &arrow.Decimal128Type{} has precision and scale 0.
                    return Ok(DataType::Decimal128(0, 0));
                }
                "arrow_month_day_nano_interval" if fields == month_day_nano_interval_fields() => {
                    return Ok(DataType::Interval(IntervalUnit::MonthDayNano));
                }
                _ => {}
            }
            let mut out = Vec::with_capacity(fields.len());
            for f in fields {
                out.push(arrow_field(&f.name, &f.ty)?);
            }
            DataType::Struct(out.into())
        }
        TypeView::Array(inner) | TypeView::Set(inner) => {
            if name == "arrow_decimal256" && *inner == Type::UINT64 {
                return Ok(DataType::Decimal256(0, 0));
            }
            let f = Arc::new(arrow_field("", inner)?);
            if let Some(n) = name.strip_prefix("arrow_fixed_size_list_")
                && let Ok(n) = n.parse::<i32>()
            {
                return Ok(DataType::FixedSizeList(f, n));
            }
            if name == "arrow_large_list" {
                DataType::LargeList(f)
            } else {
                DataType::List(f)
            }
        }
        TypeView::Map(k, v) => {
            // Arrow map keys can't be nullable: a key of a nullable union
            // is a dense union here (whose Parquet error is Go's), and
            // build_field rejects it.
            let key = Field::new("key", arrow_data_type(k)?, false);
            let key = if *k.under() == Type::UUID {
                key.with_extension_type(arrow_schema::extension::Uuid)
            } else {
                key
            };
            let item = arrow_field("value", v)?;
            let entries = Field::new(
                "entries",
                DataType::Struct(Fields::from(vec![key, item])),
                false,
            );
            DataType::Map(Arc::new(entries), false)
        }
        TypeView::Union(types) => {
            if types.len() > 255 {
                return Err(Unsupported(format!("union with more than {} fields", 255)));
            }
            let (fields, _) = union_layout(types)?;
            DataType::Union(union_fields(fields)?, arrow_schema::UnionMode::Dense)
        }
        TypeView::Enum(_) | TypeView::Error(_) => DataType::Utf8,
        _ => return Err(Unsupported(superdb::sup::format_type(typ))),
    })
}

/// The Arrow fields of a dense union of `types` and the type code of each
/// type: types with equal fields share one.
fn union_layout(types: &[Type]) -> Result<(Vec<Field>, Vec<usize>), Unsupported> {
    let mut fields: Vec<Field> = Vec::new();
    let mut mapping = Vec::with_capacity(types.len());
    for t in types {
        let f = arrow_field("", t)?;
        if let Some(j) = fields.iter().position(|ff| *ff == f) {
            mapping.push(j);
            continue;
        }
        mapping.push(fields.len());
        fields.push(f);
    }
    // A nullable child (an option's, whose nones and some(null)s are
    // nulls) needs a Null child to put its nulls in: readers read a null
    // in another child as the zero beneath it.  Go has none and writes
    // zeros (port/DIVERGENCES.md).
    if fields.iter().any(|f| f.is_nullable())
        && !fields.iter().any(|f| *f.data_type() == DataType::Null)
    {
        fields.push(Field::new("", DataType::Null, true));
    }
    Ok((fields, mapping))
}

/// The fields of a union of children `fields`, whose type IDs are their
/// indexes: an error past 128, the most type IDs an Arrow union has.
fn union_fields(fields: Vec<Field>) -> Result<UnionFields, Unsupported> {
    if fields.len() > 128 {
        return Err(Unsupported(format!(
            "union with more than {} Arrow types",
            128
        )));
    }
    let ids = (0..fields.len()).map(|i| i as i8);
    UnionFields::try_new(ids, fields).map_err(|e| Unsupported(e.to_string()))
}

/// Go's `isRecursive`: whether a named type refers to itself.
pub(crate) fn is_recursive(typ: &Type, seen: &mut Vec<String>) -> bool {
    match view(typ) {
        TypeView::Named(name, inner) => {
            if seen.iter().any(|s| s == name) {
                return true;
            }
            seen.push(name.to_string());
            let r = is_recursive(inner, seen);
            seen.pop();
            r
        }
        TypeView::Record(fields) => fields.iter().any(|f| is_recursive(&f.ty, seen)),
        TypeView::Array(t)
        | TypeView::Set(t)
        | TypeView::Option(t)
        | TypeView::Error(t)
        | TypeView::Super(t) => is_recursive(t, seen),
        TypeView::Map(k, v) => is_recursive(k, seen) || is_recursive(v, seen),
        TypeView::Union(types) => types.iter().any(|t| is_recursive(t, seen)),
        _ => false,
    }
}

/// The values of `arr` at `index`, with a null where a slot is `None`.
fn take_nullable(arr: &ArrayRef, index: Vec<Option<u32>>) -> Result<ArrayRef, Error> {
    let picks: Vec<Pick> = index.iter().map(|i| i.map(|i| (0, i as usize))).collect();
    gather(arr.data_type(), &[arr.as_ref()], &picks)
}

fn take(arr: &ArrayRef, index: Vec<u32>) -> Result<ArrayRef, Error> {
    let picks: Vec<Pick> = index.iter().map(|&i| Some((0, i as usize))).collect();
    gather(arr.data_type(), &[arr.as_ref()], &picks)
}

/// The array of the values of `vec`, of type `typ`, for field `f` (Go's
/// `buildArrowValue` for each value).  It fails if the offsets of a list,
/// map, string or union would overflow.
pub(crate) fn build_field(f: &Field, typ: &Type, vec: &Any) -> Result<ArrayRef, Error> {
    let vec = vector::under(vec);
    if vec.is_empty() {
        return Ok(arrow_array::new_empty_array(f.data_type()));
    }
    match vec {
        Any::View(v) => return take(&build_field(f, typ, &v.any)?, v.index.clone()),
        Any::Dict(d) => {
            let index = d.index.iter().map(|&i| u32::from(i)).collect();
            return take(&build_field(f, typ, &d.any)?, index);
        }
        Any::Const(c) => {
            let arr = build_field(f, typ, &c.any)?;
            return take(&arr, vec![0; vec.len() as usize]);
        }
        Any::NoRip(n) => return build_field(f, typ, &n.any),
        _ => {}
    }
    let len = vec.len() as usize;
    if *typ == Type::MISSING || *typ == Type::NONE {
        return null_array(f.data_type(), len);
    }
    if let TypeView::Option(inner) = view(typ.under()) {
        let o = match vector::under(vec) {
            Any::Option(o) => o.clone(),
            v => panic!("option vector: {}", vector::format(v)),
        };
        return o.apply(|tags, some, _none| match some {
            None => null_array(f.data_type(), len),
            Some(_) if inner.is_super_all() => Err(Error::new("unsupported type: super(all)")),
            Some(some) if tags.is_empty() => build_field(f, inner, some),
            Some(some) => {
                let arr = build_field(f, inner, some)?;
                let mut k = 0;
                let index = tags
                    .iter()
                    .map(|&t| {
                        (t == OPTION_SOME_TAG).then(|| {
                            k += 1;
                            k - 1
                        })
                    })
                    .collect();
                take_nullable(&arr, index)
            }
        });
    }
    if let Some(which) = nullable_union(typ) {
        let Type::Union(members) = typ else {
            unreachable!()
        };
        let u = match vector::under(vec) {
            Any::Union(u) => u.clone(),
            v => panic!("union vector: {}", vector::format(v)),
        };
        // The union vector's vectors that hold values: that of the member
        // picked and those of options of it.
        let ks: Vec<usize> = u
            .type_tags()
            .iter()
            .enumerate()
            .filter(|&(_, &t)| t == which || option_inner(&members[t]).is_some())
            .map(|(k, _)| k)
            .collect();
        if ks.is_empty() {
            return null_array(f.data_type(), len);
        }
        let arrays = ks
            .iter()
            .map(|&k| build_field(f, &members[u.type_tags()[k]], &u.values()[k]))
            .collect::<Result<Vec<_>, _>>()?;
        let refs: Vec<&dyn Array> = arrays.iter().map(|a| a.as_ref()).collect();
        let dynamic = u.dynamic();
        let forward = dynamic.forward_tag_map();
        let picks: Vec<Pick> = dynamic
            .tags
            .iter()
            .enumerate()
            .map(|(i, &t)| {
                let src = ks.iter().position(|&k| k == t as usize)?;
                Some((src, forward[i] as usize))
            })
            .collect();
        return gather(f.data_type(), &refs, &picks);
    }
    build_value(f, typ, vector::under(vec))
}

/// `len` nulls of type `dt`, made as [`gather`] makes them (a union's in
/// its Null child).
fn null_array(dt: &DataType, len: usize) -> Result<ArrayRef, Error> {
    gather(dt, &[], &vec![None; len])
}

/// [`build_field`] for a value that isn't null.
fn build_value(f: &Field, typ: &Type, vec: &Any) -> Result<ArrayRef, Error> {
    let typ = typ.under();
    let len = vec.len() as usize;
    use DataType as D;
    Ok(match f.data_type() {
        D::Null => Arc::new(NullArray::new(len)),
        D::Boolean => {
            let Any::Bool(b) = vec else {
                panic!("bool vector")
            };
            Arc::new(BooleanArray::from_iter(
                (0..len as u32).map(|i| Some(b.bits.is_set(i))),
            ))
        }
        D::UInt8 => Arc::new(PrimitiveArray::<UInt8Type>::from_iter_values(
            uints(vec).iter().map(|&v| v as u8),
        )),
        D::UInt16 => Arc::new(PrimitiveArray::<UInt16Type>::from_iter_values(
            uints(vec).iter().map(|&v| v as u16),
        )),
        D::UInt32 => Arc::new(PrimitiveArray::<UInt32Type>::from_iter_values(
            uints(vec).iter().map(|&v| v as u32),
        )),
        D::UInt64 => Arc::new(PrimitiveArray::<UInt64Type>::new(
            ScalarBuffer::from(uints(vec).to_vec()),
            None,
        )),
        D::Int8 => Arc::new(PrimitiveArray::<Int8Type>::from_iter_values(
            ints(vec).iter().map(|&v| v as i8),
        )),
        D::Int16 => Arc::new(PrimitiveArray::<Int16Type>::from_iter_values(
            ints(vec).iter().map(|&v| v as i16),
        )),
        D::Int32 => Arc::new(PrimitiveArray::<Int32Type>::from_iter_values(
            ints(vec).iter().map(|&v| v as i32),
        )),
        D::Int64 => Arc::new(PrimitiveArray::<Int64Type>::new(
            ScalarBuffer::from(ints(vec).to_vec()),
            None,
        )),
        D::Interval(IntervalUnit::YearMonth) => {
            Arc::new(PrimitiveArray::<IntervalYearMonthType>::from_iter_values(
                ints(vec).iter().map(|&v| v as i32),
            ))
        }
        D::Float16 => Arc::new(PrimitiveArray::<Float16Type>::from_iter_values(
            floats(vec).iter().map(|&v| half::f16::from_f32(v as f32)),
        )),
        D::Float32 => Arc::new(PrimitiveArray::<Float32Type>::from_iter_values(
            floats(vec).iter().map(|&v| v as f32),
        )),
        D::Float64 => Arc::new(PrimitiveArray::<Float64Type>::new(
            ScalarBuffer::from(floats(vec).to_vec()),
            None,
        )),
        D::Utf8 => match vec {
            Any::String(s) => {
                let (offsets, bytes) = offsets_and_bytes(s.table())?;
                Arc::new(GenericStringArray::<i32>::new(offsets, bytes.into(), None))
            }
            _ => utf8_array(len, |i, buf| format_as_string(typ, vec, i as u32, buf))?,
        },
        D::LargeUtf8 => {
            let Any::String(s) = vec else {
                panic!("string vector")
            };
            Arc::new(GenericStringArray::<i64>::from_iter_values(
                (0..len as u32).map(|i| String::from_utf8_lossy(s.table().bytes(i)).into_owned()),
            ))
        }
        D::Binary => {
            let t = bytes_table(vec);
            let (offsets, bytes) = offsets_and_bytes(t)?;
            Arc::new(GenericBinaryArray::<i32>::new(offsets, bytes.into(), None))
        }
        D::LargeBinary => {
            let t = bytes_table(vec);
            Arc::new(GenericBinaryArray::<i64>::from_iter_values(
                (0..len as u32).map(|i| t.bytes(i)),
            ))
        }
        D::FixedSizeBinary(w) => match vec {
            Any::Uuid(u) => Arc::new(
                FixedSizeBinaryArray::try_from_iter(u.values.iter())
                    .unwrap_or_else(|_| FixedSizeBinaryArray::new_null(16, 0)),
            ),
            _ => {
                let t = bytes_table(vec);
                let mut data = Vec::with_capacity(len * *w as usize);
                for i in 0..len as u32 {
                    let mut b = t.bytes(i).to_vec();
                    b.resize(*w as usize, 0);
                    data.extend_from_slice(&b);
                }
                Arc::new(FixedSizeBinaryArray::new(*w, data.into(), None))
            }
        },
        D::Date32 => Arc::new(PrimitiveArray::<Date32Type>::from_iter_values(
            ints(vec)
                .iter()
                .map(|&ts| ts.div_euclid(86_400_000_000_000) as i32),
        )),
        D::Date64 => Arc::new(PrimitiveArray::<Date64Type>::from_iter_values(
            ints(vec)
                .iter()
                .map(|&ts| ts.div_euclid(86_400_000_000_000) * 86_400_000),
        )),
        D::Timestamp(u, tz) => {
            let m = multiplier(u);
            let vals = ints(vec).iter().map(|&v| v / m);
            match u {
                TimeUnit::Second => Arc::new(
                    PrimitiveArray::<TimestampSecondType>::from_iter_values(vals)
                        .with_timezone_opt(tz.clone()),
                ),
                TimeUnit::Millisecond => Arc::new(
                    PrimitiveArray::<TimestampMillisecondType>::from_iter_values(vals)
                        .with_timezone_opt(tz.clone()),
                ),
                TimeUnit::Microsecond => Arc::new(
                    PrimitiveArray::<TimestampMicrosecondType>::from_iter_values(vals)
                        .with_timezone_opt(tz.clone()),
                ),
                TimeUnit::Nanosecond => Arc::new(
                    PrimitiveArray::<TimestampNanosecondType>::from_iter_values(vals)
                        .with_timezone_opt(tz.clone()),
                ),
            }
        }
        D::Time32(u) => {
            let m = multiplier(u);
            let vals = ints(vec).iter().map(|&v| (v / m) as i32);
            match u {
                TimeUnit::Second => {
                    Arc::new(PrimitiveArray::<Time32SecondType>::from_iter_values(vals))
                }
                _ => Arc::new(PrimitiveArray::<Time32MillisecondType>::from_iter_values(
                    vals,
                )),
            }
        }
        D::Time64(u) => {
            let m = multiplier(u);
            let vals = ints(vec).iter().map(|&v| v / m);
            match u {
                TimeUnit::Microsecond => Arc::new(
                    PrimitiveArray::<Time64MicrosecondType>::from_iter_values(vals),
                ),
                _ => Arc::new(PrimitiveArray::<Time64NanosecondType>::from_iter_values(
                    vals,
                )),
            }
        }
        D::Duration(u) => {
            let m = multiplier(u);
            let vals = ints(vec).iter().map(|&v| v / m);
            match u {
                TimeUnit::Second => {
                    Arc::new(PrimitiveArray::<DurationSecondType>::from_iter_values(vals))
                }
                TimeUnit::Millisecond => Arc::new(
                    PrimitiveArray::<DurationMillisecondType>::from_iter_values(vals),
                ),
                TimeUnit::Microsecond => Arc::new(
                    PrimitiveArray::<DurationMicrosecondType>::from_iter_values(vals),
                ),
                TimeUnit::Nanosecond => Arc::new(
                    PrimitiveArray::<DurationNanosecondType>::from_iter_values(vals),
                ),
            }
        }
        D::Interval(IntervalUnit::DayTime) => {
            let r = record(vec);
            let days = column_ints(&r.fields[0]);
            // The milliseconds, a uint32 field, are bits of an int32 (Go
            // decodes them as an int: port/DIVERGENCES.md).
            let ms = column_uints(&r.fields[1]);
            Arc::new(PrimitiveArray::<IntervalDayTimeType>::from_iter_values(
                days.iter()
                    .zip(ms.iter())
                    .map(|(&d, &m)| IntervalDayTime::new(d as i32, m as u32 as i32)),
            ))
        }
        D::Interval(IntervalUnit::MonthDayNano) => {
            let r = record(vec);
            let months = column_ints(&r.fields[0]);
            let days = column_ints(&r.fields[1]);
            let nanos = column_ints(&r.fields[2]);
            Arc::new(
                PrimitiveArray::<IntervalMonthDayNanoType>::from_iter_values((0..len).map(|i| {
                    IntervalMonthDayNano::new(months[i] as i32, days[i] as i32, nanos[i])
                })),
            )
        }
        D::Decimal128(p, s) => {
            let r = record(vec);
            let hi = column_ints(&r.fields[0]);
            let lo = column_uints(&r.fields[1]);
            Arc::new(
                PrimitiveArray::<Decimal128Type>::from_iter_values(
                    (0..len).map(|i| ((hi[i] as i128) << 64) | lo[i] as i128),
                )
                .with_data_type(D::Decimal128(*p, *s)),
            )
        }
        D::Decimal256(p, s) => {
            let (offsets, values) = list_parts(vec);
            let words = column_uints(&values);
            let vals = (0..len).map(|i| {
                let o = offsets[i] as usize;
                let w = |k: usize| words.get(o + k).copied().unwrap_or(0);
                let lo = u128::from(w(0)) | (u128::from(w(1)) << 64);
                let hi = (u128::from(w(2)) | (u128::from(w(3)) << 64)) as i128;
                i256::from_parts(lo, hi)
            });
            Arc::new(
                PrimitiveArray::<Decimal256Type>::from_iter_values(vals)
                    .with_data_type(D::Decimal256(*p, *s)),
            )
        }
        D::List(ef) | D::LargeList(ef) | D::FixedSizeList(ef, _) => {
            let inner = superdb_vector::types::inner_type(typ).expect("array type");
            let (offsets, values) = list_parts(vec);
            let (start, end) = (offsets[0] as usize, offsets[len] as usize);
            let child = build_field(ef, inner, &values)?.slice(start, end - start);
            // Checked before they're cast below.
            if !matches!(f.data_type(), D::LargeList(_)) {
                offset(end - start)?;
            }
            match f.data_type() {
                // SAFETY (here and below): the offsets index the child,
                // which has the element field's type.  Only the check that
                // a field that isn't nullable holds no nulls is skipped:
                // arrow-go doesn't make it, and a union's nulls are those
                // of its children.
                D::List(_) => Arc::new(unsafe {
                    GenericListArray::<i32>::new_unchecked(
                        ef.clone(),
                        OffsetBuffer::new_unchecked(ScalarBuffer::from_iter(
                            offsets.iter().map(|&o| (o as usize - start) as i32),
                        )),
                        child,
                        None,
                    )
                }),
                D::LargeList(_) => Arc::new(unsafe {
                    GenericListArray::<i64>::new_unchecked(
                        ef.clone(),
                        OffsetBuffer::new_unchecked(ScalarBuffer::from_iter(
                            offsets.iter().map(|&o| (o as usize - start) as i64),
                        )),
                        child,
                        None,
                    )
                }),
                D::FixedSizeList(_, n) => Arc::new(unsafe {
                    FixedSizeListArray::new_unchecked(ef.clone(), *n, child, None, len)
                }),
                _ => unreachable!(),
            }
        }
        D::Struct(fields) => {
            let r = record(vec);
            let tfields = typ.fields().expect("record type");
            let cols = fields
                .iter()
                .zip(tfields)
                .zip(&r.fields)
                .map(|((af, tf), v)| build_field(af, &tf.ty, v))
                .collect::<Result<Vec<_>, _>>()?;
            // SAFETY: as for lists above.
            Arc::new(unsafe { StructArray::new_unchecked(fields.clone(), cols, None) })
        }
        D::Map(entries, sorted) => {
            let Any::Map(m) = vec else {
                panic!("map vector")
            };
            let TypeView::Map(kt, vt) = view(typ) else {
                panic!("map type")
            };
            let D::Struct(ef) = entries.data_type() else {
                panic!("map entries")
            };
            // A key that can be null (`map{null:2}`, `map{1:1,null:2}`,
            // `map{2:1,null:2,"a":3}`) is an error: an Arrow map's keys
            // can't be null, and arrow-rs's reader rejects the file.  (Go
            // panics or writes it: port/DIVERGENCES.md.)
            if can_be_null(kt) {
                return Err(Error::new(format!(
                    "unsupported type: map key {} (an Arrow map key can't be null)",
                    superdb::sup::format_type(kt)
                )));
            }
            let (start, end) = (m.offsets[0] as usize, m.offsets[len] as usize);
            let keys = build_field(&ef[0], kt, &m.keys)?.slice(start, end - start);
            let vals = build_field(&ef[1], vt, &m.values)?.slice(start, end - start);
            offset(end - start)?;
            let offsets = OffsetBuffer::new(ScalarBuffer::from_iter(
                m.offsets.iter().map(|&o| (o as usize - start) as i32),
            ));
            // SAFETY: as for lists above.
            let entries_arr =
                unsafe { StructArray::new_unchecked(ef.clone(), vec![keys, vals], None) };
            Arc::new(unsafe {
                MapArray::new_unchecked(entries.clone(), offsets, entries_arr, None, *sorted)
            })
        }
        D::Union(ufields, _) => build_union(ufields, typ, vec)?,
        dt => panic!("unexpected Arrow type {dt}"),
    })
}

/// A dense union's array: each value's type ID is its type's code, and
/// each child holds the values of its types in order.
fn build_union(ufields: &UnionFields, typ: &Type, vec: &Any) -> Result<ArrayRef, Error> {
    let TypeView::Union(types) = view(typ) else {
        panic!("union type")
    };
    let (_, mapping) = union_layout(types).ok().expect("union layout");
    let u = match vec {
        Any::Union(u) => u.clone(),
        v => panic!("union vector: {}", vector::format(v)),
    };
    let d = u.dynamic();
    let forward = d.forward_tag_map();
    // The member (tag in typ) of each of the union vector's vectors.
    let member_of: Vec<usize> = u.type_tags().to_vec();
    let fields: Vec<FieldRef> = ufields.iter().map(|(_, f)| f.clone()).collect();
    // The arrays of each vector.
    let arrays = u
        .values()
        .iter()
        .enumerate()
        .map(|(k, v)| build_field(&fields[mapping[member_of[k]]], &types[member_of[k]], v))
        .collect::<Result<Vec<_>, _>>()?;
    // The code of the union's Null child, if it has one: an option's none
    // is a null there, which every reader sees.  (A null in another
    // child's array is read as the zero beneath it, by Go's reader and
    // Rust's; Go writes a zero: port/DIVERGENCES.md.)
    let null_code = fields.iter().position(|f| *f.data_type() == DataType::Null);
    let mut type_ids = Vec::with_capacity(d.tags.len());
    let mut offsets = Vec::with_capacity(d.tags.len());
    // For each child, the (array, slot) of each of its values in order.
    let mut picks: Vec<Vec<(usize, usize)>> = vec![Vec::new(); fields.len()];
    // The nones of each option member's array: its logical nulls, as an
    // option of a union is a union array, whose nulls are its children's
    // (`is_null` of a union is always false).
    let nones: Vec<Option<NullBuffer>> = (0..arrays.len())
        .map(|k| {
            (null_code.is_some() && fields[mapping[member_of[k]]].is_nullable())
                .then(|| arrays[k].logical_nulls())
                .flatten()
        })
        .collect();
    for (i, &k) in d.tags.iter().enumerate() {
        let (k, slot) = (k as usize, forward[i] as usize);
        let mut code = mapping[member_of[k]];
        if let (Some(nc), Some(n)) = (null_code, &nones[k])
            && n.is_null(slot)
        {
            code = nc;
        }
        type_ids.push(code as i8);
        offsets.push(offset(picks[code].len())?);
        picks[code].push((k, slot));
    }
    let mut children = Vec::with_capacity(fields.len());
    for (code, f) in fields.iter().enumerate() {
        let picks = &picks[code];
        if Some(code) == null_code {
            children.push(new_null_array(&DataType::Null, picks.len()));
            continue;
        }
        // The vectors of the types with this code.
        let ks: Vec<usize> = (0..arrays.len())
            .filter(|&k| mapping[member_of[k]] == code)
            .collect();
        let child = match ks.as_slice() {
            [] => new_null_array(f.data_type(), 0),
            [k] if picks.len() == arrays[*k].len() => arrays[*k].clone(),
            _ => {
                let refs: Vec<&dyn Array> = ks.iter().map(|&k| arrays[k].as_ref()).collect();
                let picks: Vec<Pick> = picks
                    .iter()
                    .map(|&(k, slot)| Some((ks.iter().position(|&j| j == k).unwrap(), slot)))
                    .collect();
                gather(f.data_type(), &refs, &picks)?
            }
        };
        children.push(child);
    }
    // SAFETY: each type ID is a code of `ufields`, and each offset indexes
    // that code's child.  Only the check of nulls in a field that isn't
    // nullable is skipped (see gather.rs).
    Ok(Arc::new(unsafe {
        UnionArray::new_unchecked(
            ufields.clone(),
            type_ids.into(),
            Some(offsets.into()),
            children,
        )
    }))
}

/// Appends to `buf` the string Go writes for a value of an IP, net, type,
/// enum or error type.
fn format_as_string(typ: &Type, vec: &Any, slot: u32, buf: &mut String) {
    let v = superdb_vector::to_value(vec, slot).expect("value");
    match (&v, view(typ)) {
        (superdb::Value::Enum(_, k), TypeView::Enum(symbols)) => {
            if let Some(s) = symbols.get(*k as usize) {
                buf.push_str(s);
            }
        }
        _ => buf.push_str(&superdb::sup::format_value(&v)),
    }
}

/// A string array of `len` strings, each appended to a buffer by
/// `write`: an error if their bytes overflow its offsets (where arrow-rs's
/// `from_iter_values` panics).
fn utf8_array(len: usize, mut write: impl FnMut(usize, &mut String)) -> Result<ArrayRef, Error> {
    let mut buf = String::new();
    let mut offsets = Vec::with_capacity(len + 1);
    offsets.push(0i32);
    for i in 0..len {
        write(i, &mut buf);
        offsets.push(offset(buf.len())?);
    }
    // The offsets start at 0, never decrease, and are at the ends of
    // strings, so `new` can't fail its checks.
    Ok(Arc::new(GenericStringArray::<i32>::new(
        OffsetBuffer::new(offsets.into()),
        buf.into_bytes().into(),
        None,
    )))
}

fn offsets_and_bytes(t: &vector::BytesTable) -> Result<(OffsetBuffer<i32>, Vec<u8>), Error> {
    let offs = t.raw_offsets();
    let base = offs[0];
    let end = offs[offs.len() - 1];
    offset((end - base) as usize)?;
    let offsets = OffsetBuffer::new(ScalarBuffer::from_iter(
        offs.iter().map(|&o| (o - base) as i32),
    ));
    Ok((offsets, t.raw_bytes()[base as usize..end as usize].to_vec()))
}

fn bytes_table(vec: &Any) -> &vector::BytesTable {
    match vec {
        Any::Bytes(b) => b.table(),
        Any::String(s) => s.table(),
        v => panic!("bytes vector: {}", vector::format(v)),
    }
}

fn record(vec: &Any) -> &vector::Record {
    match vec {
        Any::Record(r) => r,
        v => panic!("record vector: {}", vector::format(v)),
    }
}

/// The offsets and values of an array or set vector.
fn list_parts(vec: &Any) -> (&[u32], Any) {
    match vec {
        Any::Array(a) => (&a.offsets, a.values.clone()),
        Any::Set(s) => (&s.offsets, s.values.clone()),
        v => panic!("array vector: {}", vector::format(v)),
    }
}

fn uints(vec: &Any) -> &[u64] {
    match vec {
        Any::Uint(u) => &u.values,
        Any::Enum(e) => &e.uint.values,
        v => panic!("uint vector: {}", vector::format(v)),
    }
}

fn ints(vec: &Any) -> &[i64] {
    match vec {
        Any::Int(i) => &i.values,
        v => panic!("int vector: {}", vector::format(v)),
    }
}

fn floats(vec: &Any) -> &[f64] {
    match vec {
        Any::Float(f) => &f.values,
        v => panic!("float vector: {}", vector::format(v)),
    }
}

/// The ints of a field vector, which may be a view, dict or constant.
fn column_ints(vec: &Any) -> Vec<i64> {
    (0..vec.len())
        .map(|i| superdb_vector::int_value(vec, i))
        .collect()
}

fn column_uints(vec: &Any) -> Vec<u64> {
    (0..vec.len())
        .map(|i| superdb_vector::uint_value(vec, i))
        .collect()
}

//! Building vectors from Arrow arrays.
//!
//! Go's Parquet reader builds vectors from the Arrow arrays arrow-go
//! decodes (`sio/parquetio/reader.go`, `vectorBuilder`), and its Arrow
//! reader builds a value at a time from the arrays of each record batch
//! (`sio/arrowio/reader.go`, `buildScode`).  Both build the same values
//! here, a vector per array: a nullable field's values are a union with
//! null whose nulls come from the array's validity, as in Go, and the
//! values under a null in a field that isn't nullable are read as they
//! are.  [`Mapping`] chooses which reader's types (see
//! [`super::types`]) and quirks to follow:
//!
//! * The Arrow reader normalizes a map's entries (Go's
//!   `super.NormalizeMap`: sorted by key, duplicates dropped); the
//!   Parquet reader keeps them as they are.
//! * A list's offsets index its whole child array, as Go's vectors share
//!   arrow-go's offsets.

use arrow_array::cast::AsArray;
use arrow_array::types::*;
use arrow_array::{Array, ArrayRef, RecordBatch};
use arrow_buffer::NullBuffer;
use arrow_schema::{DataType, Field, IntervalUnit, TimeUnit};
use superdb::{Context, Type};
use superdb_vector as vector;
use superdb_vector::bitvec::Bits;
use superdb_vector::types::{union_tag_of, union_types};
use superdb_vector::{Any, BytesTable};

use super::types::{Mapping, Types, is_uuid, map_fields, multiplier};
use crate::Error;

/// Builds vectors from Arrow arrays in a context.
pub(crate) struct VecBuilder<'a> {
    pub sctx: &'a Context,
    pub mapping: Mapping,
}

impl VecBuilder<'_> {
    fn types(&self) -> Types<'_> {
        Types {
            sctx: self.sctx,
            mapping: self.mapping,
        }
    }

    /// The vector of the records of `batch`, whose type is `typ`, the type
    /// [`Types::record`] gives its schema's fields.
    pub fn batch(&self, batch: &RecordBatch, typ: &Type) -> Result<Any, Error> {
        let fields = typ.fields().expect("record type");
        let schema = batch.schema();
        let mut vecs = Vec::with_capacity(fields.len());
        for (i, col) in batch.columns().iter().enumerate() {
            vecs.push(self.field(col, schema.field(i), &fields[i].ty)?);
        }
        Ok(vector::Record::new(typ.clone(), vecs, batch.num_rows() as u32).into())
    }

    /// Go's `buildScodeWithNullable`: the vector of `arr`, the values of
    /// field `f`, whose type, `typ`, is a union with null if `f` is
    /// nullable.
    fn field(&self, arr: &ArrayRef, f: &Field, typ: &Type) -> Result<Any, Error> {
        if !f.is_nullable() || *typ == Type::NULL {
            return self.build(arr, f, typ);
        }
        if matches!(f.data_type(), DataType::Union(..)) {
            // Go's Nullable flattens a union, and arrow-go's union arrays
            // have no nulls of their own, so the values are the union's.
            // (Go's reader panics here: see port/DIVERGENCES.md.)
            return self.build(arr, f, typ);
        }
        let members = union_types(typ);
        let inner = members
            .iter()
            .find(|t| **t != Type::NULL)
            .expect("nullable union")
            .clone();
        let vec = self.build(arr, f, &inner)?;
        Ok(nullable(typ, vec, arr.nulls(), arr.len()))
    }

    /// The vector of the values of `arr` (of field `f`), whose type is `typ`
    /// (Go's `buildScode`, `vectorBuilder.build`).
    fn build(&self, arr: &ArrayRef, f: &Field, typ: &Type) -> Result<Any, Error> {
        if is_uuid(f) {
            let a = arr.as_fixed_size_binary();
            let values = (0..a.len())
                .map(|i| a.value(i).try_into().expect("16 bytes"))
                .collect();
            return Ok(vector::Uuid::new(values).into());
        }
        let len = arr.len() as u32;
        // A named type's vector is its underlying type's, named.
        if let Type::Named(_) = typ {
            let vec = self.build(arr, f, typ.under())?;
            return Ok(vector::Named::new(typ.clone(), vec).into());
        }
        use DataType as D;
        let vec: Any = match arr.data_type() {
            D::Null => vector::Null::new(len).into(),
            D::Boolean => {
                let a = arr.as_boolean();
                let mut words = vec![0u64; a.len().div_ceil(64)];
                for i in a.values().set_indices() {
                    words[i / 64] |= 1 << (i % 64);
                }
                vector::Bool::new(Bits::new(words, len)).into()
            }
            D::UInt8 => uints::<UInt8Type>(arr, typ),
            D::UInt16 => uints::<UInt16Type>(arr, typ),
            D::UInt32 => uints::<UInt32Type>(arr, typ),
            D::UInt64 => uints::<UInt64Type>(arr, typ),
            D::Int8 => ints::<Int8Type>(arr, typ, 1),
            D::Int16 => ints::<Int16Type>(arr, typ, 1),
            D::Int32 => ints::<Int32Type>(arr, typ, 1),
            D::Int64 => ints::<Int64Type>(arr, typ, 1),
            D::Float16 => {
                let values = arr
                    .as_primitive::<Float16Type>()
                    .values()
                    .iter()
                    .map(|v| f64::from(v.to_f32()))
                    .collect();
                vector::Float::new(typ.clone(), values).into()
            }
            D::Float32 => {
                let values = arr
                    .as_primitive::<Float32Type>()
                    .values()
                    .iter()
                    .map(|&v| f64::from(v))
                    .collect();
                vector::Float::new(typ.clone(), values).into()
            }
            D::Float64 => {
                let values = arr.as_primitive::<Float64Type>().values().to_vec();
                vector::Float::new(typ.clone(), values).into()
            }
            // Parquet's JSON columns are bytes, as pqarrow reads them.
            D::Utf8 if *typ == Type::BYTES => {
                let a = arr.as_string::<i32>();
                vector::Bytes::new(table32(a.value_offsets(), a.value_data())).into()
            }
            D::Utf8 => {
                let a = arr.as_string::<i32>();
                vector::StringVec::new(table32(a.value_offsets(), a.value_data())).into()
            }
            D::LargeUtf8 if *typ == Type::BYTES => {
                let a = arr.as_string::<i64>();
                vector::Bytes::new(table64(a.value_offsets(), a.value_data())?).into()
            }
            D::LargeUtf8 => {
                let a = arr.as_string::<i64>();
                vector::StringVec::new(table64(a.value_offsets(), a.value_data())?).into()
            }
            D::Binary => {
                let a = arr.as_binary::<i32>();
                vector::Bytes::new(table32(a.value_offsets(), a.value_data())).into()
            }
            D::LargeBinary => {
                let a = arr.as_binary::<i64>();
                vector::Bytes::new(table64(a.value_offsets(), a.value_data())?).into()
            }
            D::FixedSizeBinary(w) => {
                let a = arr.as_fixed_size_binary();
                let w = *w as usize;
                let mut bytes = Vec::with_capacity(a.len() * w);
                for i in 0..a.len() {
                    bytes.extend_from_slice(a.value(i));
                }
                let offsets = (0..=a.len()).map(|i| (i * w) as u32).collect();
                vector::Bytes::new(BytesTable::new(offsets, bytes)).into()
            }
            D::Date32 => ints::<Date32Type>(arr, typ, 86_400_000_000_000),
            D::Date64 => {
                // arrow-go's Date64.ToTime: whole days, truncated toward 0.
                let values = arr
                    .as_primitive::<Date64Type>()
                    .values()
                    .iter()
                    .map(|&ms| (ms / 86_400_000).wrapping_mul(86_400_000_000_000))
                    .collect();
                vector::Int::new(typ.under().clone(), values).into()
            }
            D::Timestamp(u, _) => match u {
                TimeUnit::Second => ints::<TimestampSecondType>(arr, typ, multiplier(u)),
                TimeUnit::Millisecond => ints::<TimestampMillisecondType>(arr, typ, multiplier(u)),
                TimeUnit::Microsecond => ints::<TimestampMicrosecondType>(arr, typ, multiplier(u)),
                TimeUnit::Nanosecond => ints::<TimestampNanosecondType>(arr, typ, 1),
            },
            D::Time32(u) => match u {
                TimeUnit::Second => ints::<Time32SecondType>(arr, typ, multiplier(u)),
                _ => ints::<Time32MillisecondType>(arr, typ, multiplier(u)),
            },
            D::Time64(u) => match u {
                TimeUnit::Microsecond => ints::<Time64MicrosecondType>(arr, typ, multiplier(u)),
                _ => ints::<Time64NanosecondType>(arr, typ, 1),
            },
            D::Duration(u) => match u {
                TimeUnit::Second => ints::<DurationSecondType>(arr, typ, multiplier(u)),
                TimeUnit::Millisecond => ints::<DurationMillisecondType>(arr, typ, multiplier(u)),
                TimeUnit::Microsecond => ints::<DurationMicrosecondType>(arr, typ, multiplier(u)),
                TimeUnit::Nanosecond => ints::<DurationNanosecondType>(arr, typ, 1),
            },
            D::Interval(IntervalUnit::YearMonth) => ints::<IntervalYearMonthType>(arr, typ, 1),
            D::Interval(IntervalUnit::DayTime) => {
                let a = arr.as_primitive::<IntervalDayTimeType>();
                let days = a.values().iter().map(|v| i64::from(v.days)).collect();
                // Go encodes the milliseconds, a uint32 field, as an int, so
                // it reads them doubled (port/DIVERGENCES.md).
                let ms = a
                    .values()
                    .iter()
                    .map(|v| u64::from(v.milliseconds as u32))
                    .collect();
                vector::Record::new(
                    typ.clone(),
                    vec![
                        vector::Int::new(Type::INT32, days).into(),
                        vector::Uint::new(Type::UINT32, ms).into(),
                    ],
                    len,
                )
                .into()
            }
            D::Interval(IntervalUnit::MonthDayNano) => {
                let a = arr.as_primitive::<IntervalMonthDayNanoType>();
                let v = a.values();
                let months = v.iter().map(|v| i64::from(v.months)).collect();
                let days = v.iter().map(|v| i64::from(v.days)).collect();
                let nanos = v.iter().map(|v| v.nanoseconds).collect();
                vector::Record::new(
                    typ.clone(),
                    vec![
                        vector::Int::new(Type::INT32, months).into(),
                        vector::Int::new(Type::INT32, days).into(),
                        vector::Int::new(Type::INT64, nanos).into(),
                    ],
                    len,
                )
                .into()
            }
            D::Decimal128(_, scale) => {
                let a = arr.as_primitive::<Decimal128Type>();
                if *typ == Type::FLOAT64 {
                    let values = a
                        .values()
                        .iter()
                        .map(|&v| dec128_to_f64(v, *scale))
                        .collect();
                    vector::Float::new(Type::FLOAT64, values).into()
                } else {
                    let hi = a.values().iter().map(|&v| (v >> 64) as i64).collect();
                    let lo = a.values().iter().map(|&v| v as u64).collect();
                    vector::Record::new(
                        typ.clone(),
                        vec![
                            vector::Int::new(Type::INT64, hi).into(),
                            vector::Uint::new(Type::UINT64, lo).into(),
                        ],
                        len,
                    )
                    .into()
                }
            }
            D::Decimal256(_, scale) => {
                let a = arr.as_primitive::<Decimal256Type>();
                if *typ == Type::FLOAT64 {
                    let values = a
                        .values()
                        .iter()
                        .map(|v| dec256_to_f64(words256(v), *scale))
                        .collect();
                    vector::Float::new(Type::FLOAT64, values).into()
                } else {
                    let mut values = Vec::with_capacity(a.len() * 4);
                    for v in a.values().iter() {
                        values.extend(words256(v));
                    }
                    let offsets = (0..=a.len()).map(|i| (i * 4) as u32).collect();
                    let elems = vector::Uint::new(Type::UINT64, values).into();
                    vector::Array::new(typ.clone(), offsets, elems).into()
                }
            }
            D::List(ef) => {
                let a = arr.as_list::<i32>();
                let offsets = a.value_offsets().iter().map(|&o| o as u32).collect();
                self.list(typ, offsets, a.values(), ef)?
            }
            D::LargeList(ef) => {
                let a = arr.as_list::<i64>();
                let offsets = a.value_offsets().iter().map(|&o| o as u32).collect();
                self.list(typ, offsets, a.values(), ef)?
            }
            D::FixedSizeList(ef, n) => {
                // Go's Arrow reader gives every list the child's first values,
                // as many as there are lists; each list here has its own
                // (port/DIVERGENCES.md).
                let a = arr.as_fixed_size_list();
                let start = a.value_offset_at(0) as u32;
                let offsets = (0..=len).map(|i| start + i * (*n as u32)).collect();
                self.list(typ, offsets, a.values(), ef)?
            }
            D::Struct(sf) => {
                let a = arr.as_struct();
                let fields = typ.fields().expect("record type");
                let mut vecs = Vec::with_capacity(sf.len());
                for (i, f) in sf.iter().enumerate() {
                    vecs.push(self.field(a.column(i), f, &fields[i].ty)?);
                }
                vector::Record::new(typ.clone(), vecs, len).into()
            }
            D::Map(entries, _) => {
                let a = arr.as_map();
                let (kf, vf) = map_fields(entries)?;
                let Type::Map(kv) = typ else {
                    panic!("map type");
                };
                let (kt, vt) = (&kv.0, &kv.1);
                let keys = self.field(a.keys(), kf, kt)?;
                let vals = self.field(a.values(), vf, vt)?;
                let offsets: Vec<u32> = a.value_offsets().iter().map(|&o| o as u32).collect();
                if self.mapping == Mapping::Parquet {
                    vector::Map::new(typ.clone(), offsets, keys, vals).into()
                } else {
                    let (offsets, keys, vals) = normalize_map(offsets, keys, vals);
                    vector::Map::new(typ.clone(), offsets, keys, vals).into()
                }
            }
            D::Union(uf, _) => {
                let a = arr.as_union();
                if let Type::Union(_) = typ {
                    self.union(a, uf, typ)?
                } else {
                    // A union of children of one type is that type (see
                    // Types::data_type): its values are those of the union
                    // of that one type.
                    let one = self.sctx.must_lookup_type_union(std::slice::from_ref(typ));
                    let Any::Union(u) = self.union(a, uf, &one)? else {
                        return Err(Error::new("arrow union: not a union vector"));
                    };
                    u.values()[0].clone()
                }
            }
            D::Dictionary(..) => {
                let a = arr.as_any_dictionary();
                let vf = Field::new("", a.values().data_type().clone(), true);
                let vals = self.build(a.values(), &vf, typ)?;
                let n = vals.len() as usize;
                let index: Vec<u32> = a
                    .normalized_keys()
                    .into_iter()
                    .map(|k| if k < n { k as u32 } else { 0 })
                    .collect();
                vector::pick(&vals, &index)
            }
            dt => {
                return Err(self
                    .types()
                    .data_type(dt)
                    .err()
                    .unwrap_or_else(|| Error::new(format!("unimplemented Arrow type: {dt}"))));
            }
        };
        Ok(vec)
    }

    fn list(
        &self,
        typ: &Type,
        offsets: Vec<u32>,
        values: &ArrayRef,
        ef: &Field,
    ) -> Result<Any, Error> {
        let inner = superdb_vector::types::inner_type(typ).expect("array type");
        let vals = self.field(values, ef, inner)?;
        Ok(vector::Array::new(typ.clone(), offsets, vals).into())
    }

    /// Go's `buildScodeUnion`: each value is its child's, whose type has the
    /// tag in `typ` of the child's type.
    fn union(
        &self,
        a: &arrow_array::UnionArray,
        uf: &arrow_schema::UnionFields,
        typ: &Type,
    ) -> Result<Any, Error> {
        let members = union_types(typ);
        // The vectors of the values of the children, each with its tag in
        // `typ`, and how each child's slots map to them, by type ID.  A
        // child that's a union gives a vector of each of its own vectors.
        let mut vecs: Vec<(usize, Any)> = Vec::new();
        let mut slots: Vec<Option<ChildSlots>> = vec![None; 128];
        for (tid, f) in uf.iter() {
            let t = self.types().of_field(f)?;
            let vec = self.build(a.child(tid), f, &t)?;
            if let Type::Union(inner) = &t {
                let Any::Union(u) = vector::under(&vec) else {
                    return Err(Error::new("arrow union: child isn't a union"));
                };
                let base = vecs.len();
                for (k, v) in u.values().iter().enumerate() {
                    let tag = union_tag_of(typ, &inner[u.type_tags()[k]])
                        .ok_or_else(|| Error::new("arrow union: member not in union"))?;
                    vecs.push((tag, v.clone()));
                }
                let d = u.dynamic();
                slots[tid as usize] = Some(ChildSlots::Union {
                    base,
                    tags: d.tags.clone(),
                    forward: d.forward_tag_map().to_vec(),
                });
            } else {
                let tag = union_tag_of(typ, &t)
                    .ok_or_else(|| Error::new("arrow union: member not in union"))?;
                slots[tid as usize] = Some(ChildSlots::One(vecs.len()));
                vecs.push((tag, vec));
            }
        }
        let offsets = a.offsets();
        let mut tags = Vec::with_capacity(a.len());
        // For each tag, the (vector, slot) of each of its values.
        let mut picks: Vec<Vec<(usize, u32)>> = vec![Vec::new(); members.len()];
        for (i, &tid) in a.type_ids().iter().enumerate() {
            let slot = match offsets {
                Some(o) => o[i] as u32,
                None => i as u32,
            };
            let (v, slot) = match slots[tid as usize].as_ref().expect("union child") {
                ChildSlots::One(v) => (*v, slot),
                ChildSlots::Union {
                    base,
                    tags,
                    forward,
                } => (base + tags[slot as usize] as usize, forward[slot as usize]),
            };
            let tag = vecs[v].0;
            tags.push(tag as u32);
            picks[tag].push((v, slot));
        }
        let mut vals = Vec::with_capacity(members.len());
        for (tag, member) in members.iter().enumerate() {
            let vs: Vec<usize> = (0..vecs.len()).filter(|&v| vecs[v].0 == tag).collect();
            let vec = match vs.as_slice() {
                [] => {
                    // Only null, from a nullable union, has no child.
                    assert_eq!(*member, Type::NULL);
                    vector::Null::new(0).into()
                }
                [v] => {
                    let index: Vec<u32> = picks[tag].iter().map(|&(_, s)| s).collect();
                    vector::pick(&vecs[*v].1, &index)
                }
                _ => {
                    // Vectors of one type: merge their values in order.
                    let mut parts = Vec::new();
                    for v in &vs {
                        let index: Vec<u32> = picks[tag]
                            .iter()
                            .filter(|(w, _)| w == v)
                            .map(|&(_, s)| s)
                            .collect();
                        parts.push(vector::pick(&vecs[*v].1, &index));
                    }
                    let subtags: Vec<u32> = picks[tag]
                        .iter()
                        .map(|(w, _)| vs.iter().position(|x| x == w).unwrap() as u32)
                        .collect();
                    vector::vbuild::merge(&subtags, &parts)
                }
            };
            vals.push(vec);
        }
        Ok(vector::Union::new(typ.clone(), tags, vals).into())
    }
}

/// How a union child's slots map to the vectors of a union's values.
#[derive(Clone)]
enum ChildSlots {
    /// Each slot is that of a vector.
    One(usize),
    /// A child that's itself a union: slot `s` is slot `forward[s]` of
    /// vector `base + tags[s]`.
    Union {
        base: usize,
        tags: Vec<u32>,
        forward: Vec<u32>,
    },
}

/// Go's `buildNullableUnion`: `vec` in union `typ` with null, its values
/// null where `nulls` says.
pub(crate) fn nullable(typ: &Type, vec: Any, nulls: Option<&NullBuffer>, len: usize) -> Any {
    let num_nulls = nulls.map_or(0, |n| n.null_count());
    if num_nulls == 0 {
        return vector::Union::new_of_one(typ.clone(), vec).into();
    }
    if num_nulls == len {
        return vector::Union::new_of_one(typ.clone(), vector::Null::new(len as u32).into()).into();
    }
    let nulls = nulls.unwrap();
    let null_tag = union_tag_of(typ, &Type::NULL).unwrap() as u32;
    let vec_tag = 1 - null_tag;
    let mut tags = Vec::with_capacity(len);
    let mut index = Vec::with_capacity(len - num_nulls);
    for i in 0..len {
        if nulls.is_null(i) {
            tags.push(null_tag);
        } else {
            tags.push(vec_tag);
            index.push(i as u32);
        }
    }
    let mut vecs = vec![
        Any::from(vector::Null::new(num_nulls as u32)),
        vector::pick(&vec, &index),
    ];
    if null_tag == 1 {
        vecs.swap(0, 1);
    }
    vector::Union::new(typ.clone(), tags, vecs).into()
}

fn uints<T: ArrowPrimitiveType>(arr: &ArrayRef, typ: &Type) -> Any
where
    T::Native: Into<u64>,
{
    let values = arr
        .as_primitive::<T>()
        .values()
        .iter()
        .map(|&v| v.into())
        .collect();
    vector::Uint::new(typ.under().clone(), values).into()
}

/// The values of `arr` times `m`, wrapping as Go's arithmetic does.
fn ints<T: ArrowPrimitiveType>(arr: &ArrayRef, typ: &Type, m: i64) -> Any
where
    T::Native: Into<i64>,
{
    let vals = arr.as_primitive::<T>().values();
    let values = if m == 1 {
        vals.iter().map(|&v| v.into()).collect()
    } else {
        vals.iter().map(|&v| v.into().wrapping_mul(m)).collect()
    };
    vector::Int::new(typ.under().clone(), values).into()
}

fn table32(offsets: &[i32], bytes: &[u8]) -> BytesTable {
    // The bytes the offsets index, from the first.
    let base = offsets[0] as usize;
    let end = offsets[offsets.len() - 1] as usize;
    let offsets = offsets
        .iter()
        .map(|&o| (o as usize - base) as u32)
        .collect();
    BytesTable::new(offsets, bytes[base..end].to_vec())
}

fn table64(offsets: &[i64], bytes: &[u8]) -> Result<BytesTable, Error> {
    let base = offsets[0] as usize;
    let end = offsets[offsets.len() - 1] as usize;
    if end - base > u32::MAX as usize {
        return Err(Error::new("string offset exceeds uint32 range"));
    }
    let offsets = offsets
        .iter()
        .map(|&o| (o as usize - base) as u32)
        .collect();
    Ok(BytesTable::new(offsets, bytes[base..end].to_vec()))
}

/// The four 64-bit words of `v`, least significant first (arrow-go's
/// `decimal256.Num.Array()`).
fn words256(v: &arrow_buffer::i256) -> [u64; 4] {
    let (lo, hi) = v.to_parts();
    [lo as u64, (lo >> 64) as u64, hi as u64, (hi >> 64) as u64]
}

/// arrow-go's `float64PowersOfTen`: 10^e for e in -76..=76.
fn pow10(e: i32) -> f64 {
    POW10_TABLE[(e + 76) as usize]
}

/// arrow-go's `decimal128.Num.ToFloat64`.
fn dec128_to_f64(v: i128, scale: i8) -> f64 {
    let positive = |v: i128| -> f64 {
        const TWO_TO_64: f64 = 1.8446744073709552e19;
        let hi = (v >> 64) as i64;
        let lo = v as u64;
        let x = hi as f64 * TWO_TO_64 + lo as f64;
        let s = i32::from(scale);
        if (-38..=38).contains(&s) {
            x * pow10(-s)
        } else {
            x * 10f64.powi(-s)
        }
    };
    if (v >> 64) < 0 {
        -positive(v.wrapping_neg())
    } else {
        positive(v)
    }
}

/// arrow-go's `decimal256.Num.ToFloat64`.
fn dec256_to_f64(w: [u64; 4], scale: i8) -> f64 {
    let positive = |w: [u64; 4]| -> f64 {
        const TWO_TO_64: f64 = 1.8446744073709552e19;
        const TWO_TO_128: f64 = 3.402823669209385e38;
        const TWO_TO_192: f64 = 6.277101735386681e57;
        let mut x = w[3] as f64 * TWO_TO_192;
        x += w[2] as f64 * TWO_TO_128;
        x += w[1] as f64 * TWO_TO_64;
        x += w[0] as f64;
        let s = i32::from(scale);
        if (-76..=76).contains(&s) {
            x * pow10(-s)
        } else {
            x * 10f64.powi(-s)
        }
    };
    if (w[3] as i64) < 0 {
        // Two's complement negation.
        let mut n = [!w[0], !w[1], !w[2], !w[3]];
        for word in n.iter_mut() {
            let (s, carry) = word.overflowing_add(1);
            *word = s;
            if !carry {
                break;
            }
        }
        -positive(n)
    } else {
        positive(w)
    }
}

/// Go's `super.NormalizeMap` for each map of a vector: entries sorted by
/// the serialization of their keys, with duplicate keys dropped.
fn normalize_map(offsets: Vec<u32>, keys: Any, vals: Any) -> (Vec<u32>, Any, Any) {
    let mut b = superdb_vector::scode::Builder::new();
    let mut index = Vec::with_capacity(keys.len() as usize);
    let mut new_offsets = Vec::with_capacity(offsets.len());
    let mut changed = false;
    new_offsets.push(0u32);
    for w in offsets.windows(2) {
        let (start, end) = (w[0], w[1]);
        if end - start < 2 {
            index.extend(start..end);
        } else {
            let mut entries: Vec<(Vec<u8>, u32)> = (start..end)
                .map(|j| {
                    let (_, body) = superdb_vector::value_at(&mut b, &keys, j);
                    let mut tagged = Vec::with_capacity(body.len() + 2);
                    superdb_vector::scode::append(&mut tagged, body);
                    (tagged, j)
                })
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            entries.dedup_by(|a, b| a.0 == b.0);
            for (_, j) in entries {
                index.push(j);
            }
        }
        new_offsets.push(index.len() as u32);
    }
    if offsets[0] != 0 || index.iter().enumerate().any(|(i, &j)| i as u32 != j) {
        changed = true;
    }
    if !changed {
        return (offsets, keys, vals);
    }
    (
        new_offsets,
        vector::pick(&keys, &index),
        vector::pick(&vals, &index),
    )
}

/// 10^-76 through 10^76, as arrow-go's literals.
const POW10_TABLE: [f64; 153] = [
    1e-76, 1e-75, 1e-74, 1e-73, 1e-72, 1e-71, 1e-70, 1e-69, 1e-68, 1e-67, 1e-66, 1e-65, 1e-64,
    1e-63, 1e-62, 1e-61, 1e-60, 1e-59, 1e-58, 1e-57, 1e-56, 1e-55, 1e-54, 1e-53, 1e-52, 1e-51,
    1e-50, 1e-49, 1e-48, 1e-47, 1e-46, 1e-45, 1e-44, 1e-43, 1e-42, 1e-41, 1e-40, 1e-39, 1e-38,
    1e-37, 1e-36, 1e-35, 1e-34, 1e-33, 1e-32, 1e-31, 1e-30, 1e-29, 1e-28, 1e-27, 1e-26, 1e-25,
    1e-24, 1e-23, 1e-22, 1e-21, 1e-20, 1e-19, 1e-18, 1e-17, 1e-16, 1e-15, 1e-14, 1e-13, 1e-12,
    1e-11, 1e-10, 1e-9, 1e-8, 1e-7, 1e-6, 1e-5, 1e-4, 1e-3, 1e-2, 1e-1, 1e0, 1e1, 1e2, 1e3, 1e4,
    1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16, 1e17, 1e18, 1e19, 1e20,
    1e21, 1e22, 1e23, 1e24, 1e25, 1e26, 1e27, 1e28, 1e29, 1e30, 1e31, 1e32, 1e33, 1e34, 1e35, 1e36,
    1e37, 1e38, 1e39, 1e40, 1e41, 1e42, 1e43, 1e44, 1e45, 1e46, 1e47, 1e48, 1e49, 1e50, 1e51, 1e52,
    1e53, 1e54, 1e55, 1e56, 1e57, 1e58, 1e59, 1e60, 1e61, 1e62, 1e63, 1e64, 1e65, 1e66, 1e67, 1e68,
    1e69, 1e70, 1e71, 1e72, 1e73, 1e74, 1e75, 1e76,
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Date64 values that aren't whole days are truncated to the day,
    /// toward 0, as arrow-go's `Date64.ToTime` does.
    #[test]
    fn date64_truncates_to_days() {
        use arrow_array::Date64Array;
        let sctx = Context::new();
        let arr: ArrayRef =
            std::sync::Arc::new(Date64Array::from(vec![1_641_600_000_123, -1, -86_400_001]));
        let b = VecBuilder {
            sctx: &sctx,
            mapping: Mapping::Arrows,
        };
        let f = Field::new("d", DataType::Date64, false);
        let typ = Types {
            sctx: &sctx,
            mapping: Mapping::Arrows,
        }
        .of_field(&f)
        .unwrap();
        let vec = b.build(&arr, &f, &typ).unwrap();
        let vals: Vec<String> = (0..3)
            .map(|i| superdb::sup::format_value(&superdb_vector::to_value(&vec, i).unwrap()))
            .collect();
        assert_eq!(
            vals,
            [
                "2022-01-08T00:00:00Z::arrow_date64",
                "1970-01-01T00:00:00Z::arrow_date64",
                "1969-12-31T00:00:00Z::arrow_date64",
            ]
        );
    }

    #[test]
    fn decimals_as_go() {
        assert_eq!(dec128_to_f64(125, 2), 1.25);
        assert_eq!(dec128_to_f64(-125, 2), -1.25);
        assert_eq!(
            dec256_to_f64(words256(&arrow_buffer::i256::from_i128(-25)), 1),
            -2.5
        );
    }
}

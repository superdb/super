//! Arrays of values picked from other arrays: the `take`, `interleave` and
//! `concat` of the Arrow writer.
//!
//! arrow-rs's kernels rebuild nested arrays with constructors that check
//! that a field that isn't nullable holds no nulls.  The arrays the writer
//! builds may fail that check where arrow-go's builders, which don't make
//! it, give the same layout: a dense union's nulls are those of its
//! children, so a union of a fused value (`bool|missing|{y:string}`, say)
//! has nulls in a field Go and Rust both write as not nullable.  Types
//! with no union (and no Null field) in them go through arrow-rs's
//! kernels, whose checks they always pass; for the others, nested arrays
//! are put together here without that check, and only their leaf arrays
//! go through the kernels.

use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::{
    Array, ArrayRef, FixedSizeListArray, GenericListArray, MapArray, OffsetSizeTrait, StructArray,
    UInt32Array, UnionArray, new_empty_array, new_null_array,
};
use arrow_buffer::{BooleanBufferBuilder, NullBuffer, OffsetBuffer, ScalarBuffer};
use arrow_schema::{DataType, FieldRef, UnionMode};

use crate::Error;

/// A value to pick: a slot of one of the sources, or `None` for a null.
pub(crate) type Pick = Option<(usize, usize)>;

/// The array of type `dt` holding `picks` of `sources` (each of type
/// `dt`).  A null is made as arrow-go's `AppendNull` makes one: a null
/// struct has nulls in its fields, a null list is empty, a null
/// fixed-size list has nulls for its values, and a null dense union
/// value is a value of its Null child, if it has one (Rust's writer gives
/// a union that can hold a null one: port/DIVERGENCES.md), or else a
/// null of its first child.  It fails, as arrow-rs's `concat`
/// does, if a list's or union's offsets would overflow.
pub(crate) fn gather(
    dt: &DataType,
    sources: &[&dyn Array],
    picks: &[Pick],
) -> Result<ArrayRef, Error> {
    debug_assert!(
        sources.iter().all(|s| s.data_type() == dt),
        "gather: a source isn't of type {dt}"
    );
    if picks.is_empty() {
        return Ok(new_empty_array(dt));
    }
    // Nulls of a type with a union in it are made below (see the union
    // case).
    if sources.is_empty() && !needs_gather(dt) {
        return Ok(new_null_array(dt, picks.len()));
    }
    let no_nulls = picks.iter().all(Option::is_some);
    if no_nulls
        && let [s] = sources
        && is_identity(s.len(), picks)
    {
        return Ok(s.slice(0, s.len()));
    }
    if !needs_gather(dt) {
        return kernels(dt, sources, picks, no_nulls);
    }
    Ok(match dt {
        DataType::Struct(fields) => {
            let mut cols = Vec::with_capacity(fields.len());
            for j in 0..fields.len() {
                let children: Vec<&dyn Array> = sources
                    .iter()
                    .map(|s| s.as_struct().column(j).as_ref())
                    .collect();
                cols.push(gather(fields[j].data_type(), &children, picks)?);
            }
            let nulls = nulls(sources, picks);
            // SAFETY: each column has a value for each pick, of its field's
            // type.  Only the check of nulls in a field that isn't nullable
            // is skipped (see above).
            Arc::new(unsafe {
                StructArray::new_unchecked_with_length(fields.clone(), cols, nulls, picks.len())
            })
        }
        DataType::List(f) => {
            let lists: Vec<&GenericListArray<i32>> =
                sources.iter().map(|s| s.as_list::<i32>()).collect();
            let (offsets, values) = gather_lists(&lists, picks, f)?;
            // SAFETY: as for structs above; the offsets index `values`.
            Arc::new(unsafe {
                GenericListArray::<i32>::new_unchecked(
                    f.clone(),
                    offsets,
                    values,
                    nulls(sources, picks),
                )
            })
        }
        DataType::LargeList(f) => {
            let lists: Vec<&GenericListArray<i64>> =
                sources.iter().map(|s| s.as_list::<i64>()).collect();
            let (offsets, values) = gather_lists(&lists, picks, f)?;
            // SAFETY: as for lists above.
            Arc::new(unsafe {
                GenericListArray::<i64>::new_unchecked(
                    f.clone(),
                    offsets,
                    values,
                    nulls(sources, picks),
                )
            })
        }
        DataType::FixedSizeList(f, n) => {
            let lists: Vec<&FixedSizeListArray> =
                sources.iter().map(|s| s.as_fixed_size_list()).collect();
            let n = *n as usize;
            let mut child = Vec::with_capacity(picks.len() * n);
            for p in picks {
                match *p {
                    Some((s, i)) => {
                        let o = lists[s].value_offset_at(i);
                        child.extend((o..o + n).map(|k| Some((s, k))));
                    }
                    None => child.extend(std::iter::repeat_n(None, n)),
                }
            }
            let values: Vec<&dyn Array> = lists.iter().map(|l| l.values().as_ref()).collect();
            let values = gather(f.data_type(), &values, &child)?;
            // SAFETY: as for structs above; `values` holds `n` values for
            // each pick.
            Arc::new(unsafe {
                FixedSizeListArray::new_unchecked(
                    f.clone(),
                    n as i32,
                    values,
                    nulls(sources, picks),
                    picks.len(),
                )
            })
        }
        DataType::Map(entries, sorted) => {
            let maps: Vec<&MapArray> = sources.iter().map(|s| s.as_map()).collect();
            let total: usize = picks
                .iter()
                .flatten()
                .map(|&(s, i)| maps[s].value_length(i) as usize)
                .sum();
            offset(total)?;
            let mut offsets = Vec::with_capacity(picks.len() + 1);
            offsets.push(0i32);
            let mut child = Vec::new();
            for p in picks {
                if let Some((s, i)) = *p {
                    let o = maps[s].value_offsets();
                    let (start, end) = (o[i] as usize, o[i + 1] as usize);
                    child.extend((start..end).map(|k| Some((s, k))));
                }
                offsets.push(offset(child.len())?);
            }
            let ents: Vec<&dyn Array> = maps.iter().map(|m| m.entries() as &dyn Array).collect();
            let ents = gather(entries.data_type(), &ents, &child)?;
            // SAFETY: as for lists above.
            Arc::new(unsafe {
                MapArray::new_unchecked(
                    entries.clone(),
                    OffsetBuffer::new_unchecked(offsets.into()),
                    ents.as_struct().clone(),
                    nulls(sources, picks),
                    *sorted,
                )
            })
        }
        DataType::Union(fields, UnionMode::Dense) => {
            let unions: Vec<&UnionArray> = sources.iter().map(|s| s.as_union()).collect();
            let null_id = fields
                .iter()
                .find(|(_, f)| *f.data_type() == DataType::Null)
                .or_else(|| fields.iter().next())
                .map_or(0, |(id, _)| id);
            // The index in `fields` of each type ID.
            let mut index = [0usize; 128];
            for (k, (id, _)) in fields.iter().enumerate() {
                index[id as usize] = k;
            }
            let mut child_picks: Vec<Vec<Pick>> = vec![Vec::new(); fields.len()];
            let mut type_ids = Vec::with_capacity(picks.len());
            let mut offsets = Vec::with_capacity(picks.len());
            for p in picks {
                let (id, pick) = match *p {
                    Some((s, i)) => {
                        let id = unions[s].type_id(i);
                        (id, Some((s, unions[s].value_offset(i))))
                    }
                    None => (null_id, None),
                };
                let c = &mut child_picks[index[id as usize]];
                type_ids.push(id);
                offsets.push(offset(c.len())?);
                c.push(pick);
            }
            let mut children = Vec::with_capacity(fields.len());
            for ((id, f), picks) in fields.iter().zip(&child_picks) {
                let ch: Vec<&dyn Array> = unions.iter().map(|u| u.child(id).as_ref()).collect();
                children.push(gather(f.data_type(), &ch, picks)?);
            }
            // SAFETY: each type ID is a field's, and each offset indexes
            // that field's child.
            Arc::new(unsafe {
                UnionArray::new_unchecked(
                    fields.clone(),
                    type_ids.into(),
                    Some(offsets.into()),
                    children,
                )
            })
        }
        _ => return kernels(dt, sources, picks, no_nulls),
    })
}

/// An offset of a list or dense union, an error past `i32::MAX` (the
/// limit at which arrow-rs's `concat` fails).
pub(crate) fn offset(n: usize) -> Result<i32, Error> {
    i32::try_from(n).map_err(|_| offset_overflow())
}

fn offset_overflow() -> Error {
    Error::new("arrow: offset overflow: more values than an Arrow array's offsets can hold")
}

/// The offsets of the lists of `picks` and the array of their values.
fn gather_lists<O: OffsetSizeTrait>(
    lists: &[&GenericListArray<O>],
    picks: &[Pick],
    child: &FieldRef,
) -> Result<(OffsetBuffer<O>, ArrayRef), Error> {
    // The values' count is checked first, so an overflow fails before
    // anything is made of them.
    let total: usize = picks
        .iter()
        .flatten()
        .map(|&(s, i)| lists[s].value_length(i).as_usize())
        .sum();
    O::from_usize(total).ok_or_else(offset_overflow)?;
    let mut offsets = Vec::with_capacity(picks.len() + 1);
    offsets.push(O::zero());
    let mut values = Vec::with_capacity(total);
    for p in picks {
        if let Some((s, i)) = *p {
            let o = lists[s].value_offsets();
            let (start, end) = (o[i].as_usize(), o[i + 1].as_usize());
            values.extend((start..end).map(|k| Some((s, k))));
        }
        offsets.push(O::usize_as(values.len()));
    }
    let sources: Vec<&dyn Array> = lists.iter().map(|l| l.values().as_ref()).collect();
    let values = gather(child.data_type(), &sources, &values)?;
    // SAFETY: the offsets start at 0 and never decrease.
    let offsets = unsafe { OffsetBuffer::new_unchecked(ScalarBuffer::from(offsets)) };
    Ok((offsets, values))
}

/// The nulls of `picks`: a pick is null if it's `None` or picks a null.
fn nulls(sources: &[&dyn Array], picks: &[Pick]) -> Option<NullBuffer> {
    let src: Vec<Option<&NullBuffer>> = sources.iter().map(|s| s.nulls()).collect();
    if src.iter().all(Option::is_none) && picks.iter().all(Option::is_some) {
        return None;
    }
    let mut b = BooleanBufferBuilder::new(picks.len());
    for p in picks {
        b.append(match *p {
            Some((s, i)) => src[s].is_none_or(|n| n.is_valid(i)),
            None => false,
        });
    }
    let n = NullBuffer::new(b.finish());
    (n.null_count() > 0).then_some(n)
}

/// [`gather`] through arrow-rs's kernels, for leaf arrays and types
/// without unions.  A `None` gets a zero value beneath its null, as
/// arrow-go's builders give.
fn kernels(
    dt: &DataType,
    sources: &[&dyn Array],
    picks: &[Pick],
    no_nulls: bool,
) -> Result<ArrayRef, Error> {
    let arrow = |e: arrow_schema::ArrowError| Error::new(e.to_string());
    if no_nulls && sources.len() > 1 && is_concatenation(sources, picks) {
        return arrow_select::concat::concat(sources).map_err(arrow);
    }
    if let [s] = sources {
        // A null's index is out of range, so take puts a zero beneath it.
        let values: Vec<u32> = picks
            .iter()
            .map(|p| p.map_or(u32::MAX, |(_, i)| i as u32))
            .collect();
        let valid =
            (!no_nulls).then(|| picks.iter().map(Option::is_some).collect::<Vec<_>>().into());
        let index = UInt32Array::new(values.into(), valid);
        return arrow_select::take::take(*s, &index, None).map_err(arrow);
    }
    let null = new_null_array(dt, 1);
    let mut all = sources.to_vec();
    all.push(null.as_ref());
    let n = sources.len();
    let index: Vec<(usize, usize)> = picks.iter().map(|p| p.unwrap_or((n, 0))).collect();
    arrow_select::interleave::interleave(&all, &index).map_err(arrow)
}

/// Whether arrow-rs's kernels could fail on arrays of `dt` with the
/// check of nulls in fields that aren't nullable: whether a union, or a
/// field of the Null type, is in it.
fn needs_gather(dt: &DataType) -> bool {
    use DataType as D;
    let field = |f: &FieldRef| matches!(f.data_type(), D::Null) || needs_gather(f.data_type());
    match dt {
        D::Union(..) => true,
        D::Struct(fs) => fs.iter().any(field),
        D::List(e) | D::LargeList(e) | D::FixedSizeList(e, _) | D::Map(e, _) => field(e),
        _ => false,
    }
}

/// Whether `picks` are each of the `len` values of one source in order.
fn is_identity(len: usize, picks: &[Pick]) -> bool {
    picks.len() == len && picks.iter().enumerate().all(|(i, p)| *p == Some((0, i)))
}

/// Whether `picks` are each value of each source in order.
fn is_concatenation(sources: &[&dyn Array], picks: &[Pick]) -> bool {
    if picks.len() != sources.iter().map(|s| s.len()).sum::<usize>() {
        return false;
    }
    let mut it = picks.iter();
    sources
        .iter()
        .enumerate()
        .all(|(s, src)| (0..src.len()).all(|i| it.next().is_some_and(|p| *p == Some((s, i)))))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_array::{ArrayRef, GenericListArray, NullArray};
    use arrow_buffer::OffsetBuffer;
    use arrow_schema::{DataType, Field};

    use super::{gather, offset};

    #[test]
    fn offsets_past_i32_max_fail() {
        assert_eq!(offset(i32::MAX as usize).unwrap(), i32::MAX);
        assert!(offset(i32::MAX as usize + 1).is_err());
        // A list of i32::MAX nulls (a Null array holds no buffers), picked
        // twice: its values would overflow a list's offsets.
        let n = i32::MAX as usize;
        let f = Arc::new(Field::new("", DataType::Null, true));
        let list: ArrayRef = Arc::new(GenericListArray::<i32>::new(
            f.clone(),
            OffsetBuffer::from_lengths([n]),
            Arc::new(NullArray::new(n)),
            None,
        ));
        let dt = DataType::List(f);
        let err = gather(&dt, &[list.as_ref()], &[Some((0, 0)), Some((0, 0))]).unwrap_err();
        assert!(err.to_string().contains("offset overflow"), "{err}");
    }
}

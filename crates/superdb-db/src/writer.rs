//! Writing values into a table's data objects (Go's `db/writer.go`).
//!
//! A [`Writer`] buffers the values pushed to it until it has a table's
//! object cap of them, sorts them by the table's sort keys, and writes
//! them as a data object: a BSUP file of column frames of at most the
//! table's frame cap values each.
//!
//! Go buffers vectors in a `vbuild.DynamicBuilder` and writes them with
//! its vector column writer.  Here the buffer holds values and the
//! `superdb` crate's BSUP writer writes them in column frames; the sort
//! evaluates the sort keys on a vector of the buffered values with the
//! runtime's [`Comparator`], so objects are in the order the runtime's
//! merges expect.  Lakes need not be byte-identical to Go's
//! (port/P4-PLAN.md, decision 5), so object sizes may differ.

use std::io::{self, Write};
use std::sync::Arc;

use superdb::bsup::WriterOptions;
use superdb::{Fuser, Type, Value};
use superdb_compiler::optimizer::sortkey::SortKeys;
use superdb_dag::field::ChainElem;
use superdb_dag::{Nulls, Which};
use superdb_runtime::context::Context;
use superdb_runtime::expr::dot::new_dotted_expr;
use superdb_runtime::expr::sortcmp::{Comparator, SortExpr};
use superdb_runtime::expr::{BoxEval, Evaluator};
use superdb_runtime::vio::Pusher;
use superdb_vector::{APPLY_RIP_UNIONS, Any, Kind, Missing, apply, from_values, to_value, under};

use crate::commits::sup_error;
use crate::data;
use crate::error::Result;
use crate::storage;
use crate::table::Table;

/// Counts of what a [`Writer`] wrote (Go's `ImportStats`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImportStats {
    pub objects_written: i64,
    pub record_bytes_written: i64,
    pub records_written: i64,
}

impl ImportStats {
    /// Go's `Accumulate`.
    pub fn accumulate(&mut self, b: ImportStats) {
        self.objects_written += b.objects_written;
        self.record_bytes_written += b.record_bytes_written;
        self.records_written += b.records_written;
    }
}

/// The first and last sort keys of an object's values in sort order
/// (Go's `keyRange`).
struct KeyRange {
    first: Value,
    last: Value,
    order: Which,
}

/// Writes values into data objects of a table (Go's `Writer`).  Push
/// values to it, then [`Writer::close`] it and commit
/// [`Writer::objects`].  Objects written by a writer that isn't
/// committed are garbage, which a vacuum doesn't see (as in Go).
pub struct Writer {
    table: Table,
    rctx: Arc<Context>,
    objects: Vec<data::Object>,
    input_sorted: bool,
    buffer: Vec<Value>,
    stats: ImportStats,
}

impl Writer {
    /// Go's `NewWriter`: a writer of values in any order, whose types are
    /// in `rctx.sctx`.
    pub fn new(rctx: &Arc<Context>, table: &Table) -> Writer {
        Writer {
            table: table.clone(),
            rctx: rctx.clone(),
            objects: Vec::new(),
            input_sorted: false,
            buffer: Vec::new(),
            stats: ImportStats::default(),
        }
    }

    /// Go's `NewSortedWriter`: a writer of values already in the table's
    /// sort order, such as a merge of the table's own objects during
    /// compaction.  It never splits a run of equal sort keys across
    /// objects, so the objects it writes don't overlap, and an object may
    /// therefore exceed the table's object cap when many values share a
    /// key.
    pub fn new_sorted(rctx: &Arc<Context>, table: &Table) -> Writer {
        Writer {
            input_sorted: true,
            ..Writer::new(rctx, table)
        }
    }

    /// The data objects written so far.
    pub fn objects(&self) -> &[data::Object] {
        &self.objects
    }

    /// Takes the data objects written.
    pub fn into_objects(self) -> Vec<data::Object> {
        self.objects
    }

    /// Go's `Stats`.
    pub fn stats(&self) -> ImportStats {
        self.stats
    }

    /// Go's `Push`: buffers the values of `vec`, writing an object when
    /// the buffer reaches the table's object cap.
    pub fn push_vec(&mut self, vec: &Any) -> Result<()> {
        self.rctx.err()?;
        let vals = superdb_vector::to_values(vec).map_err(sup_error)?;
        self.buffer.extend(vals);
        if self.buffer.len() as u64 >= self.table.config.object_cap {
            return self.flush(false);
        }
        Ok(())
    }

    /// Go's `Close`: writes the buffered values.
    pub fn close(&mut self) -> Result<()> {
        self.flush(true)
    }

    /// Go's `flush`: writes the buffered values as data objects.  `last`
    /// is true when no more input follows.
    fn flush(&mut self, last: bool) -> Result<()> {
        let vals = std::mem::take(&mut self.buffer);
        if vals.is_empty() {
            return Ok(());
        }
        let Some(key) = self.table.config.sort_keys.first().cloned() else {
            return self.write_object(&vals, None);
        };
        let (vals, first, last_key) = self.sort(vals)?;
        if !self.input_sorted {
            let keys = KeyRange {
                first,
                last: last_key,
                order: key.order,
            };
            return self.write_object(&vals, Some(keys));
        }
        self.flush_sorted(vals, &key.path, key.order, last)
    }

    /// Go's `flushSorted`: writes objects of about the object cap values
    /// from `vals`, which are in sort order, cutting only where the sort
    /// key changes so no key spans two objects.  Unless `last`, the
    /// values after the last cut stay buffered, as equal keys may still
    /// be coming.
    fn flush_sorted(
        &mut self,
        vals: Vec<Value>,
        path: &[String],
        order: Which,
        last: bool,
    ) -> Result<()> {
        let keys = self.keys_of(&vals, path)?;
        let n = vals.len();
        let object_cap = (self.table.config.object_cap as usize).min(n);
        let mut start = 0;
        while object_cap > 0 && n - start > object_cap {
            let mut k = start + object_cap;
            // As vals is sorted, if the last key equals the key at the cut,
            // so do the keys between and there's no cut.
            if same_value(&keys[k - 1], &keys[n - 1]) {
                break;
            }
            while same_value(&keys[k], &keys[k - 1]) {
                k += 1;
            }
            let range = KeyRange {
                first: keys[start].clone(),
                last: keys[k - 1].clone(),
                order,
            };
            self.write_object(&vals[start..k], Some(range))?;
            start = k;
        }
        if !last {
            self.buffer = vals[start..].to_vec();
            return Ok(());
        }
        let range = KeyRange {
            first: keys[start].clone(),
            last: keys[n - 1].clone(),
            order,
        };
        self.write_object(&vals[start..], Some(range))
    }

    /// The primary sort key of each of `vals`, missing as null (Go's
    /// `deref` and `MissingAsNull`).
    fn keys_of(&self, vals: &[Value], path: &[String]) -> Result<Vec<Value>> {
        let vec = from_values(&self.rctx.sctx, vals).expect("values");
        let keys = new_sort_key_expr(&self.rctx, path).eval(&vec);
        (0..vals.len() as u32)
            .map(|slot| to_value(&keys, slot).map(missing_as_null))
            .collect::<superdb::Result<_>>()
            .map_err(sup_error)
    }

    /// Go's `sort`: `vals` in the table's sort order and the first and
    /// last values of the primary sort key in that order.
    fn sort(&self, vals: Vec<Value>) -> Result<(Vec<Value>, Value, Value)> {
        let vec = from_values(&self.rctx.sctx, &vals).expect("values");
        let mut cmp = sort_comparator(&self.rctx, &self.table.config.sort_keys);
        let keys = cmp.eval(&vec);
        let mut index: Vec<u32> = (0..vals.len() as u32).collect();
        // A stable sort, as Go's slices.SortStableFunc.
        index.sort_by(|&a, &b| cmp.compare(&keys, a, &keys, b));
        let key = &self.table.config.sort_keys[0];
        let primary = new_sort_key_expr(&self.rctx, &key.path).eval(&vec);
        let (first, last) = (index[0], index[index.len() - 1]);
        let (first, last) = match fast_sort_key(&self.table.config.sort_keys, &primary) {
            // Go's fastSort takes the key range from the values of the
            // key's vector under any named type.
            Some(inner) => (to_value(inner, first), to_value(inner, last)),
            None => (to_value(&primary, first), to_value(&primary, last)),
        };
        let (first, last) = (
            missing_as_null(first.map_err(sup_error)?),
            missing_as_null(last.map_err(sup_error)?),
        );
        let mut slots: Vec<Option<Value>> = vals.into_iter().map(Some).collect();
        let sorted = index
            .iter()
            .map(|&k| slots[k as usize].take().expect("each slot once"))
            .collect();
        Ok((sorted, first, last))
    }

    /// Go's `writeObject`: writes `vals` as a new data object.
    fn write_object(&mut self, vals: &[Value], keys: Option<KeyRange>) -> Result<()> {
        self.rctx.err()?;
        let mut object = data::Object::new();
        if let Some(k) = keys {
            (object.min, object.max) = match k.order {
                Which::Asc => (k.first, k.last),
                Which::Desc => (k.last, k.first),
            };
        }
        let uri = object.uri(self.table.data_path());
        let out = self.table.engine().put(&uri)?;
        let (out, size, typ) = write_column_frames(out, vals, self.table.config.frame_cap)?;
        // Nothing is visible until the object is closed, so a failure
        // above (or a cancellation) leaves no object.
        out.close()?;
        object.typ = typ;
        object.count = vals.len() as u64;
        object.size = size as i64;
        self.stats.accumulate(ImportStats {
            objects_written: 1,
            record_bytes_written: size as i64,
            records_written: vals.len() as i64,
        });
        self.objects.push(object);
        Ok(())
    }
}

impl Pusher for Writer {
    fn push(&mut self, vec: &Any) -> superdb_runtime::error::Result<()> {
        Ok(self.push_vec(vec)?)
    }
}

/// Writes `vals` to `out` as one super frame of column frames of at most
/// `frame_cap` values each (Go's `ColumnWriter.WriteSuperFrame`), and
/// returns `out`, the size of the frames (Go's `WriteSuperFrame` size,
/// which leaves out the super footer, as the object's size does), and
/// the fused type of the values.
fn write_column_frames(
    out: Box<dyn storage::Writer>,
    vals: &[Value],
    frame_cap: u64,
) -> Result<(Box<dyn storage::Writer>, u64, Option<Type>)> {
    let opts = WriterOptions {
        frame_values: usize::MAX,
        frame_bytes: usize::MAX,
        super_frame_frames: None,
        column_frames: true,
    };
    let mut w = superdb::bsup::Writer::with_options(Counter { w: out, n: 0 }, opts);
    let sctx = superdb::Context::new();
    let mut fuser = Fuser::new(&sctx);
    // Go writes all the values in one frame when the cap is 0.
    let cap = if frame_cap == 0 {
        usize::MAX
    } else {
        frame_cap as usize
    };
    for v in vals {
        w.write_value(v).map_err(sup_error)?;
        fuser
            .fuse(&v.try_typ(&sctx).map_err(sup_error)?)
            .map_err(sup_error)?;
        if w.frame_len() >= cap {
            w.end_frame().map_err(sup_error)?;
        }
    }
    w.end_frame().map_err(sup_error)?;
    let size = w.get_ref().n;
    let counter = w.finish().map_err(sup_error)?;
    Ok((counter.w, size, fuser.fused_type()))
}

/// Counts the bytes written through it.
struct Counter {
    w: Box<dyn storage::Writer>,
    n: u64,
}

impl Write for Counter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.w.write(buf)?;
        self.n += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

/// Go's `SortComparator`: a comparator for the order of `sort_keys`.  The
/// order of values with equal sort keys is undefined (the writer's sort is
/// stable).
pub fn sort_comparator(rctx: &Arc<Context>, sort_keys: &SortKeys) -> Comparator {
    let exprs = sort_keys
        .iter()
        .map(|k| {
            SortExpr::new(
                new_sort_key_expr(rctx, &k.path),
                k.order,
                nulls_max(k.order),
            )
        })
        .collect();
    Comparator::new(rctx, exprs)
}

/// Go's `Which.NullsMax(true)`: null is the greatest value.
pub(crate) fn nulls_max(order: Which) -> Nulls {
    match order {
        Which::Asc => Nulls::Last,
        Which::Desc => Nulls::First,
    }
}

/// Go's `newSortKeyExpr`: an evaluator of a table's sort key at `path`.
/// The key of a value without the path is missing, so it sorts, and is
/// recorded in an object's key range, as null.
pub fn new_sort_key_expr(rctx: &Arc<Context>, path: &[String]) -> BoxEval {
    let chain: Vec<ChainElem> = path
        .iter()
        .map(|id| ChainElem {
            id: id.clone(),
            noneish: false,
            nullish: false,
        })
        .collect();
    Box::new(MissingIfError(new_dotted_expr(rctx, &chain)))
}

/// Go's `missingIfError`: an error from the expression is missing.
struct MissingIfError(BoxEval);

impl Evaluator for MissingIfError {
    fn eval(&mut self, this: &Any) -> Any {
        let vec = self.0.eval(this);
        let mut f = |vecs: &[Any]| {
            let v = &vecs[0];
            if under(v).kind() == Kind::Error {
                return Some(Missing::new(v.len()).into());
            }
            Some(v.clone())
        };
        apply(APPLY_RIP_UNIONS, &mut f, vec![vec]).expect("a vector")
    }
}

/// The vector of a single sort key whose values Go's `fastSort` sorts
/// natively, under any named type: integers, floats, strings, bytes,
/// UUIDs and IPs.
fn fast_sort_key<'a>(sort_keys: &SortKeys, key: &'a Any) -> Option<&'a Any> {
    if sort_keys.len() != 1 {
        return None;
    }
    let mut key = key;
    while let Any::Named(n) = key {
        key = &n.any;
    }
    match key {
        Any::Int(_)
        | Any::Uint(_)
        | Any::Float(_)
        | Any::String(_)
        | Any::Bytes(_)
        | Any::Uuid(_)
        | Any::Ip(_) => Some(key),
        _ => None,
    }
}

/// Go's `Value.MissingAsNull`.
fn missing_as_null(v: Value) -> Value {
    match v {
        Value::Missing => Value::Null,
        v => v,
    }
}

/// Go's `Value.Equal`: the same type and body.
fn same_value(a: &Value, b: &Value) -> bool {
    let sctx = superdb::Context::new();
    let enc = |v: &Value| -> Option<(Type, Vec<u8>)> {
        let t = v.try_typ(&sctx).ok()?;
        let mut body = Vec::new();
        v.encode_body(&mut body).ok()?;
        Some((t, body))
    };
    match (enc(a), enc(b)) {
        (Some(a), Some(b)) => a == b,
        _ => a == b,
    }
}

/// The ordering the writer sorts values in, for tests: values `a` and `b`
/// compared by `sort_keys`.
#[cfg(test)]
pub(crate) fn compare_values(
    rctx: &Arc<Context>,
    sort_keys: &SortKeys,
    a: &Value,
    b: &Value,
) -> std::cmp::Ordering {
    let vec = from_values(&rctx.sctx, &[a.clone(), b.clone()]).expect("values");
    let mut cmp = sort_comparator(rctx, sort_keys);
    let keys = cmp.eval(&vec);
    cmp.compare(&keys, 0, &keys, 1)
}

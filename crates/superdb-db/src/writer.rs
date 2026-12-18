//! Writing values into a table's data objects (Go's `db/writer.go`).
//!
//! A [`Writer`] buffers the vectors pushed to it until they hold a
//! table's object cap of values, sorts them by the table's sort keys, and
//! writes them as a data object: a BSUP file of one super frame of column
//! frames of at most the table's frame cap values each, encoded by the
//! vector column writer (`superdb_vector::bsup`) as Go's `ColumnWriter`
//! encodes them.
//!
//! As in Go, the buffer is a `DynamicBuilder`, the sort orders an index
//! of its values with the runtime's [`Comparator`] (or, for a single key
//! of integers or strings, by the keys themselves, as Go's `fastSort`), and
//! each frame is picked from the buffer by that index.  Unlike Go, the
//! frames of an object are encoded on several threads at once and written
//! in order (Go encodes the columns of a frame concurrently).

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};

use superdb::{Type, Value};
use superdb_compiler::optimizer::sortkey::SortKeys;
use superdb_dag::field::ChainElem;
use superdb_dag::{Nulls, Which};
use superdb_runtime::context::Context;
use superdb_runtime::expr::dot::new_dotted_expr;
use superdb_runtime::expr::sortcmp::{Comparator, SortExpr};
use superdb_runtime::expr::{BoxEval, Evaluator};
use superdb_runtime::vio::Pusher;
use superdb_vector::bsup::{ColumnWriter, EncodedFrame, encode_frame};
use superdb_vector::scode::Builder;
use superdb_vector::vbuild::DynamicBuilder;
use superdb_vector::{
    APPLY_RIP_UNIONS, Any, Kind, Missing, apply, pick, to_value, under, unlabel, value_at,
};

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
    /// The values pushed since the last object was written.
    builder: DynamicBuilder,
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
            builder: DynamicBuilder::new(),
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
        let Some(vec) = unlabel(vec).0 else {
            return Ok(());
        };
        if vec.is_empty() {
            return Ok(());
        }
        self.builder.write(vec);
        if u64::from(self.builder.len()) >= self.table.config.object_cap {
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
        // Each object is one big vector limited in length by the object
        // cap, written in frames limited in length by the frame cap.
        let vec = std::mem::take(&mut self.builder).build();
        if vec.is_empty() {
            return Ok(());
        }
        let Some(key) = self.table.config.sort_keys.first().cloned() else {
            let index: Vec<u32> = (0..vec.len()).collect();
            return self.write_object(&vec, &index, None);
        };
        // first and last are the first and last keys in sort order.
        let (index, first, last_key) = self.sort(&vec)?;
        if !self.input_sorted {
            let keys = KeyRange {
                first,
                last: last_key,
                order: key.order,
            };
            return self.write_object(&vec, &index, Some(keys));
        }
        self.flush_sorted(&vec, &index, &key.path, key.order, last)
    }

    /// Go's `flushSorted`: writes objects of about the object cap values
    /// from the values of `vec` in the order of `index`, which is the sort
    /// order, cutting only where the sort key changes so no key spans two
    /// objects.  Unless `last`, the values after the last cut stay
    /// buffered, as equal keys may still be coming.
    fn flush_sorted(
        &mut self,
        vec: &Any,
        index: &[u32],
        path: &[String],
        order: Which,
        last: bool,
    ) -> Result<()> {
        let keys = new_sort_key_expr(&self.rctx, path).eval(vec);
        let mut b = Builder::new();
        let mut key_at = |k: usize| key_encoding(&mut b, &keys, index[k]);
        let key = |k: usize| key_value(&keys, index[k]);
        let n = index.len();
        let object_cap = (self.table.config.object_cap as usize).min(n);
        let mut start = 0;
        while object_cap > 0 && n - start > object_cap {
            let mut k = start + object_cap;
            // As the values are sorted, if the last key equals the key at
            // the cut, so do the keys between and there's no cut.
            if key_at(k - 1) == key_at(n - 1) {
                break;
            }
            let mut prev = key_at(k - 1);
            loop {
                let next = key_at(k);
                if next != prev {
                    break;
                }
                prev = next;
                k += 1;
            }
            let range = KeyRange {
                first: key(start)?,
                last: key(k - 1)?,
                order,
            };
            self.write_object(vec, &index[start..k], Some(range))?;
            start = k;
        }
        if !last {
            self.builder.write(&pick(vec, &index[start..]));
            return Ok(());
        }
        let range = KeyRange {
            first: key(start)?,
            last: key(n - 1)?,
            order,
        };
        self.write_object(vec, &index[start..], Some(range))
    }

    /// Go's `sort`: the index of the values of `vec` in the table's sort
    /// order and the first and last values of the primary sort key in that
    /// order.
    fn sort(&self, vec: &Any) -> Result<(Vec<u32>, Value, Value)> {
        let sort_keys = &self.table.config.sort_keys;
        let key = &sort_keys[0];
        let primary = new_sort_key_expr(&self.rctx, &key.path).eval(vec);
        let mut index: Vec<u32> = (0..vec.len()).collect();
        // Stable sorts, as Go's slices.SortStableFunc.
        let native = sort_keys.len() == 1
            && single_type(&primary).is_some_and(|t| fast_sort_type(&t))
            && fast_sort(&primary, &mut index, key.order);
        if !native {
            let mut cmp = sort_comparator(&self.rctx, sort_keys);
            let keys = cmp.eval(vec);
            index.sort_by(|&a, &b| cmp.compare(&keys, a, &keys, b));
        }
        let first = key_value(&primary, index[0])?;
        let last = key_value(&primary, index[index.len() - 1])?;
        // Go's fastSort, which sorts by a key vector of one type (not a
        // dynamic), takes the key range from the values of the key's
        // vector under any named type.
        let (first, last) =
            if sort_keys.len() == 1 && flat_type(&primary).is_some_and(|t| fast_sort_type(&t)) {
                (unnamed(first), unnamed(last))
            } else {
                (first, last)
            };
        Ok((index, first, last))
    }

    /// Go's `writeObject`: writes the values of `vec` in the order of
    /// `index` as a new data object.
    fn write_object(&mut self, vec: &Any, index: &[u32], keys: Option<KeyRange>) -> Result<()> {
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
        let (out, size, typ) = write_super_frame(out, vec, index, self.table.config.frame_cap)?;
        // Nothing is visible until the object is closed, so a failure
        // above (or a cancellation) leaves no object.
        out.close()?;
        object.typ = typ;
        object.count = index.len() as u64;
        object.size = size as i64;
        self.stats.accumulate(ImportStats {
            objects_written: 1,
            record_bytes_written: size as i64,
            records_written: index.len() as i64,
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

/// The most frames picked and encoded at once.  Each holds a copy of
/// its values while it's encoded, so this bounds the memory of a write.
const MAX_FRAMES_IN_FLIGHT: usize = 4;

/// Writes the values of `vec` in the order of `index` to `out` as one
/// super frame of column frames of at most `frame_cap` values each (Go's
/// `ColumnWriter.WriteSuperFrame` of the vector `Pick(vec, index)`), and
/// returns `out`, the size of the frames (Go's object size, which doesn't
/// count the super footer), and the fused type of the values.
///
/// The frames are picked and encoded on up to MAX_FRAMES_IN_FLIGHT
/// threads, a frame per thread at a time, and written in order, so the
/// bytes are those of Go's writer.
fn write_super_frame(
    out: Box<dyn storage::Writer>,
    vec: &Any,
    index: &[u32],
    frame_cap: u64,
) -> Result<(Box<dyn storage::Writer>, u64, Option<Type>)> {
    let written = Rc::new(Cell::new(0));
    let counter = Counter {
        w: out,
        n: written.clone(),
    };
    let mut w = ColumnWriter::with_cap(counter, frame_cap);
    // Go writes all the values in one frame when the cap is 0.
    let cap = match frame_cap {
        0 => index.len().max(1),
        cap => cap as usize,
    };
    let frames: Vec<&[u32]> = index.chunks(cap).collect();
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(MAX_FRAMES_IN_FLIGHT)
        .min(frames.len());
    if workers <= 1 {
        for frame in &frames {
            w.write_encoded(encode_picked(vec, frame).map_err(sup_error)?)
                .map_err(sup_error)?;
        }
    } else {
        // Each worker takes the next frame, picks and encodes it, and
        // sends it here, where the frames are written in order.  A worker
        // holds one frame's values at a time, which bounds the memory.
        let next = AtomicUsize::new(0);
        std::thread::scope(|s| -> Result<()> {
            let (tx, rx) = mpsc::channel();
            for _ in 0..workers {
                let (tx, next, frames) = (tx.clone(), &next, &frames);
                s.spawn(move || {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(frame) = frames.get(i) else { break };
                        // The writer stopped (on an error): stop too.
                        if tx.send((i, encode_picked(vec, frame))).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(tx);
            let mut done = BTreeMap::new();
            for want in 0..frames.len() {
                let frame = loop {
                    if let Some(f) = done.remove(&want) {
                        break f;
                    }
                    // Every worker gone without sending this frame means
                    // one panicked; the scope then resumes the panic.
                    let Ok((i, f)) = rx.recv() else {
                        return Ok(());
                    };
                    done.insert(i, f);
                };
                w.write_encoded(frame.map_err(sup_error)?)
                    .map_err(sup_error)?;
            }
            Ok(())
        })?;
    }
    let size = written.get();
    let typ = w.fused_type();
    let counter = w.close().map_err(sup_error)?;
    Ok((counter.w, size, typ))
}

/// Encodes the values of `vec` at `index` as a column frame, as Go's
/// `ColumnWriter` encodes the vector it builds of them.
fn encode_picked(vec: &Any, index: &[u32]) -> superdb::Result<EncodedFrame> {
    let mut b = DynamicBuilder::new();
    b.write(&pick(vec, index));
    encode_frame(&b.build_dynamic())
}

/// Counts the bytes written through it.
struct Counter {
    w: Box<dyn storage::Writer>,
    n: Rc<Cell<u64>>,
}

impl Write for Counter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.w.write(buf)?;
        self.n.set(self.n.get() + n as u64);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

/// The primary sort key of the value at `slot` of `keys`, missing as null
/// (Go's `MissingAsNull`).
fn key_value(keys: &Any, slot: u32) -> Result<Value> {
    to_value(keys, slot).map(missing_as_null).map_err(sup_error)
}

/// The type and body of the primary sort key at `slot` of `keys`, missing
/// as null, which are equal when Go's `Value.Equal` finds the keys equal.
fn key_encoding(b: &mut Builder, keys: &Any, slot: u32) -> (Type, Vec<u8>) {
    let (typ, body) = value_at(b, keys, slot);
    if typ == Type::MISSING || typ == Type::NULL {
        return (Type::NULL, Vec::new());
    }
    (typ, body.to_vec())
}

/// A value without the named types it's under.
fn unnamed(mut v: Value) -> Value {
    while let Value::Named(_, inner) = &mut v {
        let inner = std::mem::replace(&mut **inner, Value::Null);
        v = inner;
    }
    v
}

/// The type of all the values of `vecs`, by `typ`, if they have one.
fn one_type(vecs: &[Any], typ: fn(&Any) -> Option<Type>) -> Option<Type> {
    let mut one = None;
    for v in vecs.iter().filter(|v| !v.is_empty()) {
        let t = typ(v)?;
        match &one {
            None => one = Some(t),
            Some(one) if *one == t => {}
            Some(_) => return None,
        }
    }
    one
}

/// Whether Go's `fastSort` sorts by keys of type `t`: under any named
/// type, an integer, float, string, bytes, UUID or IP type.
fn fast_sort_type(t: &Type) -> bool {
    let mut t = t;
    while let Type::Named(n) = t {
        t = n.inner();
    }
    use superdb::Primitive as P;
    matches!(
        t,
        Type::Primitive(
            P::Uint8
                | P::Uint16
                | P::Uint32
                | P::Uint64
                | P::Int8
                | P::Int16
                | P::Int32
                | P::Int64
                | P::Duration
                | P::Timestamp
                | P::Float16
                | P::Float32
                | P::Float64
                | P::String
                | P::Bytes
                | P::Uuid
                | P::Ip
        )
    )
}

/// The type of the values of `vec` if Go's `fastSortWithKey` would sort
/// it natively and drop its name: it unwraps only named vectors (and
/// refs, which Rust doesn't have).  Const, dict, view and dynamic key
/// vectors take Go's comparator path, which keeps a named key's name in
/// object min/max.
fn flat_type(vec: &Any) -> Option<Type> {
    match vec {
        Any::Named(n) => flat_type(&n.any).map(|_| vec.typ()),
        Any::NoRip(v) => flat_type(&v.any),
        Any::Const(_)
        | Any::Dict(_)
        | Any::View(_)
        | Any::Dynamic(_)
        | Any::Labeled(_)
        | Any::Control(_) => None,
        vec => Some(vec.typ()),
    }
}

/// The type of the values of `vec` if they have one.  (Go's expressions
/// return a vector of one type where Rust's may return a dynamic whose
/// vectors have one type.)
fn single_type(vec: &Any) -> Option<Type> {
    match vec {
        Any::Const(v) => single_type(&v.any),
        Any::Dict(v) => single_type(&v.any),
        Any::View(v) => single_type(&v.any),
        Any::NoRip(v) => single_type(&v.any),
        Any::Labeled(_) | Any::Control(_) => None,
        Any::Dynamic(d) => one_type(&d.values, single_type),
        vec => Some(vec.typ()),
    }
}

/// Sorts `index` stably by the key vector `keys` in `order`, natively for
/// keys of integers or strings, whose order is the comparator's, and
/// returns true, or returns false for keys of other types.
fn fast_sort(keys: &Any, index: &mut [u32], order: Which) -> bool {
    fn by<K: Ord>(keys: Vec<K>, index: &mut [u32], order: Which) {
        let key = |&slot: &u32| &keys[slot as usize];
        match order {
            Which::Asc => index.sort_by(|a, b| key(a).cmp(key(b))),
            Which::Desc => index.sort_by(|a, b| key(b).cmp(key(a))),
        }
    }
    if let Some(ints) = native_keys(keys, &int_keys) {
        by::<i64>(ints, index, order);
        return true;
    }
    if let Some(uints) = native_keys(keys, &uint_keys) {
        by::<u64>(uints, index, order);
        return true;
    }
    if let Some(strs) = native_keys(keys, &bytes_keys) {
        by::<&[u8]>(strs, index, order);
        return true;
    }
    false
}

/// The keys of each value of `vec` that `leaf` takes from the vector of
/// keys under any named type, const, dict, view or dynamic, if it takes
/// them.
fn native_keys<'a, K: Clone>(
    vec: &'a Any,
    leaf: &impl Fn(&'a Any) -> Option<Vec<K>>,
) -> Option<Vec<K>> {
    match vec {
        Any::Named(n) => native_keys(&n.any, leaf),
        Any::NoRip(v) => native_keys(&v.any, leaf),
        Any::Const(c) => {
            let k = native_keys(&c.any, leaf)?.into_iter().next()?;
            Some(vec![k; vec.len() as usize])
        }
        Any::Dict(d) => {
            let inner = native_keys(&d.any, leaf)?;
            Some(d.index.iter().map(|&i| inner[i as usize].clone()).collect())
        }
        Any::View(v) => {
            let inner = native_keys(&v.any, leaf)?;
            Some(v.index.iter().map(|&i| inner[i as usize].clone()).collect())
        }
        Any::Dynamic(d) => {
            let inner = d
                .values
                .iter()
                .map(|v| native_keys(v, leaf))
                .collect::<Option<Vec<_>>>()?;
            let forward = d.forward_tag_map();
            Some(
                d.tags
                    .iter()
                    .zip(forward)
                    .map(|(&tag, &slot)| inner[tag as usize][slot as usize].clone())
                    .collect(),
            )
        }
        vec => leaf(vec),
    }
}

fn int_keys(vec: &Any) -> Option<Vec<i64>> {
    match vec {
        Any::Int(v) => Some(v.values.clone()),
        _ => None,
    }
}

fn uint_keys(vec: &Any) -> Option<Vec<u64>> {
    match vec {
        Any::Uint(v) => Some(v.values.clone()),
        _ => None,
    }
}

fn bytes_keys(vec: &Any) -> Option<Vec<&[u8]>> {
    let table = match vec {
        Any::String(v) => v.table(),
        Any::Bytes(v) => v.table(),
        _ => return None,
    };
    Some((0..table.len()).map(|slot| table.bytes(slot)).collect())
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

/// Go's `Value.MissingAsNull`.
fn missing_as_null(v: Value) -> Value {
    match v {
        Value::Missing => Value::Null,
        v => v,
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
    let vec = superdb_vector::from_values(&rctx.sctx, &[a.clone(), b.clone()]).expect("values");
    let mut cmp = sort_comparator(rctx, sort_keys);
    let keys = cmp.eval(&vec);
    cmp.compare(&keys, 0, &keys, 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{Engine, MockEngine, Uri, get};

    #[test]
    fn frames_encoded_apart_are_go_frames() {
        // An object's frames, picked and encoded on several threads, are
        // byte for byte those Go's writer makes of the picked vector
        // (superdb_vector::bsup::ColumnWriter.write_super_frame), and the
        // size is that of the frames.
        let sctx = superdb::Context::new();
        let sup = [
            r#"{a:1,s:"x",u:1::(int64|string),o:some(2),e:"b"::enum(a,b)}"#,
            r#"{a:2,s:"x",u:"y"::(int64|string),o:none::int64,e:"a"::enum(a,b)}"#,
            r#"{a:3,s:"y",set:set[3,1,2,1],m:map{"b":1,"a":2},one:set[1]}"#,
            r#"{n:{r:[{x:1},{x:2}],f:1.5,b:0x01,ok:true},ip:10.0.0.1,net:10.1.0.0/16}"#,
            r#"{id:00000000-0000-0000-0000-000000000001,t:<int64>,d:5s,err:error("e")}"#,
            r#"{p:80::port,z:null,ts:2024-01-01T00:00:00Z,f32:1.5::float32}"#,
            r#"[1,2,3]"#,
            r#""str""#,
            r#"7"#,
            r#"null"#,
            r#"{a:4,s:"x",u:2::(int64|string),o:some(5),e:"b"::enum(a,b)}"#,
        ];
        let text = format!("type port=uint16\n{}", sup.join("\n"));
        let vals: Vec<Value> = superdb::sup::Reader::new(&sctx, text.as_bytes())
            .map(|v| v.unwrap())
            .collect();
        let vec = superdb_vector::from_values(&sctx, &vals).unwrap();
        let index: Vec<u32> = vec![10, 0, 7, 1, 8, 2, 4, 3, 5, 9, 6];
        for cap in [0, 1, 3, 4, 100] {
            let engine = MockEngine::new();
            let uri = Uri::parse("/o.bsup").unwrap();
            let (out, size, typ) =
                write_super_frame(engine.put(&uri).unwrap(), &vec, &index, cap).unwrap();
            out.close().unwrap();
            let got = get(&engine, &uri).unwrap();
            let mut w = ColumnWriter::with_cap(Vec::new(), cap);
            let go_size = w.write_super_frame(&pick(&vec, &index)).unwrap();
            let go_typ = w.fused_type();
            let want = w.close().unwrap();
            assert!(got == want, "frame cap {cap}");
            assert_eq!(size, go_size, "frame cap {cap}");
            assert_eq!(typ, go_typ, "frame cap {cap}");
        }
    }
}

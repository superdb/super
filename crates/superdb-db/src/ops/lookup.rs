//! Looking up a table's rows by primary key (Go's `runtime/op/lookup.go`)
//! and the `get` function.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::mem::discriminant;
use std::sync::{Arc, Mutex, Weak};

use superdb::Value;
use superdb::bsup::{
    Frame, FrameIter, OffsetsSeekable, ReadAt, Seekable, compare_floats, compare_nets,
};
use superdb_dag::{Nulls, Uuid, Which};
use superdb_runtime::bsupio::{Pushdown, Reader};
use superdb_runtime::context::Context;
use superdb_runtime::expr::sortcmp::{Comparator, SortExpr, SortKeys};
use superdb_runtime::expr::{BoxEval, Evaluator, SuperChecker, This};
use superdb_runtime::vio::{BoxPuller, Puller};
use superdb_vector::loader::{FrameLoader, unmarshal};
use superdb_vector::projection::Projection;
use superdb_vector::{
    Any, DynamicValueBuilder, Error as ErrorVec, from_values, to_value, to_values,
};

use crate::commits::{View, to_objects};
use crate::data::Object;
use crate::error::{Error, Result};
use crate::extent::ValueCompare;
use crate::table::Table;

use super::scanner::{StorageReadAt, object_reader};

/// A filter on the row of a ref looks up the rows of its refs until that
/// would cost more than scanning the table, and then uses a semi-join, which
/// scans it.  The unit of cost is reading a row in a lookup, which makes a
/// value of it.  That takes 1 to 2 microseconds, while the time of a scan
/// depends on the bytes it reads.  This is about how many bytes of stored data
/// it reads in that time, if it reads every column.
const SCAN_BYTES: u64 = 200;

/// About how many bytes of uncompressed data a scan reads in that time.  For data
/// that compresses well, this limits its speed.
const SCAN_UNCOMPRESSED_BYTES: u64 = 1250;

/// Finding a row that a lookup has read costs about half as much as reading
/// it, so this many refs cost as much as one row.
const REFS_PER_ROW: u64 = 2;

/// The frames that a lookup may read whatever the size of the table.
const MIN_FRAMES: u64 = 2;

/// Go's `Lookup`: the rows of a table at a commit by primary key, loaded
/// lazily and cached for the life of a query.  The commit's data objects
/// are listed on first use.  To look up keys that aren't cached, it finds
/// the objects whose key range may hold them, reads the zone maps of those
/// objects (once per object) to find the column frames whose key range may
/// hold them, and reads those frames (once per frame), caching every row
/// of each frame by its key.  A key is then resolved: it's either cached
/// or not in the table, so it's never looked up again.  When a key is in
/// more than one row, which row is returned is undefined; this returns the
/// row of the most recently written object.
///
/// The cache isn't bounded: a query that looks up keys from many frames
/// keeps all of their rows in memory until it ends.
pub(crate) struct Lookup {
    /// The query's context, held weakly since a putter in it (whose flush
    /// the context holds) holds the lookup.
    rctx: Weak<Context>,
    sctx: superdb::Context,
    table: Table,
    commit: Uuid,
    key_path: Vec<String>,
    cmp: ValueCompare,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    objects: Option<Vec<LookupObject>>,
    rows: HashMap<Vec<u8>, Row>,
    resolved: HashSet<Vec<u8>>,
    /// The number of frames read (for tests).
    frames_read: usize,
    /// The number of rows read.
    rows_read: u64,
    /// See [`Lookup::compression_ratio`].
    ratio: Option<f64>,
}

struct Row {
    val: Value,
    /// The index of the row's object in write order.
    age: usize,
}

struct LookupObject {
    object: Object,
    age: usize,
    /// The object's column frames, known once its zone maps are read.
    frames: Vec<LookupFrame>,
    stats_ok: bool,
    /// The object has frames without zone maps and is read in full.
    no_stats: bool,
    /// All of its rows have been read.
    read_all: bool,
    reader: Option<Arc<dyn ReadAt>>,
}

struct LookupFrame {
    offset: u64,
    min: Option<Value>,
    max: Option<Value>,
    read: bool,
}

/// Keys to look up.
struct Keys<'a> {
    /// The keys of each type whose values all have bounds in zone maps (see
    /// [`superdb::bsup::ZoneMaps`]), in order, so whether any is in the range
    /// of a frame is found without comparing them all.
    bounded: Vec<Vec<&'a Value>>,
    /// The keys that any frame may hold whatever its bounds: the others, and
    /// those that [`names_super`] is true of.
    unbounded: KeyFinder,
}

/// Keys that may be in an object.
struct ObjectKeys<'a> {
    /// The keys of each type that zone maps bound, in order.
    bounded: Vec<&'a [&'a Value]>,
    /// Whether there are others.
    unbounded: bool,
}

impl<'a> Keys<'a> {
    fn new(rctx: &Arc<Context>, keys: impl IntoIterator<Item = &'a Value>) -> Keys<'a> {
        let mut bounded: Vec<Vec<&Value>> = Vec::new();
        let mut unbounded = Vec::new();
        for key in keys {
            let val = bare(key);
            let is_bounded = compare_bounded(val, val).is_some();
            if !is_bounded || names_super(key) {
                unbounded.push(key);
            }
            if !is_bounded {
                continue;
            }
            let same = |vals: &&mut Vec<&Value>| discriminant(vals[0]) == discriminant(val);
            match bounded.iter_mut().find(same) {
                Some(vals) => vals.push(val),
                None => bounded.push(vec![val]),
            }
        }
        for vals in &mut bounded {
            vals.sort_unstable_by(|a, b| compare_bounded(a, b).expect("one type"));
        }
        Keys {
            bounded,
            unbounded: KeyFinder::new(rctx, &unbounded),
        }
    }
}

/// Compares values of one type as a [`ValueCompare`] does, if it's a type
/// whose values all have bounds in zone maps.
fn compare_bounded(a: &Value, b: &Value) -> Option<Ordering> {
    Some(match (a, b) {
        (Value::Uint8(a), Value::Uint8(b)) => a.cmp(b),
        (Value::Uint16(a), Value::Uint16(b)) => a.cmp(b),
        (Value::Uint32(a), Value::Uint32(b)) => a.cmp(b),
        (Value::Uint64(a), Value::Uint64(b)) => a.cmp(b),
        (Value::Int8(a), Value::Int8(b)) => a.cmp(b),
        (Value::Int16(a), Value::Int16(b)) => a.cmp(b),
        (Value::Int32(a), Value::Int32(b)) => a.cmp(b),
        (Value::Int64(a), Value::Int64(b))
        | (Value::Duration(a), Value::Duration(b))
        | (Value::Timestamp(a), Value::Timestamp(b)) => a.cmp(b),
        (Value::Float16(a), Value::Float16(b)) | (Value::Float32(a), Value::Float32(b)) => {
            compare_floats(f64::from(*a), f64::from(*b))
        }
        (Value::Float64(a), Value::Float64(b)) => compare_floats(*a, *b),
        (Value::Bytes(a), Value::Bytes(b)) => a.cmp(b),
        (Value::String(a), Value::String(b)) => a.cmp(b),
        (Value::Uuid(a), Value::Uuid(b)) => a.cmp(b),
        (Value::Ip(a), Value::Ip(b)) => a.cmp(b),
        (Value::Net(a, n), Value::Net(b, m)) => compare_nets((a, *n), (b, *m)),
        _ => return None,
    })
}

/// Finds whether any of a list of keys may be in an object by comparing them
/// with its least and greatest keys in the order that the writer sorts keys in.
struct KeyFinder {
    sctx: superdb::Context,
    cmp: Comparator,
    /// Sort keys and how many there are.
    keys: Vec<(SortKeys, u32)>,
}

impl KeyFinder {
    fn new(rctx: &Arc<Context>, keys: &[&Value]) -> KeyFinder {
        let sctx = &rctx.sctx;
        let this = SortExpr::new(Box::new(This), Which::Asc, Nulls::Last);
        let mut cmp = Comparator::new(rctx, vec![this]);
        // A key equals (see `key_id`) one of a named type with its value, but
        // the writer defuses a key with super values in it (e.g.,
        // {p:1::any}) only if it isn't of a named type, so the row of such a
        // key may be where either would be.  So may that of one that
        // `names_super` is true of.
        let mut supers = SuperChecker::default();
        let mut has_super = |k: &Value| bare(k).try_typ(sctx).is_ok_and(|t| supers.check(&t));
        let fused: Vec<&Value> = keys
            .iter()
            .filter(|k| names_super(k) || has_super(k))
            .copied()
            .collect();
        let mut out = Vec::new();
        let mut add = |vals: Vec<Value>, defuse: bool| {
            if let Some(vec) = from_values(sctx, &vals) {
                let sort_keys = match defuse {
                    true => cmp.eval(&vec),
                    false => cmp.eval_fused(&vec),
                };
                out.push((sort_keys, vec.len()));
            }
        };
        let bares: Vec<Value> = fused.iter().map(|k| bare(k).clone()).collect();
        add(keys.iter().copied().cloned().collect(), true);
        add(bares.clone(), true);
        add(bares, false);
        KeyFinder {
            sctx: sctx.clone(),
            cmp,
            keys: out,
        }
    }

    /// Whether any of the keys may be in `o`.  It stops at the first that may.
    fn any_in(&mut self, o: &Object) -> bool {
        if self.keys.is_empty() || says_nothing(o) {
            return !self.keys.is_empty();
        }
        let range = from_values(&self.sctx, &[o.min.clone(), o.max.clone()]).expect("two values");
        let range = self.cmp.eval(&range);
        let cmp = &self.cmp;
        self.keys.iter().any(|(keys, n)| {
            (0..*n).any(|i| {
                cmp.compare(&range, 0, keys, i).is_le() && cmp.compare(&range, 1, keys, i).is_ge()
            })
        })
    }
}

impl Lookup {
    /// Go's `NewLookup`: a lookup of `table` at `commit`, whose primary key
    /// is `key_path`.
    pub(crate) fn new(
        rctx: &Arc<Context>,
        table: Table,
        commit: Uuid,
        key_path: Vec<String>,
    ) -> Lookup {
        Lookup {
            rctx: Arc::downgrade(rctx),
            sctx: rctx.sctx.clone(),
            table,
            commit,
            key_path,
            cmp: ValueCompare::new(Which::Asc, Nulls::Last),
            state: Mutex::default(),
        }
    }

    /// The number of frames read (Go's `FramesRead`, for tests).
    #[cfg(test)]
    pub(crate) fn frames_read(&self) -> usize {
        self.state.lock().unwrap().frames_read
    }

    /// Whether each object may hold any of `keys`.
    #[cfg(test)]
    pub(crate) fn objects_for<'a>(&self, keys: impl IntoIterator<Item = &'a Value>) -> Vec<bool> {
        let mut keys = Keys::new(&self.rctx.upgrade().unwrap(), keys);
        let objects = self.list_objects().unwrap();
        let may_hold = |o: &LookupObject| self.object_keys(&o.object, &mut keys).is_some();
        objects.iter().map(may_hold).collect()
    }

    /// Go's `Get`: the row of each of `keys`, or `None` if a key isn't in
    /// the table.
    pub(crate) fn get(&self, keys: &[Value]) -> Result<Vec<Option<Value>>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let ids: Vec<Vec<u8>> = keys.iter().map(|k| self.key_id(k)).collect();
        let missing: Vec<&Value> = keys
            .iter()
            .zip(&ids)
            .filter(|(_, id)| !st.resolved.contains(*id))
            .map(|(k, _)| k)
            .collect();
        if !missing.is_empty() {
            self.load(&mut st, missing)?;
            for id in ids
                .iter()
                .filter(|id| !st.resolved.contains(*id))
                .cloned()
                .collect::<Vec<_>>()
            {
                st.resolved.insert(id);
            }
        }
        Ok(ids
            .iter()
            .map(|id| st.rows.get(id).map(|r| r.val.clone()))
            .collect())
    }

    /// Go's `Put`: caches `row` as the row of the key with ID `id` (e.g., a
    /// row the query put into the table) so it's seen by later gets.
    pub(crate) fn put(&self, id: Vec<u8>, row: Value) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let age = st.objects.as_ref().map_or(0, Vec::len) + (1 << 30);
        st.rows.insert(id.clone(), Row { val: row, age });
        st.resolved.insert(id);
    }

    /// Go's `keyID`: identifies a key by its value, so keys are equal if
    /// they have the same underlying type and value.
    pub(crate) fn key_id(&self, key: &Value) -> Vec<u8> {
        key_id(&self.sctx, key)
    }

    /// Go's `load`: reads the frames that may hold `keys` and aren't read
    /// yet.
    fn load(&self, st: &mut State, keys: Vec<&Value>) -> Result<()> {
        if st.objects.is_none() {
            st.objects = Some(self.list_objects()?);
        }
        let mut objects = st.objects.take().expect("objects");
        let r = self.load_objects(st, &mut objects, keys);
        st.objects = Some(objects);
        r
    }

    fn load_objects(
        &self,
        st: &mut State,
        objects: &mut [LookupObject],
        keys: Vec<&Value>,
    ) -> Result<()> {
        let rctx = self.context()?;
        let mut keys = Keys::new(&rctx, keys);
        for o in objects.iter_mut().filter(|o| !o.read_all) {
            let Some(keys) = self.object_keys(&o.object, &mut keys) else {
                continue;
            };
            self.read_stats(o)?;
            if o.no_stats {
                let puller = object_reader(&rctx, &self.table, &o.object, Pushdown::default())?;
                self.index(st, o.age, puller)?;
                o.read_all = true;
                continue;
            }
            let picked: Vec<usize> = self.unread_frames(o, &keys).collect();
            if picked.is_empty() {
                continue;
            }
            let offs = picked.iter().map(|k| o.frames[*k].offset).collect();
            let reader = o.reader.clone().expect("a reader");
            let frames = OffsetsSeekable::new(Seekable::new(reader), offs);
            let puller = Box::new(Reader::from_frames(
                &rctx,
                Box::new(frames),
                Pushdown::default(),
            ));
            self.index(st, o.age, puller)?;
            for k in &picked {
                o.frames[*k].read = true;
            }
            o.read_all = o.frames.iter().all(|f| f.read);
            st.frames_read += picked.len();
        }
        Ok(())
    }

    /// The frames of `o` that aren't read yet and may hold a key of `keys`.
    fn unread_frames<'a>(
        &'a self,
        o: &'a LookupObject,
        keys: &'a ObjectKeys,
    ) -> impl Iterator<Item = usize> + 'a {
        let holds = |f: &LookupFrame| match (&f.min, &f.max) {
            (Some(min), Some(max)) => {
                let bounded = &mut keys.bounded.iter();
                keys.unbounded || bounded.any(|k| !self.in_range(min, max, k).is_empty())
            }
            _ => true,
        };
        let unread = move |(_, f): &(usize, &LookupFrame)| !f.read && holds(f);
        o.frames.iter().enumerate().filter(unread).map(|(k, _)| k)
    }

    /// Whether looking up the rows of `refs` refs, the last of them to
    /// `keys`, costs less than scanning the table (see [`SCAN_BYTES`]).
    pub(crate) fn is_cheap(&self, keys: &[Value], refs: u64) -> Result<bool> {
        let rctx = self.context()?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let st = &mut *st;
        if st.objects.is_none() {
            st.objects = Some(self.list_objects()?);
        }
        let objects = st.objects.as_mut().expect("objects");
        let missing = keys
            .iter()
            .filter(|k| !st.resolved.contains(&self.key_id(k)));
        let mut missing = Keys::new(&rctx, missing);
        let stored: u64 = objects.iter().map(|o| o.object.stored()).sum();
        let least = (stored / SCAN_BYTES).max(MIN_FRAMES * self.table.config.frame_cap);
        let read = refs / REFS_PER_ROW + st.rows_read;
        let mut cost = |objects: &mut [LookupObject], limit| {
            self.lookup_cost(objects, &mut missing, read, limit)
        };
        if cost(objects, least)? <= least {
            return Ok(true);
        }
        // The size of the uncompressed data takes another read to find, so it's
        // found only when it matters.
        let ratio = match st.ratio {
            Some(ratio) => ratio,
            None => *st.ratio.insert(self.compression_ratio(objects)?),
        };
        let limit = (stored as f64 * ratio) as u64 / SCAN_UNCOMPRESSED_BYTES;
        Ok(limit > least && cost(objects, limit)? <= limit)
    }

    /// `cost` and the number of rows in the frames of `objects` that aren't
    /// read yet and may hold a key of `keys`, or, if it's more than `limit`, a
    /// number that's more than it.
    fn lookup_cost(
        &self,
        objects: &mut [LookupObject],
        keys: &mut Keys,
        mut cost: u64,
        limit: u64,
    ) -> Result<u64> {
        for o in objects.iter_mut().filter(|o| !o.read_all) {
            if cost > limit {
                break;
            }
            let Some(keys) = self.object_keys(&o.object, keys) else {
                continue;
            };
            let frame_rows = self.table.config.frame_cap.min(o.object.count);
            if !o.stats_ok && cost + frame_rows > limit {
                return Ok(cost + frame_rows);
            }
            self.read_stats(o)?;
            cost += match o.no_stats {
                true => o.object.count,
                false => frame_rows * self.unread_frames(o, &keys).count() as u64,
            };
        }
        Ok(cost)
    }

    /// How many times larger the table's data is uncompressed, going by one
    /// frame of the largest object whose zone maps were read, if any were, or
    /// else of the largest object.
    fn compression_ratio(&self, objects: &mut [LookupObject]) -> Result<f64> {
        let Some(o) = objects
            .iter_mut()
            .max_by_key(|o| (o.stats_ok, o.object.stored()))
        else {
            return Ok(1.0);
        };
        self.read_stats(o)?;
        let (Some(frame), Some(reader)) = (o.frames.get(o.frames.len() / 2), &o.reader) else {
            return Ok(1.0);
        };
        frame_compression_ratio(reader.clone(), frame.offset)
            .map_err(|e| Error::other(e.to_string()))
    }

    fn context(&self) -> Result<Arc<Context>> {
        self.rctx
            .upgrade()
            .ok_or_else(|| Error::from(superdb_runtime::context::canceled()))
    }

    /// Go's `listObjects`: the objects at the commit in write order.
    fn list_objects(&self) -> Result<Vec<LookupObject>> {
        if self.commit == Uuid::default() {
            // The table has no commits.
            return Ok(Vec::new());
        }
        let mut objects = to_objects(&self.table.snapshot(self.commit)?.select_all());
        // Object IDs order objects by when they were written.
        objects.sort_by_key(|o| o.id);
        Ok(objects
            .into_iter()
            .enumerate()
            .map(|(age, object)| LookupObject {
                object,
                age,
                frames: Vec::new(),
                stats_ok: false,
                no_stats: false,
                read_all: false,
                reader: None,
            })
            .collect())
    }

    /// The keys of `keys` that may be in `o`, or `None` if none may.
    fn object_keys<'a>(&self, o: &Object, keys: &'a mut Keys) -> Option<ObjectKeys<'a>> {
        let unbounded = keys.unbounded.any_in(o);
        let bounded: Vec<&[&Value]> = if says_nothing(o) {
            keys.bounded.iter().map(Vec::as_slice).collect()
        } else {
            let in_range = keys
                .bounded
                .iter()
                .map(|k| self.in_range(&o.min, &o.max, k));
            in_range.filter(|k| !k.is_empty()).collect()
        };
        (unbounded || !bounded.is_empty()).then_some(ObjectKeys { bounded, unbounded })
    }

    /// The keys of `keys`, which are of one type that zone maps bound and in
    /// order, in the range `[min, max]` of the keys of an object or frame.
    fn in_range<'a>(&self, min: &Value, max: &Value, keys: &'a [&'a Value]) -> &'a [&'a Value] {
        let compare = |bound: &Value, key: &Value| {
            let same_type = match names_super(bound) {
                true => None,
                false => compare_bounded(bare(bound), key),
            };
            same_type.unwrap_or_else(|| self.cmp.compare(bound, key))
        };
        let keys = &keys[keys.partition_point(|k| compare(min, k).is_gt())..];
        &keys[..keys.partition_point(|k| compare(max, k).is_ge())]
    }

    /// Go's `readStats`: reads the zone maps of `o`, once.
    fn read_stats(&self, o: &mut LookupObject) -> Result<()> {
        if o.stats_ok || o.no_stats {
            return Ok(());
        }
        let r = self.table.open_object(&o.object)?;
        let size = r.size()?;
        let reader: Arc<dyn ReadAt> = Arc::new(StorageReadAt::new(r, size));
        o.reader = Some(reader.clone());
        match read_frame_stats(&self.sctx, reader, &self.key_path)? {
            None => o.no_stats = true,
            Some(frames) => {
                o.stats_ok = true;
                o.frames = frames;
            }
        }
        Ok(())
    }

    /// Go's `index`: caches the rows `puller` reads from the object of age
    /// `age` by their keys.
    fn index(&self, st: &mut State, age: usize, mut puller: BoxPuller) -> Result<()> {
        while let Some(vec) = puller.pull(false)? {
            st.rows_read += u64::from(vec.len());
            for row in to_values(&vec).map_err(|e| Error::other(e.to_string()))? {
                let Some(key) = deref_path(&row, &self.key_path) else {
                    continue;
                };
                let id = self.key_id(key);
                if st.rows.get(&id).is_some_and(|old| old.age > age) {
                    continue;
                }
                st.rows.insert(id, Row { val: row, age });
            }
        }
        Ok(())
    }
}

/// Go's `bsupio.ReadFrameStats`: the bounds of the values at `path` of each
/// column frame of the BSUP object `r`, from the zone maps of its super
/// footers, without reading frame data, or `None` if it has frames
/// without zone maps (e.g., row frames), which must then be read in full.
fn read_frame_stats(
    sctx: &superdb::Context,
    r: Arc<dyn ReadAt>,
    path: &[String],
) -> Result<Option<Vec<LookupFrame>>> {
    let mut stats = Vec::new();
    let bsup_err = |e: superdb::Error| Error::other(e.to_string());
    let offs = Seekable::new(r)
        .filter_frames(|zone_maps, fused| {
            // Bounds that don't cover every value at the path (e.g., of
            // super(all)) aren't used: the frames are read.  A key may be
            // a container, which a container in the table may equal.
            let covered = !fused.is_empty()
                && superdb::bsup::bounds_cover(&sctx.lookup_fused_type(fused)?, path, true);
            let vec = FrameLoader::new(sctx, zone_maps)?.load(&Projection::all())?;
            let mut offs = Vec::new();
            for slot in 0..vec.len() {
                let rec = to_value(&vec, slot)?;
                let Some(Value::Uint64(off)) = rec.field("offset").map(unnamed) else {
                    return Err(superdb::Error::Message(
                        "BSUP zone map records have no uint64 offset".into(),
                    ));
                };
                offs.push(*off);
                let bound = |name: &str| {
                    if !covered {
                        return None;
                    }
                    rec.field(name)
                        .and_then(|v| deref_path(v, path))
                        .filter(|v| !matches!(unnamed(v), Value::Missing | Value::Error(_)))
                        .cloned()
                };
                stats.push(LookupFrame {
                    offset: 0,
                    min: bound("min"),
                    max: bound("max"),
                    read: false,
                });
            }
            Ok(offs)
        })
        .map_err(bsup_err)?;
    let Some(offs) = offs else {
        return Ok(None);
    };
    if offs.len() != stats.len() {
        return Err(Error::other("BSUP zone maps don't match frame offsets"));
    }
    for (s, off) in stats.iter_mut().zip(offs) {
        s.offset = off;
    }
    Ok(Some(stats))
}

/// The size of the vectors of the column frame at `offset` in `r` once they're
/// uncompressed, over the frame's size.  It reads only the frame's metadata.
fn frame_compression_ratio(r: Arc<dyn ReadAt>, offset: u64) -> superdb::Result<f64> {
    let mut frames = OffsetsSeekable::new(Seekable::new(r), vec![offset]);
    let Some(Frame::Column(frame)) = frames.next_frame()? else {
        return Ok(1.0);
    };
    let mut locators = frame.locators();
    unmarshal(frame.vector_type_defs(), &mut locators)?;
    Ok(locators.mem_length() as f64 / frame.size() as f64)
}

/// `v` with named types, refs, unions and super types removed.
fn bare(v: &Value) -> &Value {
    let mut v = v;
    while let Value::Named(_, x) | Value::Union(_, x) | Value::Ref(_, x) | Value::Super(_, x, _) = v
    {
        v = x;
    }
    v
}

/// Whether [`bare`] removes a super type from under a named type, as in 1::foo
/// where foo is any.  The writer doesn't defuse such a key, so it sorts it by
/// its super type and not by the value that `bare` returns.
fn names_super(v: &Value) -> bool {
    let (mut v, mut named) = (v, false);
    loop {
        v = match v {
            Value::Super(..) if named => return true,
            Value::Named(_, x) => {
                named = true;
                x
            }
            Value::Union(_, x) | Value::Ref(_, x) | Value::Super(_, x, _) => x,
            _ => return false,
        };
    }
}

/// Go's `keyID`: a key's underlying type (named types, unions and super
/// types removed) and body, so keys are equal if those are.
pub(crate) fn key_id(sctx: &superdb::Context, key: &Value) -> Vec<u8> {
    let v = bare(key);
    let mut b = Vec::new();
    let id = v.try_typ(sctx).map_or(u32::MAX, |t| t.type_id());
    let mut id = u64::from(id);
    while id >= 0x80 {
        b.push(id as u8 | 0x80);
        id >>= 7;
    }
    b.push(id as u8);
    let _ = v.encode_body(&mut b);
    b
}

/// Go's `DerefPath`: the value at `path` in `v`, if it has one.
pub(crate) fn deref_path<'a>(v: &'a Value, path: &[String]) -> Option<&'a Value> {
    let mut v = v;
    for name in path {
        v = match unnamed(v) {
            Value::Record(fields) => fields.iter().find(|(n, _)| n == name).map(|(_, v)| v)?,
            _ => return None,
        };
    }
    Some(v)
}

/// `v` with named types and refs removed.
pub(crate) fn unnamed(v: &Value) -> &Value {
    let mut v = v;
    while let Value::Named(_, x) | Value::Ref(_, x) = v {
        v = x;
    }
    v
}

/// Whether the range of `o`'s keys may not include them all, as when its least
/// or greatest is null (e.g., if they're all missing).
fn says_nothing(o: &Object) -> bool {
    is_null(&o.min) || is_null(&o.max)
}

fn is_null(v: &Value) -> bool {
    matches!(unnamed(v), Value::Null)
}

/// Go's `Value.IsError`.
pub(crate) fn is_error(v: &Value) -> bool {
    matches!(unnamed(v), Value::Error(_))
}

/// Go's `Get`: the row of a lookup's table whose primary key is the value
/// of its key expression, or none if there's no such row.
pub(crate) struct Get {
    rctx: Arc<Context>,
    lookup: Arc<Lookup>,
    key: BoxEval,
}

impl Get {
    pub(crate) fn new(rctx: &Arc<Context>, lookup: Arc<Lookup>, key: BoxEval) -> Get {
        Get {
            rctx: rctx.clone(),
            lookup,
            key,
        }
    }
}

impl Evaluator for Get {
    fn eval(&mut self, this: &Any) -> Any {
        let sctx = &self.rctx.sctx;
        let vec = self.key.eval(this);
        let n = vec.len();
        let vals = match to_values(&vec) {
            Ok(vals) => vals,
            Err(e) => return ErrorVec::new_string(sctx, &format!("get: {e}"), n).into(),
        };
        let keys: Vec<Value> = vals.iter().filter(|v| !is_error(v)).cloned().collect();
        let rows = match self.lookup.get(&keys) {
            Ok(rows) => rows,
            Err(e) => return ErrorVec::new_string(sctx, &format!("get: {e}"), n).into(),
        };
        let mut rows = rows.into_iter();
        let mut b = DynamicValueBuilder::new();
        for v in &vals {
            if is_error(v) {
                b.write_value(sctx, v);
                continue;
            }
            match rows.next().flatten() {
                Some(row) => b.write_value(sctx, &row),
                None => b.write_value(sctx, &Value::None),
            }
        }
        b.build(sctx)
    }
}

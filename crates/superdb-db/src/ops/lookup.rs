//! Looking up a table's rows by primary key (Go's `runtime/op/lookup.go`)
//! and the `get` function.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};

use superdb::Value;
use superdb::bsup::{OffsetsSeekable, ReadAt, Seekable};
use superdb_dag::{Nulls, Uuid, Which};
use superdb_runtime::bsupio::{Pushdown, Reader};
use superdb_runtime::context::Context;
use superdb_runtime::expr::{BoxEval, Evaluator};
use superdb_runtime::vio::{BoxPuller, Puller};
use superdb_vector::loader::FrameLoader;
use superdb_vector::projection::Projection;
use superdb_vector::{Any, DynamicValueBuilder, Error as ErrorVec, to_value, to_values};

use crate::commits::{View, to_objects};
use crate::data::Object;
use crate::error::{Error, Result};
use crate::extent::ValueCompare;
use crate::table::Table;

use super::scanner::{StorageReadAt, object_reader};

/// Go's `Lookup`: the rows of a table at a commit by primary key, loaded
/// lazily and cached for the life of a query.  The commit's data objects
/// are listed on first use.  To look up keys that aren't cached, it finds
/// the objects whose key range may hold them, reads the zone maps of those
/// objects (once per object) to find the column frames whose key range may
/// hold them, and reads those frames (once per frame), caching every row
/// of each frame by its key.  A key is then resolved: it's either cached
/// or not in the table, so it's never looked up again.  When a key is in
/// more than one row, the row of the most recently written object wins.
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
    read_all: bool,
    reader: Option<Arc<dyn ReadAt>>,
}

struct LookupFrame {
    offset: u64,
    min: Option<Value>,
    max: Option<Value>,
    read: bool,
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
            self.load(&mut st, &missing)?;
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
    fn load(&self, st: &mut State, keys: &[&Value]) -> Result<()> {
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
        keys: &[&Value],
    ) -> Result<()> {
        let rctx = self
            .rctx
            .upgrade()
            .ok_or_else(|| Error::from(superdb_runtime::context::canceled()))?;
        for o in objects.iter_mut() {
            if o.read_all || !self.may_hold(&o.object.min, &o.object.max, keys) {
                continue;
            }
            self.read_stats(o)?;
            if o.no_stats {
                let puller = object_reader(&rctx, &self.table, &o.object, Pushdown::default())?;
                self.index(st, o.age, puller)?;
                o.read_all = true;
                continue;
            }
            let mut offs = Vec::new();
            let mut picked = Vec::new();
            for (k, f) in o.frames.iter().enumerate() {
                if f.read {
                    continue;
                }
                let hold = match (&f.min, &f.max) {
                    (Some(min), Some(max)) => self.may_hold(min, max, keys),
                    _ => true,
                };
                if hold {
                    offs.push(f.offset);
                    picked.push(k);
                }
            }
            if offs.is_empty() {
                continue;
            }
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
            st.frames_read += picked.len();
        }
        Ok(())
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

    /// Go's `mayHold`: whether a key of `keys` may be in the range
    /// `[min, max]`.  A null min or max (e.g., of an object whose keys are
    /// all missing) says nothing, so it may hold any key.
    fn may_hold(&self, min: &Value, max: &Value, keys: &[&Value]) -> bool {
        if is_null(min) || is_null(max) {
            return true;
        }
        keys.iter().any(
            |key| match (self.compare_bound(min, key), self.compare_bound(max, key)) {
                (Some(lo), Some(hi)) => lo != Ordering::Greater && hi != Ordering::Less,
                _ => true,
            },
        )
    }

    /// Go's `compareBound`: compares `bound`, the least or greatest key of
    /// an object or frame, with `key`.  Records compare lexicographically in
    /// the order of key's fields, matching bound's fields by name, since a
    /// zone map's bounds of a record key are records of the bounds of each
    /// of its fields, whose order may differ from key's.  It returns `None`
    /// if bound lacks a field of key, so it bounds nothing.
    fn compare_bound(&self, bound: &Value, key: &Value) -> Option<Ordering> {
        let (Value::Record(key_fields), Value::Record(_)) = (unnamed(key), unnamed(bound)) else {
            return Some(self.cmp.compare(bound, key));
        };
        for (name, k) in key_fields {
            let b = unnamed(bound).field(name)?;
            match self.compare_bound(b, k)? {
                Ordering::Equal => {}
                c => return Some(c),
            }
        }
        Some(Ordering::Equal)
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

/// Go's `keyID`: a key's underlying type (named types, unions and super
/// types removed) and body, so keys are equal if those are.
pub(crate) fn key_id(sctx: &superdb::Context, key: &Value) -> Vec<u8> {
    let mut v = key;
    while let Value::Named(_, x) | Value::Union(_, x) | Value::Ref(_, x) | Value::Super(_, x, _) = v
    {
        v = x;
    }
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

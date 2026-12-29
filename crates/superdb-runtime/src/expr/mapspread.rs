//! Maps with string keys treated like records (Go's
//! `runtime/expr/mapspread.go`).
//!
//! The record-shaping expressions treat the keys of a map whose key type is
//! `string` (or a named string type) as field names: a record expression
//! spreads such a map's keys as fields, put sets keys, drop drops keys and
//! rename renames them.  This module has the helpers they share for taking
//! such maps apart and putting them back together.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};

use superdb::Field;
use superdb_vector::types::{Context, Type, TypeView, view};
use superdb_vector::{
    Any, Dynamic, Empty, Kind, Map, Named, Record, StringVec, Union, deunion, pick,
    push_view_or_const, string_value, under,
};

use super::listexpr::merge_into_one;

thread_local! {
    static SHARED_TYPES: Cell<u64> = const { Cell::new(0) };
}

/// How many times this thread has rebuilt a vector of maps whose type, that of
/// the values in all of them, may not be the type that each would get alone.
pub(crate) fn shared_map_types() -> u64 {
    SHARED_TYPES.get()
}

fn count_shared_type() {
    SHARED_TYPES.set(SHARED_TYPES.get() + 1);
}

/// Go's `stringKeyedMap`: `vec` as a map vector if it's a map with string
/// keys (under any named types, views and constants).
pub fn string_keyed_map(vec: &Any) -> Option<std::sync::Arc<Map>> {
    let u = under(vec);
    if u.kind() != Kind::Map {
        return None;
    }
    match push_view_or_const(u) {
        Any::Map(m) if is_string_key_map_type(&m.typ) => Some(m),
        _ => None,
    }
}

/// Reports whether `typ` is a map type (under any names) whose key type is
/// `string` (under any names).
pub fn is_string_key_map_type(typ: &Type) -> bool {
    matches!(view(typ.under()), TypeView::Map(k, _) if *k.under() == Type::STRING)
}

/// Go's `entries`: the values of a vector held as the values of each of its
/// types (i.e., the members of a union), so that values of different types
/// can be combined.  Slot `i` of the vector is slot `idxs[i]` of
/// `vecs[tags[i]]`, or slot `i` of `vecs[0]` if there are no tags.
pub struct Entries {
    /// The vectors, one per type.
    pub vecs: Vec<Any>,
    tags: Option<(Vec<u32>, Vec<u32>)>,
}

impl Entries {
    /// Go's `newEntries`.
    pub fn new(vec: &Any) -> Entries {
        // Look under a named type only for a union or dynamic, so the
        // values of other named types keep their types.
        let mut u = under(vec).clone();
        if let Any::View(v) = &u
            && let Any::Union(_) = &v.any
        {
            u = pick(&v.any, &v.index);
        }
        let vec = match &u {
            Any::Union(_) | Any::Dynamic(_) => deunion(&u),
            _ => vec.clone(),
        };
        if let Any::Dynamic(d) = &vec {
            return Entries {
                vecs: d.values.clone(),
                tags: Some((d.tags.clone(), d.forward_tag_map().to_vec())),
            };
        }
        Entries {
            vecs: vec![vec],
            tags: None,
        }
    }

    /// Go's `at`: the vector (tag) and slot in it of slot `slot`.
    pub fn at(&self, slot: u32) -> (u32, u32) {
        match &self.tags {
            None => (0, slot),
            Some((tags, idxs)) => (tags[slot as usize], idxs[slot as usize]),
        }
    }
}

/// Go's `valuesBuilder`: builds a vector from values picked from the
/// vectors of a set of [`Entries`].
#[derive(Default)]
pub struct ValuesBuilder {
    vecs: Vec<Any>,
    tags: Vec<u32>,
    idxs: Vec<Vec<u32>>,
}

impl ValuesBuilder {
    /// Go's `add`: adds the vectors of `e` and returns the base tag for
    /// them.
    pub fn add(&mut self, e: &Entries) -> u32 {
        let base = self.vecs.len() as u32;
        self.vecs.extend(e.vecs.iter().cloned());
        self.idxs.resize(self.vecs.len(), Vec::new());
        base
    }

    /// Go's `append`: appends slot `idx` of the vector with tag `tag`.
    pub fn append(&mut self, tag: u32, idx: u32) {
        self.tags.push(tag);
        self.idxs[tag as usize].push(idx);
    }

    /// Go's `build`: the values, which are a union if they have more than
    /// one type, or an empty vector of type `typ` if there are none.  They
    /// are the values of the maps whose offsets are `offsets`.
    pub fn build(self, sctx: &Context, typ: &Type, offsets: &[u32]) -> Any {
        let mut remap = vec![0u32; self.vecs.len()];
        let mut vecs = Vec::new();
        for (k, vec) in self.vecs.iter().enumerate() {
            if self.idxs[k].is_empty() {
                continue;
            }
            remap[k] = vecs.len() as u32;
            vecs.push(pick(vec, &self.idxs[k]));
        }
        if !self.is_type_of_each(&vecs, &remap, typ, offsets) {
            count_shared_type();
        }
        match vecs.len() {
            0 => return Empty::new(typ.clone()).into(),
            1 => return vecs.pop().expect("one vector"),
            _ => {}
        }
        let tags = self.tags.iter().map(|&t| remap[t as usize]).collect();
        merge_into_one(sctx, tags, vecs)
    }

    /// Whether each of the maps would get values of the same type if built
    /// alone: whether each has values of all the types, those of `vecs`, or
    /// none if that's `typ`.
    fn is_type_of_each(&self, vecs: &[Any], remap: &[u32], typ: &Type, offsets: &[u32]) -> bool {
        if offsets.len() <= 2 || vecs.is_empty() {
            return true;
        }
        let mut types: Vec<Type> = Vec::new();
        let kinds: Vec<usize> = vecs
            .iter()
            .map(|v| {
                let t = v.typ();
                types.iter().position(|u| *u == t).unwrap_or_else(|| {
                    types.push(t);
                    types.len() - 1
                })
            })
            .collect();
        // The last map with a value of each type.
        let mut last = vec![usize::MAX; types.len()];
        offsets.windows(2).enumerate().all(|(row, w)| {
            if w[0] == w[1] {
                return types == std::slice::from_ref(typ);
            }
            if types.len() == 1 {
                return true;
            }
            let mut found = 0;
            for &tag in &self.tags[w[0] as usize..w[1] as usize] {
                let kind = kinds[remap[tag as usize] as usize];
                if last[kind] != row {
                    last[kind] = row;
                    found += 1;
                }
            }
            found == types.len()
        })
    }
}

/// Go's `mapToRecords`: the values of `m` as records whose fields are the
/// map's keys (e.g., for spreading a map into a record), which is a
/// dynamic if the maps have different keys or values of different types.
/// A map with a duplicate key (which it shouldn't have) keeps only the
/// first.
pub fn map_to_records(sctx: &Context, m: &Map) -> Any {
    /// The rows whose maps have the same keys with values of the same
    /// types, in the same order.
    struct Group {
        names: Vec<String>,
        tags: Vec<u32>,
        idxs: Vec<Vec<u32>>,
        count: u32,
    }
    let n = m.len();
    let vals = Entries::new(&m.values);
    let mut groups: Vec<Group> = Vec::new();
    // A group's signature is its keys and their value tags.
    let mut sigs: HashMap<Vec<(String, u32)>, u32> = HashMap::new();
    let mut row_tags = Vec::with_capacity(n as usize);
    let keys = under(&m.keys);
    let mut seen = HashSet::new();
    for i in 0..n as usize {
        let mut sig: Vec<(String, u32)> = Vec::new();
        let mut idxs = Vec::new();
        seen.clear();
        for off in m.offsets[i]..m.offsets[i + 1] {
            let name = string_value(keys, off).into_owned();
            if !seen.insert(name.clone()) {
                continue;
            }
            let (tag, idx) = vals.at(off);
            sig.push((name, tag));
            idxs.push(idx);
        }
        let k = match sigs.get(&sig) {
            Some(&k) => k,
            None => {
                let k = groups.len() as u32;
                groups.push(Group {
                    names: sig.iter().map(|(name, _)| name.clone()).collect(),
                    tags: sig.iter().map(|&(_, tag)| tag).collect(),
                    idxs: vec![Vec::new(); sig.len()],
                    count: 0,
                });
                sigs.insert(sig, k);
                k
            }
        };
        let g = &mut groups[k as usize];
        for (j, idx) in idxs.into_iter().enumerate() {
            g.idxs[j].push(idx);
        }
        g.count += 1;
        row_tags.push(k);
    }
    let mut recs: Vec<Any> = groups
        .iter()
        .map(|g| {
            let mut fields = Vec::with_capacity(g.names.len());
            let mut field_vecs = Vec::with_capacity(g.names.len());
            for (j, name) in g.names.iter().enumerate() {
                let vec = pick(&vals.vecs[g.tags[j] as usize], &g.idxs[j]);
                fields.push(Field::new(name.clone(), vec.typ()));
                field_vecs.push(vec);
            }
            // The keys of a group are distinct, so this can't fail.
            let typ = sctx.must_lookup_type_record(fields);
            Record::new(typ, field_vecs, g.count).into()
        })
        .collect();
    if recs.len() == 1 {
        return recs.pop().expect("one record vector");
    }
    if recs.is_empty() {
        // Go returns a dynamic of no vectors for an empty map vector.
        return Empty::new(sctx.must_lookup_type_record(vec![])).into();
    }
    Dynamic::new(row_tags, recs).into()
}

/// Go's `putMap`: the maps of `m` with the keys in `names`, which are
/// distinct, set to the values in `vecs`, as the put operator does for the
/// fields of a record.  A key already in a map keeps its place; a new key
/// goes at the end.  A key whose value is a plain none is deleted.
pub fn put_map(sctx: &Context, m: &Map, names: &[String], vecs: &[Any]) -> Any {
    let n = m.len();
    let mut b = ValuesBuilder::default();
    let old = Entries::new(&m.values);
    let old_base = b.add(&old);
    let news: Vec<Entries> = vecs.iter().map(Entries::new).collect();
    let new_base: Vec<u32> = news.iter().map(|e| b.add(e)).collect();
    let mut keys = StringVec::new_empty(0);
    let mut offsets = Vec::with_capacity(n as usize + 1);
    offsets.push(0);
    let mut set = vec![false; names.len()];
    let index: HashMap<&str, usize> = names
        .iter()
        .enumerate()
        .map(|(k, name)| (name.as_str(), k))
        .collect();
    let key_vec = under(&m.keys);
    let put = |k: usize, slot: u32, keys: &mut StringVec, b: &mut ValuesBuilder| {
        let (tag, idx) = news[k].at(slot);
        if news[k].vecs[tag as usize].typ() == Type::NONE {
            return;
        }
        keys.append(&names[k]);
        b.append(new_base[k] + tag, idx);
    };
    for i in 0..n {
        set.fill(false);
        for off in m.offsets[i as usize]..m.offsets[i as usize + 1] {
            let name = string_value(key_vec, off);
            if let Some(&k) = index.get(name.as_ref()) {
                // Replace the value in place as for a record field.
                if !set[k] {
                    set[k] = true;
                    put(k, i, &mut keys, &mut b);
                }
                continue;
            }
            let (tag, idx) = old.at(off);
            keys.append(&name);
            b.append(old_base + tag, idx);
        }
        for (k, &done) in set.iter().enumerate() {
            if !done {
                put(k, i, &mut keys, &mut b);
            }
        }
        offsets.push(keys.len());
    }
    let values = b.build(sctx, &m.values.typ(), &offsets);
    new_map_like(sctx, m, offsets, keys, values)
}

/// Go's `newMapLike`: a map with the key type of `m` (`string` or a named
/// string type) and the given keys, values and offsets.
pub fn new_map_like(
    sctx: &Context,
    m: &Map,
    offsets: Vec<u32>,
    keys: StringVec,
    values: Any,
) -> Any {
    let TypeView::Map(key_type, _) = view(&m.typ) else {
        panic!("new_map_like: not a map type: {}", m.typ);
    };
    let key_type = key_type.clone();
    let mut key_vec: Any = keys.into();
    if key_type != Type::STRING {
        // A named string type or a ref type (whose vectors are named
        // vectors here).
        key_vec = Named::new(key_type.clone(), key_vec).into();
    }
    let typ = sctx.lookup_type_map(&key_type, &values.typ());
    Map::new(typ, offsets, key_vec, values).into()
}

/// Go's `mapKeys`: the keys of the entries of `m`.
pub fn map_keys(m: &Map) -> Vec<String> {
    let n = *m.offsets.last().unwrap_or(&0);
    let key_vec = under(&m.keys);
    (0..n)
        .map(|off| string_value(key_vec, off).into_owned())
        .collect()
}

/// Go's `rebuildMap`: a map with `m`'s key type whose entries have the keys
/// in `keys`, the values given by `tags` and `idxs` (entry `k` is slot
/// `idxs[k]` of `srcs[tags[k]]`), and the per-row offsets in `offsets`.
pub fn rebuild_map(
    sctx: &Context,
    m: &Map,
    offsets: Vec<u32>,
    keys: &[String],
    srcs: &[Any],
    tags: &[u32],
    idxs: &[u32],
) -> Any {
    let mut b = ValuesBuilder::default();
    let ents: Vec<Entries> = srcs.iter().map(Entries::new).collect();
    let bases: Vec<u32> = ents.iter().map(|e| b.add(e)).collect();
    for (k, &t) in tags.iter().enumerate() {
        let (tag, idx) = ents[t as usize].at(idxs[k]);
        b.append(bases[t as usize] + tag, idx);
    }
    let mut key_vec = StringVec::new_empty(0);
    for key in keys {
        key_vec.append(key);
    }
    let values = b.build(sctx, &m.values.typ(), &offsets);
    if offsets.len() > 2 && values.typ() != m.values.typ() {
        // Alone, a map that doesn't change isn't rebuilt.
        count_shared_type();
    }
    new_map_like(sctx, m, offsets, key_vec, values)
}

/// The union vector under `vec` (under any named types, and picked from
/// under a view or constant), if `vec` is a vector of a union type.
pub fn as_union(vec: &Any) -> Option<std::sync::Arc<Union>> {
    match under(vec) {
        Any::Union(u) => Some(u.clone()),
        Any::View(v) if matches!(under(&v.any), Any::Union(_)) => {
            match under(&pick(&v.any, &v.index)) {
                Any::Union(u) => Some(u.clone()),
                _ => None,
            }
        }
        Any::Const(c) if matches!(under(&c.any), Any::Union(_)) => {
            match under(&pick(&c.any, &vec![0; vec.len() as usize])) {
                Any::Union(u) => Some(u.clone()),
                _ => None,
            }
        }
        _ => None,
    }
}

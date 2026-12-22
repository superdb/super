//! The drop operator's evaluator (Go's `runtime/expr/dropper.go`).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use superdb::Field;
use superdb_vector::types::record_fields;
use superdb_vector::{APPLY_NONE, Any, Const, Dict, Map, Record, Union, pick, under};

use super::listexpr::merge_into_one;
use super::mapspread::{Entries, as_union, map_keys, rebuild_map, string_keyed_map};
use super::{Evaluator, SuperDefuse, apply_all};
use crate::context::Context;

/// The fields to drop, as a tree of names (Go's `fieldsMap`).  A name that
/// maps to `None` drops the whole field; one that maps to a tree drops the
/// fields in the tree from the field's value.
#[derive(Debug, Default)]
pub struct FieldsMap(BTreeMap<String, Option<FieldsMap>>);

impl FieldsMap {
    /// Go's `Add`: adds `path`.  Dropping a field covers dropping any field
    /// under it, so `a` wins over `a.b`, whichever is added first.
    pub fn add(&mut self, path: &[String]) {
        // Paths are as long as the parser allows.
        superdb_vector::stack::grow(|| self.add_here(path))
    }

    fn add_here(&mut self, path: &[String]) {
        match path {
            [] => {}
            [name] => {
                self.0.insert(name.clone(), None);
            }
            [name, rest @ ..] => match self.0.get_mut(name) {
                Some(None) => {}
                Some(Some(ff)) => ff.add(rest),
                None => {
                    let mut ff = FieldsMap::default();
                    ff.add(rest);
                    self.0.insert(name.clone(), Some(ff));
                }
            },
        }
    }

    fn get(&self, name: &str) -> Option<&Option<FieldsMap>> {
        self.0.get(name)
    }
}

impl Drop for FieldsMap {
    /// Drops a deep tree without recursing once per level.
    fn drop(&mut self) {
        let mut stack: Vec<FieldsMap> = Vec::new();
        let take = |m: &mut FieldsMap, stack: &mut Vec<FieldsMap>| {
            for (_, child) in std::mem::take(&mut m.0) {
                stack.extend(child);
            }
        };
        take(self, &mut stack);
        while let Some(mut m) = stack.pop() {
            take(&mut m, &mut stack);
        }
    }
}

/// The result of dropping fields from a vector (Go returns a vector, which
/// may be nil, and a bool).
enum Dropped {
    /// Nothing was dropped, because the vector isn't a record (or a map with
    /// string keys) or has none of the fields.
    Unchanged,
    /// All of the record's fields were dropped.
    All,
    /// Some fields were dropped or changed.
    Changed(Any),
}

/// Drops fields from records (Go's `Dropper`).  If it drops all the fields
/// of a top-level record, the record becomes an empty record.  If it drops
/// all the fields of a nested record, the nested record's field is dropped
/// too.  The keys of a map with string keys are dropped like fields, but a
/// map that loses all its keys stays an (empty) map.  Other values are
/// unchanged.
pub struct Dropper {
    rctx: Arc<Context>,
    defuse: SuperDefuse,
    fm: FieldsMap,
}

impl Dropper {
    /// Go's `NewDropper`.
    pub fn new(rctx: &Arc<Context>, fields: &[Vec<String>]) -> Dropper {
        let mut fm = FieldsMap::default();
        for f in fields {
            fm.add(f);
        }
        Dropper {
            rctx: rctx.clone(),
            defuse: SuperDefuse::new(rctx),
            fm,
        }
    }

    fn eval_one(&self, vec: &Any) -> Any {
        if let Some(m) = string_keyed_map(vec) {
            return match self.drop_map(&m, &self.fm) {
                Dropped::Changed(out) => out,
                _ => vec.clone(),
            };
        }
        if let Some(u) = as_union(vec) {
            // Go leaves a union unchanged, even one of records
            // (DIVERGENCES.md).
            return match self.drop_union(&u, &self.fm) {
                Dropped::Changed(out) => out,
                _ => vec.clone(),
            };
        }
        if vec.typ().under().kind() != superdb::Kind::Record {
            return vec.clone();
        }
        match self.drop(vec, &self.fm) {
            Dropped::Unchanged => vec.clone(),
            Dropped::All => {
                let typ = self.rctx.sctx.must_lookup_type_record(vec![]);
                Record::new(typ, vec![], vec.len()).into()
            }
            Dropped::Changed(out) => out,
        }
    }

    /// Go's `drop`: drops the fields in `fm` from `val`.
    fn drop(&self, val: &Any, fm: &FieldsMap) -> Dropped {
        // Records nest as deeply as values do.
        superdb_vector::stack::grow(|| self.drop_here(val, fm))
    }

    fn drop_here(&self, val: &Any, fm: &FieldsMap) -> Dropped {
        match under(val) {
            Any::Record(rec) => self.drop_record(rec, fm),
            Any::Map(_) => match string_keyed_map(val) {
                Some(m) => self.drop_map(&m, fm),
                None => Dropped::Unchanged,
            },
            // When all the fields of the record under a dict or view are
            // dropped, Go would build a dict or view of a nil vector.
            // Here they're dropped as for a record.
            Any::Dict(d) => match self.drop(&d.any, fm) {
                Dropped::Changed(out) => {
                    Dropped::Changed(Dict::new(out, d.index.clone(), d.counts.clone()).into())
                }
                other => other,
            },
            Any::View(v) => match self.drop(&v.any, fm) {
                Dropped::Changed(out) => Dropped::Changed(pick(&out, &v.index)),
                other => other,
            },
            Any::Const(c) => match self.drop(&c.any, fm) {
                Dropped::Changed(out) => Dropped::Changed(Const::new(out, under(val).len()).into()),
                other => other,
            },
            Any::Union(u) => self.drop_union(u, fm),
            _ => Dropped::Unchanged,
        }
    }

    /// Drops the fields in `fm` from the records (and maps) in union `u`,
    /// giving a union of the changed members and the others.  (Go leaves
    /// unions unchanged: see DIVERGENCES.md.)  A record member whose fields
    /// are all dropped becomes an empty record, since the field holding the
    /// union can't be dropped from some values and not others.
    fn drop_union(&self, u: &Union, fm: &FieldsMap) -> Dropped {
        let d = u.dynamic();
        let mut changed = false;
        let members = d
            .values
            .iter()
            .map(|member| match self.drop(member, fm) {
                Dropped::Unchanged => member.clone(),
                Dropped::All => {
                    changed = true;
                    let typ = self.rctx.sctx.must_lookup_type_record(vec![]);
                    Record::new(typ, vec![], member.len()).into()
                }
                Dropped::Changed(out) => {
                    changed = true;
                    out
                }
            })
            .collect();
        if !changed {
            return Dropped::Unchanged;
        }
        Dropped::Changed(merge_into_one(&self.rctx.sctx, d.tags.clone(), members))
    }

    fn drop_record(&self, rec: &Record, fm: &FieldsMap) -> Dropped {
        let mut vecs = Vec::new();
        let mut fields = Vec::new();
        let mut changed = false;
        for (i, f) in record_fields(&rec.typ).iter().enumerate() {
            let field_vec = &rec.fields[i];
            match fm.get(&f.name) {
                Some(None) => {
                    // Drop the field.
                    changed = true;
                    continue;
                }
                Some(Some(ff)) => match self.drop(field_vec, ff) {
                    Dropped::Unchanged => {}
                    // Drop the field since all its fields were dropped.
                    Dropped::All => {
                        changed = true;
                        continue;
                    }
                    Dropped::Changed(out) => {
                        changed = true;
                        fields.push(Field::new(f.name.clone(), out.typ()));
                        vecs.push(out);
                        continue;
                    }
                },
                None => {}
            }
            // Keep the field.
            fields.push(Field::new(f.name.clone(), field_vec.typ()));
            vecs.push(field_vec.clone());
        }
        if !changed {
            return Dropped::Unchanged;
        }
        if vecs.is_empty() {
            return Dropped::All;
        }
        // The fields are a subset of a record's, so they're distinct.
        let typ = self.rctx.sctx.must_lookup_type_record(fields);
        Dropped::Changed(Record::new(typ, vecs, rec.len()).into())
    }

    /// Go's `dropMap`: drops the keys in `fm` from the maps of `m`, and
    /// drops fields from (or keys from) the values of the keys with nested
    /// fields in `fm`.  Unlike a record, a map with no keys left stays an
    /// empty map, so this never gives [`Dropped::All`].
    fn drop_map(&self, m: &Map, fm: &FieldsMap) -> Dropped {
        let keys = map_keys(m);
        // For each key with nested fields to drop, the offsets of its
        // entries, in order of first appearance.
        let mut nested: Vec<(&str, &FieldsMap, Vec<u32>)> = Vec::new();
        let mut nested_index: HashMap<&str, usize> = HashMap::new();
        let mut changed = false;
        for (off, key) in keys.iter().enumerate() {
            match fm.get(key) {
                None => {}
                Some(None) => changed = true,
                Some(Some(ff)) => {
                    changed = true;
                    let k = *nested_index.entry(key).or_insert_with(|| {
                        nested.push((key, ff, Vec::new()));
                        nested.len() - 1
                    });
                    nested[k].2.push(off as u32);
                }
            }
        }
        if !changed {
            return Dropped::Unchanged;
        }
        // srcs[0] is m's values, and srcs[k] for k > 0 is the result of
        // dropping fields from the values of a key with nested fields.
        let mut srcs = vec![m.values.clone()];
        // Maps an entry's offset to its source and slot there, or to None
        // if the entry is dropped.
        let mut replaced: HashMap<u32, Option<(u32, u32)>> = HashMap::new();
        for (_, ff, offs) in &nested {
            // Drop from each type of the values (e.g., each record type of
            // a union) separately.
            let vals = Entries::new(&pick(&m.values, offs));
            let mut part_src: Vec<Option<u32>> = vec![Some(0); vals.vecs.len()];
            for (tag, part) in vals.vecs.iter().enumerate() {
                if part.is_empty() {
                    continue;
                }
                let out = match self.drop(part, ff) {
                    Dropped::Unchanged => part.clone(),
                    Dropped::All => {
                        part_src[tag] = None;
                        continue;
                    }
                    Dropped::Changed(out) => out,
                };
                part_src[tag] = Some(srcs.len() as u32);
                srcs.push(out);
            }
            for (k, &off) in offs.iter().enumerate() {
                let (tag, idx) = vals.at(k as u32);
                replaced.insert(off, part_src[tag as usize].map(|src| (src, idx)));
            }
        }
        let mut offsets = Vec::with_capacity(m.offsets.len());
        offsets.push(0);
        let mut out_keys = Vec::new();
        let mut tags = Vec::new();
        let mut idxs = Vec::new();
        for i in 0..m.len() as usize {
            for off in m.offsets[i]..m.offsets[i + 1] {
                let key = &keys[off as usize];
                if let Some(None) = fm.get(key) {
                    continue;
                }
                let (src, idx) = match replaced.get(&off) {
                    None => (0, off),
                    Some(Some(r)) => *r,
                    // All of the nested fields were dropped.
                    Some(None) => continue,
                };
                out_keys.push(key.clone());
                tags.push(src);
                idxs.push(idx);
            }
            offsets.push(out_keys.len() as u32);
        }
        Dropped::Changed(rebuild_map(
            &self.rctx.sctx,
            m,
            offsets,
            &out_keys,
            &srcs,
            &tags,
            &idxs,
        ))
    }
}

impl Evaluator for Dropper {
    fn eval(&mut self, this: &Any) -> Any {
        let vec = self.defuse.eval(this);
        apply_all(APPLY_NONE, |vecs| self.eval_one(&vecs[0]), vec![vec])
    }
}

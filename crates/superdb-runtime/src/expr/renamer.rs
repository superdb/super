//! The rename operator's evaluator (Go's `runtime/expr/renamer.go` and the
//! parts of `runtime/sam/expr/renamer.go` it relies on).
//!
//! A field can be renamed only within its own record: `id.orig_h` can
//! become `id.src` but not `src`.  Renames apply left to right, and each
//! sees the effect of those before it.  Renaming a field changes only the
//! type of a record, not its values, so a record vector is renamed by
//! changing its type.

// Types are hash keys here as in Go: a type's hash and equality depend
// only on its immutable identity, not on the caches inside it.
#![allow(clippy::mutable_key_type)]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use superdb::Field;
use superdb_vector::types::{Type, TypeView, record_fields, view};
use superdb_vector::{
    APPLY_NONE, Any, Dict, Dynamic, Empty, Error as ErrorVec, Kind, Map, Record, StringVec, Union,
    combine, pick, push_view_or_const, under,
};

use super::listexpr::merge_into_one;
use super::lval::{Lval, LvalPath, check_rename_field};
use super::mapspread::{Entries, as_union, map_keys, new_map_like, rebuild_map, string_keyed_map};
use super::{Evaluator, SuperDefuse, apply_all};
use crate::context::Context;

/// The source and destination paths of each rename, in order.
type Renames = (Vec<Vec<String>>, Vec<Vec<String>>);

/// The result of renaming a field or key in a vector: the renamed vector,
/// or `None` if nothing was renamed, or the slots of the values for which
/// renaming would duplicate a field or key.
type Renamed = Result<Option<Any>, Vec<u32>>;

/// Renames fields of records, and keys of maps with string keys (Go's
/// `Renamer`).  A value that isn't a record or a map is unchanged.
pub struct Renamer {
    rctx: Arc<Context>,
    defuse: SuperDefuse,
    srcs: Vec<Lval>,
    dsts: Vec<Lval>,
    /// The paths when every lval is static (has no `this[expr]`) and every
    /// rename is valid, which the semantic pass makes sure of.
    paths: Option<Renames>,
    /// The record type each record type and set of renames gives, or the
    /// error renaming gives (Go's `typeMap`).
    types: HashMap<(Type, Renames), Result<Type, String>>,
}

impl Renamer {
    /// Go's `NewRenamer`.  `srcs[k]` is renamed to `dsts[k]`.
    pub fn new(rctx: &Arc<Context>, srcs: Vec<Lval>, dsts: Vec<Lval>) -> Renamer {
        let mut paths: Option<Renames> = Some((Vec::new(), Vec::new()));
        for (src, dst) in srcs.iter().zip(&dsts) {
            match (src.path(), dst.path(), &mut paths) {
                (Some(src), Some(dst), Some((s, d))) if check_rename_field(&src, &dst).is_ok() => {
                    s.push(src);
                    d.push(dst);
                }
                _ => paths = None,
            }
        }
        Renamer {
            rctx: rctx.clone(),
            defuse: SuperDefuse::new(rctx),
            srcs,
            dsts,
            paths,
            types: HashMap::new(),
        }
    }

    fn eval_one(&mut self, vec: &Any) -> Any {
        if let Some(paths) = &self.paths {
            let paths = paths.clone();
            return self.rename_static(vec, &paths);
        }
        if vec.is_empty() {
            return vec.clone();
        }
        // A union is renamed as a whole, as a nested one is: values whose
        // paths don't apply (e.g., integers in a union with records) are
        // unchanged (see Lval::eval), and the others are renamed in every
        // member with the field, as a static rename does.
        if !matches!(under(vec).kind(), Kind::Record | Kind::Union | Kind::Map) {
            return vec.clone();
        }
        // Go evaluates an lval with an expression on a value with no
        // bytes, and crashes (DIVERGENCES.md).  Here each value gets its
        // own paths, and values with the same paths are renamed together.
        let srcs: Vec<_> = self
            .srcs
            .iter_mut()
            .map(|l| l.eval(&self.rctx, vec))
            .collect();
        let dsts: Vec<_> = self
            .dsts
            .iter_mut()
            .map(|l| l.eval(&self.rctx, vec))
            .collect();
        let mut groups: Vec<(Result<Renames, String>, Vec<u32>)> = Vec::new();
        let mut index: HashMap<Result<Renames, String>, usize> = HashMap::new();
        let mut tags = Vec::with_capacity(vec.len() as usize);
        for slot in 0..vec.len() as usize {
            let key = renames_at(&srcs, &dsts, slot);
            let k = *index.entry(key.clone()).or_insert_with(|| {
                groups.push((key, Vec::new()));
                groups.len() - 1
            });
            groups[k].1.push(slot as u32);
            tags.push(k as u32);
        }
        if groups.len() == 1 {
            let (renames, _) = groups.pop().expect("one group");
            return match renames {
                Err(msg) => ErrorVec::new_wrapped(&self.rctx.sctx, &msg, vec).into(),
                Ok(paths) => self.rename_static(vec, &paths),
            };
        }
        // A group's renames may give some of its rows errors (duplicate
        // fields), so its output may be a Dynamic, whose vectors become
        // the result's, since a Dynamic can't hold another.
        let mut outs: Vec<Any> = Vec::new();
        for (renames, slots) in groups {
            let part = pick(vec, &slots);
            let out = match renames {
                Err(msg) => ErrorVec::new_wrapped(&self.rctx.sctx, &msg, &part).into(),
                Ok(paths) => self.rename_static(&part, &paths),
            };
            let base = outs.len() as u32;
            match out {
                Any::Dynamic(d) => {
                    for (j, &slot) in slots.iter().enumerate() {
                        tags[slot as usize] = base + d.tags[j];
                    }
                    outs.extend(d.values.iter().cloned());
                }
                out => {
                    for &slot in &slots {
                        tags[slot as usize] = base;
                    }
                    outs.push(out);
                }
            }
        }
        Dynamic::new(tags, outs).into()
    }

    /// Renames by the paths of `renames` in `vec`, whose values have one
    /// type.  Go renames records by changing their types (see
    /// [`Renamer::rename_record`]), and it renames vector by vector (see
    /// [`Renamer::rename_with_paths`]) only when a path leads to a map
    /// with string keys.  The latter is also needed here when a path leads
    /// to a union or to a nested record of a named type, which Go leaves
    /// unchanged (DIVERGENCES.md).
    fn rename_static(&mut self, vec: &Any, renames: &Renames) -> Any {
        let typ = vec.typ();
        if renames.0.iter().any(|src| needs_vector_rename(&typ, src)) {
            return self.rename_with_paths(vec, renames);
        }
        let Any::Record(rec) = push_view_or_const(under(vec)) else {
            return vec.clone();
        };
        self.rename_record(vec, &rec, renames.clone())
    }

    /// Renames the fields of `rec`, the record vector under `vec`, by
    /// changing its type.
    fn rename_record(&mut self, vec: &Any, rec: &Record, paths: Renames) -> Any {
        let typ = vec.typ().under().clone();
        let key = (typ, paths);
        let result = match self.types.get(&key) {
            Some(result) => result.clone(),
            None => {
                let result = compute_type(&self.rctx.sctx, &key.0, &key.1.0, &key.1.1);
                self.types.insert(key.clone(), result.clone());
                result
            }
        };
        match result {
            // Go gives the record's type without its name when nothing is
            // renamed (DIVERGENCES.md).
            Ok(typ) if typ == key.0 => vec.clone(),
            Ok(typ) => change_type(rec, &typ).into(),
            Err(msg) => {
                ErrorVec::new_wrapped(&self.rctx.sctx, &format!("rename: {msg}"), vec).into()
            }
        }
    }

    /// Go's `renameWithMaps`: renames the fields or keys of `vec` by the
    /// paths of `renames`, one rename at a time.  A value for which a
    /// rename would duplicate a field or key is an error.
    fn rename_with_paths(&self, vec: &Any, renames: &Renames) -> Any {
        let (srcs, dsts) = renames;
        let mut out = vec.clone();
        for (k, src) in srcs.iter().enumerate() {
            let dst = &dsts[k][src.len() - 1];
            match self.rename_path(&out, src, dst) {
                Ok(Some(next)) => out = next,
                Ok(None) => {}
                Err(bad) => {
                    let msg = format!("rename: duplicate field: {dst:?}");
                    let errs: Any =
                        ErrorVec::new_wrapped(&self.rctx.sctx, &msg, &pick(vec, &bad)).into();
                    if bad.len() == vec.len() as usize {
                        return errs;
                    }
                    let good = complement(&bad, vec.len());
                    let rest = self.rename_with_paths(&pick(vec, &good), renames);
                    return combine(&rest, &bad, errs);
                }
            }
        }
        out
    }

    /// Go's `renamePath`: renames the field or key at `path` in `vec` to
    /// `dst`, giving `None` if nothing is renamed (unlike Go, which gives
    /// `vec`, or a copy of it of its record type without its name).  If
    /// renaming would duplicate a field or key, it gives the slots of the
    /// values in `vec` for which it would.
    fn rename_path(&self, vec: &Any, path: &[String], dst: &str) -> Renamed {
        superdb_vector::stack::grow(|| {
            // An empty vector (e.g., the member of a picked union with no
            // values there) is renamed as an empty record or union, so its
            // type is renamed as it is when it has values.
            let expanded;
            let vec = match expand_empty(&self.rctx.sctx, vec) {
                Some(e) => {
                    expanded = e;
                    &expanded
                }
                None => vec,
            };
            if let Some(m) = string_keyed_map(vec) {
                return self.rename_map(&m, path, dst);
            }
            if let Some(u) = as_union(vec) {
                return self.rename_union(&u, path, dst);
            }
            let Any::Record(rec) = push_view_or_const(under(vec)) else {
                return Ok(None);
            };
            let mut fields = record_fields(&rec.typ).to_vec();
            let Some(i) = fields.iter().position(|f| f.name == path[0]) else {
                return Ok(None);
            };
            let mut vecs = rec.fields.clone();
            if path.len() == 1 {
                if dst == path[0] {
                    return Ok(None);
                }
                fields[i] = Field::new(dst, fields[i].ty.clone());
            } else {
                let Some(inner) = self.rename_path(&vecs[i], &path[1..], dst)? else {
                    return Ok(None);
                };
                fields[i] = Field::new(fields[i].name.clone(), inner.typ());
                vecs[i] = inner;
            }
            match self.rctx.sctx.lookup_type_record(fields) {
                Ok(typ) => Ok(Some(Record::new(typ, vecs, rec.len()).into())),
                // The new field name duplicates another field in every
                // value.
                Err(_) => Err(complement(&[], vec.len())),
            }
        })
    }

    /// Renames the field or key at `path` in the members of union `u`,
    /// giving a union of the renamed members and the others.  (Go leaves
    /// unions unchanged: see DIVERGENCES.md.)  On a duplicate, it gives
    /// the slots of `u` for which renaming would duplicate a field.
    fn rename_union(&self, u: &Union, path: &[String], dst: &str) -> Renamed {
        let d = u.dynamic();
        let mut bad = Vec::new();
        let mut changed = false;
        let mut members = Vec::with_capacity(d.values.len());
        for (tag, member) in d.values.iter().enumerate() {
            match self.rename_path(member, path, dst) {
                Ok(Some(out)) => {
                    changed = true;
                    members.push(out);
                }
                Ok(None) => members.push(member.clone()),
                Err(slots) => {
                    let rev = &d.reverse_tag_map()[tag];
                    bad.extend(slots.iter().map(|&slot| rev[slot as usize]));
                    members.push(member.clone());
                }
            }
        }
        if !bad.is_empty() {
            bad.sort_unstable();
            return Err(bad);
        }
        if !changed {
            return Ok(None);
        }
        Ok(Some(merge_into_one(
            &self.rctx.sctx,
            d.tags.clone(),
            members,
        )))
    }

    /// Go's `renameMap`: renames key `path[0]` of the maps of `m` to `dst`
    /// or, for a longer path, renames the rest of the path in the values of
    /// that key.
    fn rename_map(&self, m: &Map, path: &[String], dst: &str) -> Renamed {
        let sctx = &self.rctx.sctx;
        let keys = map_keys(m);
        if path.len() == 1 {
            let mut bad = Vec::new();
            for i in 0..m.len() as usize {
                let entries = &keys[m.offsets[i] as usize..m.offsets[i + 1] as usize];
                let has_src = entries.iter().any(|k| *k == path[0]);
                let has_dst = entries.iter().any(|k| k == dst);
                if has_src && has_dst && dst != path[0] {
                    bad.push(i as u32);
                }
            }
            if !bad.is_empty() {
                return Err(bad);
            }
            if dst == path[0] || !keys.iter().any(|k| *k == path[0]) {
                return Ok(None);
            }
            let mut key_vec = StringVec::new_empty(0);
            for key in &keys {
                key_vec.append(if *key == path[0] { dst } else { key });
            }
            return Ok(Some(new_map_like(
                sctx,
                m,
                m.offsets.clone(),
                key_vec,
                m.values.clone(),
            )));
        }
        let offs: Vec<u32> = (0..keys.len() as u32)
            .filter(|&off| keys[off as usize] == path[0])
            .collect();
        if offs.is_empty() {
            return Ok(None);
        }
        // Rename in each type of the values (e.g., each record type of a
        // union) separately.
        let vals = Entries::new(&pick(&m.values, &offs));
        let mut srcs = vec![m.values.clone()];
        let mut part_src = vec![0u32; vals.vecs.len()];
        let mut bad_parts: Vec<Option<HashSet<u32>>> = vec![None; vals.vecs.len()];
        let mut changed = false;
        for (tag, part) in vals.vecs.iter().enumerate() {
            if part.is_empty() {
                continue;
            }
            match self.rename_path(part, &path[1..], dst) {
                Ok(Some(out)) => {
                    changed = true;
                    part_src[tag] = srcs.len() as u32;
                    srcs.push(out);
                }
                Ok(None) => {
                    part_src[tag] = srcs.len() as u32;
                    srcs.push(part.clone());
                }
                Err(bad) => bad_parts[tag] = Some(bad.into_iter().collect()),
            }
        }
        let mut rows: Vec<u32> = Vec::new();
        let mut tags = vec![0u32; keys.len()];
        let mut idxs: Vec<u32> = (0..keys.len() as u32).collect();
        for (k, &off) in offs.iter().enumerate() {
            let (tag, idx) = vals.at(k as u32);
            if let Some(bad) = &bad_parts[tag as usize] {
                if bad.contains(&idx) {
                    // Report the map holding the bad value.
                    let row = row_of(&m.offsets, off);
                    if rows.last() != Some(&row) {
                        rows.push(row);
                    }
                }
                continue;
            }
            tags[off as usize] = part_src[tag as usize];
            idxs[off as usize] = idx;
        }
        if !rows.is_empty() {
            return Err(rows);
        }
        if !changed {
            return Ok(None);
        }
        Ok(Some(rebuild_map(
            sctx,
            m,
            m.offsets.clone(),
            &keys,
            &srcs,
            &tags,
            &idxs,
        )))
    }
}

impl Evaluator for Renamer {
    fn eval(&mut self, this: &Any) -> Any {
        let vec = self.defuse.eval(this);
        apply_all(APPLY_NONE, |vecs| self.eval_one(&vecs[0]), vec![vec])
    }
}

/// The renames of the value at `slot`, from the paths of each lval at each
/// slot, or the error message that evaluating or checking them gives (Go's
/// `evalFields`, with its errors prefixed as `EvalToValAndError` does).  A
/// rename whose paths don't apply to the value (see [`Lval::eval`]) is
/// left out.
fn renames_at(
    srcs: &[Vec<LvalPath>],
    dsts: &[Vec<LvalPath>],
    slot: usize,
) -> Result<Renames, String> {
    let mut out: Renames = (Vec::new(), Vec::new());
    for (src, dst) in srcs.iter().zip(dsts) {
        let src = src[slot].clone().map_err(|e| format!("rename: {e}"))?;
        let dst = dst[slot].clone().map_err(|e| format!("rename: {e}"))?;
        let (Some(src), Some(dst)) = (src, dst) else {
            continue;
        };
        check_rename_field(&src, &dst).map_err(|e| format!("rename: {e}"))?;
        out.0.push(src);
        out.1.push(dst);
    }
    Ok(out)
}

/// Go's `computeType`: the record type `typ` with the fields at `srcs`
/// renamed to `dsts`, one after another.
fn compute_type(
    sctx: &superdb::Context,
    typ: &Type,
    srcs: &[Vec<String>],
    dsts: &[Vec<String>],
) -> Result<Type, String> {
    let mut typ = typ.clone();
    for (src, dst) in srcs.iter().zip(dsts) {
        typ = dst_type(sctx, &typ, src, dst)?;
    }
    Ok(typ)
}

/// Go's `dstType`: the record type `typ` with the field at `src` renamed
/// to the last name of `dst`.  A path that's absent leaves the type as it
/// is, as does a path through a field whose type isn't a plain record type
/// (e.g., a named record type or a union).
fn dst_type(
    sctx: &superdb::Context,
    typ: &Type,
    src: &[String],
    dst: &[String],
) -> Result<Type, String> {
    superdb_vector::stack::grow(|| {
        let mut fields = record_fields(typ).to_vec();
        let Some(i) = fields.iter().position(|f| f.name == src[0]) else {
            return Ok(typ.clone());
        };
        let inner = if src.len() > 1 {
            if !matches!(fields[i].ty, Type::Record(_)) {
                return Ok(typ.clone());
            }
            dst_type(sctx, &fields[i].ty, &src[1..], &dst[1..])?
        } else {
            fields[i].ty.clone()
        };
        fields[i] = Field::new(dst[0].clone(), inner);
        sctx.lookup_type_record(fields).map_err(|e| e.to_string())
    })
}

/// Reports whether renaming the field at `path` in a value of type `typ`
/// must be done vector by vector rather than by changing a record type:
/// when a map with string keys is on the path, as for Go's `mapOnPath`,
/// or a union is, or a record of a named type is nested on it (Go's
/// `dstType` stops at the last two and renames nothing).
fn needs_vector_rename(typ: &Type, path: &[String]) -> bool {
    superdb_vector::stack::grow(|| needs_vector_rename_here(typ, path))
}

fn needs_vector_rename_here(typ: &Type, path: &[String]) -> bool {
    match view(typ.under()) {
        TypeView::Map(k, _) => *k.under() == Type::STRING,
        TypeView::Union(_) => true,
        TypeView::Record(fields) if path.len() > 1 => {
            fields.iter().find(|f| f.name == path[0]).is_some_and(|f| {
                (f.ty.is_named() && matches!(view(f.ty.under()), TypeView::Record(_)))
                    || needs_vector_rename(&f.ty, &path[1..])
            })
        }
        _ => false,
    }
}

/// Go's `ChangeType` (`Record::change_type`, which recurses without
/// growing the stack): the records of `rec` with type `typ`, which has the
/// same fields but for the names of fields of records nested in plain
/// record types (as `dst_type` renames them).
fn change_type(rec: &Record, typ: &Type) -> Record {
    superdb_vector::stack::grow(|| {
        let mut fields = rec.fields.clone();
        for (i, f) in record_fields(typ).iter().enumerate() {
            if let TypeView::Record(_) = view(&f.ty) {
                fields[i] = change_vec_type(&rec.fields[i], &f.ty);
            }
        }
        Record::new(typ.clone(), fields, rec.len())
    })
}

/// [`change_type`] for a vector of records, which may be under a view, a
/// constant or a dict.  A dict keeps its index and gets its records with
/// type `typ`.  (Go's `ChangeType` panics on a dict.)
fn change_vec_type(vec: &Any, typ: &Type) -> Any {
    if let Any::Dict(d) = vec {
        let any = change_vec_type(&d.any, typ);
        return Dict::new(any, d.index.clone(), d.counts.clone()).into();
    }
    match push_view_or_const(vec) {
        Any::Record(rec) => change_type(&rec, typ).into(),
        // Values of a plain record type are in one of the above.
        other => panic!("rename: values of a record type in a {:?}", other.kind()),
    }
}

/// An empty vector of a record or union type that isn't a record or union
/// vector (e.g., an [`Empty`]), as an empty record or union vector, whose
/// fields or members are themselves empty.  Other vectors give `None`.
fn expand_empty(sctx: &superdb::Context, vec: &Any) -> Option<Any> {
    if !vec.is_empty() || matches!(under(vec), Any::Record(_) | Any::Union(_)) {
        return None;
    }
    let typ = vec.typ();
    match view(typ.under()) {
        TypeView::Record(fields) => {
            let vecs = fields
                .iter()
                .map(|f| Empty::new(f.ty.clone()).into())
                .collect();
            Some(Record::new(typ.under().clone(), vecs, 0).into())
        }
        TypeView::Union(types) => {
            let vecs = types.iter().map(|t| Empty::new(t.clone()).into()).collect();
            let d = Arc::new(Dynamic::new(Vec::new(), vecs));
            Some(Union::from_dynamic(sctx, d).into())
        }
        _ => None,
    }
}

/// Go's `complement`: the slots of a vector of length `n` that aren't in
/// `slots`, which are in order.
fn complement(slots: &[u32], n: u32) -> Vec<u32> {
    let mut out = Vec::with_capacity(n as usize - slots.len());
    let mut k = 0;
    for slot in 0..n {
        if k < slots.len() && slots[k] == slot {
            k += 1;
            continue;
        }
        out.push(slot);
    }
    out
}

/// Go's `rowOf`: the index of the map whose entries include `off`.
fn row_of(offsets: &[u32], off: u32) -> u32 {
    offsets[1..].partition_point(|&end| end <= off) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expr::merge::tests::{sups, vec_of};

    /// Renaming a field of a record nested in a dict changes the type of
    /// the dict's records and keeps its index.
    #[test]
    fn change_type_of_dict() {
        let sctx = superdb::Context::new();
        let distinct = vec_of(&sctx, &["{a:1}", "{a:2}"]);
        let dict: Any = Dict::new(distinct, vec![1, 0, 1], vec![1, 2]).into();
        let rec = Record::new(
            sctx.lookup_type_record(vec![Field::new("x", dict.typ())])
                .unwrap(),
            vec![dict],
            3,
        );
        let src = vec![vec!["x".to_string(), "a".to_string()]];
        let dst = vec![vec!["x".to_string(), "b".to_string()]];
        let typ = compute_type(&sctx, &rec.typ, &src, &dst).unwrap();
        let out = change_type(&rec, &typ);
        let Any::Dict(d) = &out.fields[0] else {
            panic!("not a dict: {:?}", out.fields[0].kind())
        };
        assert_eq!(d.index, [1, 0, 1]);
        assert_eq!(d.any.typ(), record_fields(&typ)[0].ty);
        assert_eq!(sups(&out.into()), ["{x:{b:2}}", "{x:{b:1}}", "{x:{b:2}}"]);
    }
}

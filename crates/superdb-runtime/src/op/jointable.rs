//! The build side of a hash join (Go's `runtime/op/jointable.go`).

use std::collections::HashMap;

use superdb_vector::types::Type;
use superdb_vector::{APPLY_RIP_UNIONS, Any, Dynamic, NoRip, NoneVec, apply, under};

use crate::context::Context;
use crate::error::{Error, Result};
use crate::expr::coerce::{comparison_type, is_unknown};
use crate::expr::hashkey::equality_key;
use crate::expr::{Evaluator, SuperChecker, cast};
use crate::vhash::{self, MISS};

/// The build side of a hash join.  Rows are grouped by the type of their
/// key, with one [`JoinTable`] per type (Go's `joinTables`).
pub(crate) struct JoinTables {
    /// Tables to probe, by key type, as indexes into `order`.  Rows with
    /// null keys (see [`equality_key`]) have a table in `order` but not here,
    /// since null keys never match, so outer joins emit them as unmatched.
    by_type: HashMap<Type, usize>,
    /// Caches [`JoinTables::matching`] by the type of the probe keys.
    matching: HashMap<Type, Vec<(usize, Type)>>,
    has_super: SuperChecker,
    /// Tables in creation order, so output is the same from run to run.
    pub order: Vec<JoinTable>,
}

/// The build rows whose keys have one type (Go's `joinTable`).  Each
/// distinct key is a group, identified by its vhash key ID, whose rows are
/// listed in pull order:
///
/// ```text
/// rows of {k:1} {k:2} {k:1} → keys 1 (ID 0), 2 (ID 1)
/// offsets = [0, 2, 3]
/// rows    = [0, 2, 1]       (group 0 is rows 0 and 2, group 1 is row 1)
/// ```
pub(crate) struct JoinTable {
    typ: Type,
    hash: vhash::Table,
    /// Tables of the keys cast to the types in which they compare with probe
    /// keys of other types, made when first probed.
    casts: HashMap<Type, CastTable>,
    /// The build rows with keys of this type.
    pub vec: Any,
    /// The rows of group `g` are `rows[offsets[g]..offsets[g+1]]`.
    offsets: Vec<u32>,
    rows: Vec<u32>,
    /// Whether each group matched, when the join emits the build side's
    /// unmatched rows.
    pub hits: Option<Vec<bool>>,

    // Used only while building.
    vecs: Vec<Any>,
    key_ids: Vec<u32>,
}

/// The keys of a [`JoinTable`] cast to another type.
struct CastTable {
    hash: vhash::Table,
    /// The groups of the join table whose keys cast to each key here.  There
    /// can be more than one since a cast can round (e.g., int64 to float64).
    groups: Vec<Vec<u32>>,
}

impl JoinTables {
    /// Builds the tables from `vecs`, keyed by `key` (Go's
    /// `newJoinTables`).
    pub fn new(vecs: &[Any], key: &mut dyn Evaluator) -> Result<JoinTables> {
        let mut ts = JoinTables {
            by_type: HashMap::new(),
            matching: HashMap::new(),
            has_super: SuperChecker::default(),
            order: Vec::new(),
        };
        let mut nulls: Option<usize> = None;
        let mut err: Option<Error> = None;
        for vec in vecs {
            let keys = key.eval(vec);
            // Rip the keys by type (and union member) and pick the rows
            // that go with each.  Apply's output is unused, so a None
            // stands in.
            apply(
                APPLY_RIP_UNIONS,
                &mut |vecs: &[Any]| {
                    let (keys, rows) = (&vecs[0], &vecs[1]);
                    let none = Some(NoneVec::new(keys.len()).into());
                    if err.is_some() {
                        return none;
                    }
                    let keys = &equality_key(keys);
                    let typ = keys.typ();
                    let k = if typ == Type::NULL {
                        *nulls.get_or_insert_with(|| ts.push(typ))
                    } else if let Some(&k) = ts.by_type.get(&typ) {
                        k
                    } else {
                        let k = ts.push(typ.clone());
                        ts.by_type.insert(typ, k);
                        k
                    };
                    let t = &mut ts.order[k];
                    match t.hash.find_or_insert(std::slice::from_ref(keys)) {
                        Ok((ids, _)) => {
                            t.key_ids.extend(ids);
                            t.vecs.push(rows.clone());
                        }
                        Err(e) => err = Some(e),
                    }
                    none
                },
                vec![keys, NoRip { any: vec.clone() }.into()],
            );
            if let Some(err) = err {
                return Err(err);
            }
        }
        for t in &mut ts.order {
            t.finish();
        }
        Ok(ts)
    }

    fn push(&mut self, typ: Type) -> usize {
        self.order.push(JoinTable {
            hash: vhash::Table::new(vec![typ.clone()]),
            typ,
            casts: HashMap::new(),
            vec: NoneVec::new(0).into(),
            offsets: Vec::new(),
            rows: Vec::new(),
            hits: None,
            vecs: Vec::new(),
            key_ids: Vec::new(),
        });
        self.order.len() - 1
    }

    /// Returns the tables whose keys may equal keys of type `typ`, as indexes
    /// into `order`, each with the type in which == compares the two.
    pub fn matching(&mut self, sctx: &superdb::Context, typ: &Type) -> Vec<(usize, Type)> {
        if let Some(m) = self.matching.get(typ) {
            return m.clone();
        }
        let has_super = &mut self.has_super;
        let mut m: Vec<(usize, Type)> = self
            .by_type
            .iter()
            .filter_map(|(t, &k)| {
                if t == typ {
                    return Some((k, typ.clone()));
                }
                // None has a comparison type with any type but equals only
                // none.
                if *t == Type::NONE || *typ == Type::NONE {
                    return None;
                }
                comparison_type(sctx, &mut |t| has_super.check(t), typ, t)
                    .filter(|c| !is_unknown(c))
                    .map(|c| (k, c))
            })
            .collect();
        m.sort_by_key(|&(k, _)| k);
        self.matching.insert(typ.clone(), m.clone());
        m
    }

    /// Tracks which groups of each table match (Go sets `hits` in
    /// `buildTable`).
    pub fn track_hits(&mut self) {
        for t in &mut self.order {
            t.hits = Some(vec![false; t.hash.len() as usize]);
        }
    }
}

impl JoinTable {
    /// Calls `f` with the slot of each of `keys` and each group whose key
    /// equals it when both are compared as type `typ`, which is from
    /// [`JoinTables::matching`].
    pub fn find(
        &mut self,
        rctx: &Context,
        keys: &Any,
        typ: &Type,
        mut f: impl FnMut(u32, u32),
    ) -> Result<()> {
        if self.typ == *typ && keys.typ() == *typ {
            for (i, id) in self
                .hash
                .find(std::slice::from_ref(keys))?
                .into_iter()
                .enumerate()
            {
                if id != MISS {
                    f(i as u32, id);
                }
            }
            return Ok(());
        }
        if !self.casts.contains_key(typ) {
            let mut t = CastTable {
                hash: vhash::Table::new(vec![typ.clone()]),
                groups: Vec::new(),
            };
            let build_keys = self.hash.keys(&rctx.sctx).remove(0);
            let ids = cast_ids(rctx, &build_keys, typ, |vec| {
                Ok(t.hash.find_or_insert(std::slice::from_ref(vec))?.0)
            })?;
            t.groups.resize(t.hash.len() as usize, Vec::new());
            for (group, id) in ids.into_iter().enumerate() {
                if id != MISS {
                    t.groups[id as usize].push(group as u32);
                }
            }
            self.casts.insert(typ.clone(), t);
        }
        let t = self.casts.get_mut(typ).expect("cast table");
        let ids = cast_ids(rctx, keys, typ, |vec| {
            t.hash.find(std::slice::from_ref(vec))
        })?;
        for (i, id) in ids.into_iter().enumerate() {
            if id != MISS {
                for &group in &t.groups[id as usize] {
                    f(i as u32, group);
                }
            }
        }
        Ok(())
    }

    /// Groups the rows by key ID, a counting sort that keeps each group's
    /// rows in pull order (Go's `finish`).
    fn finish(&mut self) {
        self.vec = concat_vecs(std::mem::take(&mut self.vecs));
        let n = self.hash.len() as usize;
        let mut offsets = vec![0u32; n + 1];
        for &id in &self.key_ids {
            offsets[id as usize + 1] += 1;
        }
        for id in 0..n {
            offsets[id + 1] += offsets[id];
        }
        let mut next = offsets[..n].to_vec();
        let mut rows = vec![0u32; self.key_ids.len()];
        for (row, &id) in self.key_ids.iter().enumerate() {
            rows[next[id as usize] as usize] = row as u32;
            next[id as usize] += 1;
        }
        self.offsets = offsets;
        self.rows = rows;
        self.key_ids = Vec::new();
    }

    /// The rows of group `id` (Go's `group`).
    pub fn group(&self, id: u32) -> &[u32] {
        let id = id as usize;
        &self.rows[self.offsets[id] as usize..self.offsets[id + 1] as usize]
    }

    /// Returns the rows of the groups that no probe row hit (Go's
    /// `unmatched`).
    pub fn unmatched(&self) -> Vec<u32> {
        let mut index = Vec::new();
        if let Some(hits) = &self.hits {
            for (id, &hit) in hits.iter().enumerate() {
                if !hit {
                    index.extend_from_slice(self.group(id as u32));
                }
            }
        }
        index
    }
}

/// Casts `keys` to `typ` as a comparison does and returns the ID that `ids`
/// gives each, or [`MISS`] for one that can't be cast, which equals no value
/// of that type.
fn cast_ids(
    rctx: &Context,
    keys: &Any,
    typ: &Type,
    mut ids: impl FnMut(&Any) -> Result<Vec<u32>>,
) -> Result<Vec<u32>> {
    let keys = under(keys);
    let vec = if keys.typ() == *typ {
        keys.clone()
    } else if matches!(typ, Type::Primitive(_)) {
        cast::to(rctx, keys, typ)
    } else {
        cast::cast(rctx, keys, typ)
    };
    let mut ids_of = |vec: &Any| {
        if vec.typ() == *typ {
            ids(vec)
        } else {
            Ok(vec![MISS; vec.len() as usize])
        }
    };
    let Any::Dynamic(d) = &vec else {
        return ids_of(&vec);
    };
    let mut parts = Vec::with_capacity(d.values.len());
    for vec in d.values.iter() {
        parts.push(ids_of(vec)?.into_iter());
    }
    Ok(d.tags
        .iter()
        .map(|&tag| parts[tag as usize].next().expect("a value per tag"))
        .collect())
}

/// Returns the concatenation of `vecs` as a Dynamic with one value per
/// vector (or per value of a Dynamic vector) without copying them (Go's
/// `concatVecs`).
pub(crate) fn concat_vecs(mut vecs: Vec<Any>) -> Any {
    if vecs.len() == 1 {
        return vecs.pop().unwrap();
    }
    let n: u32 = vecs.iter().map(Any::len).sum();
    let mut tags = Vec::with_capacity(n as usize);
    let mut values = Vec::new();
    for vec in vecs {
        let base = values.len() as u32;
        if let Any::Dynamic(d) = &vec {
            tags.extend(d.tags.iter().map(|&tag| base + tag));
            values.extend(d.values.iter().cloned());
            continue;
        }
        tags.extend(std::iter::repeat_n(base, vec.len() as usize));
        values.push(vec);
    }
    Dynamic::new(tags, values).into()
}

//! The build side of a hash join (Go's `runtime/op/jointable.go`).

use std::collections::HashMap;

use superdb_vector::types::Type;
use superdb_vector::{APPLY_RIP_UNIONS, Any, Dynamic, NoRip, NoneVec, apply};

use crate::error::{Error, Result};
use crate::expr::Evaluator;
use crate::vhash;

/// The build side of a hash join.  Rows are grouped by the type of their
/// key, with one [`JoinTable`] per type (Go's `joinTables`).
pub(crate) struct JoinTables {
    /// Tables to probe, by key type, as indexes into `order`.  Rows with
    /// null keys have a table in `order` but not here, since null keys
    /// never match, so outer joins emit them as unmatched.  Rows with
    /// missing keys are in no table.
    by_type: HashMap<Type, usize>,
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
    pub hash: vhash::Table,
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

impl JoinTables {
    /// Builds the tables from `vecs`, keyed by `key` (Go's
    /// `newJoinTables`).
    pub fn new(vecs: &[Any], key: &mut dyn Evaluator) -> Result<JoinTables> {
        let mut ts = JoinTables {
            by_type: HashMap::new(),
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
                    let typ = keys.typ();
                    let k = if typ == Type::MISSING {
                        return none;
                    } else if typ == Type::NULL {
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
            hash: vhash::Table::new(vec![typ]),
            vec: NoneVec::new(0).into(),
            offsets: Vec::new(),
            rows: Vec::new(),
            hits: None,
            vecs: Vec::new(),
            key_ids: Vec::new(),
        });
        self.order.len() - 1
    }

    /// Returns the table to probe with keys of type `typ`, if any.
    pub fn get_mut(&mut self, typ: &Type) -> Option<&mut JoinTable> {
        let k = *self.by_type.get(typ)?;
        Some(&mut self.order[k])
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

//! Building record vectors from leaf vectors.
//!
//! Go source: `vector/recordbuilder.go`.

use crate::types::{Context, DuplicateFieldError, Field, Type};
use crate::{Any, Record};

/// Builds records from the vectors of their leaf fields (Go's
/// `RecordBuilder`).
pub struct RecordBuilder {
    sctx: Context,
    base: Rec,
    /// The number of leading fields (e.g., an aggregate's group keys) that
    /// disappear from a record when their values are plain nones (e.g., from
    /// ok() or ?.), as in a record expression.
    pub none_drops: usize,
}

impl RecordBuilder {
    /// Go's `NewRecordBuilder`: a builder of records with the leaf fields at
    /// `fields` (Go's `field.List`).  Paths with a common prefix are nested
    /// in the same record, in the order in which the prefix first appears.
    pub fn new(
        sctx: &Context,
        fields: &[Vec<String>],
    ) -> Result<RecordBuilder, DuplicateFieldError> {
        let mut base = Rec::default();
        for (k, path) in fields.iter().enumerate() {
            add_path(&mut base, path, k)?;
        }
        Ok(RecordBuilder {
            sctx: sctx.clone(),
            base,
            none_drops: 0,
        })
    }

    /// Go's `New`: a record vector whose leaf fields are `vecs` in the order
    /// of the fields passed to [`RecordBuilder::new`].
    pub fn build(&self, vecs: &[Any]) -> Record {
        self.base.build(&self.sctx, vecs, self.none_drops)
    }
}

#[derive(Default)]
struct Rec {
    paths: Vec<String>,
    /// recs[k] is the record for paths[k], or None if it's a leaf, in which
    /// case leaves[k] is the index of its vector in the vectors passed to
    /// build.
    recs: Vec<Option<Rec>>,
    leaves: Vec<usize>,
}

impl Drop for Rec {
    /// Drops the nested records without recursing, since they may be
    /// nested as deeply as a path is long.
    fn drop(&mut self) {
        let mut recs: Vec<Rec> = self.recs.drain(..).flatten().collect();
        while let Some(mut rec) = recs.pop() {
            recs.extend(rec.recs.drain(..).flatten());
        }
    }
}

/// Go's `field.Path.String`.
fn path_string(path: &[String]) -> String {
    if path.is_empty() {
        return "this".to_string();
    }
    path.join(".")
}

fn add_path(mut r: &mut Rec, path: &[String], leaf: usize) -> Result<(), DuplicateFieldError> {
    for (k, name) in path.iter().enumerate() {
        let idx = r.paths.iter().position(|p| p == name);
        if k == path.len() - 1 {
            if idx.is_some() {
                return Err(DuplicateFieldError {
                    name: path_string(path),
                });
            }
            r.paths.push(name.clone());
            r.recs.push(None);
            r.leaves.push(leaf);
            return Ok(());
        }
        let idx = match idx {
            Some(idx) => idx,
            None => {
                r.paths.push(name.clone());
                r.recs.push(Some(Rec::default()));
                r.leaves.push(usize::MAX);
                r.paths.len() - 1
            }
        };
        match &mut r.recs[idx] {
            Some(rec) => r = rec,
            None => {
                return Err(DuplicateFieldError {
                    name: path_string(&path[..k + 1]),
                });
            }
        }
    }
    Ok(())
}

impl Rec {
    /// Returns a record whose leaf fields are taken from `leafs`.  A leaf
    /// field whose index is less than `none_drops` and whose value is a
    /// plain none disappears from the record.
    fn build(&self, sctx: &Context, leafs: &[Any], none_drops: usize) -> Record {
        let n = leafs[0].len();
        let mut fields = Vec::new();
        let mut out = Vec::new();
        for (i, name) in self.paths.iter().enumerate() {
            let vec: Any = match &self.recs[i] {
                // Paths may be as long as a field name (e.g., nest_dotted's
                // "a.b.(...)"), nesting records more deeply than the stack
                // holds.
                Some(rec) => crate::stack::grow(|| rec.build(sctx, leafs, none_drops)).into(),
                None => {
                    let leaf = self.leaves[i];
                    let vec = &leafs[leaf];
                    if leaf < none_drops && vec.typ() == Type::NONE {
                        continue;
                    }
                    vec.clone()
                }
            };
            fields.push(Field::new(name.clone(), vec.typ()));
            out.push(vec);
        }
        let typ = sctx.must_lookup_type_record(fields);
        Record::new(typ, out, n)
    }
}

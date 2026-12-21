//! Reading JSON into vectors of a type by fusing, then casting: each batch
//! is read by the fused reader into a plain fused vector (see
//! `VectorBuilder::set_plain`), which [`super::fusecast`] casts to `T`.
//! The values that don't fit `T` are read the slow way, as with a
//! [`super::TypedBuilder`].
//!
//! The objects at the paths where `T` has a map are read as maps (the
//! fused reader's map paths), and all others as records, whatever their
//! keys.  So a `T` with both a map and a record at a path (in different
//! members of a union, e.g., `{a:int64}|map{string:string}`) is rejected:
//! the fused reader reads the objects at a path one way or the other, and
//! casting the fused records there to maps (or maps to records) isn't
//! done.

use std::collections::HashSet;
use std::sync::Arc;

use superdb::Type;
use superdb_sio::Error;
use superdb_sio::jsonio::{Batch, MapPaths, PathElem, VectorBuilder};
use superdb_vector::{Any, combine};

use super::fusecast::FuseCast;
use super::plan::{Plan, PlanId, Plans};
use super::{BuildBatch, Stats, check, slow_path};
use crate::context::Context;

/// Builds batches of JSON values into vectors of a type by fusing and
/// casting.  Like a [`super::TypedBuilder`], it keeps what it learns from
/// batch to batch, so each parallel reader has its own.
pub struct FuseCastBuilder {
    rctx: Arc<Context>,
    typ: Type,
    plans: Plans,
    fc: FuseCast,
    /// The plain fused reader, and the paths of its maps.
    reader: VectorBuilder,
    maps: MapPaths,
    /// The builder of the values read the slow way.
    slow: VectorBuilder,
    stats: Stats,
}

impl FuseCastBuilder {
    /// A builder of vectors of `typ`, a type in `rctx`'s type context, or
    /// the error that says why the type isn't one the reader reads (as
    /// for [`super::TypedBuilder::new`]).
    pub fn new(rctx: &Arc<Context>, typ: &Type) -> Result<FuseCastBuilder, Error> {
        let typ = rctx.sctx.any_to_super(typ);
        let plans = Plans::new(&typ);
        check::check(rctx, &plans).map_err(|r| Error::new(r.msg))?;
        let mut paths = Paths::default();
        paths.walk(&plans, 0, &mut Vec::new(), &mut Vec::new());
        if paths.maps.iter().any(|p| paths.records.contains(p)) {
            return Err(Error::new(format!(
                "type {} has a map and a record at the same path, which the fuse-and-cast \
                 reader doesn't read",
                superdb::sup::format_type(&typ)
            )));
        }
        let mut reader = VectorBuilder::new(&rctx.sctx);
        reader.set_plain(true);
        reader.set_detect_maps(false);
        Ok(FuseCastBuilder {
            rctx: rctx.clone(),
            typ,
            plans,
            fc: FuseCast::default(),
            reader,
            maps: paths.paths,
            slow: VectorBuilder::new(&rctx.sctx),
            stats: Stats::default(),
        })
    }

    pub fn stats(&self) -> Stats {
        Stats {
            ambiguous: self.fc.ambiguous,
            ..self.stats
        }
    }

    /// Builds the values of `batch` as [`super::TypedBuilder::build`]
    /// does.
    pub fn build(&mut self, batch: &Batch) -> (Option<Any>, Option<Error>) {
        self.stats.passes += 1;
        let (vec, err) = self.reader.build(batch, Some(&mut self.maps));
        let Some(vec) = vec else {
            return (None, err);
        };
        let n = vec.len();
        let (typed, slow) = self.fc.cast(&self.rctx, &self.plans, &vec);
        self.stats.slow += slow.len() as u64;
        self.stats.typed += u64::from(n) - slow.len() as u64;
        let Some(typed) = typed else {
            let all: Vec<u32> = (0..n).collect();
            let vec = slow_path(&self.rctx, &mut self.slow, &batch.table, &all, &self.typ);
            return (Some(vec), err);
        };
        if slow.is_empty() {
            return (Some(typed), err);
        }
        let vec = slow_path(&self.rctx, &mut self.slow, &batch.table, &slow, &self.typ);
        (Some(combine(&typed, &slow, vec)), err)
    }
}

impl BuildBatch for FuseCastBuilder {
    fn build(&mut self, batch: &Batch) -> (Option<Any>, Option<Error>) {
        FuseCastBuilder::build(self, batch)
    }

    fn stats(&self) -> Stats {
        FuseCastBuilder::stats(self)
    }
}

/// The paths of `T`'s maps and records.
#[derive(Default)]
struct Paths {
    paths: MapPaths,
    /// The paths of the maps and the records, as keys.
    maps: HashSet<Vec<u8>>,
    records: HashSet<Vec<u8>>,
}

impl Paths {
    /// Adds the paths of the maps and records of position `p`, at `path`.
    /// A recursive type's are found down to its first recursion (`stack`
    /// has the positions on the way): below, its objects are records, and
    /// a value with a map there is read the slow way.
    fn walk(
        &mut self,
        plans: &Plans,
        p: PlanId,
        path: &mut Vec<PathElem>,
        stack: &mut Vec<PlanId>,
    ) {
        if stack.contains(&p) {
            return;
        }
        stack.push(p);
        match plans.get(p) {
            Plan::Leaf { .. } => {}
            Plan::Named { inner, .. } | Plan::Option { inner, .. } => {
                self.walk(plans, *inner, path, stack);
            }
            Plan::Union { members, .. } => {
                for &m in members {
                    self.walk(plans, m, path, stack);
                }
            }
            Plan::Record { fields, names, .. } => {
                self.records.insert(key(path));
                for (&f, name) in fields.iter().zip(names) {
                    path.push(PathElem::Key(name.to_vec()));
                    self.walk(plans, f, path, stack);
                    path.pop();
                }
            }
            Plan::Array { elem, .. } => {
                path.push(PathElem::Elem);
                self.walk(plans, *elem, path, stack);
                path.pop();
            }
            Plan::Map { val, .. } => {
                self.paths.add(path);
                self.maps.insert(key(path));
                path.push(PathElem::Val);
                self.walk(plans, *val, path, stack);
                path.pop();
            }
        }
        stack.pop();
    }
}

/// `path` as a key: the elements, a key as its length and bytes.
fn key(path: &[PathElem]) -> Vec<u8> {
    let mut k = Vec::new();
    for e in path {
        match e {
            PathElem::Key(name) => {
                k.push(b'k');
                k.extend_from_slice(&(name.len() as u32).to_le_bytes());
                k.extend_from_slice(name);
            }
            PathElem::Elem => k.push(b'e'),
            PathElem::Val => k.push(b'v'),
        }
    }
    k
}

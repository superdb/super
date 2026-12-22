//! A branch of a table and the commits made to it (Go's `db.Branch` in
//! `db/branch.go`).
//!
//! Every write to a branch is a commit: a commit object with the
//! branch's tip as its parent, written to the table's commits, and then
//! the branch moved to it.  [`Branch`]'s commit loop retries when another
//! writer moves the branch in between, as Go's does.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::Arc;

use superdb::Value;
use superdb_compiler::parser::AST;
use superdb_dag::Uuid;
use superdb_runtime::context::Context;
use superdb_runtime::vio::{self, Puller};

use crate::branches;
use crate::cast::CastPuller;
use crate::commits::{self, DataObject, Object, Patch, Snapshot, View, Writeable, diff};
use crate::compiler::{ChildContext, Compiler};
use crate::data;
use crate::dbid::Committish;
use crate::error::{Error, ErrorKind, Result};
use crate::table::Table;
use crate::writer::Writer;

/// How many times a commit that loses the branch to another writer is
/// tried: Go's `maxCommitRetries` is 10, and under contention Go fails
/// loads that would land on a later try.  100 is a stopgap against that
/// starvation (port/DIVERGENCES.md); a writer that keeps losing still
/// fails, with "exceeded max update attempts (100)".
const MAX_COMMIT_RETRIES: usize = 100;

/// Go's `maxMessageObjects`: the most objects a commit message lists.
const MAX_MESSAGE_OBJECTS: usize = 10;

/// A branch opened on its table (Go's `Branch`).
#[derive(Clone)]
pub struct Branch {
    /// The branch's config as of when it was opened.
    pub config: branches::Config,
    table: Table,
}

/// Go's `plural.Slice`.
fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

impl Branch {
    /// Go's `OpenBranch`.
    pub fn open(config: branches::Config, table: Table) -> Branch {
        Branch { config, table }
    }

    /// The branch's table.
    pub fn table(&self) -> &Table {
        &self.table
    }

    /// The branch's name.
    pub fn name(&self) -> &str {
        &self.config.name
    }

    /// The branch's commit when it was opened: the nil UUID for a new
    /// table's main branch until something is committed to it.
    pub fn commit(&self) -> Uuid {
        self.config.commit
    }

    /// Go's `Load`: writes the values `r` pulls (with types in
    /// `rctx.sctx`) as data objects and commits them.  `meta` is a SUP
    /// value for the commit's metadata, or empty.
    pub fn load(
        &self,
        rctx: &Arc<Context>,
        r: &mut dyn Puller,
        author: &str,
        message: &str,
        meta: &str,
    ) -> Result<Uuid> {
        self.load_with_pre_commit(rctx, r, author, message, meta, None)
    }

    /// Go's `LoadWithPreCommit`: [`Branch::load`], calling `pre_commit`,
    /// if given, after the data objects are written and before they're
    /// committed.  If it fails, nothing is committed.
    pub fn load_with_pre_commit(
        &self,
        rctx: &Arc<Context>,
        r: &mut dyn Puller,
        author: &str,
        message: &str,
        meta: &str,
        pre_commit: Option<&mut dyn FnMut() -> Result<()>>,
    ) -> Result<Uuid> {
        let mut w = Writer::new(rctx, &self.table);
        let r = self.write_load(rctx, r, &mut w);
        let objects = w.into_objects();
        // Go leaves the objects of a failed load in storage, where nothing
        // refers to them (port/DIVERGENCES.md); here they're removed.
        let r =
            r.and_then(|()| self.commit_load(rctx, &objects, author, message, meta, pre_commit));
        if r.as_ref().is_err_and(not_uncertain) {
            self.table.remove_uncommitted(&objects);
        }
        r
    }

    /// Writes the values `r` pulls with `w`, cast to the table's type if
    /// it has one.
    fn write_load(&self, rctx: &Arc<Context>, r: &mut dyn Puller, w: &mut Writer) -> Result<()> {
        match self.table.type_constraint(&rctx.sctx)? {
            // Nothing is committed unless every value can be cast to the
            // table's type.
            Some(typ) => {
                let mut cast = CastPuller::new(rctx, r, typ, self.table.config.sql);
                vio::copy(w, &mut cast)?;
            }
            None => vio::copy(w, r)?,
        }
        w.close()
    }

    /// Commits the data objects of a load.
    fn commit_load(
        &self,
        rctx: &Arc<Context>,
        objects: &[data::Object],
        author: &str,
        message: &str,
        meta: &str,
        pre_commit: Option<&mut dyn FnMut() -> Result<()>>,
    ) -> Result<Uuid> {
        if objects.is_empty() {
            return Err(commits::empty_transaction());
        }
        let message = if message.is_empty() {
            load_message(objects)
        } else {
            message.to_string()
        };
        let meta = load_meta(meta)?;
        if let Some(f) = pre_commit {
            f()?;
        }
        // A load only adds new objects, so it commits at the tip without
        // conflicts (except for moving the branch, which commit handles).
        self.commit_loop(rctx, |parent, retries| {
            Ok(Object::new_adds(
                parent.commit,
                retries,
                author,
                &message,
                meta.clone(),
                objects,
            ))
        })
    }

    /// Go's `Delete`: deletes the data objects `ids` from the branch.
    pub fn delete(
        &self,
        rctx: &Arc<Context>,
        ids: &[Uuid],
        author: &str,
        message: &str,
    ) -> Result<Uuid> {
        // A repeated ID deletes its object once.
        let ids = &dedup(ids);
        self.commit_loop(rctx, |parent, retries| {
            let snap = self.snapshot_or_empty(parent.commit)?;
            let objects = ids
                .iter()
                .map(|id| snap.lookup(*id))
                .collect::<Result<Vec<_>>>()?;
            let message = if message.is_empty() {
                let mut b = format!(
                    "deleted {} data object{}\n\n",
                    objects.len(),
                    plural(objects.len())
                );
                print_objects(&mut b, objects.iter().map(|o| &**o), MAX_MESSAGE_OBJECTS);
                b
            } else {
                message.to_string()
            };
            Ok(Object::new_deletes(
                parent.commit,
                retries,
                author,
                &message,
                ids,
            ))
        })
    }

    /// Go's `DeleteWhere`: deletes the values that the filter `ast`
    /// matches, by replacing each object with a match with an object of
    /// the values that don't match.  `meta` is as for [`Branch::load`].
    pub fn delete_where(
        &self,
        rctx: &Arc<Context>,
        c: &dyn Compiler,
        ast: &AST,
        author: &str,
        message: &str,
        meta: &str,
    ) -> Result<Uuid> {
        let meta = load_meta(meta)?;
        // The objects of the latest attempt.  Go leaves those of a failed
        // or retried attempt in storage, where nothing refers to them
        // (port/DIVERGENCES.md); here they're removed.
        let mut written: Vec<data::Object> = Vec::new();
        let r = self.commit_loop(rctx, |parent, retries| {
            self.table.remove_uncommitted(&std::mem::take(&mut written));
            // Go's Committish names the table, which a rename could change
            // under this; its ID can't change.
            let head = Committish {
                table: self.table.id().to_string(),
                branch: parent.commit.to_string(),
            };
            // The query runs in its own context, as its pull(true)
            // cancels it; the writer and commit run in the caller's.
            let qctx = ChildContext::new(rctx);
            let mut query = c.new_delete_query(qctx.ctx(), ast, &head)?;
            let mut w = Writer::new(rctx, &self.table);
            let r = vio::copy(&mut w, &mut query).map_err(Error::from);
            // Go's deferred query.Pull(true).
            let _ = query.pull(true);
            let r = r.and_then(|()| w.close());
            written = w.into_objects();
            r?;
            let added = &written;
            let base = self.snapshot_or_empty(parent.commit)?;
            let deleted = query.deletion_set();
            if deleted.is_empty() {
                return Err(commits::empty_transaction());
            }
            let mut patch = Patch::new(base.clone());
            for id in &deleted {
                patch.delete_object(*id)?;
            }
            for o in added {
                patch.add_data_object(DataObject::new(o.clone()))?;
            }
            let message = if message.is_empty() {
                let deleted = deleted
                    .iter()
                    .map(|id| base.lookup(*id))
                    .collect::<Result<Vec<_>>>()?;
                delete_where_message(&deleted, added)
            } else {
                message.to_string()
            };
            Ok(patch.new_commit_object(parent.commit, retries, author, &message, meta.clone()))
        });
        if r.as_ref().is_err_and(not_uncertain) {
            self.table.remove_uncommitted(&written);
        }
        r
    }

    /// Go's `Revert`: undoes commit `commit` with a new commit on the
    /// branch.
    pub fn revert(
        &self,
        rctx: &Arc<Context>,
        commit: Uuid,
        author: &str,
        message: &str,
    ) -> Result<Uuid> {
        self.commit_loop(rctx, |parent, retries| {
            let patch = self
                .table
                .commits()
                .patch_of_commit(commit)
                .map_err(|_| Error::other(format!("commit not found: {commit}")))?;
            let tip = self.snapshot_or_empty(parent.commit)?;
            let message = if message.is_empty() {
                format!("reverted commit {commit}")
            } else {
                message.to_string()
            };
            patch.revert(&tip, parent.commit, retries, author, &message)
        })
    }

    /// The snapshot at `commit`, or an empty one for the nil commit (the
    /// tip of a new table's main branch).  Go builds the empty snapshot
    /// and saves it as `00000000-0000-0000-0000-000000000000.snap.bsup`.
    fn snapshot_or_empty(&self, commit: Uuid) -> Result<Arc<Snapshot>> {
        if commit == Uuid::default() {
            return Ok(Arc::new(Snapshot::new()));
        }
        self.table.commits().snapshot(commit)
    }

    /// Go's `Compact`: replaces the data objects `ids` with objects of
    /// the same values, merged in sort order so that they don't overlap.
    /// `meta` is as for [`Branch::load`].
    pub fn compact(
        &self,
        rctx: &Arc<Context>,
        c: &dyn Compiler,
        ids: &[Uuid],
        author: &str,
        message: &str,
        meta: &str,
    ) -> Result<Uuid> {
        if ids.len() < 2 {
            return Err(Error::other("compact: two or more source objects required"));
        }
        // Go ignores a repeated ID (after counting it above).
        let ids = &dedup(ids);
        let meta = load_meta(meta)?;
        let base = self.snapshot_or_empty(self.commit())?;
        let mut compact = Snapshot::new();
        for id in ids {
            compact.add_data_object(base.lookup(*id)?)?;
        }
        // Scan the objects and write them back to the table, which gives
        // them new IDs.
        // Go's object scanner orders the caller's objects in place, as its
        // lister does, and the commit message lists them in that order.
        let mut original = compact.select_all();
        crate::data::lister_order(
            &mut original,
            self.table.config.sort_keys.first().map(|k| k.order),
        );
        // As Go, the scanner runs in its own context.
        let qctx = ChildContext::new(rctx);
        let mut q = c.new_object_scanner(qctx.ctx(), self.table.id(), &original)?;
        // The scanner merges the objects in sort order, so a sorted writer
        // writes objects that don't overlap.
        let mut w = Writer::new_sorted(rctx, &self.table);
        let r = match vio::copy(&mut w, &mut q) {
            Ok(()) => w.close(),
            Err(e) => {
                let _ = q.pull(true);
                Err(e.into())
            }
        };
        let rollup = w.into_objects();
        // Go leaves the objects of a failed compaction in storage, where
        // nothing refers to them (port/DIVERGENCES.md); here they're
        // removed.
        let r =
            r.and_then(|()| self.commit_compact(rctx, &original, &rollup, author, message, &meta));
        if r.as_ref().is_err_and(not_uncertain) {
            self.table.remove_uncommitted(&rollup);
        }
        r
    }

    /// Commits a compaction of the objects `original` into `rollup`.
    fn commit_compact(
        &self,
        rctx: &Arc<Context>,
        original: &[Arc<data::Object>],
        rollup: &[data::Object],
        author: &str,
        message: &str,
        meta: &Value,
    ) -> Result<Uuid> {
        if rollup.is_empty() {
            return Err(Error::other("compact: one or more rollup objects required"));
        }
        self.commit_loop(rctx, |parent, retries| {
            let base = self.snapshot_or_empty(parent.commit)?;
            let mut patch = Patch::new(base);
            for o in rollup {
                patch.add_data_object(DataObject::new(o.clone()))?;
            }
            for o in original {
                patch.delete_object(o.id)?;
            }
            let message = if message.is_empty() {
                let mut b = format!(
                    "compacted {} object{}\n\n",
                    original.len(),
                    plural(original.len())
                );
                print_objects(&mut b, original.iter().map(|o| &**o), MAX_MESSAGE_OBJECTS);
                let _ = write!(
                    b,
                    "\ncreated {} object{}\n\n",
                    rollup.len(),
                    plural(rollup.len())
                );
                print_objects(
                    &mut b,
                    rollup.iter(),
                    MAX_MESSAGE_OBJECTS.saturating_sub(original.len()),
                );
                b
            } else {
                message.to_string()
            };
            Ok(patch.new_commit_object(parent.commit, retries, author, &message, meta.clone()))
        })
    }

    /// Go's `mergeInto`: merges this branch into `parent` with a commit on
    /// `parent`.
    pub fn merge_into(
        &self,
        rctx: &Arc<Context>,
        parent: &Branch,
        author: &str,
        message: &str,
    ) -> Result<Uuid> {
        // Go refuses to merge a branch into itself only if both are the
        // same *Branch, which they never are, so merging a branch into
        // itself fails as an empty merge.
        parent.commit_loop(rctx, |head, retries| {
            self.build_merge_object(head, retries, author, message)
        })
    }

    /// Go's `buildMergeObject`: the commit on `parent` that merges this
    /// branch into it.  The patches of both branches from their common
    /// ancestor must not conflict.
    fn build_merge_object(
        &self,
        parent: &branches::Config,
        retries: usize,
        author: &str,
        message: &str,
    ) -> Result<Object> {
        let commits = self.table.commits();
        let child_path = commits.path(self.commit())?;
        let parent_path = commits.path(parent.commit)?;
        let base_id = common_ancestor(&parent_path, &child_path);
        if base_id == Uuid::default() {
            return Err(Error::other(
                "system error: cannot locate common ancestor for branch merge",
            ));
        }
        let base = commits.snapshot(base_id)?;
        let child_patch = commits.patch_of_path(base.clone(), base_id, self.commit())?;
        let parent_patch = commits.patch_of_path(base, base_id, parent.commit)?;
        let message = if message.is_empty() {
            format!(
                "merged {} into {}",
                superdb_sio::go_quote(self.name().as_bytes()),
                superdb_sio::go_quote(parent.name.as_bytes())
            )
        } else {
            message.to_string()
        };
        // The diff of the two patches is the change the child makes to the
        // parent; it fails on a delete conflict.
        let diff = diff(Arc::new(parent_patch), &child_patch).map_err(|e| {
            e.wrap(format!(
                "error merging {} into {}",
                superdb_sio::go_quote(self.name().as_bytes()),
                superdb_sio::go_quote(parent.name.as_bytes())
            ))
        })?;
        Ok(diff.new_commit_object(parent.commit, retries, author, &message, Value::Null))
    }

    /// Go's `commit`: makes a commit object with `create` from the
    /// branch's tip, writes it, and moves the branch to it if the branch
    /// is still at that tip.  If another writer moved the branch
    /// meanwhile, it removes the commit object and tries again from the
    /// new tip, up to [`MAX_COMMIT_RETRIES`] (100) times.
    fn commit_loop(
        &self,
        rctx: &Arc<Context>,
        mut create: impl FnMut(&branches::Config, usize) -> Result<Object>,
    ) -> Result<Uuid> {
        let branches = self.table.branches();
        let commits = self.table.commits();
        for retries in 0..MAX_COMMIT_RETRIES {
            rctx.err()?;
            let mut config = branches.lookup_by_name(self.name())?;
            let object = create(&config, retries)?;
            // A cancellation before the branch moves leaves the lake as it
            // was: the commit object isn't written or is removed.
            rctx.err()?;
            commits.put(&object).map_err(|e| {
                e.wrap(format!(
                    "branch {} failed to write commit object",
                    superdb_sio::go_quote(self.name().as_bytes())
                ))
            })?;
            let parent = config.commit;
            config.commit = object.commit;
            let check = |e: &branches::Config| e.commit == parent;
            match branches.update_canceling(config, Some(&check), &|| Ok(rctx.err()?)) {
                Ok(()) => return Ok(object.commit),
                Err(e) => {
                    // The branch's entry may have landed whatever the
                    // error (a lost response, then a move of the journal's
                    // tail that took the entry; or a cancel or failure
                    // after that), and then the commit object and its data
                    // must stay.  If the commit is in the branch's history
                    // (another writer may have moved the branch past it),
                    // it did.  It's removed only when it definitely didn't
                    // land: not in the history, after an error that isn't
                    // uncertain.  Otherwise the caller keeps everything.
                    match self.landed(object.commit, parent) {
                        Ok(true) => return Ok(object.commit),
                        Ok(false) if e.kind() != ErrorKind::Uncertain => {
                            let rm = commits.remove(&object);
                            if e.kind() != ErrorKind::Constraint {
                                return Err(e);
                            }
                            // Another writer moved the branch: try again.
                            rm?;
                        }
                        Ok(false) => return Err(e),
                        // The history can't be read, so whether the commit
                        // landed can't be told: uncertain, whatever `e`
                        // was, so the caller keeps its objects.
                        Err(l) => {
                            return Err(Error::new(
                                ErrorKind::Uncertain,
                                format!(
                                    "{e}; and whether the commit landed can't be told ({l}): check the branch before trying again"
                                ),
                            ));
                        }
                    }
                }
            }
        }
        Err(Error::other(format!(
            "branch {}: exceeded max update attempts ({MAX_COMMIT_RETRIES}) to branch tip: commit failed",
            superdb_sio::go_quote(self.name().as_bytes())
        )))
    }

    /// Whether `commit`, made on `parent`, is in the branch's history: on
    /// the path from its tip back to `parent`, which holds only the
    /// commits made since (or, if the branch was reset off `parent`, back
    /// to the first).
    fn landed(&self, commit: Uuid, parent: Uuid) -> Result<bool> {
        // Not `lookup_by_name`, which takes a failed read for a missing
        // branch: the caller reports this error.
        let tip = self
            .table
            .branches()
            .all()?
            .into_iter()
            .find(|c| c.name == self.name())
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::BranchNotFound,
                    format!(
                        "{}: branch not found",
                        superdb_sio::go_quote(self.name().as_bytes())
                    ),
                )
            })?
            .commit;
        if tip == commit {
            return Ok(true);
        }
        if tip == parent {
            return Ok(false);
        }
        Ok(self
            .table
            .commits()
            .path_range(tip, parent)?
            .contains(&commit))
    }

    /// Go's `LookupTags`: the IDs of the data objects `tags` names, where
    /// a tag is a data object's ID or a commit's, which names the objects
    /// the commit adds.  A tag that's neither is skipped.
    pub fn lookup_tags(&self, tags: &[Uuid]) -> Result<Vec<Uuid>> {
        let mut ids = Vec::new();
        for tag in tags {
            if self.table.object_exists(*tag)? {
                ids.push(*tag);
                continue;
            }
            if let Ok(patch) = self.table.commits().patch_of_commit(*tag) {
                ids.extend(patch.data_objects());
            }
        }
        Ok(ids)
    }
}

/// Whether `e` says the commit didn't happen, so that what it wrote can be
/// removed: anything but [`ErrorKind::Uncertain`], whose commit may have
/// landed.
fn not_uncertain(e: &Error) -> bool {
    e.kind() != ErrorKind::Uncertain
}

/// Go's `commonAncestor`: the first commit of `b` that's in `a`.
fn common_ancestor(a: &[Uuid], b: &[Uuid]) -> Uuid {
    let set: HashSet<&Uuid> = a.iter().collect();
    b.iter()
        .find(|id| set.contains(id))
        .copied()
        .unwrap_or_default()
}

/// `ids` without repeats, in order of first appearance.
fn dedup(ids: &[Uuid]) -> Vec<Uuid> {
    let mut seen = HashSet::new();
    ids.iter().copied().filter(|id| seen.insert(*id)).collect()
}

/// Go's `loadMessage`.
fn load_message(objects: &[data::Object]) -> String {
    let mut b = format!(
        "loaded {} data object{}\n\n",
        objects.len(),
        plural(objects.len())
    );
    print_objects(&mut b, objects.iter(), MAX_MESSAGE_OBJECTS);
    b
}

/// Go's `loadMeta`: the commit metadata `meta`, a SUP value, or null if
/// it's empty.
pub fn load_meta(meta: &str) -> Result<Value> {
    if meta.is_empty() {
        return Ok(Value::Null);
    }
    superdb::sup::parse_value(&superdb::Context::new(), meta).map_err(|e| {
        Error::other(format!(
            "cannot parse SUP string {}: {e}",
            superdb_sio::go_quote(meta.as_bytes())
        ))
    })
}

/// Go's `deleteWhereMessage`.
fn delete_where_message(deleted: &[DataObject], added: &[data::Object]) -> String {
    let mut b = format!(
        "deleted {} data object{}\n\n",
        deleted.len(),
        plural(deleted.len())
    );
    print_objects(&mut b, deleted.iter().map(|o| &**o), MAX_MESSAGE_OBJECTS);
    if !added.is_empty() {
        let _ = write!(
            b,
            "\nadded {} data object{}\n\n",
            added.len(),
            plural(added.len())
        );
        print_objects(
            &mut b,
            added.iter(),
            MAX_MESSAGE_OBJECTS.saturating_sub(deleted.len()),
        );
    }
    b
}

/// Go's `printObjects` (and the loop of `loadMessage`): a line for each
/// object up to the one at index `max`, then "...".  Go's printObjects
/// doesn't stop there, so it prints "..." after each later object; this
/// stops, as Go's `loadMessage` does (port/DIVERGENCES.md).
fn print_objects<'a>(b: &mut String, objects: impl Iterator<Item = &'a data::Object>, max: usize) {
    for (k, o) in objects.enumerate() {
        let _ = writeln!(b, "  {o}");
        if k >= max {
            b.push_str("  ...\n");
            break;
        }
    }
}

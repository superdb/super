//! Patches: the difference between a base view and a changed one (Go:
//! `db/commits/patch.go`).

use std::collections::HashSet;
use std::sync::Arc;

use superdb::Value;
use superdb_dag::{Uuid, Which};

use super::object::{DataObject, Object};
use super::snapshot::{Snapshot, View, Writeable};
use crate::error::{Error, Result};
use crate::extent::Span;

/// A difference between a base view and a patched one (Go's `Patch`).
/// A patch is itself a [`View`], so patches chain.
///
/// As in Go, the patch's view is its base's objects and the objects it
/// adds: the objects it deletes from its base are still in the view.  Its
/// deletions show only in the commit objects it makes and in [`diff`].
pub struct Patch {
    base: Arc<dyn View>,
    diff: Snapshot,
    deleted_objects: Vec<Uuid>,
}

impl Patch {
    /// Go's `NewPatch`: an empty patch of `base`.
    pub fn new(base: Arc<dyn View>) -> Patch {
        Patch {
            base,
            diff: Snapshot::new(),
            deleted_objects: Vec::new(),
        }
    }

    /// Go's `DataObjects`: the IDs of the objects the patch adds.
    pub fn data_objects(&self) -> Vec<Uuid> {
        self.diff.select_all().iter().map(|o| o.id).collect()
    }

    /// The IDs of the base's objects the patch deletes, in the order
    /// they were deleted.
    pub fn deleted_objects(&self) -> &[Uuid] {
        &self.deleted_objects
    }

    /// Go's `NewCommitObject`: a commit object with the patch's deletes
    /// and then its adds.
    pub fn new_commit_object(
        &self,
        parent: Uuid,
        retries: usize,
        author: &str,
        message: &str,
        meta: Value,
    ) -> Object {
        let mut o = Object::new(parent, author, message, meta, retries);
        for id in &self.deleted_objects {
            o.append_delete(*id);
        }
        for object in self.diff.select_all() {
            o.append_add((*object).clone());
        }
        o
    }

    /// Go's `Revert`: a commit object on `parent` that undoes the patch
    /// in `tip`: it deletes what the patch added and is still in `tip`,
    /// and adds back what the patch deleted and is no longer in `tip`.
    /// (Go also takes the ID of the commit to revert, which it doesn't
    /// use.)
    pub fn revert(
        &self,
        tip: &Snapshot,
        parent: Uuid,
        retries: usize,
        author: &str,
        message: &str,
    ) -> Result<Object> {
        let mut object = Object::new(parent, author, message, Value::Null, retries);
        for o in self.diff.select_all() {
            if tip.exists(o.id) {
                object.append_delete(o.id);
            }
        }
        for id in &self.deleted_objects {
            // Reach back to the object before this patch deleted it.
            let o = self.base.lookup(*id)?;
            if !tip.exists(o.id) {
                object.append_add((*o).clone());
            }
        }
        if object.actions.len() == 1 {
            return Err(Error::other("revert commit is empty"));
        }
        Ok(object)
    }
}

impl View for Patch {
    fn lookup(&self, id: Uuid) -> Result<DataObject> {
        if let Ok(o) = self.diff.lookup(id) {
            return Ok(o);
        }
        self.base.lookup(id)
    }

    fn select(&self, span: Option<&Span>, order: Which) -> Vec<DataObject> {
        let mut objects = self.base.select(span, order);
        objects.extend(self.diff.select(span, order));
        objects
    }

    fn select_all(&self) -> Vec<DataObject> {
        let mut objects = self.base.select_all();
        objects.extend(self.diff.select_all());
        objects
    }
}

impl Writeable for Patch {
    fn add_data_object(&mut self, object: DataObject) -> Result<()> {
        // Adding back an object the patch deleted from its base (as a
        // revert of a delete does) undoes the delete.  Go fails here (see
        // port/DIVERGENCES.md).
        if let Some(i) = self.deleted_objects.iter().position(|id| *id == object.id) {
            self.deleted_objects.remove(i);
            return Ok(());
        }
        if self.base.exists(object.id) {
            return Err(Error::other("commit object already exists"));
        }
        self.diff.add_data_object(object)
    }

    fn delete_object(&mut self, id: Uuid) -> Result<()> {
        if self.diff.exists(id) {
            return self.diff.delete_object(id);
        }
        // An object the patch deleted already is gone.  (Go deletes it
        // again, and the commit then fails.)
        if !self.base.exists(id) || self.deleted_objects.contains(&id) {
            return Err(Error::new(
                crate::error::ErrorKind::CommitNotFound,
                "commit object not found",
            ));
        }
        // Keep the deletions from the base for the commit object's
        // delete actions.
        self.deleted_objects.push(id);
        Ok(())
    }
}

/// Go's `Diff`: the patch to `parent` that merges `child` into it, where
/// both are patches of the same base.  It adds the objects `child` adds
/// and deletes the objects `child` deletes.  It fails if `child` deletes
/// an object that `parent` doesn't have (a delete conflict) or if there's
/// nothing to merge.
///
/// Go checks only that `parent`'s view has an object `child` deletes, and
/// a patch's view keeps the objects it deletes, so when both branches
/// delete an object (e.g., both compacted it), Go merges a second delete
/// that leaves the branch's snapshot unbuildable.  Here that's a delete
/// conflict (see port/DIVERGENCES.md).
pub fn diff(parent: Arc<Patch>, child: &Patch) -> Result<Patch> {
    let mut dirty = false;
    let parent_deleted: HashSet<Uuid> = parent.deleted_objects.iter().copied().collect();
    let child_deleted: HashSet<Uuid> = child.deleted_objects.iter().copied().collect();
    let mut p = Patch::new(parent.clone());
    // For each object in the child that isn't in the parent, add it,
    // unless the child deletes it.
    for o in child.select_all() {
        if !parent.exists(o.id) {
            if child_deleted.contains(&o.id) {
                return Err(Error::other(format!(
                    "parent branch deletes object that child branch adds: {}",
                    o.id
                )));
            }
            p.add_data_object(o)?;
            dirty = true;
        }
    }
    // For each delete in the child, delete the object from the parent,
    // which must still have it.
    for id in &child.deleted_objects {
        if parent.exists(*id) && !parent_deleted.contains(id) {
            p.delete_object(*id)?;
            dirty = true;
        } else {
            return Err(Error::other(format!("delete conflict: {id}")));
        }
    }
    if !dirty {
        return Err(Error::other("difference is empty"));
    }
    Ok(p)
}

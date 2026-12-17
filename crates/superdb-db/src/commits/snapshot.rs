//! Snapshots: a table's data objects as of a commit (Go:
//! `db/commits/snapshot.go`).

use std::collections::BTreeMap;

use superdb_dag::{Uuid, Which};

use super::actions::{Action, Add};
use super::object::{DataObject, Object, decode_actions, serialize_actions};
use crate::data;
use crate::error::{Error, Result};
use crate::extent::{self, Span};

/// Go's `ErrWriteConflict`, wrapped as Go wraps it.
fn write_conflict(id: Uuid, what: &str) -> Error {
    Error::other(format!("{id}: {what}: write conflict"))
}

/// Go's `ErrNotFound` ("commit object not found", which Go also uses for
/// data objects missing from a snapshot), wrapped with the ID.
pub(crate) fn not_found(id: Uuid) -> Error {
    Error::new(
        crate::error::ErrorKind::CommitNotFound,
        format!("{id}: commit object not found"),
    )
}

/// A set of data objects that can be looked up and selected by span (Go's
/// `View`).
pub trait View: Send + Sync {
    /// Go's `Lookup`: the data object `id`.
    fn lookup(&self, id: Uuid) -> Result<DataObject>;

    /// Go's `Select`: the data objects whose spans in `order` overlap
    /// `span`, or all of them if `span` is `None`.
    fn select(&self, span: Option<&Span>, order: Which) -> Vec<DataObject>;

    /// Go's `SelectAll`.
    fn select_all(&self) -> Vec<DataObject>;

    /// Go's `Exists(view, id)`.
    fn exists(&self, id: Uuid) -> bool {
        self.lookup(id).is_ok()
    }
}

/// A [`View`] that actions can change (Go's `Writeable`).
pub trait Writeable: View {
    /// Go's `AddDataObject`.
    fn add_data_object(&mut self, object: DataObject) -> Result<()>;

    /// Go's `DeleteObject`.
    fn delete_object(&mut self, id: Uuid) -> Result<()>;
}

/// The data objects of a table at a commit (Go's `Snapshot`).
///
/// Objects are kept in order of their IDs, which for UUIDv7s is the order
/// in which they were made, so selections and serialized snapshots come
/// out in a fixed order.  (Go's map gives a random order.)  Go's snapshot
/// also tracks a set of vectors, which nothing reads; it's left out.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    objects: BTreeMap<Uuid, DataObject>,
}

impl Snapshot {
    /// Go's `NewSnapshot`.
    pub fn new() -> Snapshot {
        Snapshot::default()
    }

    /// The number of data objects.
    pub fn len(&self) -> usize {
        self.objects.len()
    }

    /// Whether the snapshot has no data objects.
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// Go's `serialize`: the snapshot as a sequence of [`Add`] actions
    /// with nil commit IDs.
    pub fn serialize(&self) -> Result<Vec<u8>> {
        let actions: Vec<Action> = self
            .objects
            .values()
            .map(|o| {
                Action::Add(Add {
                    commit: Uuid::default(),
                    object: (**o).clone(),
                })
            })
            .collect();
        serialize_actions(actions.iter())
    }

    /// Go's `decodeSnapshot`: the snapshot made by playing the actions in
    /// `b`.
    pub fn decode(b: &[u8]) -> Result<Snapshot> {
        let mut s = Snapshot::new();
        for action in decode_actions(b)? {
            play_action(&mut s, &action)?;
        }
        Ok(s)
    }
}

impl View for Snapshot {
    fn lookup(&self, id: Uuid) -> Result<DataObject> {
        self.objects.get(&id).cloned().ok_or_else(|| not_found(id))
    }

    fn select(&self, span: Option<&Span>, order: Which) -> Vec<DataObject> {
        self.objects
            .values()
            .filter(|o| span.is_none_or(|scan| extent::overlaps(scan, &o.span(order))))
            .cloned()
            .collect()
    }

    fn select_all(&self) -> Vec<DataObject> {
        self.objects.values().cloned().collect()
    }
}

impl Writeable for Snapshot {
    fn add_data_object(&mut self, object: DataObject) -> Result<()> {
        let id = object.id;
        if self.objects.contains_key(&id) {
            return Err(write_conflict(id, "add of a duplicate data object"));
        }
        self.objects.insert(id, object);
        Ok(())
    }

    fn delete_object(&mut self, id: Uuid) -> Result<()> {
        if self.objects.remove(&id).is_none() {
            return Err(write_conflict(id, "delete of a non-existent data object"));
        }
        Ok(())
    }
}

/// Go's `PlayAction`: applies `action` to `w`.  A [`Commit`] action does
/// nothing.
///
/// [`Commit`]: super::Commit
pub fn play_action(w: &mut dyn Writeable, action: &Action) -> Result<()> {
    match action {
        Action::Add(a) => w.add_data_object(DataObject::new(a.object.clone())),
        Action::Delete(d) => w.delete_object(d.id),
        Action::Commit(_) => Ok(()),
    }
}

/// Go's `Play`: applies the actions of `o` to `w`.
pub fn play(w: &mut dyn Writeable, o: &Object) -> Result<()> {
    for action in &o.actions {
        play_action(w, action)?;
    }
    Ok(())
}

/// The data objects of `objects`, owned, for callers that want
/// [`data::Object`]s rather than shared ones.
pub fn to_objects(objects: &[DataObject]) -> Vec<data::Object> {
    objects.iter().map(|o| (**o).clone()).collect()
}

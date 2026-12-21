//! Commit objects (Go: `db/commits/object.go`) and the BSUP encoding of
//! actions (Go's `bsupbytes` writer and reader bound to `ActionTypes`).

use std::sync::Arc;

use superdb::marshal::TypeStyle;
use superdb::{Context, Marshaler, Value};
use superdb_dag::Uuid;

use super::actions::{Action, Add, Commit, Delete};
use crate::data::{self, new_id};
use crate::database::Ts;
use crate::error::{Error, ErrorKind, Result};

/// A commit object (Go's `Object`): its ID, its parent's, and its
/// actions, the first of which is a [`Commit`].
#[derive(Clone, Debug)]
pub struct Object {
    pub commit: Uuid,
    pub parent: Uuid,
    pub actions: Vec<Action>,
}

impl Object {
    /// Go's `NewObject`: a commit object with a new ID and a [`Commit`]
    /// action dated now.
    pub fn new(parent: Uuid, author: &str, message: &str, meta: Value, retries: usize) -> Object {
        let commit = new_id();
        Object {
            commit,
            parent,
            actions: vec![Action::Commit(Commit {
                id: commit,
                parent,
                // Go's uint8(retries), which never passes 10; Rust's
                // retry limit is 100, and a larger count saturates.
                retries: u8::try_from(retries).unwrap_or(u8::MAX),
                date: now(),
                author: author.to_string(),
                message: message.to_string(),
                meta,
            })],
        }
    }

    /// Go's `NewAddsObject`: a commit object that adds `objects`.
    pub fn new_adds(
        parent: Uuid,
        retries: usize,
        author: &str,
        message: &str,
        meta: Value,
        objects: &[data::Object],
    ) -> Object {
        let mut o = Object::new(parent, author, message, meta, retries);
        for object in objects {
            o.append_add(object.clone());
        }
        o
    }

    /// Go's `NewDeletesObject`: a commit object that deletes `ids`, each
    /// once.  (Go deletes a repeated ID twice, which leaves the branch's
    /// snapshot unbuildable; see port/DIVERGENCES.md.)
    pub fn new_deletes(
        parent: Uuid,
        retries: usize,
        author: &str,
        message: &str,
        ids: &[Uuid],
    ) -> Object {
        let mut o = Object::new(parent, author, message, Value::Null, retries);
        let mut seen = std::collections::HashSet::new();
        for id in ids {
            if seen.insert(*id) {
                o.append_delete(*id);
            }
        }
        o
    }

    pub(crate) fn append_add(&mut self, object: data::Object) {
        self.actions.push(Action::Add(Add {
            commit: self.commit,
            object,
        }));
    }

    pub(crate) fn append_delete(&mut self, id: Uuid) {
        self.actions.push(Action::Delete(Delete {
            commit: self.commit,
            id,
        }));
    }

    /// Go's `Serialize`: the object's actions as BSUP.  It fails with
    /// [`ErrorKind::EmptyTransaction`] if there are none.
    pub fn serialize(&self) -> Result<Vec<u8>> {
        let b = serialize_actions(self.actions.iter())?;
        if b.is_empty() {
            return Err(empty_transaction());
        }
        Ok(b)
    }

    /// Go's `DecodeObject`: the commit object in `b`, whose IDs come from
    /// its first action, which must be a [`Commit`].
    pub fn decode(b: &[u8]) -> Result<Object> {
        let actions = decode_actions(b)?;
        let (commit, parent) = match actions.first() {
            None => (Uuid::default(), Uuid::default()),
            Some(Action::Commit(c)) => (c.id, c.parent),
            Some(_) => return Err(bad_commit_object()),
        };
        Ok(Object {
            commit,
            parent,
            actions,
        })
    }

    /// The object's [`Commit`] action.
    pub fn commit_action(&self) -> Option<&Commit> {
        match self.actions.first() {
            Some(Action::Commit(c)) => Some(c),
            _ => None,
        }
    }
}

/// Go's `ErrEmptyTransaction`.
pub fn empty_transaction() -> Error {
    Error::new(ErrorKind::EmptyTransaction, "empty transaction")
}

/// Go's `ErrBadCommitObject`.
pub(crate) fn bad_commit_object() -> Error {
    Error::other("first record of object not a commit")
}

/// Go's `nano.Now`.
pub(crate) fn now() -> Ts {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as Ts)
}

/// Go's `bsupbytes.NewWriterWithStyle(StylePackage)`: the actions as BSUP
/// row frames, with types named `commits.Add` and so on.  Nothing is
/// written for no actions.
pub(crate) fn serialize_actions<'a>(actions: impl Iterator<Item = &'a Action>) -> Result<Vec<u8>> {
    let sctx = Context::new();
    let mut m = Marshaler::new(&sctx);
    m.decorate(TypeStyle::Package);
    let mut w = superdb::bsup::Writer::new(Vec::new());
    for action in actions {
        let v = m.marshal(action).map_err(sup_error)?;
        w.write_value(&v).map_err(sup_error)?;
    }
    w.finish().map_err(sup_error)
}

/// Go's `bsupbytes.Reader` bound to `ActionTypes`: the actions in `b`.
pub(crate) fn decode_actions(b: &[u8]) -> Result<Vec<Action>> {
    let mut r = superdb::bsup::Reader::new(b);
    let mut out = Vec::new();
    while let Some(v) = r.next_value().map_err(sup_error)? {
        out.push(Action::from_value(&v)?);
    }
    Ok(out)
}

pub(crate) fn sup_error(e: superdb::Error) -> Error {
    Error::other(e.to_string())
}

/// A data object shared by the snapshots and patches that hold it, as Go
/// shares `*data.Object`.
pub type DataObject = Arc<data::Object>;

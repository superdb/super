//! The actions a commit object records (Go: `db/commits/actions.go`).

use std::fmt;

use superdb::marshal::GoType;
use superdb::{Marshal, Marshaler, Timestamp, Type, Value};
use superdb_dag::Uuid;

use crate::data::{self, Fields};
use crate::database::Ts;
use crate::error::{Error, Result};

/// The Go package path of `db/commits`.
const PKG: &str = "github.com/superdb/super/db/commits";

/// An action in a commit object or snapshot (Go's `Action` interface,
/// whose types are `ActionTypes`).
#[derive(Clone, Debug)]
pub enum Action {
    Add(Add),
    Delete(Delete),
    Commit(Commit),
}

impl Commit {
    /// Unmarshals a commit record by its fields, whatever its type's name
    /// (`commits.Commit` in commit objects, `Commit` in the commit log).
    pub fn from_value(v: &Value) -> Result<Commit> {
        let name = match v {
            Value::Named(n, _) => n.name(),
            _ => "commits.Commit",
        };
        let f = Fields::of(v, name)?;
        Ok(Commit {
            id: f.uuid("id")?,
            parent: f.uuid("parent")?,
            retries: match f.get("retries") {
                Some(Value::Uint8(n)) => *n,
                None | Some(Value::Null) => 0,
                Some(_) => return Err(f.bad("retries")),
            },
            author: f.string("author")?,
            date: match f.get("date") {
                Some(Value::Timestamp(t)) => *t,
                None | Some(Value::Null) => 0,
                Some(_) => return Err(f.bad("date")),
            },
            message: f.string("message")?,
            meta: f.super_value("meta")?,
        })
    }
}

impl Action {
    /// Go's `CommitID`: the ID of the commit the action is part of.
    pub fn commit_id(&self) -> Uuid {
        match self {
            Action::Add(a) => a.commit,
            Action::Delete(d) => d.commit,
            Action::Commit(c) => c.id,
        }
    }

    /// Unmarshals an action as Go's `bsupbytes.Reader` does with
    /// `ActionTypes` bound: by the name of its type, `commits.Add`,
    /// `commits.Delete` or `commits.Commit`.
    pub fn from_value(v: &Value) -> Result<Action> {
        let name = match v {
            Value::Named(n, _) => n.name(),
            _ => "",
        };
        Ok(match name {
            "commits.Add" => {
                let f = Fields::of(v, name)?;
                let object = match f.record("object") {
                    Some(o) => data::Object::from_value(o)?,
                    None => data::Object::default(),
                };
                Action::Add(Add {
                    commit: f.uuid("commit")?,
                    object,
                })
            }
            "commits.Delete" => {
                let f = Fields::of(v, name)?;
                Action::Delete(Delete {
                    commit: f.uuid("commit")?,
                    id: f.uuid("id")?,
                })
            }
            "commits.Commit" => Action::Commit(Commit::from_value(v)?),
            _ => {
                let typ = superdb::sup::format_value(v);
                return Err(Error::other(format!(
                    "internal error: corrupt commit object has unknown entry {typ}"
                )));
            }
        })
    }
}

/// Go's `Action.String`.
impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Action::Add(a) => write!(f, "ADD {}", a.object),
            Action::Delete(d) => write!(f, "DEL {}", d.id),
            Action::Commit(c) => write!(
                f,
                "COMMIT {} -> {} {} {} {}",
                c.id,
                c.parent,
                ts_string(c.date),
                c.author,
                c.message
            ),
        }
    }
}

/// Go's `nano.Ts.String`: RFC 3339 in UTC, to the second.
fn ts_string(ts: Ts) -> String {
    let secs = ts.div_euclid(1_000_000_000) * 1_000_000_000;
    superdb::sup::format_value(&Value::Timestamp(secs))
}

/// Marshals as the Go type the action holds, as Go marshals an interface.
impl Marshal for Action {
    fn lookup_type(_: &Marshaler) -> superdb::Result<Type> {
        Ok(Type::NULL)
    }

    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        match self {
            Action::Add(a) => m.encode_value(a),
            Action::Delete(d) => m.encode_value(d),
            Action::Commit(c) => m.encode_value(c),
        }
    }
}

/// Adds a data object (Go's `Add`).
#[derive(Clone, Debug)]
pub struct Add {
    pub commit: Uuid,
    pub object: data::Object,
}

impl Marshal for Add {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type_record(vec![
            ("commit", m.lookup_type::<Uuid>()?),
            ("object", m.lookup_type::<data::Object>()?),
        ])
    }

    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![
            ("commit", m.encode_value(&self.commit)?),
            ("object", m.encode_value(&self.object)?),
        ])
    }

    fn go_type() -> Option<GoType> {
        Some(GoType {
            name: "Add",
            path: PKG,
        })
    }
}

/// A commit's metadata, the first action of every commit object (Go's
/// `Commit`).  `retries` counts the attempts to commit that lost a race
/// for the branch, so meta-queries can show contention.
#[derive(Clone, Debug)]
pub struct Commit {
    pub id: Uuid,
    pub parent: Uuid,
    pub retries: u8,
    pub author: String,
    pub date: Ts,
    pub message: String,
    pub meta: Value,
}

impl Marshal for Commit {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type_record(vec![
            ("id", m.lookup_type::<Uuid>()?),
            ("parent", m.lookup_type::<Uuid>()?),
            ("retries", m.lookup_type::<u8>()?),
            ("author", m.lookup_type::<String>()?),
            ("date", m.lookup_type::<Timestamp>()?),
            ("message", m.lookup_type::<String>()?),
            ("meta", m.lookup_type::<Value>()?),
        ])
    }

    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![
            ("id", m.encode_value(&self.id)?),
            ("parent", m.encode_value(&self.parent)?),
            ("retries", m.encode_value(&self.retries)?),
            ("author", m.encode_value(&self.author)?),
            ("date", m.encode_value(&Timestamp(self.date))?),
            ("message", m.encode_value(&self.message)?),
            ("meta", m.encode_value(&self.meta)?),
        ])
    }

    fn go_type() -> Option<GoType> {
        Some(GoType {
            name: "Commit",
            path: PKG,
        })
    }
}

/// Deletes a data object (Go's `Delete`).
#[derive(Clone, Debug)]
pub struct Delete {
    pub commit: Uuid,
    pub id: Uuid,
}

impl Marshal for Delete {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type_record(vec![
            ("commit", m.lookup_type::<Uuid>()?),
            ("id", m.lookup_type::<Uuid>()?),
        ])
    }

    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![
            ("commit", m.encode_value(&self.commit)?),
            ("id", m.encode_value(&self.id)?),
        ])
    }

    fn go_type() -> Option<GoType> {
        Some(GoType {
            name: "Delete",
            path: PKG,
        })
    }
}

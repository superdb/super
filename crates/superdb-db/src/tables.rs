//! The lake's tables: their configs, kept in the journal `tables/` at the
//! lake's root (Go's `db/tables`).

mod names;

use std::sync::Arc;

use superdb::{Marshal, Marshaler, Timestamp, Type, Value};
use superdb_compiler::optimizer::sortkey::{SortKey, SortKeys};
use superdb_dag::{Uuid, Which};
use superdb_sio::go_quote;

use crate::error::{Error, ErrorKind, Result};
use crate::journal::{self, Entry, Fields, Store as JournalStore};
use crate::storage::{Engine, Uri};
pub use names::{is_in_folder, validate_name};

/// The default number of bytes of a data object (Go's
/// `data.DefaultObjectCap`).
pub const DEFAULT_OBJECT_CAP: u64 = 1024 * 1024;

/// The default number of values in a column frame (Go's
/// `bsup.DefaultFrameCap`).
pub const DEFAULT_FRAME_CAP: u64 = 20_000;

/// A table's config (Go's `tables.Config`), which marshals as
/// `tables.Config`.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// When the table was made.
    pub ts: Timestamp,
    pub name: String,
    pub id: Uuid,
    /// The table's sort keys, which may be none.
    pub sort_keys: SortKeys,
    /// The number of bytes at which a data object is cut.
    pub object_cap: u64,
    /// The number of values in a column frame of a data object.
    pub frame_cap: u64,
    /// The encoded type value (see [`superdb::encode_type_value`]) of the
    /// type to which the table's values must conform, or empty if the
    /// table has no type.
    pub typ: Vec<u8>,
    /// Whether the table was made with SQL columns, in which case a
    /// column missing from a loaded value is null if its type admits null.
    pub sql: bool,
}

impl Config {
    /// A config for a new table named `name`, with a new ID (Go's
    /// `NewConfig`).  A cap of 0 is the default.
    pub fn new(name: &str, sort_keys: SortKeys, object_cap: u64, frame_cap: u64) -> Config {
        Config {
            ts: journal::now(),
            name: name.to_string(),
            id: new_id(),
            sort_keys,
            object_cap: if object_cap == 0 {
                DEFAULT_OBJECT_CAP
            } else {
                object_cap
            },
            frame_cap: if frame_cap == 0 {
                DEFAULT_FRAME_CAP
            } else {
                frame_cap
            },
            typ: Vec::new(),
            sql: false,
        }
    }

    /// The table's directory in the lake at `root` (Go's `Path`).
    pub fn path(&self, root: &Uri) -> Uri {
        root.join(&self.id.to_string())
    }
}

/// A new UUIDv7, as Go's `uuid.NewV7` makes table and commit IDs.
pub fn new_id() -> Uuid {
    Uuid(*uuid::Uuid::now_v7().as_bytes())
}

const ORDER_PKG: &str = "superdb.ai/order";

/// Go's `order.Which`, a named string type.
struct GoWhich(Which);

impl Marshal for GoWhich {
    fn lookup_type(_: &Marshaler) -> superdb::Result<Type> {
        Ok(Type::STRING)
    }
    fn encode_any(&self, _: &Marshaler) -> superdb::Result<Value> {
        Ok(Value::String(self.0.as_str().to_string()))
    }
    fn go_type() -> Option<superdb::marshal::GoType> {
        journal::go_type("Which", ORDER_PKG)
    }
}

/// Go's `field.Path`, a named `[]string`.
struct GoPath<'a>(&'a [String]);

impl Marshal for GoPath<'_> {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type::<Vec<String>>()
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_array(self.0)
    }
    fn go_type() -> Option<superdb::marshal::GoType> {
        journal::go_type("Path", "superdb.ai/pkg/field")
    }
}

/// Go's `order.SortKey`.
struct GoSortKey<'a>(&'a SortKey);

impl Marshal for GoSortKey<'_> {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type_record(vec![
            ("order", m.lookup_type::<GoWhich>()?),
            ("path", m.lookup_type::<GoPath>()?),
        ])
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![
            ("order", m.encode_value(&GoWhich(self.0.order))?),
            ("path", m.encode_value(&GoPath(&self.0.path))?),
        ])
    }
    fn go_type() -> Option<superdb::marshal::GoType> {
        journal::go_type("SortKey", ORDER_PKG)
    }
}

/// Go's `order.SortKeys`, a named `[]SortKey`.
struct GoSortKeys<'a>(&'a [SortKey]);

impl Marshal for GoSortKeys<'_> {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type::<Vec<GoSortKey>>()
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        let keys: Vec<GoSortKey> = self.0.iter().map(GoSortKey).collect();
        m.encode_array(&keys)
    }
    fn go_type() -> Option<superdb::marshal::GoType> {
        journal::go_type("SortKeys", ORDER_PKG)
    }
}

/// Reads Go's `order.SortKeys`.
pub(crate) fn decode_sort_keys(vals: &[Value]) -> Result<SortKeys> {
    vals.iter()
        .map(|v| {
            let f = Fields::new(v, "order.SortKey")?;
            let order = match f.string("order")?.as_str() {
                "asc" => Which::Asc,
                "desc" => Which::Desc,
                s => {
                    return Err(Error::other(format!(
                        "unknown sort order: {}",
                        go_quote(s.as_bytes())
                    )));
                }
            };
            let path = f
                .array("path")?
                .iter()
                .map(|v| match journal::unnamed(v) {
                    Value::String(s) => Ok(s.clone()),
                    v => Err(Error::other(format!(
                        "cannot unmarshal {v} into field.Path"
                    ))),
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(SortKey::new(order, path))
        })
        .collect()
}

impl Marshal for Config {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type_record(vec![
            ("ts", Type::TIMESTAMP),
            ("name", Type::STRING),
            ("id", Type::UUID),
            ("sortkeys", m.lookup_type::<GoSortKeys>()?),
            ("objectcap", Type::UINT64),
            ("framecap", Type::UINT64),
            ("type", Type::BYTES),
            ("sql", Type::BOOL),
        ])
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![
            ("ts", Value::Timestamp(self.ts.0)),
            ("name", Value::String(self.name.clone())),
            ("id", Value::Uuid(self.id.0)),
            ("sortkeys", m.encode_value(&GoSortKeys(&self.sort_keys))?),
            ("objectcap", Value::Uint64(self.object_cap)),
            ("framecap", Value::Uint64(self.frame_cap)),
            ("type", Value::Bytes(self.typ.clone())),
            ("sql", Value::Bool(self.sql)),
        ])
    }
    fn go_type() -> Option<superdb::marshal::GoType> {
        journal::go_type("Config", "superdb.ai/db/tables")
    }
}

impl Entry for Config {
    fn key(&self) -> &str {
        &self.name
    }

    fn decode(v: &Value) -> Result<Config> {
        let f = Fields::new(v, "tables.Config")?;
        Ok(Config {
            ts: f.ts("ts")?,
            name: f.string("name")?,
            id: f.uuid("id")?,
            sort_keys: decode_sort_keys(f.array("sortkeys")?)?,
            object_cap: f.uint64("objectcap")?,
            frame_cap: f.uint64("framecap")?,
            typ: f.bytes("type")?,
            sql: f.bool("sql")?,
        })
    }
}

/// The table configs of a lake (Go's `tables.Store`).
pub struct Store {
    store: JournalStore<Config>,
}

fn not_found(what: impl std::fmt::Display) -> Error {
    Error::new(ErrorKind::TableNotFound, format!("{what}: table not found"))
}

impl Store {
    /// Makes an empty store in `path` (Go's `CreateStore`).
    pub fn create(engine: Arc<dyn Engine>, path: Uri) -> Result<Store> {
        Ok(Store {
            store: JournalStore::create(engine, path)?,
        })
    }

    /// Opens the store in `path` (Go's `OpenStore`).
    pub fn open(engine: Arc<dyn Engine>, path: Uri) -> Result<Store> {
        Ok(Store {
            store: JournalStore::open(engine, path)?,
        })
    }

    /// The store's journal store.
    pub fn journal(&self) -> &JournalStore<Config> {
        &self.store
    }

    /// Every table, by name (Go's `All`, in map order).
    pub fn all(&self) -> Result<Vec<Config>> {
        self.store.all()
    }

    /// The table with ID `id` (Go's `LookupByID`), failing with
    /// [`ErrorKind::TableNotFound`], also when the store can't be read,
    /// as in Go.
    pub fn lookup_by_id(&self, id: Uuid) -> Result<Config> {
        self.all()
            .ok()
            .and_then(|list| list.into_iter().find(|c| c.id == id))
            .ok_or_else(|| not_found(id))
    }

    /// The table with ID `id`, if the journal has it, or the error of
    /// reading the journal: unlike [`Store::lookup_by_id`], a failed read
    /// isn't taken for its absence.
    pub fn find_by_id(&self, id: Uuid) -> Result<Option<Config>> {
        Ok(self.all()?.into_iter().find(|c| c.id == id))
    }

    /// The table named `name`, if any (Go's `LookupByName`, which gives
    /// nil also when the store can't be read).
    pub fn lookup_by_name(&self, name: &str) -> Option<Config> {
        self.all().ok()?.into_iter().find(|c| c.name == name)
    }

    /// Checks that a new table can be named `name`, failing as
    /// [`Store::add`] would now.
    pub fn check_new(&self, name: &str) -> Result<()> {
        self.store
            .check(|tables| names::check_available(tables, name, None))
    }

    /// Adds a table (Go's `Add`), failing with [`ErrorKind::TableExists`]
    /// or [`ErrorKind::FolderConflict`] if its name is taken.
    pub fn add(&self, config: Config) -> Result<()> {
        let name = config.name.clone();
        self.store
            .insert_checked(config, |tables| names::check_available(tables, &name, None))
    }

    /// Renames the table with ID `id` (Go's `Rename`), failing with
    /// [`ErrorKind::TableExists`], [`ErrorKind::FolderConflict`] or
    /// [`ErrorKind::TableNotFound`].
    pub fn rename(&self, id: Uuid, new_name: &str) -> Result<()> {
        let mut config = self.lookup_by_id(id)?;
        let old_name = std::mem::replace(&mut config.name, new_name.to_string());
        self.store.move_entry(&old_name, config, |tables| {
            // Another table may have taken the old name since the lookup.
            if tables.get(&old_name).is_none_or(|c| c.id != id) {
                return Err(not_found(id));
            }
            names::check_available(tables, new_name, Some(id))
        })
    }

    /// Removes the table `config` names, if it still has `config`'s ID
    /// (Go's `Remove`), failing with [`ErrorKind::TableNotFound`] or, if
    /// another table took the name meanwhile, a constraint error.
    pub fn remove(&self, config: &Config) -> Result<()> {
        let id = config.id;
        match self
            .store
            .delete(&config.name, Some(&|c: &Config| c.id == id))
        {
            Err(e) if e.kind() == ErrorKind::NoSuchKey => Err(not_found(id)),
            Err(e) if e.kind() == ErrorKind::Constraint => Err(Error::new(
                ErrorKind::Constraint,
                format!(
                    "{}: table {} renamed during removal",
                    config.name,
                    go_quote(id.to_string().as_bytes())
                ),
            )),
            r => r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Action;

    /// Go's journal entry for `create -orderby a:desc t1`, byte for byte
    /// in SUP.
    #[test]
    fn marshals_as_go() {
        let mut c = Config::new(
            "t1",
            vec![SortKey::new(Which::Desc, vec!["a".into()])],
            0,
            0,
        );
        c.ts = Timestamp(1_797_440_627_972_049_000);
        c.id = crate::dbid::parse_id("01a27fcf-6504-72f5-9047-1112dc0bc721").unwrap();
        let m = journal::marshaler();
        let v = Action::Add(c.clone()).marshal(&m).unwrap();
        // As `super -s` prints Go's tables/1.bsup.
        assert_eq!(
            superdb::sup::Formatter::with_pretty(0).format(&v),
            r#"scope order="superdb.ai/order"
scope field="superdb.ai/pkg/field"
scope tables="superdb.ai/db/tables"
scope journal="superdb.ai/db/journal"
type order.Which=string
type field.Path=[string]
type order.SortKey={order:order.Which,path:field.Path}
type order.SortKeys=[order.SortKey]
type tables.Config={ts:timestamp,name:string,id:uuid,sortkeys:order.SortKeys,objectcap:uint64,framecap:uint64,type:bytes,sql:bool}
type journal.Add={entry:tables.Config}
{entry:{ts:2026-12-16T17:03:47.972049Z,name:"t1",id:01a27fcf-6504-72f5-9047-1112dc0bc721,sortkeys:[{order:"desc",path:["a"]}],objectcap:1048576,framecap:20000,type:0x,sql:false}}::journal.Add"#
        );
        assert_eq!(
            Action::<Config>::decode(&v).unwrap(),
            Action::Add(c.clone())
        );

        // No sort keys: an empty array of the named element type.
        c.sort_keys.clear();
        let v = journal::marshal(&m, &c).unwrap();
        let sup = superdb::sup::Formatter::with_pretty(0).format(&v);
        assert!(sup.contains("type order.SortKeys=[order.SortKey]"), "{sup}");
        assert!(sup.contains("sortkeys:[]"), "{sup}");
        assert_eq!(Config::decode(&v).unwrap(), c);
    }

    #[test]
    fn store() {
        let engine = std::sync::Arc::new(crate::storage::MockEngine::new());
        let store = Store::create(engine.clone(), Uri::parse("/lake/tables").unwrap()).unwrap();
        let t1 = Config::new("t1", vec![], 0, 0);
        let t2 = Config::new("t2", vec![], 0, 0);
        store.add(t1.clone()).unwrap();
        store.add(t2.clone()).unwrap();
        assert_eq!(
            store
                .add(Config::new("t1", vec![], 0, 0))
                .unwrap_err()
                .kind(),
            ErrorKind::TableExists
        );
        assert_eq!(store.lookup_by_name("t1").unwrap(), t1);
        assert!(store.lookup_by_name("t3").is_none());
        assert_eq!(store.lookup_by_id(t2.id).unwrap(), t2);
        let missing = new_id();
        let e = store.lookup_by_id(missing).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TableNotFound);
        assert_eq!(e.to_string(), format!("{missing}: table not found"));

        let e = store.rename(t1.id, "t2").unwrap_err();
        assert_eq!(
            (e.kind(), e.to_string()),
            (ErrorKind::TableExists, "t2: table already exists".into())
        );
        store.rename(t1.id, "t3").unwrap();
        // The store itself rejects folder conflicts, as only its checks
        // are atomic with the change.
        for name in ["t2/x", "t2/x/y"] {
            let e = store.add(Config::new(name, vec![], 0, 0)).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::FolderConflict);
            let e = store.rename(t1.id, name).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::FolderConflict);
        }
        store.rename(t1.id, "t3/x").unwrap();
        let e = store.add(Config::new("t3", vec![], 0, 0)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::FolderConflict);
        store.rename(t1.id, "t3").unwrap();
        let names: Vec<_> = store.all().unwrap().into_iter().map(|c| c.name).collect();
        assert_eq!(names, ["t2", "t3"]);
        assert_eq!(store.lookup_by_id(t1.id).unwrap().name, "t3");

        // Removing by a stale config: the name now belongs to another ID.
        let mut stale = t2.clone();
        stale.name = "t3".into();
        assert_eq!(
            store.remove(&stale).unwrap_err().to_string(),
            format!("t3: table \"{}\" renamed during removal", t2.id)
        );
        store.remove(&t2).unwrap();
        let e = store.remove(&t2).unwrap_err();
        assert_eq!(
            (e.kind(), e.to_string()),
            (
                ErrorKind::TableNotFound,
                format!("{}: table not found", t2.id)
            )
        );
        let reopened = Store::open(engine, Uri::parse("/lake/tables").unwrap()).unwrap();
        assert_eq!(reopened.all().unwrap().len(), 1);
    }
}

//! A table's branches: their configs, kept in the journal
//! `<table-id>/branches/` (Go's `db/branches`).

use std::sync::Arc;

use superdb::{Marshal, Marshaler, Timestamp, Type, Value};
use superdb_dag::Uuid;
use superdb_sio::go_quote;

use crate::error::{Error, ErrorKind, Result};
use crate::journal::{self, Constraint, Entry, Fields, Id, Store as JournalStore};
use crate::storage::{Engine, Uri};

/// A branch's config (Go's `branches.Config`), which marshals as
/// `branches.Config`.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// When the branch was made or last moved.
    pub ts: Timestamp,
    pub name: String,
    /// The branch's commit, which is the nil UUID for a new table's main
    /// branch until something is committed to it.
    pub commit: Uuid,
}

impl Config {
    /// A config for branch `name` at `commit`, made now (Go's
    /// `NewConfig`).
    pub fn new(name: &str, commit: Uuid) -> Config {
        Config {
            ts: journal::now(),
            name: name.to_string(),
            commit,
        }
    }
}

impl Marshal for Config {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type_record(vec![
            ("ts", Type::TIMESTAMP),
            ("name", Type::STRING),
            ("commit", Type::UUID),
        ])
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![
            ("ts", Value::Timestamp(self.ts.0)),
            ("name", Value::String(self.name.clone())),
            ("commit", Value::Uuid(self.commit.0)),
        ])
    }
    fn go_type() -> Option<superdb::marshal::GoType> {
        journal::go_type("Config", "superdb.ai/db/branches")
    }
}

impl Entry for Config {
    fn key(&self) -> &str {
        &self.name
    }

    fn decode(v: &Value) -> Result<Config> {
        let f = Fields::new(v, "branches.Config")?;
        Ok(Config {
            ts: f.ts("ts")?,
            name: f.string("name")?,
            commit: f.uuid("commit")?,
        })
    }
}

/// A table's branch configs (Go's `branches.Store`).
pub struct Store {
    store: JournalStore<Config>,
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

    /// Every branch, by name (Go's `All`, in map order).
    pub fn all(&self) -> Result<Vec<Config>> {
        self.store.all()
    }

    /// The branch named `name` (Go's `LookupByName`), failing with
    /// [`ErrorKind::BranchNotFound`], also when the store can't be read,
    /// as in Go.
    pub fn lookup_by_name(&self, name: &str) -> Result<Config> {
        self.all()
            .ok()
            .and_then(|list| list.into_iter().find(|c| c.name == name))
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::BranchNotFound,
                    format!("{}: branch not found", go_quote(name.as_bytes())),
                )
            })
    }

    /// Adds a branch, failing with [`ErrorKind::KeyExists`] if its name
    /// is taken (Go's `Add`).
    pub fn add(&self, config: Config) -> Result<()> {
        self.store.insert(config)
    }

    /// Replaces the branch of `config`'s name if `c` (if any) accepts the
    /// old one (Go's `Update`).
    pub fn update(&self, config: Config, c: Option<Constraint<Config>>) -> Result<()> {
        self.store.update(config, c)
    }

    /// [`Store::update`], whose retries stop once `canceled` gives an
    /// error.
    pub fn update_canceling(
        &self,
        config: Config,
        c: Option<Constraint<Config>>,
        canceled: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        self.store.update_canceling(config, c, canceled)
    }

    /// Removes the branch `config` names, if it's still at `config`'s
    /// commit (Go's `Remove`); otherwise someone moved the branch
    /// meanwhile, and the removal fails.
    pub fn remove(&self, config: &Config) -> Result<()> {
        let commit = config.commit;
        match self
            .store
            .delete(&config.name, Some(&|c: &Config| c.commit == commit))
        {
            Err(e) if e.kind() == ErrorKind::NoSuchKey => Err(Error::new(
                ErrorKind::BranchNotFound,
                format!("{}: branch not found", config.name),
            )),
            Err(e) if e.kind() == ErrorKind::Constraint => Err(Error::new(
                ErrorKind::Constraint,
                format!(
                    "{}: branch at commit {commit} operated on during removal.. aborted",
                    go_quote(config.name.as_bytes())
                ),
            )),
            r => r,
        }
    }

    /// Drops the journal's entries before `at` (Go's `TruncateHistory`).
    pub fn truncate_history(&self, at: Id) -> Result<()> {
        self.store.move_tail(at)
    }

    /// The position of the newest journal entry that adds or updates a
    /// branch for which `f` is true, or of the tail if none does (Go's
    /// `EntryWhere`, whose comment says it gives [`journal::NIL`] then;
    /// it gives the last position it looked at).
    pub fn entry_where(&self, mut f: impl FnMut(&Config) -> bool) -> Result<Id> {
        let mut at = journal::NIL;
        self.store.walk_entries(|id, entries| {
            at = id;
            entries.iter().any(&mut f)
        })?;
        Ok(at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marshals_as_go() {
        let c = Config {
            ts: Timestamp(1_797_440_627_972_701_000),
            name: "main".into(),
            commit: Uuid::default(),
        };
        let v = journal::marshal(&journal::marshaler(), &c).unwrap();
        let text = format!("{v}");
        let want = "{ts:2026-12-16T17:03:47.972701Z,name:\"main\",\
             commit:00000000-0000-0000-0000-000000000000}::superdb.ai/db/branches.Config@h";
        assert!(text.starts_with(want), "{text}");
        assert_eq!(Config::decode(&v).unwrap(), c);
    }

    #[test]
    fn store() {
        let engine = std::sync::Arc::new(crate::storage::MockEngine::new());
        let store = Store::create(engine, Uri::parse("/t/branches").unwrap()).unwrap();
        let main = Config::new("main", Uuid::default());
        store.add(main.clone()).unwrap();
        store.add(Config::new("dev", Uuid([1; 16]))).unwrap();
        assert_eq!(store.lookup_by_name("main").unwrap(), main);
        let e = store.lookup_by_name("x").unwrap_err();
        assert_eq!(
            (e.kind(), e.to_string()),
            (ErrorKind::BranchNotFound, "\"x\": branch not found".into())
        );
        let moved = Config::new("main", Uuid([2; 16]));
        let at = |c: &Config| c.commit == Uuid::default();
        store.update(moved.clone(), Some(&at)).unwrap();
        assert_eq!(
            store.update(moved.clone(), Some(&at)).unwrap_err().kind(),
            ErrorKind::Constraint
        );
        // Removing at the old commit fails: someone moved the branch.
        assert_eq!(
            store.remove(&main).unwrap_err().to_string(),
            "\"main\": branch at commit 00000000-0000-0000-0000-000000000000 \
             operated on during removal.. aborted"
        );
        store.remove(&moved).unwrap();
        assert_eq!(
            store.remove(&moved).unwrap_err().to_string(),
            "main: branch not found"
        );

        // Entries 1 main, 2 dev, 3 main moved, 4 main removed.
        assert_eq!(store.entry_where(|c| c.commit == Uuid([1; 16])).unwrap(), 2);
        assert_eq!(store.entry_where(|c| c.commit == Uuid([2; 16])).unwrap(), 3);
        assert_eq!(store.entry_where(|_| false).unwrap(), 1);
        store.truncate_history(3).unwrap();
        let names: Vec<_> = store.all().unwrap().into_iter().map(|c| c.name).collect();
        assert_eq!(names, ["dev"]);
        assert_eq!(store.entry_where(|_| false).unwrap(), 3);
    }
}

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use superdb::Timestamp;
use superdb::sup::Reader;
use superdb_runtime::context::Context;
use superdb_sio::goerr;

use crate::manifest::{reserved_name, valid_name};
use crate::path::{create, mkdir_all, to_string};
use crate::semver::{Constraint, compare_versions, valid_version};
use crate::{Result, quote};

const HOME_ENV: &str = "SUPER_HOME";

fn home_dir() -> Result<PathBuf> {
    match std::env::var(HOME_ENV) {
        Ok(dir) if !dir.is_empty() => Ok(superdb_sio::uri::go_abs(&dir).into()),
        _ => match superdb_sio::home_dir() {
            Some(dir) => Ok(dir.join(".super")),
            None => Err(format!("cannot locate home directory (set {HOME_ENV})")),
        },
    }
}

/// The package cache in the packages directory of a SuperDB home directory.
/// The cache holds an index (index.sup) and a copy of each installed version
/// of a package in name/version.
#[derive(Clone, Debug)]
pub struct Cache {
    dir: PathBuf,
}

impl Cache {
    pub fn new(dir: PathBuf) -> Cache {
        Cache { dir }
    }

    /// Returns the cache in the user's SuperDB home directory.
    pub fn open() -> Result<Cache> {
        Ok(Cache::new(home_dir()?.join("packages")))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn index_path(&self) -> PathBuf {
        self.dir.join("index.sup")
    }

    /// Locks the cache's index, which a process changes only while holding
    /// the lock, waiting for another holder unless `ctx` is canceled.  Dropping the
    /// result unlocks it.
    pub(crate) fn lock(&self, ctx: &Context) -> Result<File> {
        mkdir_all(&self.dir)?;
        let path = self.dir.join("index.lock");
        let file = create(
            OpenOptions::new().read(true).write(true).create(true),
            &path,
        )?;
        loop {
            ctx.err().map_err(|e| e.to_string())?;
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(TryLockError::WouldBlock) => {
                    // Returns early if ctx is canceled.
                    let _ = ctx.done().recv_timeout(Duration::from_millis(50));
                }
                Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(TryLockError::Error(e)) => return Err(goerr::path_error("lock", &path, &e)),
            }
        }
    }

    pub(crate) fn package_dir(&self, name: &str, version: &str) -> PathBuf {
        self.dir.join(name).join(version)
    }

    /// Reads the cache's index.  A missing index is empty.
    pub fn load_index(&self) -> Result<Index> {
        let path = self.index_path();
        let b = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Index::default()),
            Err(e) => return Err(goerr::path_error("open", &path, &e)),
        };
        let mut ix = Index::default();
        for val in Reader::new(&superdb::Context::new(), b.as_slice()) {
            let mut e = val
                .map_err(|e| e.to_string())
                .and_then(|v| superdb::from_value::<Entry>(&v).map_err(|e| e.to_string()))
                .map_err(|e| format!("{}: {e}", path.display()))?;
            if reserved_name(&e.name) {
                // The name was reserved after the package was installed.
                continue;
            }
            if !valid_name(&e.name) || !valid_version(&e.version) {
                return Err(format!(
                    "{}: invalid entry for {} version {}",
                    path.display(),
                    quote(&e.name),
                    quote(&e.version)
                ));
            }
            if !e.linked {
                e.path = to_string(&self.package_dir(&e.name, &e.version));
            }
            ix.entries.push(e);
        }
        ix.sort();
        Ok(ix)
    }

    /// Writes `ix` to the cache's index, replacing it atomically.
    pub(crate) fn save_index(&self, ix: &Index) -> Result<()> {
        mkdir_all(&self.dir)?;
        let mut text = String::new();
        for e in &ix.entries {
            let mut e = e.clone();
            if !e.linked {
                e.path.clear();
            }
            let val = superdb::to_value_untyped(&e).map_err(|e| e.to_string())?;
            text += &superdb::sup::format_value(&val);
            text.push('\n');
        }
        superdb_db::storage::replace_file(self.index_path(), 0o644, |w| {
            w.write_all(text.as_bytes())
                .map_err(|e| superdb_db::Error::other(e.to_string()))
        })
        .map_err(|e| e.to_string())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Entry {
    pub name: String,
    pub version: String,
    /// The canonical form of the source the package was fetched from.
    pub source: String,
    /// The package's directory: its copy in the cache or, if it's linked, its
    /// source directory.  Only the path of a linked package is stored in the
    /// index so that the cache may be moved.
    pub path: String,
    /// The commit or revision fetched from a remote source.
    pub sha: String,
    pub fetched: Timestamp,
    pub linked: bool,
}

impl std::fmt::Display for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.name, self.version)
    }
}

/// The installed packages, ordered by name and then version.
#[derive(Clone, Debug, Default)]
pub struct Index {
    pub(crate) entries: Vec<Entry>,
}

impl Index {
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    fn sort(&mut self) {
        self.entries.sort_by(|a, b| {
            let versions = || compare_versions(&a.version, &b.version);
            a.name.cmp(&b.name).then_with(versions)
        });
    }

    /// Returns the entry for the highest installed version of `name` that
    /// satisfies every constraint in `cs`.
    pub fn lookup(&self, name: &str, cs: &[Constraint]) -> Option<&Entry> {
        self.entries
            .iter()
            .rfind(|e| e.name == name && cs.iter().all(|c| c.matches(&e.version)))
    }

    /// Returns the entries for the installed versions of `name` that satisfy
    /// `c` in version order.
    pub fn select(&self, name: &str, c: &Constraint) -> Vec<Entry> {
        self.entries
            .iter()
            .filter(|e| e.name == name && c.matches(&e.version))
            .cloned()
            .collect()
    }

    pub(crate) fn find(&self, name: &str, version: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|e| e.name == name && e.version == version)
    }

    /// Adds `e`, replacing any entry for the same name and version.
    pub(crate) fn put(&mut self, e: Entry) {
        self.entries
            .retain(|old| (&old.name, &old.version) != (&e.name, &e.version));
        self.entries.push(e);
        self.sort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::write_files;

    fn entry(name: &str) -> String {
        format!(
            "{{name:\"{name}\",version:\"1.0.0\",source:\"\",path:\"\",sha:\"\",fetched:2026-01-01T00:00:00Z,linked:false}}\n"
        )
    }

    fn cache(index: &str) -> (tempfile::TempDir, Cache) {
        let dir = tempfile::tempdir().unwrap();
        write_files(dir.path(), &[("index.sup", index)]);
        let cache = Cache::new(dir.path().to_path_buf());
        (dir, cache)
    }

    #[test]
    fn load_index_skips_reserved_name() {
        let (_dir, c) = cache(&(entry("this") + &entry("geo")));
        let ix = c.load_index().unwrap();
        let names: Vec<_> = ix.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["geo"]);
    }

    #[test]
    fn load_index_rejects_invalid_entry() {
        let (_dir, c) = cache(&entry(".."));
        let err = c.load_index().unwrap_err();
        assert!(
            err.contains(r#"invalid entry for ".." version "1.0.0""#),
            "{err}"
        );
    }

    #[test]
    fn index_format() {
        // The format of entries written by earlier versions of super.
        let text = entry("geo");
        let (_dir, c) = cache(&text);
        let ix = c.load_index().unwrap();
        c.save_index(&ix).unwrap();
        assert_eq!(std::fs::read_to_string(c.index_path()).unwrap(), text);
    }
}

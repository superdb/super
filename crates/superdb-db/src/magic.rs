//! The file that marks a directory as a lake, `superdb.bsup`, and its
//! version (Go's `db.Magic` and `Root.writeMagic` and `readMagic` in
//! `db/root.go`).

use superdb::{Marshal, Marshaler, Type, Value, bsup};
use superdb_sio::go_quote;

use crate::error::{Error, Result};
use crate::journal::{self, Fields};
use crate::storage::{self, Engine, Uri};

/// The version of the lake's layout (Go's `db.Version`).
pub const VERSION: i64 = 10;

/// The name of the magic file in the lake's root (Go's `db.MagicFile`).
pub const MAGIC_FILE: &str = "superdb.bsup";

/// The magic string (Go's `db.MagicString`).
pub const MAGIC_STRING: &str = "SUPERDB";

/// The directory of the tables journal in the lake's root (Go's
/// `db.TablesTag`).
pub const TABLES_TAG: &str = "tables";

/// The magic file's value (Go's `db.Magic`), `{magic:string,version:int64}`
/// named `db.Magic`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Magic {
    pub magic: String,
    pub version: i64,
}

impl Marshal for Magic {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type_record(vec![("magic", Type::STRING), ("version", Type::INT64)])
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![
            ("magic", Value::String(self.magic.clone())),
            ("version", Value::Int64(self.version)),
        ])
    }
    fn go_type() -> Option<superdb::marshal::GoType> {
        journal::go_type("Magic", "superdb.ai/db")
    }
}

fn corrupt(msg: impl std::fmt::Display) -> Error {
    Error::other(format!("corrupt database version file: {msg}"))
}

/// Writes the magic file of the lake at `root`, failing if there is one
/// (Go's `writeMagic`).  Of concurrent inits of one lake, Go's lose with
/// "file exists"; here they all succeed.
pub fn write_magic(engine: &dyn Engine, root: &Uri) -> Result<()> {
    if read_magic(engine, root).is_ok() {
        return Err(Error::other("database already exists"));
    }
    let magic = Magic {
        magic: MAGIC_STRING.to_string(),
        version: VERSION,
    };
    let v = journal::marshal(&journal::marshaler(), &magic)?;
    // A retried write that finds its own magic file is a success (see
    // storage::put_once).  The file is the same for every lake, so a
    // concurrent init's file passes too; either way the lake exists as
    // asked.
    storage::put_once(engine, &root.join(MAGIC_FILE), &journal::to_bsup(&[v])?)
}

/// Reads and checks the magic file of the lake at `root` (Go's
/// `readMagic`).  A missing file is [`ErrorKind::NotExist`].
///
/// An empty file is an error; Go panics on one (port/DIVERGENCES.md).
///
/// [`ErrorKind::NotExist`]: crate::ErrorKind::NotExist
pub fn read_magic(engine: &dyn Engine, root: &Uri) -> Result<Magic> {
    let b = storage::get(engine, &root.join(MAGIC_FILE))?;
    if let Some((major, minor)) = bsup::incompatible_version(&b) {
        return Err(Error::other(format!(
            "database was written by an incompatible version of SuperDB (BSUP {major}.{minor}, \
             expected {}.{})",
            bsup::VERSION_MAJOR,
            bsup::VERSION_MINOR
        )));
    }
    let vals = journal::from_bsup(&b)?;
    let val = match vals.as_slice() {
        [] => return Err(corrupt("no value")),
        [v] => v,
        [_, second, ..] => return Err(corrupt(format!("more than one value at {second}"))),
    };
    let magic = decode(val)?;
    if magic.magic != MAGIC_STRING {
        return Err(corrupt(format!(
            "magic {} should be {}",
            go_quote(magic.magic.as_bytes()),
            go_quote(MAGIC_STRING.as_bytes())
        )));
    }
    if magic.version != VERSION {
        return Err(Error::other(format!(
            "unsupported database version: found version {} while expecting {VERSION}",
            magic.version
        )));
    }
    Ok(magic)
}

/// Reads a [`Magic`] as Go's unmarshaler does: a missing field is its zero
/// value.
fn decode(v: &Value) -> Result<Magic> {
    let f =
        Fields::new(v, "db.Magic").map_err(|_| corrupt("cannot unmarshal value into Go struct"))?;
    let magic = match f.get("magic") {
        Ok(_) => f.string("magic").map_err(corrupt)?,
        Err(_) => String::new(),
    };
    let version = match f.get("version") {
        Ok(_) => f.int64("version").map_err(corrupt)?,
        Err(_) => 0,
    };
    Ok(Magic { magic, version })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::MockEngine;

    #[test]
    fn write_and_read() {
        let engine = MockEngine::new();
        let root = Uri::parse("/lake").unwrap();
        assert!(read_magic(&engine, &root).unwrap_err().is_not_exist());
        write_magic(&engine, &root).unwrap();
        let b = storage::get(&engine, &root.join(MAGIC_FILE)).unwrap();
        let v = &journal::from_bsup(&b).unwrap()[0];
        let v = format!("{v}");
        let want = "{magic:\"SUPERDB\",version:10}::superdb.ai/db.Magic@h";
        assert!(v.starts_with(want), "{v}");
        assert_eq!(read_magic(&engine, &root).unwrap().version, VERSION);
        assert_eq!(
            write_magic(&engine, &root).unwrap_err().to_string(),
            "database already exists"
        );
    }

    /// Go's errors for bad magic files, and an empty one, which Go panics
    /// on.
    #[test]
    fn bad_files() {
        let engine = MockEngine::new();
        let root = Uri::parse("/lake").unwrap();
        let sup = |s: &str| {
            let sctx = superdb::Context::new();
            let vals = superdb::sup::Reader::new(&sctx, s.as_bytes())
                .collect::<superdb::Result<Vec<_>>>()
                .unwrap();
            journal::to_bsup(&vals).unwrap()
        };
        let mut old = sup("{magic:\"SUPERDB\",version:9}");
        old[4..6].copy_from_slice(&(3u16 << 10).to_le_bytes());
        for (b, want) in [
            (
                old,
                "database was written by an incompatible version of SuperDB (BSUP 3.0, expected 0.34)",
            ),
            (Vec::new(), "corrupt database version file: no value"),
            (
                sup("{magic:\"SUPERDB\",version:10}{x:1}"),
                "corrupt database version file: more than one value at {x:1}",
            ),
            (
                sup("{magic:\"SUPERDX\",version:10}"),
                "corrupt database version file: magic \"SUPERDX\" should be \"SUPERDB\"",
            ),
            (
                sup("{magic:\"SUPERDB\",version:7}"),
                "unsupported database version: found version 7 while expecting 10",
            ),
            (
                sup("{version:10}"),
                "corrupt database version file: magic \"\" should be \"SUPERDB\"",
            ),
            (
                sup("1"),
                "corrupt database version file: cannot unmarshal value into Go struct",
            ),
        ] {
            storage::put(&engine, &root.join(MAGIC_FILE), &b).unwrap();
            assert_eq!(read_magic(&engine, &root).unwrap_err().to_string(), want);
        }
        storage::put(
            &engine,
            &root.join(MAGIC_FILE),
            &sup("{magic:\"SUPERDB\",version:10}"),
        )
        .unwrap();
        read_magic(&engine, &root).unwrap();
    }
}

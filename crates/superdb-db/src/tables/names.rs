//! Table names and the folders they make (Go's `db/tables/names.go`).
//!
//! A name is a sequence of segments separated by `/`, of which each but
//! the last names a folder, so a folder exists only while a table is in it.

use std::collections::BTreeMap;

use superdb_dag::Uuid;
use superdb_sio::go_quote;

use super::Config;
use crate::error::{Error, ErrorKind, Result};

/// Checks the rules for the name of a new or renamed table, failing with
/// [`ErrorKind::InvalidTableName`].
pub fn validate_name(name: &str) -> Result<()> {
    let reason = if name.is_empty() {
        "name is empty"
    } else if name == "HEAD" {
        "name is reserved"
    } else if name.starts_with('/') {
        "name begins with /"
    } else if name.ends_with('/') {
        "name ends with /"
    } else {
        let bad = name.split('/').find_map(|seg| match seg {
            "" => Some("name contains an empty segment (//)"),
            "." => Some("name contains a \".\" segment"),
            ".." => Some("name contains a \"..\" segment"),
            _ => None,
        });
        match bad {
            Some(reason) => reason,
            None => return Ok(()),
        }
    };
    Err(Error::new(
        ErrorKind::InvalidTableName,
        format!("invalid table name {}: {reason}", go_quote(name.as_bytes())),
    ))
}

/// Checks that a table can take `name` in a database with `tables`, which
/// are by name: that no table has it ([`ErrorKind::TableExists`]) and that
/// no table and folder would share a name ([`ErrorKind::FolderConflict`]).
///
/// `renaming` is the table that takes the name, if it isn't a new one.  It
/// doesn't conflict with its own new name, so `a` may become `a/b`.
pub(super) fn check_available(
    tables: &BTreeMap<String, Config>,
    name: &str,
    renaming: Option<Uuid>,
) -> Result<()> {
    if tables.contains_key(name) {
        return Err(Error::new(
            ErrorKind::TableExists,
            format!("{name}: table already exists"),
        ));
    }
    let other = |c: &Config| Some(c.id) != renaming;
    let conflict = |what: String| {
        Err(Error::new(
            ErrorKind::FolderConflict,
            format!("{name}: table and folder names conflict: {what}"),
        ))
    };
    let parent = name
        .match_indices('/')
        .find_map(|(i, _)| tables.get(&name[..i]).filter(|c| other(c)));
    if let Some(parent) = parent {
        return conflict(format!(
            "{} is a table so it cannot also be a folder",
            go_quote(parent.name.as_bytes())
        ));
    }
    let prefix = format!("{name}/");
    let child = tables
        .range(prefix.clone()..)
        .map(|(_, c)| c)
        .take_while(|c| c.name.starts_with(&prefix))
        .find(|c| other(c));
    if let Some(child) = child {
        return conflict(format!(
            "{} is a folder (it contains table {})",
            go_quote(prefix.as_bytes()),
            go_quote(child.name.as_bytes())
        ));
    }
    Ok(())
}

/// Whether the table `name` is in `folder` or a folder beneath it.
pub fn is_in_folder(name: &str, folder: &str) -> bool {
    !folder.is_empty()
        && name
            .strip_prefix(folder)
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(|rest| !rest.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_names() {
        for name in [
            "a",
            "a/b",
            "a/b/c",
            "a.b",
            "...",
            "a/.b",
            "a b/c",
            "HEADS",
            "a/HEAD",
            "it's",
            "é/ü",
            "01a119bb-45ea-7d50-999a-d46d8e4acb64",
        ] {
            validate_name(name).unwrap();
        }
        for (name, reason) in [
            ("", "name is empty"),
            ("HEAD", "name is reserved"),
            ("/", "name begins with /"),
            ("/a", "name begins with /"),
            ("//", "name begins with /"),
            ("a/", "name ends with /"),
            ("a//b", "name contains an empty segment (//)"),
            (".", "name contains a \".\" segment"),
            ("..", "name contains a \"..\" segment"),
            ("./a", "name contains a \".\" segment"),
            ("a/.", "name contains a \".\" segment"),
            ("a/../b", "name contains a \"..\" segment"),
        ] {
            let e = validate_name(name).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::InvalidTableName);
            assert_eq!(
                e.to_string(),
                format!("invalid table name \"{name}\": {reason}")
            );
        }
    }

    fn tables(names: &[&str]) -> BTreeMap<String, Config> {
        names
            .iter()
            .map(|n| (n.to_string(), Config::new(n, vec![], 0, 0)))
            .collect()
    }

    #[test]
    fn checks_conflicts() {
        // "a-" and "a0" sort on either side of "a/".
        let t = tables(&["foo", "a/b", "a/c/d", "a-", "a0", "p/q/r", "p/q/s"]);
        let is_table = |t: &str| format!("\"{t}\" is a table so it cannot also be a folder");
        let is_folder =
            |f: &str, t: &str| format!("\"{f}\" is a folder (it contains table \"{t}\")");
        for (name, renaming, want) in [
            ("bar", None, None),
            ("fo", None, None),
            ("foo2", None, None),
            ("a/e", None, None),
            ("p/q/t", None, None),
            ("foo/bar", None, Some(is_table("foo"))),
            ("foo/bar/baz", None, Some(is_table("foo"))),
            ("a/b/c", None, Some(is_table("a/b"))),
            ("a", None, Some(is_folder("a/", "a/b"))),
            ("a/c", None, Some(is_folder("a/c/", "a/c/d"))),
            ("p", None, Some(is_folder("p/", "p/q/r"))),
            // A table may move into a folder named after itself and back,
            // but not if another table is in the way.
            ("foo/bar", Some("foo"), None),
            ("a/b/c", Some("a/b"), None),
            ("a/c", Some("a/c/d"), None),
            ("a", Some("a/b"), Some(is_folder("a/", "a/c/d"))),
            ("p/q", Some("p/q/r"), Some(is_folder("p/q/", "p/q/s"))),
            ("foo/bar", Some("a/b"), Some(is_table("foo"))),
        ] {
            let renaming = renaming.map(|n| t[n].id);
            match (check_available(&t, name, renaming), want) {
                (Ok(()), None) => {}
                (Err(e), Some(want)) => {
                    assert_eq!(e.kind(), ErrorKind::FolderConflict);
                    assert_eq!(
                        e.to_string(),
                        format!("{name}: table and folder names conflict: {want}")
                    );
                }
                (got, want) => panic!("{name}: got {got:?}, want {want:?}"),
            }
        }
        for renaming in [None, Some(t["foo"].id)] {
            let e = check_available(&t, "foo", renaming).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::TableExists);
        }
    }

    #[test]
    fn folders() {
        for (name, folder, want) in [
            ("n/a", "n", true),
            ("n/a/b", "n", true),
            ("n/a/b", "n/a", true),
            ("n", "n", false),
            ("n2/a", "n", false),
            ("m/n/x", "n", false),
            ("n/a", "n/a", false),
            // Names made before the rules aren't in the folder they
            // look like.
            ("n/", "n", false),
            ("/a", "", false),
            ("a", "", false),
        ] {
            assert_eq!(is_in_folder(name, folder), want, "{name} in {folder}");
        }
    }
}

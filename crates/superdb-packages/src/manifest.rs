use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use superdb::Value;
use superdb_sio::goerr;

use crate::path::{join_slash, local_slash_path};
use crate::semver::valid_version;
use crate::{Result, quote};

pub const MANIFEST_FILE: &str = "package.sup";

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Manifest {
    /// A path that begins with a host (e.g., acme.com/geo), which is the scope
    /// of the package's types.
    pub name: String,
    pub version: String,
    pub description: String,
    /// Slash-separated paths relative to the package root.
    pub scripts: Vec<String>,
}

/// Reports whether `name` may name an installed package.  Such a name is an
/// identifier that the parser doesn't take as "this" or a literal so that a
/// query may refer to its members as name.member.
pub fn valid_name(name: &str) -> bool {
    !reserved_name(name)
        && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub(crate) fn reserved_name(name: &str) -> bool {
    ["true", "false", "null", "none", "missing"]
        .iter()
        .any(|r| name.eq_ignore_ascii_case(r))
        || ["this", "NaN", "Inf"].contains(&name)
}

pub(crate) fn invalid_name_error(name: &str) -> String {
    let name_text = quote(name);
    if reserved_name(name) {
        format!("package name {name_text} is reserved")
    } else {
        format!("package name {name_text} is not an identifier")
    }
}

impl Manifest {
    pub fn read(dir: &Path) -> Result<Manifest> {
        let path = dir.join(MANIFEST_FILE);
        let b = std::fs::read(&path).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => format!(
                "{}: no {MANIFEST_FILE} found (a package directory must contain one)",
                dir.display()
            ),
            _ => goerr::path_error("open", &path, &e),
        })?;
        String::from_utf8(b)
            .map_err(|e| e.utf8_error().to_string())
            .and_then(|text| Manifest::parse(&text))
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Manifest> {
        let val =
            superdb::sup::parse_value(&superdb::Context::new(), text).map_err(|e| e.to_string())?;
        if !matches!(val.under(), Value::Record(_)) {
            return Err("manifest must be a record".into());
        }
        let m: Manifest =
            superdb::from_value(&val).map_err(|e| format!("malformed manifest: {e}"))?;
        m.validate()?;
        Ok(m)
    }

    /// The last element of the name, which names the package in the package
    /// cache and in queries unless it's installed under another name.
    pub fn short_name(&self) -> &str {
        self.name.rsplit('/').next().unwrap_or_default()
    }

    fn validate(&self) -> Result<()> {
        if self.name.is_empty() {
            return Err("manifest has no name".into());
        }
        if superdb::check_scope(&self.name).is_err() || !self.name.contains('/') {
            return Err(format!(
                "package name {} must be a path that begins with a host (e.g., acme.com/geo)",
                quote(&self.name)
            ));
        }
        if !valid_name(self.short_name()) {
            return Err(invalid_name_error(self.short_name()));
        }
        if self.version.is_empty() {
            return Err("manifest has no version".into());
        }
        if !valid_version(&self.version) {
            return Err(format!(
                "package version {} is not of the form MAJOR.MINOR.PATCH",
                quote(&self.version)
            ));
        }
        if self.scripts.is_empty() {
            return Err("manifest has no scripts".into());
        }
        match self.scripts.iter().find(|s| !local_slash_path(s)) {
            Some(s) => Err(format!(
                "script path {} must be a relative path within the package",
                quote(s)
            )),
            None => Ok(()),
        }
    }

    /// Returns the paths of the scripts of the package in `dir` in the order
    /// listed in the manifest, which is the order they're compiled.  It is an
    /// error if a script doesn't exist.
    pub fn script_paths(&self, dir: &Path) -> Result<Vec<PathBuf>> {
        let paths: Vec<PathBuf> = self.scripts.iter().map(|s| join_slash(dir, s)).collect();
        let name = self.short_name();
        for p in &paths {
            let m = std::fs::metadata(p)
                .map_err(|e| format!("package {name}: {}", goerr::path_error("stat", p, &e)))?;
            if !m.is_file() {
                return Err(format!(
                    "package {name}: script {} is not a regular file",
                    p.display()
                ));
            }
        }
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp_package;

    #[test]
    fn parse() {
        let m = Manifest::parse(
            r#"{name:"acme.com/geo",version:"1.2.3",description:"geometry",scripts:["a.spq","lib/b.spq"],demo:{tables:[]}}"#,
        );
        let expected = Manifest {
            name: "acme.com/geo".into(),
            version: "1.2.3".into(),
            description: "geometry".into(),
            scripts: vec!["a.spq".into(), "lib/b.spq".into()],
        };
        assert_eq!(m, Ok(expected));
        for (text, msg) in [
            ("1", "manifest must be a record"),
            (r#"{version:"1.0.0"}"#, "manifest has no name"),
            (
                r#"{name:"geo",version:"1.0.0"}"#,
                r#"package name "geo" must be a path that begins with a host (e.g., acme.com/geo)"#,
            ),
            (
                r#"{name:"acme.com",version:"1.0.0"}"#,
                r#"package name "acme.com" must be a path that begins with a host (e.g., acme.com/geo)"#,
            ),
            (
                r#"{name:"acme.com/a-b",version:"1.0.0"}"#,
                r#"package name "a-b" is not an identifier"#,
            ),
            (
                r#"{name:"acme.com/this",version:"1.0.0"}"#,
                r#"package name "this" is reserved"#,
            ),
            (
                r#"{name:"acme.com/Null",version:"1.0.0"}"#,
                r#"package name "Null" is reserved"#,
            ),
            (
                r#"{name:"acme.com/NaN",version:"1.0.0"}"#,
                r#"package name "NaN" is reserved"#,
            ),
            (r#"{name:"acme.com/geo"}"#, "manifest has no version"),
            (
                r#"{name:"acme.com/geo",version:"1.0"}"#,
                r#"package version "1.0" is not of the form MAJOR.MINOR.PATCH"#,
            ),
            (
                r#"{name:"acme.com/geo",version:"1.0.0"}"#,
                "manifest has no scripts",
            ),
            (
                r#"{name:"acme.com/geo",version:"1.0.0",scripts:[]}"#,
                "manifest has no scripts",
            ),
            (
                r#"{name:"acme.com/geo",version:"1.0.0",scripts:["../x.spq"]}"#,
                r#"script path "../x.spq" must be a relative path within the package"#,
            ),
            (
                r#"{name:"acme.com/geo",version:"1.0.0",scripts:["/x.spq"]}"#,
                r#"script path "/x.spq" must be a relative path within the package"#,
            ),
            (
                r#"{name:"acme.com/geo",version:"1.0.0",scripts:["a/./b.spq"]}"#,
                r#"script path "a/./b.spq" must be a relative path within the package"#,
            ),
        ] {
            assert_eq!(Manifest::parse(text), Err(msg.to_string()), "{text}");
        }
        let err = Manifest::parse(r#"{name:1,version:"1.0.0"}"#).unwrap_err();
        assert!(err.starts_with("malformed manifest: "), "{err}");
    }

    #[test]
    fn script_paths() {
        let tmp = temp_package(&[("src/a.spq", ""), ("x.spq", "")]);
        let dir = tmp.path();
        let mut m = Manifest {
            name: "acme.com/geo".into(),
            scripts: vec!["x.spq".into(), "src/a.spq".into()],
            ..Default::default()
        };
        assert_eq!(
            m.script_paths(dir),
            Ok(vec![dir.join("x.spq"), dir.join("src").join("a.spq")])
        );
        for (script, msg) in [
            ("missing.spq", "package geo: stat "),
            ("src", "is not a regular file"),
        ] {
            m.scripts = vec![script.into()];
            let err = m.script_paths(dir).unwrap_err();
            assert!(err.contains(msg), "{err}");
        }
    }
}

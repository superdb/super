use std::path::Path;
use std::sync::Arc;

use superdb_runtime::context::Context;
use tempfile::TempDir;

use crate::{Cache, Installer};

pub fn write_files(dir: &Path, files: &[(&str, &str)]) {
    for (name, text) in files {
        let p = crate::path::join_slash(dir, name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
}

pub fn temp_package(files: &[(&str, &str)]) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    write_files(dir.path(), files);
    dir
}

/// A temporary directory holding a package named geo of the given version,
/// whose script has the given text.
pub fn temp_geo(version: &str, text: &str) -> TempDir {
    temp_package(&[
        ("package.sup", &manifest("geo", version)),
        ("src/geo.spq", text),
    ])
}

/// The manifest of a package whose script is src/name.spq.
pub fn manifest(name: &str, version: &str) -> String {
    format!("{{name:\"acme.com/{name}\",version:\"{version}\",scripts:[\"src/{name}.spq\"]}}")
}

pub fn read(p: impl AsRef<Path>) -> String {
    std::fs::read_to_string(p).unwrap()
}

pub fn str(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// An installer with an empty cache in the returned directory.
pub fn installer() -> (TempDir, Installer<'static>) {
    let dir = tempfile::tempdir().unwrap();
    let cache = Cache::new(dir.path().join("packages"));
    (dir, Installer::new(cache))
}

pub fn ctx() -> Arc<Context> {
    Context::new(superdb::Context::new())
}

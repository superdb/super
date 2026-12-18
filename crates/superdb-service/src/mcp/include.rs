//! The query tool's include files (Go's `include.go`).

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use superdb_compiler::srcfiles::Input;

use super::json::{self, J, Node};
use super::{Server, ToolError, invalid_args};

/// Bounds the number of include files listed in the server's instructions
/// and the include argument's description.
const MAX_LISTED_INCLUDES: usize = 50;

/// Decodes the include argument of the query tool (Go's
/// `includeArg.UnmarshalJSON`): an array of file names or, for clients
/// whose forms make arrays awkward (e.g., n8n), a string of file names
/// separated by commas.  `raw` is a valid JSON value.
pub(super) fn parse_include_arg(raw: &[u8]) -> Result<Vec<String>, String> {
    const MSG: &str = "include must be an array of strings or a string";
    let node = json::parse(raw).map_err(|_| MSG.to_string())?;
    match &node {
        // null unmarshals into a string without error.
        Node::Null(_) => Ok(Vec::new()),
        Node::String(_) => {
            let s = json::unquote(raw);
            Ok(s.split(',')
                .map(|name| String::from_utf8_lossy(json::trim_space(name.as_bytes())).into_owned())
                .filter(|name| !name.is_empty())
                .collect())
        }
        Node::Array(elems, _) => elems
            .iter()
            .map(|e| match e {
                // null leaves an element empty.
                Node::Null(_) => Ok(String::new()),
                Node::String(_) => {
                    let (a, b) = e.span();
                    Ok(json::unquote(&raw[a..b]))
                }
                _ => Err(MSG.to_string()),
            })
            .collect(),
        _ => Err(MSG.to_string()),
    }
}

impl Server {
    /// Go's `includeSchema`.
    pub(super) fn include_schema(&self) -> J {
        let mut desc = r#"SuperSQL source files on the server whose text precedes the query in the
order given, e.g., ["common.spq"], so the query may use the constants, functions,
and operators they declare.  The names are relative to the server's include
directory.  A string of names separated by commas is also accepted."#
            .to_string();
        let mut items = vec![("type".to_string(), J::str("string"))];
        let files = self.include_files();
        if !files.is_empty() {
            desc.push_str(&format!("  The include files are {}.", files.join(", ")));
            // Listing the files as the items' enum lets a client offer
            // them as choices (e.g., n8n prefills the argument with the
            // first).  The list is a snapshot, so a client sees a file
            // added later when it lists the tools again.
            items.push(("enum".into(), J::strs(&files)));
        }
        J::Obj(vec![
            ("type".into(), J::str("array")),
            ("items".into(), J::Obj(items).sorted()),
            ("description".into(), J::Str(desc)),
        ])
        .sorted()
    }

    /// Go's `includeFiles`: the names of the .spq files in the include
    /// directory and its subdirectories, sorted, or none if there are none
    /// or there are more than [`MAX_LISTED_INCLUDES`].  Files with other
    /// names may still be included.
    pub(super) fn include_files(&self) -> Vec<String> {
        let dir = Path::new(&self.opts.include_dir);
        let mut files = Vec::new();
        // Go's filepath.WalkDir, which visits entries in lexical order and
        // doesn't follow symbolic links (not even the root's).
        let Ok(meta) = std::fs::symlink_metadata(dir) else {
            return files;
        };
        if meta.is_dir() {
            walk(dir, "", &mut files);
        }
        if files.len() > MAX_LISTED_INCLUDES {
            return Vec::new();
        }
        files.sort();
        files
    }

    /// Go's `includeInputs`: the source inputs of the include files named
    /// by `names`.  A file must be in the include directory: a name that
    /// is absolute, contains "..", or resolves (e.g., via a symbolic link)
    /// outside the directory is rejected so a client can't read other
    /// files on the server (e.g., by way of a parse error's message).
    pub(super) fn include_inputs(&self, names: &[String]) -> Result<Vec<Input>, ToolError> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        if self.opts.include_dir.is_empty() {
            return Err(invalid_args(
                "include is not available since the server has no include directory",
            ));
        }
        let mut inputs = Vec::new();
        for name in names {
            let q = superdb_sio::go_quote(name.as_bytes());
            if !is_local(name) {
                return Err(invalid_args(format!(
                    "include {q} must be a relative path within the include directory"
                )));
            }
            match read_in_root(Path::new(&self.opts.include_dir), name) {
                Ok(text) => inputs.push(Input::Plain {
                    name: name.clone(),
                    text,
                }),
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    return Err(invalid_args(format!(
                        "include {q}: no such file in the include directory"
                    )));
                }
                // Don't reveal the server's file system beyond name.
                Err(_) => {
                    return Err(invalid_args(format!(
                        "include {q}: file can't be read from the include directory"
                    )));
                }
            }
        }
        Ok(inputs)
    }
}

/// Appends the .spq files under `dir` to `files` as paths relative to the
/// include directory (`rel` is `dir`'s), stopping once there are more than
/// [`MAX_LISTED_INCLUDES`].  It returns false to stop.
fn walk(dir: &Path, rel: &str, files: &mut Vec<String>) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return true;
    };
    let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        let Ok(ft) = e.file_type() else {
            continue;
        };
        if ft.is_file() && name.ends_with(".spq") {
            files.push(path.clone());
        }
        if files.len() > MAX_LISTED_INCLUDES {
            return false;
        }
        if ft.is_dir() && !walk(&e.path(), &path, files) {
            return false;
        }
    }
    true
}

/// Go's `filepath.IsLocal` (Unix): `path` is not empty, not absolute, and
/// doesn't escape its directory lexically.
fn is_local(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') {
        return false;
    }
    let mut depth = 0i64;
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => depth += 1,
        }
    }
    true
}

/// Go's `readInRoot`: the text of the regular file `name` in `dir`
/// (Go's `os.OpenInRoot`), which fails if `name` resolves, following
/// symbolic links, outside `dir`.
fn read_in_root(dir: &Path, name: &str) -> std::io::Result<String> {
    let root = dir.canonicalize()?;
    let path = resolve_in_root(&root, name)?;
    let meta = std::fs::metadata(&path)?;
    if !meta.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    let b = std::fs::read(&path)?;
    // Go keeps a file's bytes as they are where they aren't UTF-8; Rust's
    // source text is UTF-8, so such bytes become U+FFFD (see
    // DIVERGENCES.md).
    Ok(String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

/// Resolves `name` in `root`, a canonical directory, as Go's `os.Root`
/// does (`doInRoot` in Go's `os/root_openat.go`): components are walked
/// in order, each but the last must be a directory, a symbolic link is
/// replaced by its target (an absolute target escapes), a ".." restarts
/// the walk from the root with the components it removes deleted, and a
/// path ending in a slash must name a directory.  It returns the path of
/// the last component, which is not a symbolic link.
fn resolve_in_root(root: &Path, name: &str) -> std::io::Result<PathBuf> {
    const MAX_STEPS: usize = 255;
    const MAX_RESTARTS: usize = 8;
    // Go's rootMaxSymlinks.
    const MAX_SYMLINKS: usize = 8;
    let not_dir = || std::io::Error::from_raw_os_error(libc::ENOTDIR);
    let (mut parts, mut ends_in_slash) = split_path_in_root(name, &[], &[])?;
    let (mut i, mut steps, mut restarts, mut symlinks) = (0, 0, 0, 0);
    loop {
        steps += 1;
        if steps > MAX_STEPS && restarts > MAX_RESTARTS {
            return Err(std::io::Error::from_raw_os_error(libc::ENAMETOOLONG));
        }
        if parts[i] == ".." {
            // Delete the components the ".." components remove and start
            // over from the root.
            restarts += 1;
            let mut end = i + 1;
            while end < parts.len() && parts[end] == ".." {
                end += 1;
            }
            let count = end - i;
            if count > i {
                return Err(escapes());
            }
            parts.drain(i - count..end);
            if parts.is_empty() {
                parts.push(".".into());
            }
            i = 0;
            continue;
        }
        let mut path = root.to_path_buf();
        path.extend(&parts[..=i]);
        let last = i == parts.len() - 1;
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            symlinks += 1;
            if symlinks > MAX_SYMLINKS {
                return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
            }
            let target = std::fs::read_link(&path)?;
            let target = target.to_string_lossy();
            let (newparts, new_ends_in_slash) =
                split_path_in_root(&target, &parts[..i], &parts[i + 1..])?;
            if last && new_ends_in_slash {
                ends_in_slash = true;
            }
            // Go restarts from the root if a component already walked
            // changed; walking from the root again by path is the same.
            if newparts.len() < i || parts[..i] != newparts[..i] {
                i = 0;
            }
            parts = newparts;
            continue;
        }
        if last {
            if ends_in_slash && !meta.is_dir() {
                return Err(not_dir());
            }
            return Ok(path);
        }
        if !meta.is_dir() {
            return Err(not_dir());
        }
        i += 1;
    }
}

/// Go's `errPathEscapes`.
fn escapes() -> std::io::Error {
    std::io::Error::other("path escapes from parent")
}

/// Go's `splitPathInRoot` (Unix): the components of `s` between `prefix`
/// and `suffix`, with "." components removed except at the end (and
/// there too if a suffix follows), and whether `s` ends in a slash.  An
/// absolute `s` escapes the root.
fn split_path_in_root(
    s: &str,
    prefix: &[String],
    suffix: &[String],
) -> std::io::Result<(Vec<String>, bool)> {
    if s.is_empty() {
        return Err(std::io::Error::other("empty path"));
    }
    if s.starts_with('/') {
        return Err(escapes());
    }
    let mut parts = prefix.to_vec();
    let comps: Vec<&str> = s.split('/').filter(|c| !c.is_empty()).collect();
    let ends_in_slash = s.ends_with('/');
    for (k, c) in comps.iter().enumerate() {
        if *c == "." && k + 1 < comps.len() {
            continue;
        }
        parts.push(c.to_string());
    }
    if !suffix.is_empty() && parts.last().is_some_and(|p| p == ".") {
        parts.pop();
    }
    parts.extend_from_slice(suffix);
    Ok((parts, ends_in_slash))
}

/// Go's `CheckIncludeDir`: an error if `dir`, an include directory (see
/// [`super::Options::include_dir`]), is not empty and isn't a directory.
pub fn check_include_dir(dir: &str) -> Result<(), String> {
    if dir.is_empty() {
        return Ok(());
    }
    match std::fs::metadata(dir) {
        Err(e) => Err(format!(
            "include directory: {}",
            superdb_sio::goerr::path_error("stat", dir, &e)
        )),
        Ok(m) if !m.is_dir() => Err(format!("include directory {dir} is not a directory")),
        Ok(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{is_local, parse_include_arg};

    #[test]
    fn locality() {
        for p in ["a", "a/b", ".", "a/../b", "a/.."] {
            assert!(is_local(p), "{p}");
        }
        for p in ["", "/a", "..", "../a", "a/../..", "a/../../b"] {
            assert!(!is_local(p), "{p}");
        }
    }

    #[test]
    fn include_arg() {
        assert_eq!(
            parse_include_arg(br#"" a.spq, ,b.spq ""#).unwrap(),
            vec!["a.spq", "b.spq"]
        );
        assert_eq!(
            parse_include_arg(br#"["a",null]"#).unwrap(),
            vec!["a".to_string(), String::new()]
        );
        assert!(parse_include_arg(b"[1]").is_err());
        assert!(parse_include_arg(b"null").unwrap().is_empty());
    }
}

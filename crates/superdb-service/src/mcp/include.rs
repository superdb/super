//! The query tool's include files (Go's `include.go`).

use std::io::{ErrorKind, Read};
use std::path::Path;

use cap_std::ambient_authority;
#[cfg(unix)]
use cap_std::fs::OpenOptionsExt;
use cap_std::fs::{Dir, OpenOptions};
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

/// Go's `readInRoot`: the text of the regular file `name` in `dir`, which
/// fails if `name` resolves, following symbolic links, outside `dir`.
fn read_in_root(dir: &Path, name: &str) -> std::io::Result<String> {
    let root = Dir::open_ambient_dir(dir, ambient_authority())?;
    let mut options = OpenOptions::new();
    options.read(true);
    // Keep the open of a FIFO from waiting for a writer.
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let mut file = root.open_with(name, &options)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    let mut b = Vec::new();
    file.read_to_end(&mut b)?;
    // Go keeps a file's bytes as they are where they aren't UTF-8; Rust's
    // source text is UTF-8, so such bytes become U+FFFD (see
    // DIVERGENCES.md).
    Ok(String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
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

    #[cfg(unix)]
    #[test]
    fn root_confinement() {
        use std::fs::{create_dir_all, write};
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        let root = tmp.path().join("root");
        create_dir_all(&outside).unwrap();
        create_dir_all(root.join("sub/deep")).unwrap();
        write(outside.join("secret"), "secret").unwrap();
        write(root.join("a"), "a").unwrap();
        write(root.join("sub/b"), "b").unwrap();
        for (target, link) in [
            ("a", "alias"),
            ("../a", "sub/up"),
            ("sub/deep", "deep"),
            ("sub/", "subslash"),
            ("../outside/secret", "file_out"),
            ("../outside", "dir_out"),
            ("../outside/", "dir_out_slash"),
            ("dir_out", "dir_out_chain"),
            ("sub/../../outside/secret", "dots_out"),
            ("../root/a", "out_and_back"),
            ("loop", "loop"),
            ("missing", "dangling"),
        ] {
            symlink(target, root.join(link)).unwrap();
        }
        symlink(outside.join("secret"), root.join("abs_out")).unwrap();
        symlink(root.join("a"), root.join("abs_in")).unwrap();
        let fifo = std::ffi::CString::new(root.join("fifo").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        // The root itself may be a symbolic link.
        let root_link = tmp.path().join("root_link");
        symlink("root", &root_link).unwrap();

        for dir in [&root, &root_link] {
            let read = |name: &str| super::read_in_root(dir, name);
            for (name, want) in [
                ("a", "a"),
                ("sub/b", "b"),
                ("sub/../a", "a"),
                ("alias", "a"),
                ("sub/up", "a"),
                ("subslash/b", "b"),
                // ".." applies to the link's target.
                ("deep/../b", "b"),
            ] {
                assert_eq!(read(name).unwrap(), want, "{name}");
            }
            for name in [
                "../outside/secret",
                "sub/../../outside/secret",
                "deep/../../../outside/secret",
                "../root/a",
                "file_out",
                "file_out/",
                "dir_out/secret",
                "dir_out/",
                "dir_out/.",
                "dir_out_slash/secret",
                "dir_out_chain/secret",
                "dir_out_chain/",
                "dots_out",
                "out_and_back",
                "abs_out",
                "abs_in",
                "loop",
                "a/",
                "a/../a",
                "sub",
                "sub/",
                ".",
                "fifo",
            ] {
                let e = read(name).expect_err(name);
                assert_ne!(e.kind(), std::io::ErrorKind::NotFound, "{name}: {e}");
            }
            let e = read(outside.join("secret").to_str().unwrap()).unwrap_err();
            assert_ne!(e.kind(), std::io::ErrorKind::NotFound);
            for name in ["missing", "missing/../a", "dangling"] {
                let e = read(name).expect_err(name);
                assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{name}");
            }
        }
    }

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

//! What a path names, as Go's `storage.ParseURI` and storage engines see
//! it.
//!
//! Go treats a path as a URI only when the text before its first `:` is
//! exactly (case-sensitively) one of the schemes it knows: `file`,
//! `stdio`, `http`, `https` or `s3`.  Anything else is a bare path, which
//! names a local file by its absolute path, cleaned lexically
//! (`filepath.Abs`), so `nosuch/../a.sup` opens `./a.sup` even though
//! `nosuch` doesn't exist.  The empty path names the empty file path, and
//! "-" is a bare path too: Go maps "-" to "stdio:stdin" only when it
//! looks an input up (see [`input_path`]).
//!
//! A URI is parsed as Go's `url.Parse` parses it.  So `file:///a/b`,
//! `file://host/a/b` and `file:/a/b` have the path `/a/b` (not cleaned,
//! and percent-decoded, possibly into bytes that aren't UTF-8), while
//! `file:rel` and `stdio:stderr` are opaque URIs whose path is empty:
//! Go's file engine then opens "" ("file does not exist"), and its stdio
//! engine reads standard input or writes standard output.

use std::ffi::OsString;
use std::path::PathBuf;

/// A path, resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Uri {
    /// A local file, by the path to open: absolute and clean for a bare
    /// path, as given (and possibly relative or empty) for a `file:` URI.
    File(PathBuf),
    /// Standard input or output, by Go's URL path, which is empty for an
    /// opaque URI like `stdio:stdin`, and by the URI as written, for
    /// errors (see [`Uri::stdio_input`] and [`Uri::stdio_output`]).
    Stdio { path: String, uri: String },
    /// A remote object, by its scheme ("http", "https" or "s3"), which
    /// the Rust port doesn't read or write yet.
    Remote(&'static str),
}

/// The schemes Go knows (its `knownScheme`).
const SCHEMES: [&str; 5] = ["file", "stdio", "http", "https", "s3"];

/// The path an input is looked up by: "-" is standard input, as Go's
/// `Sources.Lookup` has it, and any other path is itself.
pub fn input_path(path: &str) -> &str {
    if path == "-" { "stdio:stdin" } else { path }
}

/// The scheme of `path` if Go's `ParseURI` takes it as a URI.
fn scheme(path: &str) -> Option<&'static str> {
    let i = path.find(':')?;
    SCHEMES.into_iter().find(|s| *s == &path[..i])
}

impl Uri {
    /// Resolves `path` as Go's `storage.ParseURI` does, failing with
    /// Go's `url.Parse` error (e.g., `parse "file:/x%zz": invalid URL
    /// escape "%zz"`).
    pub fn parse(path: &str) -> Result<Uri, String> {
        if path.is_empty() {
            return Ok(Uri::File(PathBuf::new()));
        }
        let Some(scheme) = scheme(path) else {
            return Ok(Uri::File(go_abs(path).into()));
        };
        let url_path = url_path(&path[scheme.len() + 1..])
            .map_err(|e| format!("parse {}: {e}", go_quote(path)))?;
        Ok(match scheme {
            "file" => Uri::File(bytes_path(url_path)),
            "stdio" => Uri::Stdio {
                path: String::from_utf8_lossy(&url_path).into_owned(),
                uri: path.to_string(),
            },
            "http" => Uri::Remote("http"),
            "https" => Uri::Remote("https"),
            _ => Uri::Remote("s3"),
        })
    }

    /// The URI of `name` in the directory this URI names (Go's
    /// `URI.JoinPath`, which joins with `path.Join`, cleaning the result).
    pub fn join(&self, name: &str) -> Uri {
        match self {
            Uri::File(p) => {
                let p = p.to_string_lossy();
                Uri::File(clean(&join2(&p, name)).into())
            }
            Uri::Stdio { path, uri } => Uri::Stdio {
                path: clean(&join2(path, name)),
                uri: uri.clone(),
            },
            Uri::Remote(s) => Uri::Remote(s),
        }
    }

    /// For standard input: `Ok` if Go's stdio engine reads standard input
    /// for this path, else its error.
    pub fn stdio_input(path: &str, uri: &str) -> Result<(), String> {
        match path {
            "" | "stdin" => Ok(()),
            _ => Err(format!("cannot read from {}", go_quote(uri))),
        }
    }

    /// For output: whether Go's stdio engine writes standard error (true)
    /// or standard output (false) for this path, else its error.
    pub fn stdio_output(path: &str) -> Result<bool, String> {
        match path {
            "" | "stdout" => Ok(false),
            "stderr" => Ok(true),
            p => Err(format!("cannot write to '{p}'")),
        }
    }
}

/// Go's `URI.String` for `path`, as `anyio.ReadFormatFromPath` and
/// `isSeekable` compare it: the file path for a bare path or a local
/// `file:` URI (one with a path and no host), and otherwise the URI as
/// written.
pub fn go_string(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    match scheme(path) {
        None => go_abs(path),
        Some("file") => {
            let rest = &path[5..];
            let local = match rest.strip_prefix("//") {
                Some(after) => after.starts_with('/'),
                None => rest.starts_with('/'),
            };
            match url_path(rest) {
                Ok(p) if local && !p.is_empty() => String::from_utf8_lossy(&p).into_owned(),
                _ => path.to_string(),
            }
        }
        Some(_) => path.to_string(),
    }
}

/// Bytes as a path (on Unix, any bytes but NUL name a file).
fn bytes_path(b: Vec<u8>) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(OsString::from_vec(b))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(OsString::from(String::from_utf8_lossy(&b).into_owned()))
    }
}

/// Go's `%q` for the strings these errors quote, which are ASCII but for
/// rare exceptions (escaped as Rust's `{:?}` does, close to Go's).
fn go_quote(s: &str) -> String {
    format!("{s:?}")
}

/// Joins two paths with a slash (Go's `path.Join` before cleaning), where
/// an empty first path adds nothing.
fn join2(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// The path of the part of a URL after its scheme, as `url.Parse` gives
/// it: after the authority of `//host/path`, the rest of `/path`, or
/// empty for an opaque part (which `url.Parse` doesn't decode); without
/// a query or fragment; and percent-decoded.
pub(crate) fn url_path(rest: &str) -> Result<Vec<u8>, String> {
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let p = if let Some(after) = rest.strip_prefix("//") {
        match after.find('/') {
            Some(i) => &after[i..],
            None => "",
        }
    } else if rest.starts_with('/') {
        rest
    } else {
        ""
    };
    percent_decode(p)
}

/// Decodes `%XX` escapes, failing as Go's `url.PathUnescape` does on a
/// malformed one.
fn percent_decode(s: &str) -> Result<Vec<u8>, String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = |k: usize| b.get(k).and_then(|&c| (c as char).to_digit(16));
            match (hex(i + 1), hex(i + 2)) {
                (Some(h), Some(l)) => {
                    out.push((h * 16 + l) as u8);
                    i += 3;
                    continue;
                }
                _ => {
                    // Go quotes the escape and at most two bytes after it.
                    let end = (i + 3).min(b.len());
                    let esc = String::from_utf8_lossy(&b[i..end]);
                    return Err(format!("invalid URL escape {}", go_quote(&esc)));
                }
            }
        }
        out.push(b[i]);
        i += 1;
    }
    Ok(out)
}

/// Go's `os.Getwd`: `$PWD` if it's absolute and names the working
/// directory (so a path through a symbolic link stays as the shell has
/// it), else the working directory's path.
fn go_getwd() -> Option<String> {
    #[cfg(unix)]
    if let Some(pwd) = pwd_if_cwd() {
        return Some(pwd);
    }
    Some(std::env::current_dir().ok()?.display().to_string())
}

/// `$PWD`, if it's absolute and names the working directory.
#[cfg(unix)]
fn pwd_if_cwd() -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let dot = std::fs::metadata(".").ok()?;
    let pwd = std::env::var("PWD").ok()?;
    let m = std::fs::metadata(&pwd).ok()?;
    (pwd.starts_with('/') && m.dev() == dot.dev() && m.ino() == dot.ino()).then_some(pwd)
}

/// Go's `filepath.Abs`: `path` joined to the working directory if it's
/// relative, then cleaned.
pub fn go_abs(path: &str) -> String {
    if path.starts_with('/') {
        return clean(path);
    }
    match go_getwd() {
        Some(dir) => clean(&format!("{dir}/{path}")),
        None => clean(path),
    }
}

/// Go's `path.Clean` (and `filepath.Clean` on Unix): removes `.` and
/// empty elements and each `..` with the element before it, lexically.
pub fn clean(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let rooted = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for p in path.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|l| *l != "..") {
                    parts.pop();
                } else if !rooted {
                    parts.push("..");
                }
            }
            p => parts.push(p),
        }
    }
    let joined = parts.join("/");
    match (rooted, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_string(),
        (false, false) => joined,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(p: &str) -> Uri {
        Uri::File(p.into())
    }

    fn stdio(path: &str, uri: &str) -> Uri {
        Uri::Stdio {
            path: path.into(),
            uri: uri.into(),
        }
    }

    #[test]
    fn parses_as_go() {
        let p = |s| Uri::parse(s).unwrap();
        assert_eq!(p("/a/../b"), file("/b"));
        assert_eq!(p("S3://b/x"), file(&go_abs("S3:/b/x")));
        assert_eq!(p("-"), file(&go_abs("-")));
        assert_eq!(p(""), file(""));
        assert_eq!(p("s3:b"), Uri::Remote("s3"));
        assert_eq!(p("http:x"), Uri::Remote("http"));
        assert_eq!(p("stdio:stderr"), stdio("", "stdio:stderr"));
        assert_eq!(p("stdio:/x"), stdio("/x", "stdio:/x"));
        assert_eq!(p("file:rel.sup"), file(""));
        assert_eq!(p("file:rel%zz"), file(""));
        assert_eq!(p("file:///a/../b"), file("/a/../b"));
        assert_eq!(p("file://localhost/a%20b"), file("/a b"));
        assert_eq!(p("file:/a?q#f"), file("/a"));
        assert_eq!(
            Uri::parse("file:/x%zz"),
            Err(r#"parse "file:/x%zz": invalid URL escape "%zz""#.into())
        );
        assert_eq!(
            Uri::parse("file:/x%a"),
            Err(r#"parse "file:/x%a": invalid URL escape "%a""#.into())
        );
    }

    #[cfg(unix)]
    #[test]
    fn decodes_to_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let Uri::File(p) = Uri::parse("file:/x%ff.sup").unwrap() else {
            panic!("not a file")
        };
        assert_eq!(p.as_os_str().as_bytes(), b"/x\xff.sup");
    }

    #[test]
    fn go_strings() {
        assert_eq!(go_string("/dev/../dev/stdin"), "/dev/stdin");
        assert_eq!(go_string("file:/dev/stdin"), "/dev/stdin");
        assert_eq!(go_string("file:///dev/fd/0"), "/dev/fd/0");
        assert_eq!(go_string("file://h/dev/stdin"), "file://h/dev/stdin");
        assert_eq!(go_string("stdio:stdin"), "stdio:stdin");
    }

    #[test]
    fn joins_as_go() {
        assert_eq!(file("").join("0.sup"), file("0.sup"));
        assert_eq!(file("/a/../d").join("0.sup"), file("/d/0.sup"));
        assert_eq!(
            stdio("", "stdio:x").join("0.sup"),
            stdio("0.sup", "stdio:x")
        );
    }

    #[test]
    fn cleans_as_go() {
        for (p, want) in [
            ("", "."),
            ("a/../..", ".."),
            ("/..", "/"),
            ("a//b/./c/", "a/b/c"),
            ("../a/../../b", "../../b"),
        ] {
            assert_eq!(clean(p), want, "{p}");
        }
    }
}

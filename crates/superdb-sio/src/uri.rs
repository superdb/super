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
//!
//! A remote URI (`http`, `https` or `s3`) keeps what the storage engines
//! need: its authority (an S3 bucket) and its path (an S3 key), and it
//! prints and joins as Go's `url.URL` does (see [`Remote`]).
//!
//! Go's Windows forms of `ParseURI` and `URI.Filepath` (drive letters and
//! UNC paths) are in [`windows`], as functions of plain strings, so their
//! tests run on every platform.  On Windows, [`go_abs`] (and so a bare
//! path), a `file:` URI's path and [`Uri::join`] of a local file use them.

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;

use crate::util::go_quote;
pub use url::{Url, parse_query};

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
    /// A remote object: an HTTP or HTTPS URL or an S3 object.
    Remote(Remote),
}

/// A remote URI: a URL parsed as Go's `url.Parse` parses it (see
/// [`Url`]), which prints and joins as Go's does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remote {
    /// "http", "https" or "s3".
    pub scheme: &'static str,
    // Boxed to keep `Uri` small; a Url is several times its other variants.
    url: Box<Url>,
}

impl Remote {
    /// The host and port (Go's `URL.Host`), decoded, e.g., the bucket of
    /// `s3://bucket/key`.  Bytes that don't decode to UTF-8 are replaced.
    pub fn host(&self) -> String {
        String::from_utf8_lossy(self.url.host()).into_owned()
    }

    /// The decoded path (Go's `URL.Path`), e.g., `/key` for
    /// `s3://bucket/key`.  Bytes that don't decode to UTF-8 are replaced.
    pub fn path(&self) -> String {
        String::from_utf8_lossy(self.url.path()).into_owned()
    }

    /// The path, escaped as Go's `URL.EscapedPath` escapes it.
    pub fn escaped_path(&self) -> String {
        self.url.escaped_path()
    }
}

impl fmt::Display for Remote {
    /// Go's `URL.String`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.url.fmt(f)
    }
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
        let url = Url::parse(path)?;
        Ok(match scheme {
            "file" => Uri::File(file_path(url.path().to_vec())),
            "stdio" => Uri::stdio(&url),
            _ => Uri::Remote(Remote {
                scheme,
                url: Box::new(url),
            }),
        })
    }

    /// The `Uri::Stdio` of a `stdio:` URL.
    fn stdio(url: &Url) -> Uri {
        Uri::Stdio {
            path: String::from_utf8_lossy(url.path()).into_owned(),
            uri: url.to_string(),
        }
    }

    /// The URI of `name` in the directory this URI names (Go's
    /// `URI.JoinPath`, which joins with `path.Join`, cleaning the result).
    pub fn join(&self, name: &str) -> Uri {
        match self {
            Uri::File(p) => {
                let p = p.to_string_lossy();
                #[cfg(windows)]
                if !p.is_empty() {
                    return Uri::File(windows::clean(&format!("{p}\\{name}")).into());
                }
                Uri::File(clean(&join2(&p, name)).into())
            }
            // `uri` is Go's string of a parsed URL, which parses back.
            Uri::Stdio { path, uri } => match Url::parse(uri) {
                Ok(url) => Uri::stdio(&url.join(name)),
                Err(_) => Uri::Stdio {
                    path: clean(&join2(path, name)),
                    uri: uri.clone(),
                },
            },
            Uri::Remote(r) => Uri::Remote(Remote {
                scheme: r.scheme,
                url: Box::new(r.url.join(name)),
            }),
        }
    }

    /// The scheme Go's storage router picks an engine by: "file" for a
    /// bare path or a `file:` URI, else the URI's scheme.
    pub fn scheme(&self) -> &'static str {
        match self {
            Uri::File(_) => "file",
            Uri::Stdio { .. } => "stdio",
            Uri::Remote(r) => r.scheme,
        }
    }

    /// For standard input: `Ok` if Go's stdio engine reads standard input
    /// for this path, else its error.
    pub fn stdio_input(path: &str, uri: &str) -> Result<(), String> {
        match path {
            "" | "stdin" => Ok(()),
            _ => Err(format!("cannot read from {}", go_quote(uri.as_bytes()))),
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

impl fmt::Display for Uri {
    /// Go's `URI.String`: the file path of a local file, and the URL form
    /// of a standard I/O or remote URI.  (Go
    /// prints a `file:` URI with a host, which names no local path, in URL
    /// form; here such a URI is the local file its path names.)
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Uri::File(p) => write!(f, "{}", p.display()),
            Uri::Stdio { uri, .. } => f.write_str(uri),
            Uri::Remote(r) => write!(f, "{r}"),
        }
    }
}

/// Go's `URI.String` for `path`, as `anyio.ReadFormatFromPath` and
/// `isSeekable` compare it: the file path for a bare path or a local
/// `file:` URI (one with a path and no host), and otherwise the URL as Go
/// prints it (or as written, if it doesn't parse).
pub fn go_string(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    if scheme(path).is_none() {
        return go_abs(path);
    }
    match Url::parse(path) {
        Ok(u) if u.is_local_file() => file_path(u.path().to_vec()).display().to_string(),
        Ok(u) => u.to_string(),
        Err(_) => path.to_string(),
    }
}

/// The file path of a `file:` URI's (decoded) path: the path itself on
/// Unix, and on Windows Go's `URI.Filepath` of it (`/c:/x` is `c:\x`).
fn file_path(b: Vec<u8>) -> PathBuf {
    #[cfg(windows)]
    {
        windows::filepath(&String::from_utf8_lossy(&b)).into()
    }
    #[cfg(not(windows))]
    {
        bytes_path(b)
    }
}

/// Bytes as a path (on Unix, any bytes but NUL name a file).
#[cfg_attr(windows, allow(dead_code))]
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

/// Joins two paths with a slash (Go's `path.Join` before cleaning), where
/// an empty first path adds nothing.
fn join2(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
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

/// Go's `filepath.Abs` on Windows (see [`windows::abs`]).
#[cfg(windows)]
pub fn go_abs(path: &str) -> String {
    match go_getwd() {
        Some(dir) => windows::abs(path, &dir),
        None => windows::clean(path),
    }
}

/// Go's `filepath.Abs`: `path` joined to the working directory if it's
/// relative, then cleaned.
#[cfg(not(windows))]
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
        assert_eq!(p("s3:b").scheme(), "s3");
        assert_eq!(p("http:x").scheme(), "http");
        assert_eq!(p("https://h/x").scheme(), "https");
        assert_eq!(p("/a").scheme(), "file");
        assert_eq!(p("stdio:stdin").scheme(), "stdio");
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

    /// Go's `ParseURI`, `String`, `JoinPath("x.bsup").String()`, `Path`
    /// and `Host` for remote URIs, from a Go program run on these inputs.
    #[test]
    fn remote_as_go() {
        for (uri, string, joined, path, host) in [
            (
                "s3://bucket/dir",
                "s3://bucket/dir",
                "s3://bucket/dir/x.bsup",
                "/dir",
                "bucket",
            ),
            (
                "s3://bucket",
                "s3://bucket",
                "s3://bucket/x.bsup",
                "",
                "bucket",
            ),
            ("s3:bucket", "s3:bucket", "s3:bucket", "", ""),
            ("s3:/a/b", "s3:/a/b", "s3:/a/b/x.bsup", "/a/b", ""),
            (
                "s3://b/a b/c",
                "s3://b/a%20b/c",
                "s3://b/a%20b/c/x.bsup",
                "/a b/c",
                "b",
            ),
            (
                "s3://b/a%20b",
                "s3://b/a%20b",
                "s3://b/a%20b/x.bsup",
                "/a b",
                "b",
            ),
            (
                "s3://b/a%2Fb",
                "s3://b/a%2Fb",
                "s3://b/a%2Fb/x.bsup",
                "/a/b",
                "b",
            ),
            ("s3://b/a!b", "s3://b/a!b", "s3://b/a!b/x.bsup", "/a!b", "b"),
            ("s3://b/(x)", "s3://b/(x)", "s3://b/(x)/x.bsup", "/(x)", "b"),
            (
                "https://h:80/p?q=1#f",
                "https://h:80/p?q=1#f",
                "https://h:80/p/x.bsup?q=1#f",
                "/p",
                "h:80",
            ),
            (
                "http://h/p/?x",
                "http://h/p/?x",
                "http://h/p/x.bsup?x",
                "/p/",
                "h",
            ),
            (
                "s3://b/dir/",
                "s3://b/dir/",
                "s3://b/dir/x.bsup",
                "/dir/",
                "b",
            ),
            ("s3://b/a?", "s3://b/a?", "s3://b/a/x.bsup?", "/a", "b"),
        ] {
            let u = Uri::parse(uri).unwrap();
            let Uri::Remote(r) = &u else {
                panic!("{uri}: not remote")
            };
            assert_eq!(u.to_string(), string, "{uri}");
            assert_eq!(u.join("x.bsup").to_string(), joined, "{uri}");
            assert_eq!(r.path(), path, "{uri}");
            assert_eq!(r.host(), host, "{uri}");
            // Go's String parses back to an equal URI.
            assert_eq!(Uri::parse(string).unwrap().to_string(), string, "{uri}");
        }
        assert_eq!(
            Uri::parse("s3://b/x%zz"),
            Err(r#"parse "s3://b/x%zz": invalid URL escape "%zz""#.into())
        );
    }

    /// Go's `url.Parse` errors and `URL.String` escaping, from Go 1.27 run
    /// on these inputs: (input, String or error, JoinPath("x.bsup")).
    #[test]
    fn url_parse_as_go() {
        for (uri, want, joined) in [
            ("s3://b/x#a b", "s3://b/x#a%20b", "s3://b/x/x.bsup#a%20b"),
            (
                "http://h/x?q#f#g",
                "http://h/x?q#f%23g",
                "http://h/x/x.bsup?q#f%23g",
            ),
            (
                "http://u@h@i/x",
                "http://u%40h@i/x",
                "http://u%40h@i/x/x.bsup",
            ),
            ("s3:/%2f ", "s3:%2F/%20", "s3:/%20/x.bsup"),
            ("s3://b/x%00", "s3://b/x%00", "s3://b/x%00/x.bsup"),
            ("stdio:/x", "stdio:/x", "stdio:/x/x.bsup"),
        ] {
            let u = Uri::parse(uri).unwrap();
            assert_eq!(u.to_string(), want, "{uri}");
            assert_eq!(u.join("x.bsup").to_string(), joined, "{uri}");
        }
        for (uri, err) in [
            ("s3://b/x#%zz", r#"invalid URL escape "%zz""#),
            ("s3://b c/x", r#"invalid character " " in host name"#),
            ("s3://b%zz/x", r#"invalid URL escape "%zz""#),
            ("http://h:abc/x", r#"invalid port ":abc" after host"#),
            ("http://[::1/x", "missing ']' in host"),
            ("http://user:pa ss@h/x", "net/url: invalid userinfo"),
            (
                "http://h/x\ttab",
                "net/url: invalid control character in URL",
            ),
            ("file:/x\x01", "net/url: invalid control character in URL"),
            ("stdio:x\x7f", "net/url: invalid control character in URL"),
        ] {
            let want = format!("parse {}: {err}", go_quote(uri.as_bytes()));
            assert_eq!(Uri::parse(uri), Err(want), "{uri:?}");
        }
        // Go's strconv.Quote escapes unprintable characters beyond the
        // control characters, here a no-break space.
        assert_eq!(
            Uri::parse("s3://b:x\u{a0}/k"),
            Err("parse \"s3://b:x\\u00a0/k\": invalid port \":x\\u00a0\" after host".into())
        );
    }

    /// Go's TestURIStdio, TestURIFileString, TestURIParseEmpty and
    /// TestURISerializeEmpty: how URIs print.
    #[test]
    fn strings_as_go() {
        let s = |p| Uri::parse(p).unwrap().to_string();
        assert_eq!(s("stdio:stdout"), "stdio:stdout");
        assert_eq!(Uri::parse(&s("stdio:stdout")), Uri::parse("stdio:stdout"));
        assert_eq!(s("file:///databases/test"), "/databases/test");
        assert_eq!(s(""), "");
        assert_eq!(Uri::parse("").unwrap(), file(""));
    }

    /// Go's TestURIRelative: a relative path is resolved in the working
    /// directory.
    #[cfg(unix)]
    #[test]
    fn relative() {
        let dir = std::env::current_dir().unwrap();
        let want = dir.join("relative").join("path");
        assert_eq!(s_of("relative/path"), want.display().to_string());
    }

    #[cfg(unix)]
    fn s_of(p: &str) -> String {
        Uri::parse(p).unwrap().to_string()
    }

    /// Go's TestURIFileStringRoundTrip and
    /// TestParseURIWithBarePathContainingSpecialChars: characters that are
    /// special in URLs survive parsing and printing a bare path unescaped.
    #[cfg(unix)]
    #[test]
    fn bare_path_special_chars() {
        let p = "/tmp/a b/%?#";
        let u = Uri::parse(p).unwrap();
        assert_eq!(u, file(p));
        assert_eq!(u.to_string(), p);
        assert_eq!(Uri::parse(&u.to_string()).unwrap(), u);
    }

    /// Go's TestIssue2234: a colon in a bare path doesn't make it a URI.
    #[test]
    fn issue_2234() {
        let u = Uri::parse("http.06:28:42-07:00:00.log.gz").unwrap();
        assert_eq!(u.scheme(), "file");
        let Uri::File(p) = u else {
            panic!("not a file")
        };
        assert_eq!(
            p.file_name().unwrap().to_str(),
            Some("http.06:28:42-07:00:00.log.gz")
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

mod url;
pub mod windows;

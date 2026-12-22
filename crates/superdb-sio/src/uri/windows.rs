//! Go's Windows forms of `storage.ParseURI` for a bare path and of
//! `URI.Filepath` (`uri_windows.go`), with the parts of Go's Windows
//! `path/filepath` they use: `VolumeName`, `Clean`, `IsAbs` and `Abs`,
//! ported from Go 1.27's `internal/filepathlite` (`path_windows.go` and
//! `path.go`).
//!
//! They are functions of strings, with the working directory passed in,
//! so that their tests run on every platform.  A URI's path is in slash
//! form with a `/` in front of a drive letter (`/c:/test/folder`), and a
//! UNC path keeps its two leading slashes (`//host/share`).

/// Whether `c` separates path elements on Windows (Go's
/// `IsPathSeparator`).
fn is_slash(c: u8) -> bool {
    c == b'\\' || c == b'/'
}

/// Go's `cutPath`: the part of `path` before its first separator and the
/// part after, if there is a separator.
fn cut_path(path: &[u8]) -> (&[u8], Option<&[u8]>) {
    match path.iter().position(|&c| is_slash(c)) {
        Some(i) => (&path[..i], Some(&path[i + 1..])),
        None => (path, None),
    }
}

/// Whether `s` starts with `prefix`, ignoring ASCII case and treating both
/// slashes alike, and the prefix ends at a separator or the end of `s`
/// (Go's `pathHasPrefixFold`).
fn has_prefix_fold(s: &[u8], prefix: &[u8]) -> bool {
    if s.len() < prefix.len() {
        return false;
    }
    for (i, &p) in prefix.iter().enumerate() {
        if is_slash(p) {
            if !is_slash(s[i]) {
                return false;
            }
        } else if !p.eq_ignore_ascii_case(&s[i]) {
            return false;
        }
    }
    s.len() == prefix.len() || is_slash(s[prefix.len()])
}

/// The length of a UNC volume `\\host\share` whose prefix (`\\`, or
/// `\\.\UNC\`) is `prefix_len` bytes long (Go's `uncLen`).
fn unc_len(path: &[u8], prefix_len: usize) -> usize {
    let mut count = 0;
    for (i, &c) in path.iter().enumerate().skip(prefix_len) {
        if is_slash(c) {
            count += 1;
            if count == 2 {
                return i;
            }
        }
    }
    path.len()
}

/// `n`, unless the first `n` bytes of `path` have a `..` element, which
/// makes them no volume at all (Go's `validVolumeNameLen`).
fn valid_volume_name_len(path: &[u8], n: usize) -> usize {
    let mut p = &path[..n];
    while !p.is_empty() {
        let (part, rest) = cut_path(p);
        if part == b".." {
            return 0;
        }
        p = rest.unwrap_or(b"");
    }
    n
}

/// The length of the volume name at the start of `path`: a drive (`c:`),
/// a UNC volume (`\\host\share`) or a device path (`\\.\x`, `\\?\x`,
/// `\??\x`, `\\.\UNC\host\share`) (Go's `volumeNameLen`).
fn volume_name_len(path: &str) -> usize {
    let p = path.as_bytes();
    if p.len() >= 2 && p[1] == b':' {
        // A drive letter (Go doesn't check that it is a letter).
        return 2;
    }
    if p.is_empty() || !is_slash(p[0]) {
        return 0;
    }
    if has_prefix_fold(p, br"\\.") || has_prefix_fold(p, br"\\?") || has_prefix_fold(p, br"\??") {
        if p.len() == 3 {
            return 3;
        }
        if has_prefix_fold(&p[4..], b"UNC") {
            return valid_volume_name_len(p, unc_len(p, br"\\.\UNC\".len()));
        }
        return match cut_path(&p[4..]) {
            (_, None) => valid_volume_name_len(p, p.len()),
            (_, Some(rest)) => valid_volume_name_len(p, p.len() - rest.len() - 1),
        };
    }
    if p.len() >= 2 && is_slash(p[1]) {
        return valid_volume_name_len(p, unc_len(p, 2));
    }
    0
}

/// Go's `filepath.VolumeName`: the volume at the start of `path` with
/// backslashes, e.g., `c:` or `\\host\share`.
pub fn volume_name(path: &str) -> String {
    from_slash(&path[..volume_name_len(path)])
}

/// Go's `filepath.FromSlash`.
pub fn from_slash(path: &str) -> String {
    path.replace('/', "\\")
}

/// Go's `filepath.ToSlash`.
pub fn to_slash(path: &str) -> String {
    path.replace('\\', "/")
}

/// Go's `filepath.IsAbs`: a UNC or device path, or a drive with a root
/// (`c:\x`; `c:x` and `\x` are relative).
pub fn is_abs(path: &str) -> bool {
    let l = volume_name_len(path);
    if l == 0 {
        return false;
    }
    let p = path.as_bytes();
    if is_slash(p[0]) && is_slash(p[1]) {
        return true;
    }
    p.get(l).is_some_and(|&c| is_slash(c))
}

/// Go's `lazybuf`: the cleaned path being written over the path being
/// read, which allocates a buffer only when the two first differ.  Go's
/// `postClean` asks whether that happened.
struct LazyBuf<'a> {
    path: &'a [u8],
    buf: Option<Vec<u8>>,
    w: usize,
}

impl LazyBuf<'_> {
    fn index(&self, i: usize) -> u8 {
        match &self.buf {
            Some(b) => b[i],
            None => self.path[i],
        }
    }

    fn append(&mut self, c: u8) {
        if self.buf.is_none() {
            if self.w < self.path.len() && self.path[self.w] == c {
                self.w += 1;
                return;
            }
            let mut b = vec![0; self.path.len()];
            b[..self.w].copy_from_slice(&self.path[..self.w]);
            self.buf = Some(b);
        }
        let b = self.buf.as_mut().unwrap();
        b[self.w] = c;
        self.w += 1;
    }

    fn prepend(&mut self, prefix: &[u8]) {
        let b = self.buf.get_or_insert_with(Vec::new);
        b.splice(0..0, prefix.iter().copied());
        self.w += prefix.len();
    }

    fn bytes(&self) -> &[u8] {
        match &self.buf {
            Some(b) => &b[..self.w],
            None => &self.path[..self.w],
        }
    }
}

/// Go's `filepath.Clean` on Windows: removes `.` and empty elements and
/// each `..` with the element before it, keeps the volume, and writes
/// backslashes.
pub fn clean(original: &str) -> String {
    let vol_len = volume_name_len(original);
    let o = original.as_bytes();
    let path = &o[vol_len..];
    if path.is_empty() {
        if vol_len > 1 && is_slash(o[0]) && is_slash(o[1]) {
            // A UNC volume alone.
            return from_slash(original);
        }
        return format!("{original}.");
    }
    let rooted = is_slash(path[0]);
    let n = path.len();
    let mut out = LazyBuf {
        path,
        buf: None,
        w: 0,
    };
    let (mut r, mut dotdot) = (0, 0);
    if rooted {
        out.append(b'\\');
        (r, dotdot) = (1, 1);
    }
    while r < n {
        if is_slash(path[r]) || path[r] == b'.' && (r + 1 == n || is_slash(path[r + 1])) {
            // An empty or "." element.
            r += 1;
        } else if path[r] == b'.' && path[r + 1] == b'.' && (r + 2 == n || is_slash(path[r + 2])) {
            r += 2;
            if out.w > dotdot {
                // Back up to the previous separator.
                out.w -= 1;
                while out.w > dotdot && !is_slash(out.index(out.w)) {
                    out.w -= 1;
                }
            } else if !rooted {
                if out.w > 0 {
                    out.append(b'\\');
                }
                out.append(b'.');
                out.append(b'.');
                dotdot = out.w;
            }
        } else {
            if rooted && out.w != 1 || !rooted && out.w != 0 {
                out.append(b'\\');
            }
            while r < n && !is_slash(path[r]) {
                out.append(path[r]);
                r += 1;
            }
        }
    }
    if out.w == 0 {
        out.append(b'.');
    }
    post_clean(&mut out, vol_len);
    let mut s = original.as_bytes()[..vol_len].to_vec();
    s.extend_from_slice(out.bytes());
    // Cleaning cuts only at ASCII separators, so the bytes stay UTF-8.
    from_slash(&String::from_utf8(s).expect("cleaning keeps UTF-8"))
}

/// Go's `postClean`, which keeps cleaning from making a relative path
/// absolute: `a/../c:` would become the drive `c:` and `\a\..\??\c:\x`
/// the device path `\??\c:\x`.  It applies only to a path without a
/// volume that cleaning changed.
fn post_clean(out: &mut LazyBuf, vol_len: usize) {
    let Some(buf) = &out.buf else { return };
    if vol_len != 0 {
        return;
    }
    // Go looks at the whole buffer, past the cleaned length, as Go does.
    for &c in buf.iter() {
        if is_slash(c) {
            break;
        }
        if c == b':' {
            out.prepend(br".\");
            return;
        }
    }
    if buf.len() >= 3 && is_slash(buf[0]) && buf[1] == b'?' && buf[2] == b'?' {
        out.prepend(br"\.");
    }
}

/// Go's `filepath.Abs` on Windows, which resolves a relative path as
/// the system's `GetFullPathName` does, against `cwd` (an absolute
/// path): `\x` on the drive of `cwd`, and anything else in `cwd`.  (The
/// system resolves `d:x` against the working directory of drive `d:`,
/// which this takes to be its root.)
pub fn abs(path: &str, cwd: &str) -> String {
    let path = if path.is_empty() { "." } else { path };
    if is_abs(path) {
        return clean(path);
    }
    let vol = volume_name(path);
    let full = if !vol.is_empty() {
        format!("{vol}\\{}", &path[vol.len()..])
    } else if is_slash(path.as_bytes()[0]) {
        format!("{}{path}", volume_name(cwd))
    } else {
        format!("{cwd}\\{path}")
    };
    clean(&full)
}

/// Go's `parseBarePath` on Windows: the URI path of a bare path,
/// absolute, in slash form, with a `/` in front of a drive letter.
pub fn parse_bare_path(path: &str, cwd: &str) -> String {
    url_path_of(&abs(path, cwd))
}

/// The URI path of an absolute file path: in slash form, with a `/` in
/// front of a drive letter.
pub fn url_path_of(path: &str) -> String {
    if volume_name_len(path) == 2 {
        to_slash(&format!("/{path}"))
    } else {
        to_slash(path)
    }
}

/// Go's `URI.Filepath` on Windows: the file path of a URI path, without
/// the `/` in front of a drive letter and with backslashes.
pub fn filepath(url_path: &str) -> String {
    let mut p = url_path;
    if p.starts_with('/') && volume_name_len(&p[1..]) == 2 {
        p = &p[1..];
    }
    from_slash(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CWD: &str = r"c:\work\dir";

    /// Go's `ParseURI` of a bare path, then `String` (which is
    /// `Filepath` for a local file).
    fn parse(path: &str) -> String {
        filepath(&parse_bare_path(path, CWD))
    }

    // Go's TestURIWinVolume.
    #[test]
    fn volume() {
        let path = r"c:\test\folder";
        assert_eq!(parse_bare_path(path, CWD), "/c:/test/folder");
        assert_eq!(parse(path), path);
    }

    // Go's TestURIWinFileScheme: `file:///c:/test/folder` has the URL
    // path `/c:/test/folder`.
    #[test]
    fn file_scheme() {
        assert_eq!(filepath("/c:/test/folder"), r"c:\test\folder");
    }

    // Go's TestURIWinRelative.
    #[test]
    fn relative() {
        assert_eq!(parse(r"a\b\..\c"), r"c:\work\dir\a\c");
        assert_eq!(parse(r"\x\y"), r"c:\x\y");
        assert_eq!(parse(""), CWD);
    }

    // Go's TestURIWinUNCPath (superdb/zui#1284).
    #[test]
    fn unc_path() {
        for p in [r"\\34.82.284.241\foo", "//34.82.284.241/foo"] {
            assert_eq!(parse_bare_path(p, CWD), "//34.82.284.241/foo", "{p}");
            assert_eq!(parse(p), r"\\34.82.284.241\foo", "{p}");
        }
    }

    #[test]
    fn volume_names() {
        for (p, want) in [
            (r"c:\x", "c:"),
            ("c:", "c:"),
            (r"\\host\share\x", r"\\host\share"),
            ("//host/share", r"\\host\share"),
            (r"\\.\UNC\host\share\x", r"\\.\UNC\host\share"),
            (r"\\?\c:\x", r"\\?\c:"),
            (r"\x", ""),
            ("x", ""),
        ] {
            assert_eq!(volume_name(p), want, "{p}");
        }
    }

    // Cases from Go's filepath tests (wincleantests and cleantests).
    #[test]
    fn cleans_as_go() {
        for (p, want) in [
            (r"c:", r"c:."),
            (r"c:\", r"c:\"),
            (r"c:\abc", r"c:\abc"),
            (r"c:abc\..\..\.\.\", r"c:.."),
            (r"c:\abc\def\..\..", r"c:\"),
            (r"c:\..\abc", r"c:\abc"),
            (r"c:..\abc", r"c:..\abc"),
            (r"\", r"\"),
            (r"/", r"\"),
            (r"\\i\..\c$", r"\c$"),
            (r"\\i\..\i\c$", r"\i\c$"),
            (r"\\i\..\I\c$", r"\I\c$"),
            (r"\\host\share\foo\..\bar", r"\\host\share\bar"),
            (r"//host/share/foo/../baz", r"\\host\share\baz"),
            (r"\\host\share\foo\..\..\..\..\bar", r"\\host\share\bar"),
            (r"\\.\C:\a\..\..\..\..\bar", r"\\.\C:\bar"),
            (r"\\.\C:\\\\a", r"\\.\C:\a"),
            (r"\\a\b\..\c", r"\\a\b\c"),
            (r"\\a\b", r"\\a\b"),
            (r".\c:", r".\c:"),
            (r".\c:\foo", r".\c:\foo"),
            (r".\c:foo", r".\c:foo"),
            (r"//abc", r"\\abc"),
            (r"///abc", r"\\\abc"),
            (r"//abc//", r"\\abc\\"),
            (r"\\?\C:\", r"\\?\C:\"),
            (r"\\?\C:\a", r"\\?\C:\a"),
            (r"a/../c:", r".\c:"),
            (r"a\..\c:", r".\c:"),
            (r"a/../c:/a", r".\c:\a"),
            (r"a/../../c:", r"..\c:"),
            (r"foo:bar", r"foo:bar"),
            (r"\a\..\??\c:\x", r"\.\??\c:\x"),
            ("", "."),
            ("abc/def/../..", "."),
            ("../../abc", r"..\..\abc"),
            ("abc//def//ghi", r"abc\def\ghi"),
            ("abc/def/../ghi", r"abc\ghi"),
            (r"c:\a\b\..\c", r"c:\a\c"),
            ("/abc/def/../../..", r"\"),
        ] {
            assert_eq!(clean(p), want, "{p}");
        }
    }

    /// Go's `Clean`, `VolumeName` and `IsAbs` on paths from a fuzz run of
    /// Go 1.27's `internal/filepathlite` (windows_go.tsv).
    #[test]
    fn matches_go_fuzz() {
        let mut n = 0;
        for line in include_str!("windows_go.tsv").lines() {
            if line.starts_with('#') {
                continue;
            }
            let f: Vec<&str> = line.split('\t').collect();
            let [path, clean_want, vol_want, abs_want] = f[..] else {
                panic!("bad line {line:?}")
            };
            assert_eq!(clean(path), clean_want, "Clean({path:?})");
            assert_eq!(volume_name(path), vol_want, "VolumeName({path:?})");
            assert_eq!(is_abs(path).to_string(), abs_want, "IsAbs({path:?})");
            n += 1;
        }
        assert!(n > 1000);
    }
}

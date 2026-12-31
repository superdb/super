//! Windows forms of a bare path and of a `file:` URI's path, with paths
//! parsed by the typed-path crate.
//!
//! They are functions of strings, with the working directory passed in,
//! so that their tests run on every platform.  A URI's path is in slash
//! form with a `/` in front of a drive letter (`/c:/test/folder`), and a
//! UNC path keeps its two leading slashes (`//host/share`).

use typed_path::{Utf8WindowsPath, Utf8WindowsPrefix};

/// Whether `path` starts with a drive (`c:`).
fn has_drive(path: &str) -> bool {
    let components = Utf8WindowsPath::new(path).components();
    matches!(components.prefix_kind(), Some(Utf8WindowsPrefix::Disk(_)))
}

/// The length of the volume (e.g., `c:` or `\\host\share`) at the start of
/// `path`, which has only backslashes.  The crate finds it, once the forms
/// that the crate doesn't know are put in ones that it does.
fn volume_len(path: &str) -> usize {
    if path == r"\\" {
        return 2;
    }
    if path.starts_with(r"\\\") {
        return 1 + volume_len(&path[1..]);
    }
    if let Some(rest) = path.strip_prefix(r"\??\") {
        return volume_len(&format!(r"\\?\{rest}"));
    }
    // The crate knows only `\\?\UNC\host\share`, in upper case.
    let is_unc = |p: &str| [r"\\?\unc\", r"\\.\unc\"].contains(&p.to_ascii_lowercase().as_str());
    if path.get(..8).is_some_and(is_unc) {
        return 6 + volume_len(&format!(r"\{}", &path[7..]));
    }
    let components = Utf8WindowsPath::new(path).components();
    components.prefix().map_or(0, |p| p.as_str().len())
}

/// Removes `.` and empty elements and each `..` with the element before
/// it, lexically, keeps the volume, and writes backslashes.
pub fn clean(path: &str) -> String {
    let path = path.replace('/', "\\");
    let (volume, rest) = path.split_at(volume_len(&path));
    if rest.is_empty() && !volume.is_empty() {
        return path;
    }
    let rest = super::clean(&rest.replace('\\', "/")).replace('/', "\\");
    if volume.is_empty() && volume_len(&rest) > 0 {
        // Keep `a\..\c:\x` and `\a\..\??\c:\x` from gaining a volume.
        let dot = if rest.starts_with('\\') { r"\." } else { r".\" };
        return format!("{dot}{rest}");
    }
    format!("{volume}{rest}")
}

/// The absolute path of `path`, cleaned, where `cwd` is the working
/// directory (an absolute path): `\x` is on the drive of `cwd`, and any
/// other relative path is in `cwd`.  (The system resolves `d:x` against
/// the working directory of drive `d:`, which this takes to be its root.)
pub fn abs(path: &str, cwd: &str) -> String {
    let path = path.replace('/', "\\");
    if has_drive(&path) {
        let (drive, rest) = path.split_at(2);
        return clean(&format!("{drive}\\{rest}"));
    }
    if volume_len(&path) > 0 {
        return clean(&path);
    }
    clean(Utf8WindowsPath::new(cwd).join(path).as_str())
}

/// The file path of a URI path, without the `/` in front of a drive
/// letter and with backslashes.
pub fn filepath(url_path: &str) -> String {
    let path = match url_path.strip_prefix('/') {
        Some(p) if has_drive(p) => p,
        _ => url_path,
    };
    path.replace('/', "\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    const CWD: &str = r"c:\work\dir";

    #[test]
    fn filepaths() {
        for (p, want) in [
            ("/c:/test/folder", r"c:\test\folder"),
            ("/c:", "c:"),
            ("/x/y", r"\x\y"),
            ("//host/share/x", r"\\host\share\x"),
            ("/1:/x", r"\1:\x"),
            ("", ""),
        ] {
            assert_eq!(filepath(p), want, "{p}");
        }
    }

    #[test]
    fn absolute() {
        for (p, want) in [
            (r"c:\test\folder", r"c:\test\folder"),
            ("d:/a/../b", r"d:\b"),
            (r"a\b\..\c", r"c:\work\dir\a\c"),
            (r"..\..\..\a", r"c:\a"),
            (r"\x\y", r"c:\x\y"),
            ("d:x", r"d:\x"),
            ("d:", r"d:\"),
            ("", CWD),
            (".", CWD),
            (r".\b:x", r"c:\work\dir\b:x"),
            // superdb/zui#1284
            (r"\\34.82.284.241\foo", r"\\34.82.284.241\foo"),
            ("//34.82.284.241/foo", r"\\34.82.284.241\foo"),
            (r"\\?\c:\a", r"\\?\c:\a"),
            (r"\\.\pipe\a", r"\\.\pipe\a"),
            ("///srv/share/x", r"\\\srv\share\x"),
            ("//", r"\\"),
            (r"\??\c:\x", r"\??\c:\x"),
            (r"\??\UNC\h\s\..\x", r"\??\UNC\h\s\x"),
            (r"\\?\unc\h\s\a\..\..\x", r"\\?\unc\h\s\x"),
            (r"\\.\UNC\h\s\..\x", r"\\.\UNC\h\s\x"),
        ] {
            assert_eq!(abs(p, CWD), want, "{p}");
        }
        let unc = r"\\host\share\dir";
        assert_eq!(abs("a", unc), r"\\host\share\dir\a");
        assert_eq!(abs(r"\a", unc), r"\\host\share\a");
    }

    #[test]
    fn cleans() {
        for (p, want) in [
            ("c:", "c:"),
            (r"c:\", r"c:\"),
            (r"c:\abc", r"c:\abc"),
            (r"c:abc\..\..\.\.\", r"c:.."),
            (r"c:\abc\def\..\..", r"c:\"),
            (r"c:\..\abc", r"c:\abc"),
            (r"c:..\abc", r"c:..\abc"),
            (r"c:\a\\0.sup", r"c:\a\0.sup"),
            (r"c:\a\b:x", r"c:\a\b:x"),
            ("/", r"\"),
            (r"\\host\share\foo\..\bar", r"\\host\share\bar"),
            ("//host/share/foo/../baz", r"\\host\share\baz"),
            (r"\\host\share\foo\..\..\..\..\bar", r"\\host\share\bar"),
            (r"\\a\b", r"\\a\b"),
            (r"\\.\C:\a\..\..\..\..\bar", r"\\.\C:\bar"),
            (r"\\.\C:\\\\a", r"\\.\C:\a"),
            (r"\\?\C:\", r"\\?\C:\"),
            (r"\\?\C:\a/.\b\..\c", r"\\?\C:\a\c"),
            (r"\\?\UNC\host\share\a\..\..", r"\\?\UNC\host\share\"),
            (r"\\.\UNC\h\s\..\..\x", r"\\.\UNC\h\s\x"),
            (r"\\.\UNC\h\s", r"\\.\UNC\h\s"),
            ("///a/b/0.sup", r"\\\a\b\0.sup"),
            (r"\??\c:\a\..\..\x", r"\??\c:\x"),
            (r"a\..\c:\x", r".\c:\x"),
            (r".\b:x\0.sup", r".\b:x\0.sup"),
            (r"c:a\..", "c:."),
            (r"\a\..\??\c:\x", r"\.\??\c:\x"),
            ("", "."),
            ("abc/def/../..", "."),
            ("../../abc", r"..\..\abc"),
            ("abc//def//ghi", r"abc\def\ghi"),
            ("/abc/def/../../..", r"\"),
            ("é/ü/../x", r"é\x"),
        ] {
            assert_eq!(clean(p), want, "{p}");
        }
    }
}

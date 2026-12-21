//! The file engine against Go's `super`, where storage behavior shows.
//!
//! * Errors: Go's `super db init` and `super -i sup` fail with the file
//!   engine's errors (missing files, directories, permissions, a file in
//!   the way of a directory), which the Rust engine must word the same.
//! * Lakes: a lake Go wrote, copied file by file through the Rust engine
//!   (`list`, `get`, `put` and `put_if_not_exists`), is a lake Go reads
//!   back the same, with the same file modes.
//!
//! It runs `$SUPER` (the pinned Go `super`) with `HOME` and every lake in
//! a temporary directory.  Without `$SUPER` it checks nothing.

use std::path::{Path, PathBuf};
use std::process::Command;

use superdb_db::storage::{Engine, FileSystem, Uri, get, put};

/// The Go `super` to compare with, if `$SUPER` names one.
fn go_super() -> Option<PathBuf> {
    match std::env::var_os("SUPER") {
        Some(s) => Some(PathBuf::from(s)),
        None => {
            eprintln!("SUPER isn't set: not comparing with Go");
            None
        }
    }
}

/// Runs Go's `super` with `args`, `HOME` in `tmp`, returning whether it
/// succeeded, its standard output and its standard error.
fn run(go: &Path, tmp: &Path, args: &[&str]) -> (bool, String, String) {
    let home = tmp.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let out = Command::new(go)
        .args(args)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env_remove("SUPER_DB")
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

fn uri(p: &Path) -> Uri {
    Uri::parse(p.to_str().unwrap()).unwrap()
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

#[test]
fn errors_match_go() {
    let Some(go) = go_super() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let fs = FileSystem::new();

    // A file in the way of the lake's directory: Go's checkPath.
    let file = t.join("file");
    std::fs::write(&file, "x\n").unwrap();
    let lake = file.join("lake");
    let (ok, _, stderr) = run(&go, t, &["db", "init", s(&lake)]);
    assert!(!ok);
    let rust = fs
        .put_if_not_exists(&uri(&lake.join("superdb.bsup")), b"")
        .unwrap_err();
    assert_eq!(stderr.trim_end(), rust.to_string());

    // A missing input, a directory and an unreadable file: Go's super
    // prefixes the engine's error with the path.
    let dir = t.join("adir");
    std::fs::create_dir(&dir).unwrap();
    let unreadable = t.join("unreadable");
    std::fs::write(&unreadable, "{a:1}\n").unwrap();
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut paths = vec![t.join("missing.sup"), dir];
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads anything, so there's nothing to compare.
        if std::fs::read(&unreadable).is_err() {
            paths.push(unreadable);
        }
    }
    for p in paths {
        let (ok, _, stderr) = run(&go, t, &["-i", "sup", s(&p)]);
        assert!(!ok);
        let rust = get(&fs, &uri(&p)).unwrap_err();
        assert_eq!(
            stderr.trim_end(),
            format!("{}: {rust}", p.display()),
            "{}",
            p.display()
        );
    }
}

/// A `super db log` line, with the branch names in a commit's
/// decoration, "commit <id> (HEAD -> main, dev)", sorted.
fn sort_decorations(line: &str) -> String {
    let Some((head, rest)) = line.split_once(" (") else {
        return line.to_string();
    };
    let Some(names) = rest.strip_suffix(')') else {
        return line.to_string();
    };
    let mut names: Vec<_> = names.split(", ").collect();
    names.sort();
    format!("{head} ({})", names.join(", "))
}

/// Every file under `root`, by its path relative to `root`, with its size,
/// found with the engine's `list`.
fn walk(fs: &FileSystem, root: &Path, rel: &Path, out: &mut Vec<(PathBuf, u64)>) {
    for info in fs.list(&uri(&root.join(rel))).unwrap() {
        let path = rel.join(&info.name);
        if root.join(&path).is_dir() {
            walk(fs, root, &path, out);
        } else {
            out.push((path, info.size));
        }
    }
}

#[test]
fn go_reads_lake_copied_by_rust() {
    let Some(go) = go_super() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let lake = t.join("lake");
    let attach = |l: &Path| vec!["db".to_string(), "-attach".into(), s(l).into()];
    let go_db = |l: &Path, args: &[&str]| {
        let mut a = attach(l);
        a.extend(args.iter().map(|s| s.to_string()));
        let a: Vec<&str> = a.iter().map(|s| s.as_str()).collect();
        let (ok, stdout, stderr) = run(&go, t, &a);
        assert!(ok, "super {a:?}: {stderr}");
        stdout
    };
    let (ok, _, stderr) = run(&go, t, &["db", "init", s(&lake)]);
    assert!(ok, "{stderr}");
    go_db(&lake, &["create", "-q", "-orderby", "a", "t1"]);
    let data = t.join("data.sup");
    std::fs::write(&data, "{a:2,b:\"x\"}\n{a:1,b:\"y\"}\n").unwrap();
    go_db(&lake, &["load", "-q", "-use", "t1", s(&data)]);
    go_db(&lake, &["branch", "-q", "-use", "t1", "dev"]);

    // Copy the lake through the Rust engine: journal entries with
    // put_if_not_exists, as the journal writes them, and the rest with put.
    let fs = FileSystem::new();
    let mut files = Vec::new();
    walk(&fs, &lake, Path::new(""), &mut files);
    let copy = t.join("copy");
    for (rel, size) in &files {
        let b = get(&fs, &uri(&lake.join(rel))).unwrap();
        assert_eq!(b.len() as u64, *size);
        let dst = uri(&copy.join(rel));
        let name = rel.file_name().unwrap().to_str().unwrap();
        if name.ends_with(".bsup") && name.chars().next().unwrap().is_ascii_digit() {
            fs.put_if_not_exists(&dst, &b).unwrap();
        } else {
            put(&fs, &dst, &b).unwrap();
        }
    }
    let mut copied = Vec::new();
    walk(&fs, &copy, Path::new(""), &mut copied);
    assert_eq!(copied, files);

    for args in [
        &["ls"][..],
        &["ls", "t1"],
        &["-s", "-c", "from t1"],
        &["-s", "-c", "from t1@dev | sort b"],
        &["log", "-use", "t1"],
    ] {
        // Go lists a table's branches, and decorates a commit in its log
        // with them, in map order, which varies from run to run (a Go bug;
        // see port/DIVERGENCES.md), so compare sorted.
        let sorted = |s: String| {
            let mut lines: Vec<_> = s.lines().map(sort_decorations).collect();
            lines.sort();
            lines
        };
        assert_eq!(
            sorted(go_db(&copy, args)),
            sorted(go_db(&lake, args)),
            "{args:?}"
        );
    }

    #[cfg(unix)]
    for (rel, _) in &files {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode();
        assert_eq!(
            mode(&copy.join(rel)),
            mode(&lake.join(rel)),
            "{}",
            rel.display()
        );
        let dir = rel.parent().unwrap();
        assert_eq!(
            mode(&copy.join(dir)),
            mode(&lake.join(dir)),
            "{}",
            dir.display()
        );
    }
}

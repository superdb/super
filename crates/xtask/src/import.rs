//! `cargo xtask import-tests`: copies the ztests, their data and the book
//! from a Go super tree into this repository.
//!
//! What it copies, from the files git tracks in the Go tree:
//!
//! - to `ztests/`, at the same path relative to the Go tree's root, every
//!   file that isn't Go code (`*.go`) and has a path component named
//!   `ztests` or `testdata`, plus the few other data files the port's tests
//!   read ([`EXTRA`]).  So `runtime/ztests/op/count.yaml` in Go is
//!   `ztests/runtime/ztests/op/count.yaml` here, test ids (paths relative to
//!   `ztests/`) are Go's, and the relative paths in the tests (`source:
//!   ../../testdata/babble.sup`) still work;
//! - to `book/`, the whole of Go's `book/`.
//!
//! It deletes the files git tracks under `ztests/` and `book/` that the Go
//! tree no longer has (except [`KEEP`], which are this repository's own,
//! such as the book's playground;
//! untracked files, such as the book's build outputs or a test being
//! written, are left alone), writes the Go commit to `port/SUPER_PIN`, and
//! reports the files it added, removed and changed.  It refuses a Go tree
//! with uncommitted changes, and reads everything before writing anything.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args;

/// Files outside `ztests` and `testdata` directories that the port's tests
/// read: the parser's query lists (superdb-compiler's parser tests and
/// corpora) and a SUP file (xtask's sup test reads every `.sup` file).
pub const EXTRA: &[&str] = &[
    "compiler/parser/invalid.spq",
    "compiler/parser/valid.spq",
    "sup/test.sup",
];

/// Files under the destination directories that belong to this
/// repository, not the Go tree, so the import leaves them alone: neither
/// copied from Go nor deleted.  A path ending in "/" keeps everything
/// under it.  The book's playground runs this repository's engine built
/// for WebAssembly (crates/superdb-wasm), with its own build and glue.
/// from-type.yaml has a fix Go doesn't (its cat can die of SIGPIPE, #94),
/// and Go is frozen.
pub const KEEP: &[&str] = &[
    "ztests/README.md",
    "ztests/compiler/semantic/ztests/from-type.yaml",
    "book/.gitignore",
    "book/Makefile",
    "book/README.md",
    "book/super-example/",
];

/// Whether `rel` is one of [`KEEP`]'s.
pub fn kept(rel: &str) -> bool {
    KEEP.iter()
        .any(|k| rel == *k || (k.ends_with('/') && rel.starts_with(k)))
}

#[derive(Args)]
pub struct ImportArgs {
    /// The Go super tree (a git checkout) to import from.
    #[arg(long, value_name = "DIR")]
    from: PathBuf,
    /// Report what would change without changing anything.
    #[arg(long)]
    dry_run: bool,
    /// The repository to import into.  [default: this workspace]
    #[arg(long, value_name = "DIR")]
    to: Option<PathBuf>,
}

/// A file to import: its path in the Go tree, which is also its path
/// under the destination directory, and whether it's executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub rel: String,
    pub exec: bool,
}

/// Where a Go file goes in this repository, or `None` if it isn't
/// imported.
pub fn destination(rel: &str) -> Option<String> {
    if rel.starts_with("book/") {
        return (!kept(rel)).then(|| rel.to_string());
    }
    if rel.ends_with(".go") {
        return None;
    }
    let dirs = rel.rsplit_once('/').map_or("", |(d, _)| d);
    if dirs.split('/').any(|c| c == "ztests" || c == "testdata") || EXTRA.contains(&rel) {
        return Some(format!("ztests/{rel}"));
    }
    None
}

/// The files git tracks in `tree`, with their exec bits.
fn tracked(tree: &Path) -> Result<Vec<Source>, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(tree)
        .args(["ls-files", "--stage", "-z"])
        .output()
        .map_err(|e| format!("running git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{} is not a git checkout: {}",
            tree.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let mut files = Vec::new();
    for entry in out.stdout.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        // <mode> <object> <stage>\t<path>
        let entry = String::from_utf8_lossy(entry);
        let (meta, rel) = entry
            .split_once('\t')
            .ok_or_else(|| format!("unexpected git ls-files output: {entry:?}"))?;
        let mode = meta.split(' ').next().unwrap_or("");
        match mode {
            "100644" | "100755" => files.push(Source {
                rel: rel.to_string(),
                exec: mode == "100755",
            }),
            // Symlinks and submodules: none in the parts imported, and
            // they'd need more than a copy.
            _ if destination(rel).is_some() => {
                return Err(format!("{rel}: can't import a file of git mode {mode}"));
            }
            _ => {}
        }
    }
    Ok(files)
}

/// The commit `tree` is at.  Refuses a tree whose tracked files differ
/// from that commit: the import would copy files no commit has, and
/// `port/SUPER_PIN`, which CI checks out, has to name a commit.
fn clean_commit(tree: &Path) -> Result<String, String> {
    let git = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(tree)
            .args(args)
            .output()
            .map_err(|e| format!("running git: {e}"))
    };
    let out = git(&["rev-parse", "HEAD"])?;
    if !out.status.success() {
        return Err(format!("can't get the commit of {}", tree.display()));
    }
    let head = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let status = git(&["status", "--porcelain", "--untracked-files=no"])?;
    if !status.status.success() {
        return Err(format!("git status failed in {}", tree.display()));
    }
    if !status.stdout.is_empty() {
        return Err(format!(
            "{} has uncommitted changes; commit or stash them first:\n{}",
            tree.display(),
            String::from_utf8_lossy(&status.stdout).trim_end()
        ));
    }
    Ok(head)
}

/// The files git tracks under `ztests/` and `book/` in `root`, except
/// [`KEEP`].  Untracked files (build outputs such as the book's bundle,
/// a test being written) are never compared or deleted.
fn tracked_dest(root: &Path) -> Result<Vec<String>, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z", "--", "ztests", "book"])
        .output()
        .map_err(|e| format!("running git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{} is not a git checkout: {}",
            root.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out
        .stdout
        .split(|&b| b == 0)
        .filter(|e| !e.is_empty())
        .map(|e| String::from_utf8_lossy(e).into_owned())
        .filter(|rel| !kept(rel))
        .collect())
}

/// What an import changes.
#[derive(Default, Debug)]
pub struct Changes {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
    pub unchanged: usize,
    /// The Go commit imported.
    pub commit: String,
    /// `port/SUPER_PIN` before the import, if it was different.
    pub old_pin: Option<String>,
}

pub fn import_tests(args: ImportArgs) -> Result<(), String> {
    let to = match args.to {
        Some(p) => p,
        None => Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."),
    };
    let to = to
        .canonicalize()
        .map_err(|e| format!("{}: {e}", to.display()))?;
    let from = args
        .from
        .canonicalize()
        .map_err(|e| format!("{}: {e}", args.from.display()))?;
    let changes = import(&from, &to, args.dry_run)?;
    let commit = &changes.commit;

    let verb = if args.dry_run { "would be " } else { "" };
    for (what, list) in [
        ("added", &changes.added),
        ("removed", &changes.removed),
        ("changed", &changes.changed),
    ] {
        for f in list.iter() {
            println!("{what:<8} {f}");
        }
    }
    println!(
        "{} {verb}added, {} {verb}removed, {} {verb}changed, {} unchanged, from {} at {}",
        changes.added.len(),
        changes.removed.len(),
        changes.changed.len(),
        changes.unchanged,
        from.display(),
        commit
    );
    if let Some(old) = &changes.old_pin {
        println!(
            "port/SUPER_PIN {verb}changed from {} to {commit}",
            if old.is_empty() { "nothing" } else { old }
        );
    }
    if !changes.added.is_empty() || !changes.removed.is_empty() || !changes.changed.is_empty() {
        println!(
            "Next: run `cargo xtask ztest --check` and `cargo xtask mdtest --check` \
             with SUPER built from {commit}, and update the pass lists."
        );
    }
    Ok(())
}

/// Imports from the Go tree `from` into the repository `to`.  Everything
/// is read and compared before anything is written, so an error leaves
/// `to` as it was.
pub fn import(from: &Path, to: &Path, dry_run: bool) -> Result<Changes, String> {
    if !from.join("book/book.toml").is_file() {
        return Err(format!("{} is not a super tree", from.display()));
    }
    let commit = clean_commit(from)?;

    // Read: the Go files wanted, and what's here now.
    let mut want: BTreeMap<String, (Vec<u8>, bool)> = BTreeMap::new();
    for src in tracked(from)? {
        if let Some(dest) = destination(&src.rel).filter(|d| !kept(d)) {
            let data = fs::read(from.join(&src.rel)).map_err(|e| format!("{}: {e}", src.rel))?;
            want.insert(dest, (data, src.exec));
        }
    }
    let mut changes = Changes {
        commit: commit.clone(),
        ..Default::default()
    };
    let mut writes = Vec::new();
    for (dest, (data, exec)) in &want {
        let path = to.join(dest);
        match fs::read(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                changes.added.push(dest.clone());
                writes.push(dest);
            }
            Err(e) => return Err(format!("{dest}: {e}")),
            Ok(old) => {
                let had_exec = fs::metadata(&path)
                    .map_err(|e| format!("{dest}: {e}"))?
                    .permissions()
                    .mode()
                    & 0o111
                    != 0;
                if old == *data && had_exec == *exec {
                    changes.unchanged += 1;
                } else {
                    changes.changed.push(dest.clone());
                    writes.push(dest);
                }
            }
        }
    }
    for dest in tracked_dest(to)? {
        if !want.contains_key(&dest) && to.join(&dest).symlink_metadata().is_ok() {
            changes.removed.push(dest);
        }
    }
    let pin_path = to.join("port/SUPER_PIN");
    let old_pin = fs::read_to_string(&pin_path).unwrap_or_default();
    if old_pin.trim() != commit {
        changes.old_pin = Some(old_pin.trim().to_string());
    }
    if dry_run {
        return Ok(changes);
    }

    // Write.
    for dest in writes {
        let (data, exec) = &want[dest];
        let path = to.join(dest);
        fs::create_dir_all(path.parent().expect("has a parent"))
            .map_err(|e| format!("{dest}: {e}"))?;
        fs::write(&path, data).map_err(|e| format!("{dest}: {e}"))?;
        let mode = if *exec { 0o755 } else { 0o644 };
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))
            .map_err(|e| format!("{dest}: {e}"))?;
    }
    for dest in &changes.removed {
        let path = to.join(dest);
        fs::remove_file(&path).map_err(|e| format!("{dest}: {e}"))?;
        remove_empty_parents(to, &path);
    }
    if changes.old_pin.is_some() {
        fs::create_dir_all(to.join("port")).map_err(|e| format!("port: {e}"))?;
        fs::write(&pin_path, format!("{commit}\n")).map_err(|e| format!("port/SUPER_PIN: {e}"))?;
    }
    Ok(changes)
}

/// Removes the directories above `path`, up to `root`, that are empty.
fn remove_empty_parents(root: &Path, path: &Path) {
    let mut dir = path.parent();
    while let Some(d) = dir {
        if d == root || fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

#[cfg(test)]
mod tests {
    use super::{destination, import};
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let st = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            st.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&st.stderr)
        );
    }

    fn write(root: &Path, rel: &str, data: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    }

    /// A Go tree with a book and two ztests, committed; and a destination
    /// repository holding an older import.
    fn setup() -> (tempfile::TempDir, tempfile::TempDir) {
        let go = tempfile::tempdir().unwrap();
        write(go.path(), "book/book.toml", "[book]\n");
        write(go.path(), "runtime/ztests/op/count.yaml", "new\n");
        write(go.path(), "runtime/ztests/op/head.yaml", "head\n");
        write(go.path(), "runtime/op.go", "package op\n");
        git(go.path(), &["init", "-q"]);
        git(go.path(), &["add", "."]);
        git(go.path(), &["commit", "-q", "-m", "go"]);

        let to = tempfile::tempdir().unwrap();
        write(to.path(), "book/book.toml", "[book]\n");
        write(to.path(), "ztests/runtime/ztests/op/count.yaml", "old\n");
        write(to.path(), "ztests/runtime/ztests/op/gone.yaml", "gone\n");
        write(to.path(), "ztests/README.md", "ours\n");
        write(to.path(), "port/SUPER_PIN", "0000\n");
        git(to.path(), &["init", "-q"]);
        git(to.path(), &["add", "."]);
        git(to.path(), &["commit", "-q", "-m", "rs"]);
        (go, to)
    }

    #[test]
    fn untracked_files_are_left_alone() {
        let (go, to) = setup();
        // Build outputs and work in progress, which git doesn't track.
        write(to.path(), "book/super-example.bundle.js", "bundle");
        write(to.path(), "book/src/super.wasm", "wasm");
        write(to.path(), "ztests/runtime/ztests/op/wip.yaml", "wip");
        write(to.path(), "ztests/.DS_Store", "mac");

        let dry = import(go.path(), to.path(), true).unwrap();
        assert_eq!(dry.removed, ["ztests/runtime/ztests/op/gone.yaml"]);

        let c = import(go.path(), to.path(), false).unwrap();
        assert_eq!(c.added, ["ztests/runtime/ztests/op/head.yaml"]);
        assert_eq!(c.changed, ["ztests/runtime/ztests/op/count.yaml"]);
        assert_eq!(c.removed, ["ztests/runtime/ztests/op/gone.yaml"]);
        assert_eq!(c.unchanged, 1);
        for kept in [
            "book/super-example.bundle.js",
            "book/src/super.wasm",
            "ztests/runtime/ztests/op/wip.yaml",
            "ztests/.DS_Store",
            "ztests/README.md",
        ] {
            assert!(to.path().join(kept).exists(), "{kept} was deleted");
        }
        assert!(
            !to.path()
                .join("ztests/runtime/ztests/op/gone.yaml")
                .exists()
        );
        let pin = fs::read_to_string(to.path().join("port/SUPER_PIN")).unwrap();
        assert_eq!(pin.trim(), c.commit);
        assert!(!c.commit.contains("dirty"));
    }

    #[test]
    fn kept_files_are_not_copied() {
        let (go, to) = setup();
        let kept = "compiler/semantic/ztests/from-type.yaml";
        write(go.path(), kept, "go\n");
        git(go.path(), &["add", "."]);
        git(go.path(), &["commit", "-q", "-m", "kept"]);
        write(to.path(), &format!("ztests/{kept}"), "ours\n");
        git(to.path(), &["add", "."]);
        git(to.path(), &["commit", "-q", "-m", "kept"]);

        let c = import(go.path(), to.path(), false).unwrap();
        let dest = format!("ztests/{kept}");
        assert!(!c.changed.contains(&dest), "{:?}", c.changed);
        assert!(!c.removed.contains(&dest), "{:?}", c.removed);
        let got = fs::read_to_string(to.path().join(&dest)).unwrap();
        assert_eq!(got, "ours\n");
    }

    #[test]
    fn dirty_source_is_refused_before_writing() {
        for dirty in ["delete", "modify"] {
            let (go, to) = setup();
            let f = go.path().join("runtime/ztests/op/head.yaml");
            if dirty == "delete" {
                fs::remove_file(&f).unwrap();
            } else {
                fs::write(&f, "changed\n").unwrap();
            }
            let err = import(go.path(), to.path(), false).unwrap_err();
            assert!(err.contains("uncommitted changes"), "{dirty}: {err}");
            let read = |rel: &str| fs::read_to_string(to.path().join(rel)).unwrap();
            assert_eq!(
                read("ztests/runtime/ztests/op/count.yaml"),
                "old\n",
                "{dirty}"
            );
            assert_eq!(
                read("ztests/runtime/ztests/op/gone.yaml"),
                "gone\n",
                "{dirty}"
            );
            assert_eq!(read("port/SUPER_PIN"), "0000\n", "{dirty}");
            assert!(
                !to.path()
                    .join("ztests/runtime/ztests/op/head.yaml")
                    .exists()
            );
        }
    }

    #[test]
    fn destinations() {
        let d = |s| destination(s);
        assert_eq!(
            d("runtime/ztests/op/count.yaml").as_deref(),
            Some("ztests/runtime/ztests/op/count.yaml")
        );
        assert_eq!(d("ztests/x.yaml").as_deref(), Some("ztests/ztests/x.yaml"));
        assert_eq!(
            d("sio/parquetio/ztests/dns.parquet").as_deref(),
            Some("ztests/sio/parquetio/ztests/dns.parquet")
        );
        assert_eq!(
            d("testdata/babble.sup").as_deref(),
            Some("ztests/testdata/babble.sup")
        );
        assert_eq!(
            d("compiler/parser/valid.spq").as_deref(),
            Some("ztests/compiler/parser/valid.spq")
        );
        assert_eq!(d("book/book.toml").as_deref(), Some("book/book.toml"));
        // The playground is this repository's own.
        assert_eq!(d("book/super-example/main.go"), None);
        assert_eq!(d("book/super-example/super.js"), None);
        assert_eq!(d("book/Makefile"), None);
        assert_eq!(d("runtime/ztests/ztest_test.go"), None);
        assert_eq!(d("compiler/parser/parser.peg"), None);
        assert_eq!(d("Makefile"), None);
        assert_eq!(d("ztests.yaml"), None);
        assert_eq!(d("myztests/x.yaml"), None);
    }
}

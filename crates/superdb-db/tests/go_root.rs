//! The lake's read path against Go's `super`: Rust opens lakes Go made
//! (with branches, merges, deletes, a dropped and a renamed table, and a
//! vacate) and lists the same tables, branches, branch tips, commits and
//! objects as Go's `from :tables`, `:branches`, `<table>:branches`,
//! `<table>:log` and `<table>@<revision>:objects`.
//!
//! The tests run `$SUPER` (the pinned Go `super`) with `HOME` and the lake
//! in a temporary directory.  Without `$SUPER` they check nothing.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use superdb::{Context, Value};
use superdb_dag::Uuid;
use superdb_db::commits::{View, to_objects};
use superdb_db::data::sort_objects;
use superdb_db::storage::{Engine, FileSystem, Uri};
use superdb_db::table::package_marshaler;
use superdb_db::{ErrorKind, Root, Table};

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

/// Go's `super db -attach <lake>`, with `HOME` in a temporary directory.
struct Go {
    bin: PathBuf,
    tmp: tempfile::TempDir,
}

impl Go {
    fn new(bin: PathBuf) -> Go {
        let go = Go {
            bin,
            tmp: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(go.home()).unwrap();
        let out = go.cmd(&["db", "init", "-q"], Some(&go.lake()), "");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        go
    }

    fn home(&self) -> PathBuf {
        self.tmp.path().join("home")
    }

    fn lake(&self) -> PathBuf {
        self.tmp.path().join("lake")
    }

    fn cmd(&self, args: &[&str], last: Option<&Path>, stdin: &str) -> Output {
        use std::io::Write;
        let mut child = Command::new(&self.bin)
            .args(args)
            .args(last)
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env_remove("SUPER_DB")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// Runs `super db -attach <lake> args...` with `stdin`, returning its
    /// standard output and failing the test if it fails.
    fn db_in(&self, stdin: &str, args: &[&str]) -> String {
        let lake = self.lake();
        let mut all = vec!["db", "-attach", lake.to_str().unwrap()];
        all.extend_from_slice(args);
        let out = self.cmd(&all, None, stdin);
        assert!(
            out.status.success(),
            "super db {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn db(&self, args: &[&str]) -> String {
        self.db_in("", args)
    }

    /// Loads `data` into `commitish`, returning the new commit.
    fn load(&self, commitish: &str, data: &str) -> Uuid {
        commit_id(&self.db_in(data, &["load", "-use", commitish, "-"]))
    }

    /// The values of a query's `-s` output, without type declarations, in
    /// Go's order.
    fn lines(&self, query: &str) -> Vec<String> {
        values(&self.db(&["-s", "-c", query]))
    }

    /// The same, sorted (Go lists tables and branches in map order).
    fn sorted(&self, query: &str) -> Vec<String> {
        let mut v = self.lines(query);
        v.sort();
        v
    }

    fn root(&self) -> Root {
        let engine: Arc<dyn Engine> = Arc::new(FileSystem::new());
        Root::open(engine, Uri::parse(self.lake().to_str().unwrap()).unwrap()).unwrap()
    }
}

/// The commit ID in `super db load`'s or `delete`'s output, `<id>
/// committed`.
fn commit_id(out: &str) -> Uuid {
    let word = out.split_whitespace().next().unwrap_or_default();
    Uuid::parse(word).unwrap_or_else(|| panic!("no commit in {out:?}"))
}

fn values(sup: &str) -> Vec<String> {
    sup.lines()
        .filter(|l| !l.starts_with("type "))
        .map(String::from)
        .collect()
}

/// Rust values as Go's `-s` prints a stream of them, without type
/// declarations.
fn rust_lines(vals: &[Value]) -> Vec<String> {
    let mut f = superdb::sup::Formatter::with_pretty(0);
    let sup: String = vals.iter().map(|v| f.format(v) + "\n").collect();
    values(&sup)
}

fn rust_sorted(vals: &[Value]) -> Vec<String> {
    let mut v = rust_lines(vals);
    v.sort();
    v
}

/// The objects of `table` at `commit` as Go's lister lists them.
fn rust_objects(table: &Table, commit: Uuid) -> Vec<String> {
    let mut objects = to_objects(&table.snapshot(commit).unwrap().select_all());
    sort_objects(&mut objects, table.order());
    let sctx = Context::new();
    let m = package_marshaler(&sctx);
    let vals: Vec<Value> = objects.iter().map(|o| m.marshal(o).unwrap()).collect();
    rust_lines(&vals)
}

/// A Go lake that's been through branch, merge, delete, branch delete,
/// drop, rename and vacate.  Returns it and commits to look at.
fn go_lake(bin: PathBuf) -> (Go, Vec<(&'static str, Uuid)>) {
    let go = Go::new(bin);
    go.db(&["create", "-q", "-orderby", "ts", "t1"]);
    go.db(&["create", "-q", "-orderby", "s:desc", "t2"]);
    go.db(&["create", "-q", "t3"]);
    go.db(&["create", "-q", "t4"]);
    let t1a = go.load("t1", "{ts:1,x:\"a\"} {ts:5,x:\"b\"}");
    go.load("t1", "{ts:3,y:1.5}");
    go.db(&["branch", "-q", "-use", "t1", "dev"]);
    go.load("t1@dev", "{ts:10,s:\"z\"} {ts:12,s:\"w\"} {ts:11,s:null}");
    go.load("t1", "{ts:-4,x:\"c\"}");
    go.db(&["merge", "-q", "-use", "t1@dev", "main"]);
    let id = go.db(&[
        "-f",
        "line",
        "-c",
        "from t1:objects | where min==3 | values id",
    ]);
    commit_id(&go.db(&["delete", "-use", "t1", id.trim()]));
    go.db(&["branch", "-q", "-use", "t1", "old"]);
    go.db(&["branch", "-q", "-d", "-use", "t1", "old"]);
    go.load("t1", "{ts:2.5,y:2.}");

    let t2a = go.load("t2", "{s:\"b\"} {s:\"d\"}");
    let t2b = go.load("t2", "{s:\"a\",n:1}");
    go.load("t2", "{s:\"z\"} {s:\"q\"} {s:null}");
    go.db(&["branch", "-q", "-use", "t2", "feature"]);
    go.load("t2@feature", "{s:\"m\"}");
    let out = go.db(&["vacate", "-f", "-use", &format!("t2@{t2b}")]);
    assert_eq!(out.trim(), "vacated 1 commit");

    go.load("t3", "1 2 3");
    go.db(&["rename", "t3", "t3x"]);
    go.load("t4", "{a:1}");
    go.db(&["drop", "-f", "t4"]);
    (go, vec![("t1", t1a), ("t2", t2a), ("t2", t2b)])
}

#[test]
fn rust_reads_go_lake() {
    let Some(bin) = go_super() else { return };
    let (go, earlier) = go_lake(bin);
    let root = go.root();
    let sctx = Context::new();

    // :tables and :branches, and each table's :branches.
    assert_eq!(
        rust_sorted(&root.batchify_tables(&sctx).unwrap()),
        go.sorted("from :tables")
    );
    let names: Vec<String> = root
        .list_tables()
        .unwrap()
        .into_iter()
        .map(|c| c.name)
        .collect();
    assert_eq!(names, ["t1", "t2", "t3x"]);
    let branches = go.sorted("from :branches");
    assert_eq!(branches.len(), 5, "{branches:?}");
    assert_eq!(
        rust_sorted(&root.batchify_branches(&sctx).unwrap()),
        branches
    );

    for name in ["t1", "t2", "t3x"] {
        let id = root.table_id(name).unwrap();
        let table = root.open_table(id).unwrap();
        let m = package_marshaler(&sctx);
        let mut vals = Vec::new();
        table.batchify_branches(&m, &mut vals).unwrap();
        assert_eq!(
            rust_sorted(&vals),
            go.sorted(&format!("from {name}:branches"))
        );

        // :log is the branch tips, then the commits from the tip back.
        let log = go.lines(&format!("from {name}:log"));
        let (mut tips, commits): (Vec<String>, Vec<String>) =
            log.into_iter().partition(|l| l.ends_with("::db.BranchTip"));
        tips.sort();
        assert_eq!(
            rust_sorted(&table.batchify_branch_tips(&sctx).unwrap()),
            tips
        );
        let main = root.commit_object(id, "main").unwrap();
        let mut reader = table.open_commit_log(&sctx, main);
        let mut vals = Vec::new();
        while let Some(v) = reader.read().unwrap() {
            vals.push(v);
        }
        assert_eq!(rust_lines(&vals), commits, "{name}:log");

        // Each branch's objects, by name and by commit.
        for branch in table.list_branches().unwrap() {
            let want = go.lines(&format!("from {name}@{}:objects", branch.name));
            assert!(!want.is_empty(), "{name}@{}", branch.name);
            let commit = table.resolve_revision(&branch.name).unwrap();
            assert_eq!(commit, branch.commit);
            assert_eq!(root.commit_object(id, &branch.name).unwrap(), commit);
            assert_eq!(rust_objects(&table, commit), want, "{name}@{}", branch.name);
            let by_id = table.resolve_revision(&commit.to_string()).unwrap();
            assert_eq!(rust_objects(&table, by_id), want);
        }
    }

    // Earlier commits, including the one a vacate made a base.
    let vacated = earlier[1].1;
    for (name, commit) in earlier {
        let table = root.open_table(root.table_id(name).unwrap()).unwrap();
        assert_eq!(
            rust_objects(&table, commit),
            go.lines(&format!("from {name}@{commit}:objects")),
            "{name}@{commit}"
        );
    }
    // The vacated commit is gone for both.
    let t2 = root.open_table(root.table_id("t2").unwrap()).unwrap();
    let log = go.lines("from t2:log");
    let commits = log.iter().filter(|l| l.ends_with("::Commit")).count();
    assert_eq!(commits, 2, "{log:?}");
    assert!(t2.commits().get(vacated).is_err());

    // The dropped and the renamed tables.
    for name in ["t3", "t4"] {
        let e = root.table_id(name).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TableNotFound);
    }
    let main = t2.main().unwrap();
    assert_eq!(main.table.name, "t2");
    assert_eq!(
        main.branch.commit,
        root.commit_object(t2.id(), "main").unwrap()
    );
    let e = t2.lookup_branch_by_name("old").unwrap_err();
    assert_eq!(e.kind(), ErrorKind::BranchNotFound);
    let t1 = root.open_table(root.table_id("t1").unwrap()).unwrap();
    assert_eq!(
        t1.lookup_branch_by_name("old").unwrap_err().to_string(),
        "\"old\": branch not found"
    );
}

/// Rust's error for a directory that holds no lake is Go's.
#[test]
fn open_missing_lake() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let nope = go.tmp.path().join("nope");
    let out = go.cmd(&["db", "ls", "-attach"], Some(&nope), "");
    assert!(!out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    let engine: Arc<dyn Engine> = Arc::new(FileSystem::new());
    let e = Root::open(engine, Uri::parse(nope.to_str().unwrap()).unwrap())
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::DatabaseNotExist);
    assert_eq!(stderr.lines().next().unwrap(), e.to_string());
}

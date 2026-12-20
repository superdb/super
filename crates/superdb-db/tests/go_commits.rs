//! Commits and data objects against Go's `super`.
//!
//! * Rust reads Go's lakes: the snapshot at a branch's tip, read from
//!   Go's snapshot file or built from Go's commit objects (and from a base
//!   left by `super db vacate`), lists the same objects in the same order
//!   as Go's `from <table>:objects`.
//! * Go reads Rust's commit objects and snapshots: commits Rust writes on
//!   a Go tip are listed, scanned and logged by Go at those commits
//!   (`from <table>@<commit>`), and Go's own commit objects and snapshots,
//!   rewritten by Rust, read back the same.
//!
//! The journal isn't ported yet (P4-1), so the tests find tips in the
//! output of `super db load` and tables in `from :tables`, and read commit
//! objects by ID.  They run `$SUPER` (the pinned Go `super`) with `HOME`
//! and every lake in a temporary directory.  Without `$SUPER` they check
//! nothing.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use superdb::marshal::TypeStyle;
use superdb::{Context, Marshaler, Value};
use superdb_dag::{Uuid, Which};
use superdb_db::commits::{Object, Store, View, to_objects};
use superdb_db::data::{self, sort_objects};
use superdb_db::storage::{Engine, FileSystem, Uri};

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

/// A Go lake in a temporary directory, with `HOME` there too.
struct Lake {
    go: PathBuf,
    tmp: tempfile::TempDir,
}

impl Lake {
    fn new(go: PathBuf) -> Lake {
        let lake = Lake {
            go,
            tmp: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(lake.home()).unwrap();
        let path = lake.path();
        lake.run(&["db", "init", "-q", path.to_str().unwrap()], "");
        lake.run(&["db", "attach", "-q", path.to_str().unwrap()], "");
        lake
    }

    fn home(&self) -> PathBuf {
        self.tmp.path().join("home")
    }

    fn path(&self) -> PathBuf {
        self.tmp.path().join("lake")
    }

    /// Runs Go's `super` with `args` and `stdin`, returning its standard
    /// output, and fails if it fails.
    fn run(&self, args: &[&str], stdin: &str) -> String {
        let mut child = Command::new(&self.go)
            .args(args)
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
        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(out.status.success(), "super {args:?}: {stderr}{stdout}");
        stdout
    }

    /// Runs a query, returning its values as SUP lines without type
    /// declarations.
    fn query(&self, q: &str) -> Vec<String> {
        self.run(&["db", "-s", "-c", q], "")
            .lines()
            .filter(|l| !l.starts_with("type "))
            .map(str::to_string)
            .collect()
    }

    /// Loads `data` into `table`, returning the new commit.
    fn load(&self, table: &str, data: &str) -> Uuid {
        let out = self.run(&["db", "load", "-use", table, "-"], data);
        commit_id(&out)
    }

    fn table_id(&self, name: &str) -> String {
        let q = format!("from :tables | where name=='{name}' | values id");
        self.run(&["db", "-f", "line", "-c", &q], "")
            .trim()
            .to_string()
    }

    /// The store of `table`'s commits, as Rust opens it.
    fn store(&self, table: &str) -> Store {
        let dir = self.path().join(self.table_id(table)).join("commits");
        let engine: Arc<dyn Engine> = Arc::new(FileSystem::new());
        Store::open(engine, Uri::parse(dir.to_str().unwrap()).unwrap())
    }

    fn commits_dir(&self, table: &str) -> PathBuf {
        self.path().join(self.table_id(table)).join("commits")
    }
}

/// The commit ID in `super db load`'s or `super db delete`'s output,
/// `<id> committed`.
fn commit_id(out: &str) -> Uuid {
    let word = out.split_whitespace().next().unwrap_or_default();
    Uuid::parse(word).unwrap_or_else(|| panic!("no commit in {out:?}"))
}

/// The objects of `view` as Go's lister lists them: sorted, then
/// marshaled with package type names.
fn objects(view: &dyn View, order: Which) -> Vec<String> {
    let mut objects = to_objects(&view.select_all());
    sort_objects(&mut objects, order);
    let sctx = Context::new();
    let mut m = Marshaler::new(&sctx);
    m.decorate(TypeStyle::Package);
    objects
        .iter()
        .map(|o| superdb::sup::format_value(&m.marshal(o).unwrap()))
        .collect()
}

/// Removes the snapshot files of a table, so readers rebuild snapshots.
fn remove_snapshots(dir: &Path) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.to_str().unwrap().ends_with(".snap.bsup") {
            std::fs::remove_file(p).unwrap();
        }
    }
}

/// A Go lake with an ascending table `t1` (two types of values, a
/// delete) and a descending table `t2` keyed by strings.
fn go_lake(go: PathBuf) -> (Lake, Uuid, Uuid) {
    let lake = Lake::new(go);
    lake.run(&["db", "create", "-q", "-orderby", "ts", "t1"], "");
    lake.run(&["db", "create", "-q", "-orderby", "s:desc", "t2"], "");
    lake.load("t1", "{ts:1,x:\"a\"} {ts:5,x:\"b\"}");
    lake.load("t1", "{ts:3,y:1.5}");
    lake.load("t1", "{ts:10,s:\"z\"} {ts:12,s:\"w\"} {ts:11,s:null}");
    let id = lake.run(
        &[
            "db",
            "-f",
            "line",
            "-c",
            "from t1:objects | where min==3 | values id",
        ],
        "",
    );
    let out = lake.run(&["db", "delete", "-use", "t1", id.trim()], "");
    commit_id(&out);
    let t1 = lake.load("t1", "{ts:-4,x:\"c\"} {ts:2.5,y:2.}");
    lake.load("t2", "{s:\"b\"} {s:\"d\"}");
    lake.load("t2", "{s:\"a\",n:1}");
    let t2 = lake.load("t2", "{s:\"z\"} {s:\"q\"} {s:null}");
    (lake, t1, t2)
}

#[test]
fn rust_reads_go_snapshots() {
    let Some(go) = go_super() else { return };
    let (lake, t1, t2) = go_lake(go);
    for (table, tip, order) in [("t1", t1, Which::Asc), ("t2", t2, Which::Desc)] {
        let want = lake.query(&format!("from {table}:objects"));
        assert!(want.len() >= 3, "{want:?}");
        // From Go's snapshot file at the tip (Go wrote it for the query).
        let snap_file = lake.commits_dir(table).join(format!("{tip}.snap.bsup"));
        assert!(snap_file.exists());
        let store = lake.store(table);
        assert_eq!(
            objects(&*store.snapshot(tip).unwrap(), order),
            want,
            "{table}"
        );
        // Built from Go's commit objects.
        let built = lake.store(table).build_snapshot(tip).unwrap();
        assert_eq!(objects(&built, order), want, "{table}");
        remove_snapshots(&lake.commits_dir(table));
        assert_eq!(
            objects(&*lake.store(table).snapshot(tip).unwrap(), order),
            want
        );
        // At an earlier commit, as Go sees it.
        let path = store.path(tip).unwrap();
        assert!(path.len() >= 3);
        let at = path[1];
        let want = lake.query(&format!("from {table}@{at}:objects"));
        assert_eq!(
            objects(&*lake.store(table).snapshot(at).unwrap(), order),
            want
        );
    }
}

#[test]
fn rust_reads_go_vacated_lake() {
    let Some(go) = go_super() else { return };
    let (lake, tip, _) = go_lake(go);
    let store = lake.store("t1");
    let path = store.path(tip).unwrap();
    assert_eq!(path.len(), 5);
    // Vacate the commits before the third.
    let at = format!("t1@{}", path[2]);
    let out = lake.run(&["db", "vacate", "-f", "-use", &at], "");
    assert_eq!(out.trim(), "vacated 2 commits");
    let base = lake
        .commits_dir("t1")
        .join(format!("{}.base.bsup", path[3]));
    assert!(base.exists());
    remove_snapshots(&lake.commits_dir("t1"));
    let want = lake.query("from t1:objects");
    let store = lake.store("t1");
    assert_eq!(objects(&*store.snapshot(tip).unwrap(), Which::Asc), want);
    assert_eq!(*store.path(tip).unwrap(), path[..3]);
    // The base itself is a snapshot Go wrote.
    let b = std::fs::read(&base).unwrap();
    let snap = superdb_db::commits::Snapshot::decode(&b).unwrap();
    assert_eq!(snap.len(), 2);
}

#[test]
fn go_reads_rust_commits() {
    let Some(go) = go_super() else { return };
    let (lake, tip, _) = go_lake(go);
    let store = lake.store("t1");
    let snap = store.snapshot(tip).unwrap();
    let mut objs = to_objects(&snap.select_all());
    sort_objects(&mut objs, Which::Asc);
    let x = objs[0].clone();
    // Delete the first object, then add it back.
    let meta = Value::record([("by", Value::String("rust".into()))]);
    let a = Object::new_deletes(tip, 0, "rust", "delete one", &[x.id]);
    store.put(&a).unwrap();
    let b = Object::new_adds(
        a.commit,
        2,
        "rust",
        "add it back",
        meta,
        std::slice::from_ref(&x),
    );
    store.put(&b).unwrap();
    // Rust writes the snapshot at b, which Go then reads.
    store.snapshot(b.commit).unwrap();
    assert!(
        lake.commits_dir("t1")
            .join(format!("{}.snap.bsup", b.commit))
            .exists()
    );
    let fresh = lake.store("t1");
    let want_a = objects(&*fresh.snapshot(a.commit).unwrap(), Which::Asc);
    assert_eq!(want_a.len(), objs.len() - 1);
    assert_eq!(lake.query(&format!("from t1@{}:objects", a.commit)), want_a);
    let want_b = objects(&*fresh.snapshot(b.commit).unwrap(), Which::Asc);
    assert_eq!(want_b.len(), objs.len());
    assert_eq!(lake.query(&format!("from t1@{}:objects", b.commit)), want_b);
    // Go scans the data at both commits.
    let count = |c: Uuid| lake.query(&format!("from t1@{c} | count()"));
    let total: u64 = objs.iter().map(|o| o.count).sum();
    assert_eq!(count(b.commit), [total.to_string()]);
    assert_eq!(count(a.commit), [(total - x.count).to_string()]);
    // Go's log at b shows Rust's commits.
    let q = format!(
        "from t1@{}:log | where nameof(this)==\"Commit\" | head 3 | values {{author,message,retries,meta,parent}}",
        b.commit
    );
    let log = lake.query(&q);
    assert_eq!(
        log[..2],
        [
            format!(
                "{{author:\"rust\",message:\"add it back\",retries:2::uint8,meta:{{by:\"rust\"}},parent:{}}}",
                a.commit
            ),
            format!(
                "{{author:\"rust\",message:\"delete one\",retries:0::uint8,meta:null,parent:{tip}}}"
            ),
        ]
    );
}

#[test]
fn go_reads_rust_rewritten_lake() {
    let Some(go) = go_super() else { return };
    let (lake, tip, _) = go_lake(go);
    let want = lake.query("from t1:objects");
    let want_log = lake.query(
        "from t1:log | where nameof(this)==\"Commit\" | values {id,author,date,message,meta}",
    );
    let dir = lake.commits_dir("t1");
    // Rewrite every commit object and snapshot as Rust serializes it.
    let mut same = 0;
    let mut files = 0;
    for e in std::fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        let name = p.file_name().unwrap().to_str().unwrap().to_string();
        let b = std::fs::read(&p).unwrap();
        let out = if name.ends_with(".snap.bsup") {
            superdb_db::commits::Snapshot::decode(&b)
                .unwrap()
                .serialize()
                .unwrap()
        } else {
            Object::decode(&b).unwrap().serialize().unwrap()
        };
        files += 1;
        same += usize::from(out == b);
        std::fs::write(&p, out).unwrap();
    }
    assert!(files >= 5);
    eprintln!("{same} of {files} rewritten commit files are byte-identical to Go's");
    assert_eq!(lake.query("from t1:objects"), want);
    assert_eq!(
        lake.query(
            "from t1:log | where nameof(this)==\"Commit\" | values {id,author,date,message,meta}"
        ),
        want_log
    );
    remove_snapshots(&dir);
    assert_eq!(lake.query("from t1:objects"), want);
    let store = lake.store("t1");
    assert_eq!(objects(&*store.snapshot(tip).unwrap(), Which::Asc), want);
}

#[test]
fn commit_log_matches_go() {
    let Some(go) = go_super() else { return };
    let (lake, tip, _) = go_lake(go);
    let store = lake.store("t1");
    let sctx = Context::new();
    let mut log = store.open_commit_log(&sctx, tip, Uuid::default());
    let mut got = Vec::new();
    while let Some(v) = log.read().unwrap() {
        got.push(superdb::sup::format_value(&v));
    }
    let want = lake.query("from t1:log | where nameof(this)==\"Commit\"");
    assert_eq!(got.len(), 5);
    assert_eq!(got, want);
    // To a stop, which isn't included.
    let path = store.path(tip).unwrap();
    let mut log = store.open_commit_log(&sctx, tip, path[2]);
    let mut n = 0;
    while log.read().unwrap().is_some() {
        n += 1;
    }
    assert_eq!(n, 2);
}

#[test]
fn data_object_uris_match_go() {
    let Some(go) = go_super() else { return };
    let (lake, tip, _) = go_lake(go);
    let store = lake.store("t1");
    let data_dir = lake.path().join(lake.table_id("t1")).join("data");
    let path = Uri::parse(data_dir.to_str().unwrap()).unwrap();
    let objects = store.snapshot(tip).unwrap().select_all();
    assert!(!objects.is_empty());
    for o in objects {
        let uri = o.uri(&path);
        assert!(FileSystem::new().exists(&uri).unwrap(), "{uri}");
        assert_eq!(uri, data::uri(&path, o.id));
    }
}

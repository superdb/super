//! The journals, table and branch stores and the magic file against Go's
//! `super`: Rust reads the journals of a lake Go made (entries of every
//! kind, Go's snapshots and bases), and Go reads, and writes to, a lake
//! whose journals Rust made (Rust's entries, snapshots and bases).
//!
//! It runs `$SUPER` (the pinned Go `super`) with `HOME` and every lake in
//! a temporary directory.  Without `$SUPER` it checks nothing.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use superdb::marshal::TypeStyle;
use superdb::{Marshal, Marshaler};
use superdb_compiler::optimizer::sortkey::SortKey;
use superdb_dag::{Uuid, Which};
use superdb_db::storage::{Engine, FileSystem, Uri};
use superdb_db::{branches, magic, tables};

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
    home: PathBuf,
    lake: PathBuf,
}

impl Go {
    fn new(bin: &Path, tmp: &Path, lake: &Path) -> Go {
        let home = tmp.join("home");
        std::fs::create_dir_all(&home).unwrap();
        Go {
            bin: bin.to_path_buf(),
            home,
            lake: lake.to_path_buf(),
        }
    }

    /// Runs `super db -attach <lake> args...` with `stdin`, returning its
    /// standard output and failing the test if it fails.
    fn db_in(&self, stdin: &str, args: &[&str]) -> String {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = Command::new(&self.bin)
            .arg("db")
            .arg("-attach")
            .arg(&self.lake)
            .args(args)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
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

    fn init(&self) {
        let out = Command::new(&self.bin)
            .args(["db", "init", "-q"])
            .arg(&self.lake)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The values of a query's `-s` output, without type declarations,
    /// sorted (Go lists tables and branches in map order).
    fn values(&self, query: &str) -> Vec<String> {
        sorted_values(&self.db(&["-s", "-c", query]))
    }
}

fn sorted_values(sup: &str) -> Vec<String> {
    let mut lines: Vec<String> = sup
        .lines()
        .filter(|l| !l.starts_with("type "))
        .map(String::from)
        .collect();
    lines.sort();
    lines
}

/// The SUP of Rust values as Go marshals them, without type declarations,
/// sorted.
fn rust_values<T: Marshal>(vals: &[T]) -> Vec<String> {
    let mut m = Marshaler::new(&superdb::Context::new());
    m.decorate(TypeStyle::Package);
    let mut f = superdb::sup::Formatter::with_pretty(0);
    let sup: String = vals
        .iter()
        .map(|v| f.format(&m.marshal(v).unwrap()) + "\n")
        .collect();
    sorted_values(&sup)
}

fn uri(p: &Path) -> Uri {
    Uri::parse(p.to_str().unwrap()).unwrap()
}

fn engine() -> Arc<dyn Engine> {
    Arc::new(FileSystem::new())
}

fn branches_dir(lake: &Path, id: Uuid) -> PathBuf {
    lake.join(id.to_string()).join("branches")
}

/// Reads a journal's `HEAD` and `TAIL`.
fn head_tail(dir: &Path) -> (String, String) {
    (
        std::fs::read_to_string(dir.join("HEAD")).unwrap(),
        std::fs::read_to_string(dir.join("TAIL")).unwrap(),
    )
}

/// The position of the snapshot in the journal `dir`.
fn snapshot_at(dir: &Path) -> u64 {
    let snap = std::fs::read(dir.join("snap.bsup")).unwrap();
    match superdb::bsup::Reader::new(&snap[..]).next_value() {
        Ok(Some(superdb::Value::Uint64(at))) => at,
        other => panic!("{other:?}"),
    }
}

/// Copies the directory tree `src` to `dst`.
fn copy_tree(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for e in std::fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let to = dst.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_tree(&e.path(), &to);
        } else {
            std::fs::copy(e.path(), to).unwrap();
        }
    }
}

/// Rust's branches of the table `id`, as Go marshals them.
fn rust_branches(lake: &Path, id: Uuid) -> Vec<String> {
    let store = branches::Store::open(engine(), uri(&branches_dir(lake, id))).unwrap();
    rust_values(&store.all().unwrap())
}

fn rust_tables(lake: &Path) -> tables::Store {
    tables::Store::open(engine(), uri(&lake.join("tables"))).unwrap()
}

#[test]
fn rust_reads_go_journals() {
    let Some(bin) = go_super() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let lake = tmp.path().join("lake");
    let go = Go::new(&bin, tmp.path(), &lake);
    go.init();

    // Table and branch entries of every kind: adds, updates (loads move a
    // branch), deletes (drop), moves (rename), a typed SQL table, and
    // enough branch entries for Go to write a snapshot.
    go.db(&["create", "-q", "-orderby", "a:desc,b", "t1"]);
    go.db(&["-c", "create table t2 (x int64, y string)"]);
    go.db(&["create", "-q", "t4"]);
    go.db(&["branch", "-q", "-use", "t1", "dev"]);
    for i in 1..=6 {
        go.db_in(&format!("{{a:{i}}}"), &["load", "-q", "-use", "t1", "-"]);
    }
    for b in ["b1", "b2", "b3", "b4", "b5", "b6"] {
        go.db(&["branch", "-q", "-use", "t1", b]);
    }
    go.db(&["delete", "-q", "-use", "t1@b6", "-where", "a==1"]);
    go.db(&["branch", "-q", "-d", "-use", "t1", "b5"]);
    go.db(&["drop", "-q", "-f", "t4"]);
    go.db(&["rename", "t1", "t3"]);
    // A reader of over 10 entries writes a snapshot.
    go.db(&["ls", "t3"]);

    // A vacated table: its branch journal has a base.
    go.db(&["create", "-q", "tv"]);
    for i in 1..=4 {
        go.db_in(&format!("{{x:{i}}}"), &["load", "-q", "-use", "tv", "-"]);
    }
    go.db(&["branch", "-q", "-use", "tv", "b"]);
    go.db(&["vacate", "-q", "-f", "-use", "tv"]);

    // The magic file and the tables journal.
    assert_eq!(
        magic::read_magic(&*engine(), &uri(&lake)).unwrap(),
        magic::Magic {
            magic: "SUPERDB".into(),
            version: 8
        }
    );
    let store = rust_tables(&lake);
    let all = store.all().unwrap();
    let names: Vec<_> = all.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["t2", "t3", "tv"]);
    assert_eq!(rust_values(&all), go.values("from :tables"));
    let t3 = store.lookup_by_name("t3").unwrap();
    assert_eq!(
        t3.sort_keys,
        vec![
            SortKey::new(Which::Desc, vec!["a".into()]),
            SortKey::new(Which::Asc, vec!["b".into()]),
        ]
    );
    let t2 = store.lookup_by_name("t2").unwrap();
    assert!(t2.sql);
    assert_eq!(
        superdb::sup::format_type(
            &superdb::decode_type_value(&superdb::Context::new(), &t2.typ).unwrap()
        ),
        "{x:int64|null,y:string|null}"
    );

    // Branch journals: t3's from Go's snapshot and the entries after it,
    // tv's from Go's base.
    let t3_dir = branches_dir(&lake, t3.id);
    assert!(t3_dir.join("snap.bsup").exists());
    let go_branches = |t: &str| go.values(&format!("from {t}:branches | values branch"));
    assert_eq!(rust_branches(&lake, t3.id), go_branches("t3"));
    let tv = store.lookup_by_name("tv").unwrap();
    let tv_dir = branches_dir(&lake, tv.id);
    let (head, tail) = head_tail(&tv_dir);
    let base: u64 = tail.split(' ').nth(1).unwrap().parse().unwrap();
    assert!(base > 0, "TAIL {tail}");
    assert!(tv_dir.join(format!("{base}.base.bsup")).exists());
    assert!(!tv_dir.join(format!("{base}.bsup")).exists(), "HEAD {head}");
    assert_eq!(rust_branches(&lake, tv.id), go_branches("tv"));
    assert_eq!(rust_branches(&lake, t2.id), go_branches("t2"));

    // Rust uses Go's snapshot: with the entries it covers gone, Rust
    // still reads the branches.
    let copy = tmp.path().join("copy");
    copy_tree(&lake, &copy);
    let copy_dir = branches_dir(&copy, t3.id);
    for id in 1..=snapshot_at(&copy_dir) {
        std::fs::remove_file(copy_dir.join(format!("{id}.bsup"))).unwrap();
    }
    assert_eq!(rust_branches(&copy, t3.id), go_branches("t3"));

    // And without the snapshot, from the entries alone.
    let copy = tmp.path().join("copy2");
    copy_tree(&lake, &copy);
    std::fs::remove_file(branches_dir(&copy, t3.id).join("snap.bsup")).unwrap();
    assert_eq!(rust_branches(&copy, t3.id), go_branches("t3"));

    // The entry walk sees Go's entries.
    let b = branches::Store::open(engine(), uri(&t3_dir)).unwrap();
    let b6 = b.lookup_by_name("b6").unwrap();
    let at = b.entry_where(|c| c.name == "b6").unwrap();
    let (head, _) = head_tail(&t3_dir);
    // The last entry deletes b5; the one before moves b6.
    assert_eq!(at + 1, head.parse::<u64>().unwrap());
    assert_ne!(b6.commit, b.lookup_by_name("b4").unwrap().commit);
}

#[test]
fn go_reads_rust_journals() {
    let Some(bin) = go_super() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let lake = tmp.path().join("lake");
    let go = Go::new(&bin, tmp.path(), &lake);
    let engine = engine();
    let root = uri(&lake);

    // A lake as Go's `db init` and `create` would make it.
    let store = tables::Store::create(engine.clone(), root.join("tables")).unwrap();
    magic::write_magic(&*engine, &root).unwrap();
    let create = |config: &tables::Config| {
        let b =
            branches::Store::create(engine.clone(), config.path(&root).join("branches")).unwrap();
        b.add(branches::Config::new("main", Uuid::default()))
            .unwrap();
        store.add(config.clone()).unwrap();
        b
    };
    let t1 = tables::Config::new(
        "t1",
        vec![SortKey::new(Which::Desc, vec!["a".into()])],
        0,
        0,
    );
    let t1_branches = create(&t1);
    let mut t2 = tables::Config::new("t2", vec![], 500, 30);
    let sctx = superdb::Context::new();
    let typ = superdb::sup::parse_type(&sctx, "{x:int64,y:string}").unwrap();
    t2.typ = superdb::encode_type_value(&typ).unwrap();
    t2.sql = true;
    create(&t2);
    let t4 = tables::Config::new("t4", vec![], 0, 0);
    let t4_branches = create(&t4);
    let t9 = tables::Config::new("t9", vec![], 0, 0);
    create(&t9);
    store.rename(t4.id, "t5").unwrap();
    store.remove(&t9).unwrap();

    // Over 10 branch entries for t1, so Rust writes a snapshot, then a
    // move and a removal after it.
    for i in 0..12 {
        t1_branches
            .add(branches::Config::new(&format!("b{i:02}"), Uuid::default()))
            .unwrap();
    }
    t1_branches.all().unwrap();
    let t1_dir = branches_dir(&lake, t1.id);
    assert!(t1_dir.join("snap.bsup").exists());
    t1_branches
        .remove(&t1_branches.lookup_by_name("b03").unwrap())
        .unwrap();
    // t5's branch journal gets a base.
    for b in ["x", "y", "z"] {
        t4_branches
            .add(branches::Config::new(b, Uuid::default()))
            .unwrap();
    }
    t4_branches
        .remove(&t4_branches.lookup_by_name("x").unwrap())
        .unwrap();
    t4_branches.truncate_history(4).unwrap();
    let t4_dir = branches_dir(&lake, t4.id);
    assert_eq!(head_tail(&t4_dir), ("5".into(), "4 3".into()));
    assert!(t4_dir.join("3.base.bsup").exists());

    // Go reads it all.
    assert_eq!(
        go.values("from :tables"),
        rust_values(&store.all().unwrap())
    );
    let go_branches = |t: &str| go.values(&format!("from {t}:branches | values branch"));
    assert_eq!(go_branches("t1"), rust_values(&t1_branches.all().unwrap()));
    assert_eq!(go_branches("t5"), rust_values(&t4_branches.all().unwrap()));
    assert_eq!(go_branches("t5").len(), 3, "main, y and z");

    // Go reads Rust's snapshot: with the entries before it gone, Go still
    // reads the branches.  (Go reads the snapshot's own entry again, so it
    // stays.)
    let copy = tmp.path().join("copy");
    copy_tree(&lake, &copy);
    let copy_dir = branches_dir(&copy, t1.id);
    for id in 1..snapshot_at(&copy_dir) {
        std::fs::remove_file(copy_dir.join(format!("{id}.bsup"))).unwrap();
    }
    let go_copy = Go::new(&bin, tmp.path(), &copy);
    assert_eq!(
        go_copy.values("from t1:branches | values branch"),
        rust_values(&t1_branches.all().unwrap())
    );

    // Go writes to the lake Rust made, and Rust reads what Go wrote.
    go.db_in("{a:1}\n{a:2}\n", &["load", "-q", "-use", "t1", "-"]);
    go.db_in("{x:1,y:\"a\"}\n", &["load", "-q", "-use", "t2", "-"]);
    go.db(&["branch", "-q", "-use", "t1", "dev"]);
    go.db(&["create", "-q", "t6"]);
    go.db(&["rename", "t2", "t7"]);
    assert_eq!(go.db(&["-s", "-c", "from t1"]), "{a:2}\n{a:1}\n");
    assert_eq!(go.db(&["-s", "-c", "from t7"]), "{x:1,y:\"a\"}\n");
    let tables = rust_tables(&lake);
    let names: Vec<_> = tables.all().unwrap().into_iter().map(|c| c.name).collect();
    assert_eq!(names, ["t1", "t5", "t6", "t7"]);
    assert_eq!(
        go.values("from :tables"),
        rust_values(&tables.all().unwrap())
    );
    let main = t1_branches.lookup_by_name("main").unwrap();
    assert_ne!(main.commit, Uuid::default());
    assert_eq!(
        t1_branches.lookup_by_name("dev").unwrap().commit,
        main.commit
    );
    assert_eq!(go_branches("t1"), rust_branches(&lake, t1.id));
}

use std::collections::BTreeSet;
use std::io::Read;
use std::sync::{Arc, Barrier};

use superdb_dag::Uuid;

use super::*;
use crate::branches::Config;
use crate::error::ErrorKind;
use crate::storage::{self, Engine, FileSystem, MockEngine, Uri};

fn file_queue(dir: &std::path::Path) -> Queue {
    let engine: Arc<dyn Engine> = Arc::new(FileSystem::new());
    Queue::create(engine, Uri::parse(dir.to_str().unwrap()).unwrap(), NIL).unwrap()
}

fn mock_store() -> (Arc<MockEngine>, Store<Config>) {
    let engine = Arc::new(MockEngine::new());
    let store = Store::create(engine.clone(), Uri::parse("/j").unwrap()).unwrap();
    (engine, store)
}

fn branch(name: &str, commit: u8) -> Config {
    Config::new(name, Uuid([commit; 16]))
}

fn names(store: &Store<Config>) -> Vec<String> {
    store.all().unwrap().into_iter().map(|c| c.name).collect()
}

/// Go's TestJournalConcurrent: 50 threads commit at once through
/// `Queue::commit`, retrying when they lose a position.  Every commit
/// lands at a position of its own: positions 1 to 50, each holding one
/// thread's entry.
#[test]
fn journal_concurrent() {
    const N: usize = 50;
    let tmp = tempfile::tempdir().unwrap();
    let q = file_queue(tmp.path());
    let barrier = Arc::new(Barrier::new(N));
    let handles: Vec<_> = (0..N)
        .map(|i| {
            let q = q.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                loop {
                    match q.commit(format!("hello, world {i}").as_bytes()) {
                        Ok(id) => return id,
                        Err(e) if e.is_exists() => continue,
                        Err(e) => {
                            let head = q.read_head();
                            let tail = q.read_tail();
                            panic!("{i}: head {head:?}, tail {tail:?}: {e}");
                        }
                    }
                }
            })
        })
        .collect();
    let ids: BTreeSet<Id> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(ids, (1..=N as Id).collect());
    assert_eq!(q.read_head().unwrap(), N as Id);
    let entries: BTreeSet<Vec<u8>> = (1..=N as Id).map(|id| q.load(id).unwrap()).collect();
    let want: BTreeSet<Vec<u8>> = (0..N)
        .map(|i| format!("hello, world {i}").into_bytes())
        .collect();
    assert_eq!(entries, want);
    assert!(!q.engine().exists(&q.uri(N as Id + 1)).unwrap());
}

/// Threads racing to commit at one position: exactly one wins each
/// round, the others fail with Exists, and nothing is lost or written
/// twice.
#[test]
fn commit_at_races() {
    const THREADS: usize = 16;
    const ROUNDS: Id = 20;
    let tmp = tempfile::tempdir().unwrap();
    let q = file_queue(tmp.path());
    for at in 0..ROUNDS {
        let barrier = Arc::new(Barrier::new(THREADS));
        let handles: Vec<_> = (0..THREADS)
            .map(|i| {
                let q = q.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    let payload = format!("{at}/{i}");
                    match q.commit_at(at, payload.as_bytes()) {
                        Ok(()) => Some(payload),
                        Err(e) if e.kind() == ErrorKind::Exists => None,
                        Err(e) => panic!("{e}"),
                    }
                })
            })
            .collect();
        let winners: Vec<String> = handles
            .into_iter()
            .filter_map(|h| h.join().unwrap())
            .collect();
        assert_eq!(winners.len(), 1, "round {at}: {winners:?}");
        assert_eq!(q.load(at + 1).unwrap(), winners[0].as_bytes());
        assert_eq!(q.read_head().unwrap(), at + 1);
    }
    // A late writer at an old position loses and leaves HEAD alone.
    let e = q.commit_at(3, b"late").unwrap_err();
    assert!(e.is_exists(), "{e}");
    assert_eq!(q.read_head().unwrap(), ROUNDS);
}

/// Stores on one journal (as in separate processes) insert at once.
/// Every insert lands exactly once, as an entry of its own.
#[test]
fn store_concurrent_inserts() {
    const THREADS: usize = 8;
    const PER: usize = 6;
    let tmp = tempfile::tempdir().unwrap();
    let engine: Arc<dyn Engine> = Arc::new(FileSystem::new());
    let path = Uri::parse(tmp.path().to_str().unwrap()).unwrap();
    Store::<Config>::create(engine.clone(), path.clone()).unwrap();
    let barrier = Arc::new(Barrier::new(THREADS));
    let handles: Vec<_> = (0..THREADS)
        .map(|t| {
            let (engine, path, barrier) = (engine.clone(), path.clone(), barrier.clone());
            std::thread::spawn(move || {
                let store = Store::<Config>::open(engine, path).unwrap();
                barrier.wait();
                for i in 0..PER {
                    let c = branch(&format!("b{t}-{i}"), t as u8);
                    // Go gives up after 10 lost races; keep trying.
                    loop {
                        match store.insert(c.clone()) {
                            Ok(()) => break,
                            Err(e) if e.message().contains("unavailable after") => continue,
                            Err(e) => panic!("{e}"),
                        }
                    }
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let store = Store::<Config>::open(engine, path).unwrap();
    let want: Vec<String> = (0..THREADS)
        .flat_map(|t| (0..PER).map(move |i| format!("b{t}-{i}")))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    assert_eq!(names(&store), want);
    let head = store.journal().read_head().unwrap();
    assert_eq!(head, (THREADS * PER) as Id);
    let mut added = Vec::new();
    store
        .journal()
        .read_values(NIL, NIL, |_, v| {
            match Action::<Config>::decode(&v)? {
                Action::Add(c) => added.push(c.name),
                a => panic!("{a:?}"),
            }
            Ok(())
        })
        .unwrap();
    added.sort();
    assert_eq!(added, want);
}

#[test]
fn store_operations() {
    let (_, store) = mock_store();
    assert!(store.all().unwrap().is_empty());
    store.insert(branch("main", 0)).unwrap();
    store.insert(branch("dev", 1)).unwrap();
    assert_eq!(
        store.insert(branch("dev", 2)).unwrap_err().kind(),
        ErrorKind::KeyExists
    );
    assert_eq!(names(&store), ["dev", "main"]);
    assert_eq!(store.keys().unwrap(), ["dev", "main"]);
    assert_eq!(store.lookup("dev").unwrap().commit, Uuid([1; 16]));
    assert_eq!(store.lookup("x").unwrap_err().kind(), ErrorKind::NoSuchKey);

    // Updates and deletes, with and without constraints.
    store.update(branch("dev", 3), None).unwrap();
    assert_eq!(store.lookup("dev").unwrap().commit, Uuid([3; 16]));
    let at4 = |c: &Config| c.commit == Uuid([4; 16]);
    let e = store.update(branch("dev", 5), Some(&at4)).unwrap_err();
    assert_eq!(
        (e.kind(), e.message()),
        (ErrorKind::Constraint, "constraint failed")
    );
    assert_eq!(
        store.update(branch("nope", 5), None).unwrap_err().kind(),
        ErrorKind::NoSuchKey
    );
    assert_eq!(
        store.delete("dev", Some(&at4)).unwrap_err().kind(),
        ErrorKind::Constraint
    );
    let at3 = |c: &Config| c.commit == Uuid([3; 16]);
    store.delete("dev", Some(&at3)).unwrap();
    assert_eq!(
        store.delete("dev", None).unwrap_err().kind(),
        ErrorKind::NoSuchKey
    );

    // Moves.
    store.insert(branch("a", 6)).unwrap();
    store.move_entry("a", branch("b", 6)).unwrap();
    assert_eq!(names(&store), ["b", "main"]);
    assert_eq!(
        store.move_entry("a", branch("c", 6)).unwrap_err().kind(),
        ErrorKind::NoSuchKey
    );
    assert_eq!(
        store.move_entry("b", branch("main", 6)).unwrap_err().kind(),
        ErrorKind::KeyExists
    );
    assert_eq!(names(&store), ["b", "main"]);

    // Each change is one entry; failed ones write nothing.
    assert_eq!(store.journal().read_head().unwrap(), 6);

    // walk_entries goes from the head back, giving added and updated
    // entries, and stops when asked.
    let mut seen = Vec::new();
    store
        .walk_entries(|id, entries| {
            seen.push((
                id,
                entries.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
            ));
            id == 3
        })
        .unwrap();
    let want: Vec<(Id, Vec<String>)> = vec![
        (6, vec!["b".into()]),
        (5, vec!["a".into()]),
        (4, vec![]),
        (3, vec!["dev".into()]),
    ];
    assert_eq!(seen, want);
}

/// A second store on the same journal sees the first's changes: at once
/// through `all`, and through `lookup` once its table is a second old or
/// misses the key.
#[test]
fn stores_share_a_journal() {
    let (engine, a) = mock_store();
    let b = Store::<Config>::open(engine, Uri::parse("/j").unwrap()).unwrap();
    a.insert(branch("main", 0)).unwrap();
    assert_eq!(names(&b), ["main"]);
    a.update(branch("main", 1), None).unwrap();
    // b's table is fresh and has the key, so lookup doesn't reload.
    assert_eq!(b.lookup("main").unwrap().commit, Uuid([0; 16]));
    a.insert(branch("dev", 2)).unwrap();
    // A missing key reloads.
    assert_eq!(b.lookup("dev").unwrap().commit, Uuid([2; 16]));
    assert_eq!(b.lookup("main").unwrap().commit, Uuid([1; 16]));
}

/// A store writes a snapshot when it loads more than 10 entries, and a
/// new store loads from it rather than from the entries before it.
#[test]
fn snapshot() {
    let (engine, store) = mock_store();
    for i in 0..12 {
        store.insert(branch(&format!("b{i:02}"), i)).unwrap();
    }
    let snap = Uri::parse("/j/snap.bsup").unwrap();
    // Each insert loads before it commits, at most 11 entries.
    assert!(!engine.keys().contains(&"/j/snap.bsup".to_string()));
    // Loading 12 writes the snapshot.
    store.all().unwrap();
    let vals = from_bsup(&storage::get(&*engine, &snap).unwrap()).unwrap();
    assert_eq!(vals[0], superdb::Value::Uint64(12));
    assert_eq!(vals.len(), 13);
    // Remove the entries the snapshot covers: a new store still loads.
    for id in 1..=12 {
        store.journal().delete_commit(id).unwrap();
    }
    let fresh = Store::<Config>::open(engine.clone(), Uri::parse("/j").unwrap()).unwrap();
    assert_eq!(fresh.all().unwrap().len(), 12);
    store.insert(branch("x", 12)).unwrap();
    assert_eq!(fresh.lookup("x").unwrap().commit, Uuid([12; 16]));
    assert_eq!(fresh.lookup("b11").unwrap().commit, Uuid([11; 16]));

    // A corrupt snapshot is ignored, and so is one older than the entries
    // that are left: the table comes from the base and the entries.
    let (engine, store) = mock_store();
    for i in 0..3 {
        store.insert(branch(&format!("b{i}"), i)).unwrap();
    }
    storage::put(&*engine, &snap, b"garbage").unwrap();
    let fresh = Store::<Config>::open(engine.clone(), Uri::parse("/j").unwrap()).unwrap();
    assert_eq!(names(&fresh), ["b0", "b1", "b2"]);
    let vals = vec![superdb::Value::Uint64(1)];
    storage::put(&*engine, &snap, &to_bsup(&vals).unwrap()).unwrap();
    let fresh = Store::<Config>::open(engine.clone(), Uri::parse("/j").unwrap()).unwrap();
    assert_eq!(names(&fresh), ["b1", "b2"], "snapshot as of 1 is used");
    store.move_tail(3).unwrap();
    storage::put(&*engine, &snap, &to_bsup(&vals).unwrap()).unwrap();
    let fresh = Store::<Config>::open(engine, Uri::parse("/j").unwrap()).unwrap();
    assert_eq!(names(&fresh), ["b0", "b1", "b2"]);
}

/// Moving the tail writes a base, drops the entries before the tail and
/// keeps the table.
#[test]
fn move_tail() {
    let (engine, store) = mock_store();
    for i in 0..5 {
        store.insert(branch(&format!("b{i}"), i)).unwrap();
    }
    store.delete("b1", None).unwrap();
    store.update(branch("b2", 9), None).unwrap();
    let before = store.all().unwrap();
    // Head is 7.
    assert_eq!(
        store.move_tail(8).unwrap_err().to_string(),
        "new tail 8 must not be greater than head 7"
    );
    store.move_tail(1).unwrap();
    store.move_tail(4).unwrap();
    assert_eq!(store.journal().read_tail().unwrap(), (4, 3));
    let keys = engine.keys();
    assert!(keys.contains(&"/j/3.base.bsup".to_string()), "{keys:?}");
    for id in 1..=3 {
        assert!(!keys.contains(&format!("/j/{id}.bsup")), "{keys:?}");
    }
    assert_eq!(store.all().unwrap(), before);
    assert_eq!(
        store.move_tail(2).unwrap_err().to_string(),
        "new tail 2 must be greater than current tail 4"
    );
    // A second move folds the old base into the new one and removes it.
    store.move_tail(6).unwrap();
    let keys = engine.keys();
    assert!(!keys.contains(&"/j/3.base.bsup".to_string()), "{keys:?}");
    assert!(keys.contains(&"/j/5.base.bsup".to_string()), "{keys:?}");
    let fresh = Store::<Config>::open(engine.clone(), Uri::parse("/j").unwrap()).unwrap();
    assert_eq!(fresh.all().unwrap(), before);
    // walk_entries stops at the tail.
    let mut ids = Vec::new();
    fresh
        .walk_entries(|id, _| {
            ids.push(id);
            false
        })
        .unwrap();
    assert_eq!(ids, [7, 6]);

    // The tail lock: a move fails while another holds it.
    store.journal().lock_tail().unwrap();
    assert!(store.move_tail(7).unwrap_err().is_exists());
    store.journal().unlock_tail().unwrap();
    store.move_tail(7).unwrap();
    assert!(!engine.keys().contains(&"/j/TAIL.lock".to_string()));
}

#[test]
fn queue_reader() {
    let engine: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let q = Queue::create(engine.clone(), Uri::parse("/q").unwrap(), NIL).unwrap();
    let mut s = String::new();
    q.open_reader(NIL, NIL)
        .unwrap()
        .read_to_string(&mut s)
        .unwrap();
    assert_eq!(s, "");
    for b in ["a", "bb", "", "ccc"] {
        q.commit(b.as_bytes()).unwrap();
    }
    let mut s = String::new();
    q.open_reader(NIL, NIL)
        .unwrap()
        .read_to_string(&mut s)
        .unwrap();
    assert_eq!(s, "abbccc");
    let mut s = String::new();
    q.reader(3, 2).read_to_string(&mut s).unwrap();
    assert_eq!(s, "bb");
    assert_eq!(q.boundaries().unwrap(), (4, 1, 0));
    assert!(Queue::open(engine.clone(), Uri::parse("/q").unwrap()).is_ok());
    assert_eq!(
        Queue::open(engine, Uri::parse("/nope").unwrap())
            .err()
            .unwrap()
            .to_string(),
        "/nope: no such journal"
    );
}

/// A HEAD that never parses fails after Go's retries.
#[test]
fn unparsable_head() {
    let engine: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let q = Queue::create(engine.clone(), Uri::parse("/q").unwrap(), NIL).unwrap();
    storage::put(&*engine, &Uri::parse("/q/HEAD").unwrap(), b"").unwrap();
    let start = std::time::Instant::now();
    assert_eq!(
        q.read_head().unwrap_err().to_string(),
        "can read but not parse contents of journal HEAD: "
    );
    assert!(start.elapsed() > std::time::Duration::from_millis(100));
}

/// Retries an insert past Go's limit of lost races.
fn insert_retrying(store: &Store<Config>, c: Config) {
    loop {
        match store.insert(c.clone()) {
            Ok(()) => return,
            Err(e) if e.message().contains("unavailable after") => continue,
            Err(e) => panic!("{e}"),
        }
    }
}

/// Threads sharing one store, after a move of the tail: each must
/// commit after the table it checked, never at position 0 (which would
/// recreate 1.bsup below the tail and lose later entries).
#[test]
fn shared_store_commits_after_its_table() {
    const THREADS: usize = 8;
    const PER: usize = 150;
    let engine = Arc::new(MockEngine::new());
    let store =
        Arc::new(Store::<Config>::create(engine.clone(), Uri::parse("/j").unwrap()).unwrap());
    for i in 0..3 {
        store.insert(branch(&format!("init{i}"), 0)).unwrap();
    }
    store.move_tail(3).unwrap();
    let handles: Vec<_> = (0..THREADS)
        .map(|t| {
            let store = store.clone();
            std::thread::spawn(move || {
                for i in 0..PER {
                    insert_retrying(&store, branch(&format!("t{t}-{i}"), 1));
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert!(!engine.keys().contains(&"/j/1.bsup".to_string()));
    let fresh = Store::<Config>::open(engine, Uri::parse("/j").unwrap()).unwrap();
    assert_eq!(fresh.all().unwrap().len(), 3 + THREADS * PER);
    assert_eq!(
        fresh.journal().read_head().unwrap(),
        (3 + THREADS * PER) as Id
    );
}

/// Readers loading while a writer inserts and moves the tail never see
/// a table missing entries that were committed before the load began.
#[test]
fn load_during_move_tail() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    const ROUNDS: usize = 300;
    let tmp = tempfile::tempdir().unwrap();
    let engine: Arc<dyn Engine> = Arc::new(FileSystem::new());
    let path = Uri::parse(tmp.path().to_str().unwrap()).unwrap();
    let writer = Store::<Config>::create(engine.clone(), path.clone()).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let inserted = Arc::new(AtomicUsize::new(0));
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let (engine, path, done, inserted) =
                (engine.clone(), path.clone(), done.clone(), inserted.clone());
            std::thread::spawn(move || {
                let mut short = Vec::new();
                while !done.load(Ordering::SeqCst) {
                    let before = inserted.load(Ordering::SeqCst);
                    let store = Store::<Config>::open(engine.clone(), path.clone()).unwrap();
                    match store.all() {
                        Ok(all) if all.len() < before => {
                            short.push(format!("{} < {before}", all.len()))
                        }
                        Ok(_) => {}
                        Err(e) => short.push(format!("error: {e}")),
                    }
                }
                short
            })
        })
        .collect();
    for i in 0..ROUNDS {
        writer.insert(branch(&format!("b{i:04}"), 0)).unwrap();
        inserted.fetch_add(1, Ordering::SeqCst);
        let head = writer.journal().read_head().unwrap();
        writer.move_tail(head).unwrap();
    }
    done.store(true, Ordering::SeqCst);
    let short: Vec<String> = readers
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    assert!(short.is_empty(), "{short:?}");
}

/// Corrupt positions are errors, not overflows.
#[test]
fn corrupt_positions() {
    let (engine, store) = mock_store();
    store.insert(branch("a", 0)).unwrap();
    let head = Uri::parse("/j/HEAD").unwrap();
    storage::put(&*engine, &head, u64::MAX.to_string().as_bytes()).unwrap();
    assert!(store.journal().commit(b"x").is_err());
    assert!(store.journal().commit_at(u64::MAX, b"x").is_err());
    assert!(store.insert(branch("b", 0)).is_err());
    storage::put(&*engine, &head, b"1").unwrap();
    let snap = Uri::parse("/j/snap.bsup").unwrap();
    storage::put(
        &*engine,
        &snap,
        &to_bsup(&[superdb::Value::Uint64(u64::MAX)]).unwrap(),
    )
    .unwrap();
    let fresh = Store::<Config>::open(engine, Uri::parse("/j").unwrap()).unwrap();
    // The snapshot is ignored; the entries give the table.
    assert_eq!(names(&fresh), ["a"]);
}

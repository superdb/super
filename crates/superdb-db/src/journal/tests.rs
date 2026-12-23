use std::collections::BTreeSet;
use std::io::Read;
use std::sync::{Arc, Barrier, Mutex};

use superdb_dag::Uuid;

use super::queue::LAG;
use super::*;
use crate::branches::Config;
use crate::error::{Error, ErrorKind};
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

/// Stores on one journal insert while another moves the tail to the head
/// over and over: every insert that succeeds is in the table.  (A writer
/// whose position a move deleted used to commit where no reader looks.)
/// Inserts may fail after Go's retries, and then mustn't be in the table,
/// or be uncertain (a move during the insert's own put), and then may be;
/// those that succeed mustn't be lost.  Prints the counts of each.
#[test]
fn store_inserts_while_tail_moves() {
    const THREADS: usize = 6;
    const PER: usize = 40;
    let tmp = tempfile::tempdir().unwrap();
    let engine: Arc<dyn Engine> = Arc::new(FileSystem::new());
    let path = Uri::parse(tmp.path().to_str().unwrap()).unwrap();
    Store::<Config>::create(engine.clone(), path.clone()).unwrap();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mover = {
        let (engine, path, done) = (engine.clone(), path.clone(), done.clone());
        std::thread::spawn(move || {
            let store = Store::<Config>::open(engine, path).unwrap();
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                if let Ok(head) = store.journal().read_head()
                    && head > 1
                {
                    let _ = store.move_tail(head);
                }
            }
        })
    };
    let handles: Vec<_> = (0..THREADS)
        .map(|t| {
            let (engine, path) = (engine.clone(), path.clone());
            std::thread::spawn(move || {
                let store = Store::<Config>::open(engine, path).unwrap();
                let (mut landed, mut gave_up, mut uncertain) = (Vec::new(), Vec::new(), 0);
                for i in 0..PER {
                    let name = format!("b{t}-{i}");
                    match store.insert(branch(&name, t as u8)) {
                        Ok(()) => landed.push(name),
                        Err(e) if e.message().contains("unavailable after") => gave_up.push(name),
                        Err(e) if e.kind() == crate::ErrorKind::Uncertain => uncertain += 1,
                        Err(e) => panic!("{e}"),
                    }
                }
                (landed, gave_up, uncertain)
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    mover.join().unwrap();
    let store = Store::<Config>::open(engine, path).unwrap();
    let have: BTreeSet<String> = names(&store).into_iter().collect();
    let lost: Vec<_> = results
        .iter()
        .flat_map(|(landed, _, _)| landed)
        .filter(|n| !have.contains(*n))
        .collect();
    let applied: Vec<_> = results
        .iter()
        .flat_map(|(_, gave_up, _)| gave_up)
        .filter(|n| have.contains(*n))
        .collect();
    let gave_up: usize = results.iter().map(|(_, g, _)| g.len()).sum();
    let uncertain: usize = results.iter().map(|(_, _, u)| u).sum();
    eprintln!(
        "inserts={} gave_up={gave_up} uncertain={uncertain}",
        THREADS * PER
    );
    assert!(
        lost.is_empty(),
        "lost inserts: {lost:?} (gave up on {gave_up})"
    );
    assert!(applied.is_empty(), "failed inserts applied: {applied:?}");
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
    store.move_entry("a", branch("b", 6), |_| Ok(())).unwrap();
    assert_eq!(names(&store), ["b", "main"]);
    assert_eq!(
        store
            .move_entry("a", branch("c", 6), |_| Ok(()))
            .unwrap_err()
            .kind(),
        ErrorKind::NoSuchKey
    );
    assert_eq!(
        store
            .move_entry("b", branch("main", 6), |_| Ok(()))
            .unwrap_err()
            .kind(),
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

/// The check of a change runs again on the new table when another writer
/// commits between the check and the change.
#[test]
fn checks_are_atomic_with_changes() {
    let (engine, a) = mock_store();
    let b = Store::<Config>::open(engine, Uri::parse("/j").unwrap()).unwrap();
    a.insert(branch("main", 0)).unwrap();
    for rival in ["r1", "r2"] {
        let tries = std::cell::Cell::new(0);
        let check = |t: &std::collections::BTreeMap<String, Config>| {
            tries.set(tries.get() + 1);
            if t.contains_key(rival) {
                return Err(Error::other("conflict"));
            }
            b.insert(branch(rival, 2))
        };
        let e = match rival {
            "r1" => a.insert_checked(branch("x", 1), check),
            _ => a.move_entry("main", branch("x", 0), check),
        };
        assert_eq!(e.unwrap_err().to_string(), "conflict");
        assert_eq!(tries.get(), 2);
    }
    assert_eq!(names(&a), ["main", "r1", "r2"]);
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
        engine.delete(&store.journal().uri(id)).unwrap();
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
    // The entries before the tail stay until it's `LAG` past them.
    for id in 1..=3 {
        assert!(keys.contains(&format!("/j/{id}.bsup")), "{keys:?}");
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

/// Whether `uri` names a journal entry, `N.bsup`.
fn is_entry(uri: &Uri) -> bool {
    let s = uri.to_string();
    let name = s.rsplit('/').next().unwrap();
    name.strip_suffix(".bsup")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
}

/// The positions of the entries in the journal directory `dir`.
fn entries(engine: &dyn Engine, dir: &Uri) -> Vec<Id> {
    let mut ids: Vec<Id> = engine
        .list(dir)
        .unwrap()
        .iter()
        .filter_map(|i| i.name.strip_suffix(".bsup")?.parse().ok())
        .collect();
    ids.sort();
    ids
}

/// The checks of a store whose every entry write lands but reports
/// [`ErrorKind::Exists`], as the S3 client's retry of a put whose
/// response was lost does: each commit succeeds once, at the next
/// position, and `HEAD` follows.
pub(crate) fn check_lost_responses(inner: Arc<dyn Engine>, dir: Uri) {
    let engine: Arc<dyn Engine> =
        Arc::new(storage::faulty::Faulty::losing(inner.clone(), is_entry));
    let store = Store::<Config>::create(engine, dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    store.insert(branch("b", 2)).unwrap();
    store.update(branch("a", 3), None).unwrap();
    store.delete("b", None).unwrap();
    assert_eq!(names(&store), ["a"]);
    assert_eq!(store.lookup("a").unwrap().commit, Uuid([3; 16]));
    assert_eq!(entries(&*inner, &dir), [1, 2, 3, 4]);
    let head = storage::get(&*inner, &dir.join("HEAD")).unwrap();
    assert_eq!(head, b"4");
}

/// The checks of a journal whose writer stopped between an entry and
/// `HEAD`: readers see the entry (without writing `HEAD`), and writers
/// commit after it and repair `HEAD`.
pub(crate) fn check_stale_head(engine: Arc<dyn Engine>, dir: Uri) {
    let store = Store::<Config>::create(engine.clone(), dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    // Entry 2 lands; HEAD stays at 1.
    let b = Action::encode_entry(&[Action::Add(branch("b", 2))]).unwrap();
    engine.put_if_not_exists(&dir.join("2.bsup"), &b).unwrap();
    assert_eq!(storage::get(&*engine, &dir.join("HEAD")).unwrap(), b"1");
    let store = Store::<Config>::open(engine.clone(), dir.clone()).unwrap();
    assert_eq!(names(&store), ["a", "b"]);
    assert_eq!(storage::get(&*engine, &dir.join("HEAD")).unwrap(), b"1");
    // Again, with a store that loaded before entry 3 landed.
    let b = Action::encode_entry(&[Action::Add(branch("c", 3))]).unwrap();
    engine.put_if_not_exists(&dir.join("3.bsup"), &b).unwrap();
    store.insert(branch("d", 4)).unwrap();
    assert_eq!(names(&store), ["a", "b", "c", "d"]);
    assert_eq!(entries(&*engine, &dir), [1, 2, 3, 4]);
    assert_eq!(storage::get(&*engine, &dir.join("HEAD")).unwrap(), b"4");
}

/// The checks of a journal whose `HEAD` went back below its tail (a slow
/// write of an old position landing after a move of the tail): readers
/// see every entry, and a writer commits after the last one rather than
/// writing again a position the move deleted.
pub(crate) fn check_head_behind_tail(engine: Arc<dyn Engine>, dir: Uri) {
    let store = Store::<Config>::create(engine.clone(), dir.clone()).unwrap();
    for i in 0..5 {
        store.insert(branch(&format!("b{i}"), i)).unwrap();
    }
    store.move_tail(5).unwrap();
    // Go's move deletes the entries before the tail at once.
    for id in 1..5 {
        engine.delete(&dir.join(&format!("{id}.bsup"))).unwrap();
    }
    assert_eq!(entries(&*engine, &dir), [5]);
    storage::put(&*engine, &dir.join("HEAD"), b"2").unwrap();
    let store = Store::<Config>::open(engine.clone(), dir.clone()).unwrap();
    assert_eq!(names(&store), ["b0", "b1", "b2", "b3", "b4"]);
    storage::put(&*engine, &dir.join("HEAD"), b"2").unwrap();
    let store = Store::<Config>::open(engine.clone(), dir.clone()).unwrap();
    store.insert(branch("b5", 5)).unwrap();
    assert_eq!(entries(&*engine, &dir), [5, 6]);
    assert_eq!(names(&store).len(), 6);
}

#[test]
fn head_behind_tail() {
    check_head_behind_tail(Arc::new(MockEngine::new()), Uri::parse("/j").unwrap());
    let tmp = tempfile::tempdir().unwrap();
    check_head_behind_tail(
        Arc::new(FileSystem::new()),
        Uri::parse(tmp.path().to_str().unwrap()).unwrap(),
    );
}

#[test]
fn lost_responses() {
    check_lost_responses(Arc::new(MockEngine::new()), Uri::parse("/j").unwrap());
    let tmp = tempfile::tempdir().unwrap();
    check_lost_responses(
        Arc::new(FileSystem::new()),
        Uri::parse(tmp.path().to_str().unwrap()).unwrap(),
    );
}

#[test]
fn stale_head() {
    check_stale_head(Arc::new(MockEngine::new()), Uri::parse("/j").unwrap());
    let tmp = tempfile::tempdir().unwrap();
    check_stale_head(
        Arc::new(FileSystem::new()),
        Uri::parse(tmp.path().to_str().unwrap()).unwrap(),
    );
}

/// A writer whose entry write finds its position taken by another
/// writer's entry loses the position unless the entry is byte for byte
/// its own: an add of the same branch made separately (its timestamp
/// differs) is another writer's, so this one sees the key taken; a delete
/// of the same key is the same change, so both deletes succeed (see
/// `Action::encode_entry`).
#[test]
fn same_change_from_another_writer() {
    let a = branch("a", 1);
    let other_a = Config {
        ts: superdb::Timestamp(a.ts.0 + 1),
        ..a.clone()
    };
    // Each case's racing writer commits its change first.
    let cases: [(Action<Config>, Option<ErrorKind>); 2] = [
        (Action::Add(other_a), Some(ErrorKind::KeyExists)),
        (Action::Delete("a".to_string()), None),
    ];
    for (n, (other, kind)) in cases.into_iter().enumerate() {
        let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
        let race = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let other = Action::encode_entry(&[other]).unwrap();
        let armed = race.clone();
        let engine: Arc<dyn Engine> = Arc::new(storage::faulty::Faulty::new(
            inner.clone(),
            move |e, uri, _| {
                (is_entry(uri) && armed.swap(false, std::sync::atomic::Ordering::SeqCst)).then(
                    || {
                        e.put_if_not_exists(uri, &other)?;
                        Err(storage::faulty::exists(uri))
                    },
                )
            },
        ));
        let dir = Uri::parse("/j").unwrap();
        let store = Store::<Config>::create(engine, dir.clone()).unwrap();
        if n == 1 {
            store.insert(a.clone()).unwrap();
        }
        race.store(true, std::sync::atomic::Ordering::SeqCst);
        let res = match n {
            0 => store.insert(a.clone()),
            _ => store.delete("a", None),
        };
        assert_eq!(res.err().map(|e| e.kind()), kind);
        assert_eq!(
            entries(&*inner, &dir),
            (1..=n as Id + 1).collect::<Vec<_>>()
        );
    }
}

/// A move of the tail whose lock write lands but reports
/// [`ErrorKind::Exists`] holds the lock, moves the tail and releases it.
#[test]
fn lost_tail_lock_response() {
    let mock = MockEngine::new();
    let inner: Arc<dyn Engine> = Arc::new(mock.clone());
    let engine: Arc<dyn Engine> = Arc::new(storage::faulty::Faulty::losing(inner, |u| {
        u.to_string().ends_with("/TAIL.lock")
    }));
    let store = Store::<Config>::create(engine, Uri::parse("/j").unwrap()).unwrap();
    for i in 0..3 {
        store.insert(branch(&format!("b{i}"), i)).unwrap();
    }
    store.move_tail(3).unwrap();
    assert_eq!(store.journal().read_tail().unwrap(), (3, 2));
    assert!(!mock.keys().contains(&"/j/TAIL.lock".to_string()));
    // A lock another holds still stops a move.
    mock.put_if_not_exists(&Uri::parse("/j/TAIL.lock").unwrap(), b"x")
        .unwrap();
    store.insert(branch("b3", 3)).unwrap();
    assert!(store.move_tail(4).unwrap_err().is_exists());
}

/// An entry write that reports [`ErrorKind::Exists`] and whose read back
/// fails leaves the commit's outcome unknown: [`ErrorKind::Uncertain`],
/// not a retry, which could commit the change twice.
#[test]
fn uncertain_commit() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let engine: Arc<dyn Engine> = Arc::new(
        storage::faulty::Faulty::losing(inner.clone(), is_entry)
            .failing_gets(storage::faulty::fail_reads(1, is_entry)),
    );
    let store = Store::<Config>::create(engine, Uri::parse("/j").unwrap()).unwrap();
    let e = store.insert(branch("a", 1)).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Uncertain, "{e}");
    assert_eq!(entries(&*inner, &Uri::parse("/j").unwrap()), [1]);
}

/// An entry past `HEAD` that doesn't read whole (a Go writer, which writes
/// in place, still writing it) isn't committed yet: readers don't apply
/// it and writers don't commit after it, but wait for it, failing after
/// Go's retries; once whole, it counts.
fn check_partial_entry(engine: Arc<dyn Engine>, dir: Uri) {
    let store = Store::<Config>::create(engine.clone(), dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    store.insert(branch("b", 2)).unwrap();
    let whole = Action::encode_entry(&[Action::Add(branch("c", 3))]).unwrap();
    for partial in [&b""[..], &whole[..whole.len() / 2]] {
        storage::put(&*engine, &dir.join("3.bsup"), partial).unwrap();
        let store = Store::<Config>::open(engine.clone(), dir.clone()).unwrap();
        assert_eq!(names(&store), ["a", "b"]);
        let e = store.insert(branch("d", 4)).unwrap_err();
        assert!(e.message().contains("unavailable after"), "{e}");
        assert_eq!(entries(&*engine, &dir), [1, 2, 3]);
    }
    storage::put(&*engine, &dir.join("3.bsup"), &whole).unwrap();
    let store = Store::<Config>::open(engine.clone(), dir.clone()).unwrap();
    assert_eq!(names(&store), ["a", "b", "c"]);
    store.insert(branch("d", 4)).unwrap();
    assert_eq!(names(&store), ["a", "b", "c", "d"]);
    assert_eq!(entries(&*engine, &dir), [1, 2, 3, 4]);
}

#[test]
fn partial_entry() {
    check_partial_entry(Arc::new(MockEngine::new()), Uri::parse("/j").unwrap());
    let tmp = tempfile::tempdir().unwrap();
    check_partial_entry(
        Arc::new(FileSystem::new()),
        Uri::parse(tmp.path().to_str().unwrap()).unwrap(),
    );
}

/// Readers never write `HEAD`, even when they find entries past it, and
/// probe past it again only when `HEAD` or `TAIL` changes; a committer
/// first moves a stale `HEAD` up to the entries it found, then to its own.
#[test]
fn head_writes_and_reads() {
    let mock = MockEngine::new();
    let engine: Arc<dyn Engine> = Arc::new(mock.clone());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(engine.clone(), dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    let b = Action::encode_entry(&[Action::Add(branch("b", 2))]).unwrap();
    engine.put_if_not_exists(&dir.join("2.bsup"), &b).unwrap();
    let head_writes = |m: &MockEngine| {
        m.calls()
            .iter()
            .filter(|(op, u)| *op == storage::Op::Close && u == "/j/HEAD")
            .count()
    };
    let before = head_writes(&mock);
    let reader = Store::<Config>::open(engine.clone(), dir.clone()).unwrap();
    assert_eq!(names(&reader), ["a", "b"]);
    assert_eq!(head_writes(&mock), before);
    // While HEAD and TAIL don't change, a read doesn't probe again.
    let n = mock.calls().len();
    assert_eq!(names(&reader), ["a", "b"]);
    assert_eq!(
        mock.calls()[n..],
        [
            (storage::Op::Get, "/j/HEAD".to_string()),
            (storage::Op::Get, "/j/TAIL".to_string())
        ]
    );
    // The committer, whose position is past HEAD: HEAD goes to 2 before
    // entry 3 is written, then to 3.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let saw = seen.clone();
    let watched: Arc<dyn Engine> = Arc::new(storage::faulty::Faulty::new(
        engine.clone(),
        move |e, uri, _| {
            if uri.to_string() == "/j/3.bsup" {
                saw.lock()
                    .unwrap()
                    .push(storage::get(e, &Uri::parse("/j/HEAD").unwrap()).unwrap());
            }
            None
        },
    ));
    let writer = Store::<Config>::open(watched, dir.clone()).unwrap();
    writer.insert(branch("c", 3)).unwrap();
    assert_eq!(*seen.lock().unwrap(), [b"2".to_vec()]);
    assert_eq!(storage::get(&*engine, &dir.join("HEAD")).unwrap(), b"3");
}

/// A put that fails for sure (a refusal) is that error, not
/// [`ErrorKind::Uncertain`]: the entry didn't land.
#[test]
fn definite_put_error() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let engine: Arc<dyn Engine> = Arc::new(storage::faulty::Faulty::new(inner, |_, uri, _| {
        is_entry(uri).then(|| Err(Error::other("open /j/1.bsup: permission denied")))
    }));
    let store = Store::<Config>::create(engine, Uri::parse("/j").unwrap()).unwrap();
    let e = store.insert(branch("a", 1)).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Other, "{e}");
}

/// A put that reports [`ErrorKind::Exists`] and whose object is gone when
/// read back (it landed, and a move of the tail folded it into a base and
/// deleted it) leaves the outcome unknown.
#[test]
fn read_back_finds_nothing() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let engine: Arc<dyn Engine> = Arc::new(storage::faulty::Faulty::new(inner, |e, uri, data| {
        is_entry(uri).then(|| {
            e.put_if_not_exists(uri, data)?;
            e.delete(uri)?;
            Err(storage::faulty::exists(uri))
        })
    }));
    let store = Store::<Config>::create(engine, Uri::parse("/j").unwrap()).unwrap();
    let e = store.insert(branch("a", 1)).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Uncertain, "{e}");
}

/// A move of the tail whose lock write lands but reports
/// [`ErrorKind::Exists`], and whose read back fails, reads the lock again:
/// it's the mover's, so the move goes on and releases it.
#[test]
fn uncertain_tail_lock() {
    let mock = MockEngine::new();
    let lock = |u: &Uri| u.to_string().ends_with("/TAIL.lock");
    let engine: Arc<dyn Engine> = Arc::new(
        storage::faulty::Faulty::losing(Arc::new(mock.clone()), lock)
            .failing_gets(storage::faulty::fail_reads(1, lock)),
    );
    let store = Store::<Config>::create(engine, Uri::parse("/j").unwrap()).unwrap();
    for i in 0..3 {
        store.insert(branch(&format!("b{i}"), i)).unwrap();
    }
    store.move_tail(3).unwrap();
    assert_eq!(store.journal().read_tail().unwrap(), (3, 2));
    assert!(!mock.keys().contains(&"/j/TAIL.lock".to_string()));
}

/// An engine over `inner` on which a writer, about to put entry `at`,
/// finds that `race` ran first (once).
fn racing(
    inner: &Arc<dyn Engine>,
    at: &'static str,
    race: impl Fn(&Arc<dyn Engine>) -> Option<Result<(), Error>> + Send + Sync + 'static,
) -> Arc<dyn Engine> {
    let once = std::sync::atomic::AtomicBool::new(true);
    let under = inner.clone();
    Arc::new(storage::faulty::Faulty::new(
        inner.clone(),
        move |_, uri, _| {
            (uri.to_string() == at && once.swap(false, std::sync::atomic::Ordering::SeqCst))
                .then(|| race(&under))
                .flatten()
        },
    ))
}

/// Another store commits entries `from`.. (`n` of them) and moves the
/// journal's tail to its head, deleting the entries before.
fn insert_and_move(engine: &Arc<dyn Engine>, from: u8, n: u8) {
    let other = Store::<Config>::open(engine.clone(), Uri::parse("/j").unwrap()).unwrap();
    for i in from..from + n {
        other.insert(branch(&format!("o{i}"), i)).unwrap();
    }
    other
        .move_tail(other.journal().read_head().unwrap())
        .unwrap();
}

/// The error of a commit whose entry the tail passed.
const FOLDED: &str = "commit outcome unknown: the journal's history was moved while it was \
                      written, so the change may or may not have been made; check the table \
                      before trying again";

/// A writer whose position another writer takes and a move of the tail
/// passes during its put: the move keeps the entries within `LAG` of the
/// tail, so the put finds the position taken and tries again after the
/// head (Go's `CommitAt`, whose mover deletes at once, puts its entry
/// where no reader looks and reports it committed).
#[test]
fn commit_below_tail_within_lag() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    store.insert(branch("b", 2)).unwrap();
    let engine = racing(&inner, "/j/3.bsup", |e| {
        insert_and_move(e, 3, 3);
        None
    });
    let store = Store::<Config>::open(engine, dir.clone()).unwrap();
    store.insert(branch("c", 9)).unwrap();
    let fresh = Store::<Config>::open(inner.clone(), dir.clone()).unwrap();
    assert_eq!(names(&fresh), ["a", "b", "c", "o3", "o4", "o5"]);
    assert_eq!(entries(&*inner, &dir), [1, 2, 3, 4, 5, 6]);
}

/// The same with more than `LAG` commits during the put: the move deletes
/// the position, the put lands where no reader looks, and `TAIL`, read
/// after the put, is more than `LAG` past it, as it would be had the
/// entry committed and been folded in right after.  The table doesn't
/// show the change, which it wouldn't either if another writer had
/// changed it since: it's uncertain, not retried.  The entry is removed.
#[test]
fn commit_below_tail() {
    let n = LAG as u8 + 2;
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    store.insert(branch("b", 2)).unwrap();
    let engine = racing(&inner, "/j/3.bsup", move |e| {
        insert_and_move(e, 3, n);
        None
    });
    let store = Store::<Config>::open(engine, dir.clone()).unwrap();
    let e = store.insert(branch("c", 9)).unwrap_err();
    assert_eq!(e.kind(), crate::ErrorKind::Uncertain);
    assert_eq!(e.to_string(), format!("/j/3.bsup: {FOLDED}"));
    let fresh = Store::<Config>::open(inner.clone(), dir.clone()).unwrap();
    assert_eq!(names(&fresh).len(), 2 + n as usize);
    assert!(!names(&fresh).contains(&"c".to_string()));
    // The stale entry (3) is gone; the entries within `LAG` of the tail
    // stay.
    let head = 2 + n as Id;
    assert_eq!(
        entries(&*inner, &dir),
        (head - LAG..=head).collect::<Vec<_>>()
    );
}

/// A writer whose position was taken (by another, or by its own put whose
/// response was lost), and whose read back finds another entry there
/// (the move kept it, within `LAG` of the tail): it tries again.
#[test]
fn taken_position_moved_within_lag() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    let engine = racing(&inner, "/j/2.bsup", |e| {
        insert_and_move(e, 2, 2);
        Some(Err(storage::faulty::exists(
            &Uri::parse("/j/2.bsup").unwrap(),
        )))
    });
    let store = Store::<Config>::open(engine, dir.clone()).unwrap();
    store.insert(branch("c", 9)).unwrap();
    let fresh = Store::<Config>::open(inner, dir).unwrap();
    assert_eq!(names(&fresh), ["a", "c", "o2", "o3"]);
}

/// The same, with the read back finding it gone because a move more than
/// `LAG` past it deleted it: the writer can't tell whose it was, and the
/// table doesn't show its change: uncertain.
#[test]
fn taken_position_moved_away() {
    let n = LAG as u8 + 2;
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    let engine = racing(&inner, "/j/2.bsup", move |e| {
        insert_and_move(e, 2, n);
        Some(Err(storage::faulty::exists(
            &Uri::parse("/j/2.bsup").unwrap(),
        )))
    });
    let store = Store::<Config>::open(engine, dir.clone()).unwrap();
    let e = store.insert(branch("c", 9)).unwrap_err();
    assert_eq!(e.to_string(), format!("/j/2.bsup: {FOLDED}"));
    let fresh = Store::<Config>::open(inner, dir).unwrap();
    assert_eq!(names(&fresh).len(), 1 + n as usize);
}

/// A store that loaded at `HEAD` 5 sees the journal move on (entries to
/// 10, the tail to 9) and then a late write of "5" to `HEAD`: its next
/// read still finds the entries (the tail's floor) and its insert lands
/// after them.
#[test]
fn head_back_after_tail_moved() {
    let engine: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(engine.clone(), dir.clone()).unwrap();
    for i in 1..=5 {
        store.insert(branch(&format!("a{i}"), i)).unwrap();
    }
    assert_eq!(names(&store).len(), 5);
    let other = Store::<Config>::open(engine.clone(), dir.clone()).unwrap();
    for i in 6..=10 {
        other.insert(branch(&format!("b{i}"), i)).unwrap();
    }
    other.move_tail(9).unwrap();
    storage::put(&*engine, &dir.join("HEAD"), b"5").unwrap();
    assert_eq!(names(&store).len(), 10);
    store.insert(branch("late", 11)).unwrap();
    let fresh = Store::<Config>::open(engine.clone(), dir.clone()).unwrap();
    assert!(names(&fresh).contains(&"late".to_string()));
    assert_eq!(names(&fresh).len(), 11);
}

/// A store whose write of `HEAD` fails after its entry landed sees its
/// own change, as a fresh store does.
#[test]
fn head_write_fails_after_commit() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    let engine: Arc<dyn Engine> = Arc::new(
        storage::faulty::Faulty::new(inner.clone(), |_, _, _| None).failing_writes(|u| {
            (u.to_string() == "/j/HEAD").then(|| Error::other("connection reset"))
        }),
    );
    let store = Store::<Config>::open(engine, dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    assert_eq!(names(&store), ["a"]);
    store.lookup("a").unwrap();
    store.insert(branch("b", 2)).unwrap();
    assert_eq!(names(&store), ["a", "b"]);
    assert_eq!(storage::get(&*inner, &dir.join("HEAD")).unwrap(), b"0");
}

/// An engine over `inner` on which the put of entry `at` lands and then,
/// before the writer reads `TAIL` back, `after` runs (once); the put then
/// reports what `after` returns.
fn landing_then(
    inner: &Arc<dyn Engine>,
    at: &'static str,
    after: impl Fn(&Arc<dyn Engine>, &Uri, &[u8]) -> Result<(), Error> + Send + Sync + 'static,
) -> Arc<dyn Engine> {
    let once = std::sync::atomic::AtomicBool::new(true);
    let under = inner.clone();
    Arc::new(storage::faulty::Faulty::new(
        inner.clone(),
        move |e, uri, data| {
            (uri.to_string() == at && once.swap(false, std::sync::atomic::Ordering::SeqCst)).then(
                || {
                    e.put_if_not_exists(uri, data)?;
                    after(&under, uri, data)
                },
            )
        },
    ))
}

/// A commit whose entry lands and is folded into the base by a move of
/// the tail before the writer reads `TAIL` back committed: the insert
/// succeeds (it used to retry and fail with "key already exists").
#[test]
fn insert_folded_after_landing() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    store.insert(branch("b", 2)).unwrap();
    let engine = landing_then(&inner, "/j/3.bsup", |e, _, _| {
        insert_and_move(e, 4, 1);
        Ok(())
    });
    let store = Store::<Config>::open(engine, dir.clone()).unwrap();
    store.insert(branch("c", 3)).unwrap();
    let fresh = Store::<Config>::open(inner.clone(), dir).unwrap();
    assert_eq!(names(&fresh), ["a", "b", "c", "o4"]);
}

/// The same for a delete (it used to fail with "no such key"): `TAIL` is
/// within `LAG` of the entry, so the put's success says it committed,
/// though the table can't show a delete.
#[test]
fn delete_folded_after_landing() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    store.insert(branch("b", 2)).unwrap();
    let engine = landing_then(&inner, "/j/3.bsup", |e, _, _| {
        insert_and_move(e, 4, 1);
        Ok(())
    });
    let store = Store::<Config>::open(engine, dir.clone()).unwrap();
    store.delete("a", None).unwrap();
    let fresh = Store::<Config>::open(inner.clone(), dir).unwrap();
    assert_eq!(names(&fresh), ["b", "o4"]);
}

/// A put whose first try lands, is folded into the base and deleted, and
/// whose retry (a lost response) lands again below the tail, is applied
/// once: the store sees its change in the table and stops.
#[test]
fn retried_put_below_tail_applies_once() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    let engine = landing_then(&inner, "/j/2.bsup", |e, uri, data| {
        insert_and_move(e, 3, 1);
        // The retry of the put lands where the move deleted the first.
        e.put_if_not_exists(uri, data)
    });
    let store = Store::<Config>::open(engine, dir.clone()).unwrap();
    store.insert(branch("c", 2)).unwrap();
    let fresh = Store::<Config>::open(inner.clone(), dir.clone()).unwrap();
    assert_eq!(names(&fresh), ["a", "c", "o3"]);
    assert_eq!(fresh.journal().read_head().unwrap(), 3);
}

/// A probe that overlaps a commit by another thread of the same store
/// doesn't keep what it found: when the commit's write of `HEAD` fails,
/// the store still sees its own entry.
#[test]
fn probe_during_commit_isnt_kept() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    let cell: Arc<std::sync::OnceLock<Arc<Store<Config>>>> = Arc::default();
    let reader = cell.clone();
    let engine: Arc<dyn Engine> = Arc::new(
        storage::faulty::Faulty::new(inner.clone(), move |_, uri, _| {
            if uri.to_string() == "/j/1.bsup" {
                // Another thread reads while the put is in flight.
                let store = reader.get().unwrap().clone();
                std::thread::spawn(move || names(&store)).join().unwrap();
            }
            None
        })
        .failing_writes(|u| (u.to_string() == "/j/HEAD").then(|| Error::other("connection reset"))),
    );
    let store = Arc::new(Store::<Config>::open(engine, dir).unwrap());
    cell.set(store.clone()).ok().unwrap();
    store.insert(branch("a", 1)).unwrap();
    assert_eq!(names(&store), ["a"]);
}

/// A commit that finishes (its `HEAD` written, its probe cached) while an
/// older commit of the same store is between its put and its `HEAD`
/// write isn't hidden by the older commit's cache: the store sees both.
#[test]
fn older_commit_doesnt_hide_newer() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    let cell: Arc<std::sync::OnceLock<Arc<Store<Config>>>> = Arc::default();
    let other = cell.clone();
    let once = std::sync::atomic::AtomicBool::new(true);
    let engine: Arc<dyn Engine> = Arc::new(storage::faulty::Faulty::new(
        inner.clone(),
        move |e, uri, data| {
            (uri.to_string() == "/j/1.bsup"
                && once.swap(false, std::sync::atomic::Ordering::SeqCst))
            .then(|| {
                e.put_if_not_exists(uri, data)?;
                // Another thread commits entry 2 before this one's
                // HEAD write.
                let store = other.get().unwrap().clone();
                std::thread::spawn(move || store.insert(branch("b", 2)))
                    .join()
                    .unwrap()
            })
        },
    ));
    let store = Arc::new(Store::<Config>::open(engine, dir).unwrap());
    cell.set(store.clone()).ok().unwrap();
    store.insert(branch("a", 1)).unwrap();
    assert_eq!(names(&store), ["a", "b"]);
}

/// The same with the newer commit made between the older one's put and
/// its `HEAD` write.
#[test]
fn older_head_write_doesnt_hide_newer() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    let cell: Arc<std::sync::OnceLock<Arc<Store<Config>>>> = Arc::default();
    let other = cell.clone();
    let once = std::sync::atomic::AtomicBool::new(true);
    let engine: Arc<dyn Engine> = Arc::new(
        storage::faulty::Faulty::new(inner.clone(), |_, _, _| None).failing_writes(move |u| {
            if u.to_string() == "/j/HEAD" && once.swap(false, std::sync::atomic::Ordering::SeqCst) {
                let store = other.get().unwrap().clone();
                std::thread::spawn(move || store.insert(branch("b", 2)))
                    .join()
                    .unwrap()
                    .unwrap();
            }
            None
        }),
    );
    let store = Arc::new(Store::<Config>::open(engine, dir).unwrap());
    cell.set(store.clone()).ok().unwrap();
    store.insert(branch("a", 1)).unwrap();
    assert_eq!(names(&store), ["a", "b"]);
}

/// A's delete of "a" lands and a move folds it in; B then inserts a new
/// "a".  The table can't show A's delete, but `TAIL` is within `LAG` of
/// A's entry, so A knows it committed and doesn't retry: B's "a" stays (a
/// retry would delete it).
#[test]
fn folded_delete_then_insert_keeps_the_insert() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    let engine = landing_then(&inner, "/j/2.bsup", |e, _, _| {
        let b = Store::<Config>::open(e.clone(), Uri::parse("/j").unwrap()).unwrap();
        b.insert(branch("a", 7)).unwrap();
        b.move_tail(b.journal().read_head().unwrap()).unwrap();
        Ok(())
    });
    let a = Store::<Config>::open(engine, dir.clone()).unwrap();
    a.delete("a", None).unwrap();
    let fresh = Store::<Config>::open(inner, dir).unwrap();
    assert_eq!(fresh.lookup("a").unwrap().commit, Uuid([7; 16]));
}

/// A's insert of "c" lands and a move folds it in; B then deletes "c".
/// A knows it committed (`TAIL` is within `LAG` of its entry), and "c"
/// stays deleted (a retry would insert it again).
#[test]
fn folded_insert_then_delete_keeps_the_delete() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    let engine = landing_then(&inner, "/j/2.bsup", |e, _, _| {
        let b = Store::<Config>::open(e.clone(), Uri::parse("/j").unwrap()).unwrap();
        b.delete("c", None).unwrap();
        b.move_tail(b.journal().read_head().unwrap()).unwrap();
        Ok(())
    });
    let a = Store::<Config>::open(engine, dir.clone()).unwrap();
    a.insert(branch("c", 3)).unwrap();
    let fresh = Store::<Config>::open(inner, dir).unwrap();
    assert_eq!(names(&fresh), ["a"]);
}

/// A commit at a position the tail has already passed isn't written: it
/// would never be read.  The writer tries again from the journal's state.
#[test]
fn position_below_tail_isnt_written() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    insert_and_move(&inner, 2, 3);
    let e = store.journal().commit_at(1, b"late").unwrap_err();
    assert!(e.is_exists(), "{e}");
    assert_ne!(store.journal().load(2).unwrap(), b"late");
}

/// Two moves of the tail at once: the second read the journal's bounds
/// before the first, which moved further, took the tail lock; the old
/// entries were still there (the first kept them, within `LAG`, and its
/// deletes failed), so the second could read them.  It reads the bounds
/// again under the lock, so `TAIL` never goes back.
#[test]
fn moves_never_take_the_tail_back() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    for i in 1..=6 {
        store.insert(branch(&format!("b{i}"), i)).unwrap();
    }
    let first: Arc<dyn Engine> = Arc::new(
        storage::faulty::Faulty::new(inner.clone(), |_, _, _| None).failing_deletes(|u| {
            // The entries' and the base's deletes, whose errors a move
            // ignores.
            let name = u.to_string().rsplit('/').next().unwrap().to_string();
            (name.starts_with(|c: char| c.is_ascii_digit()) || name.starts_with("base"))
                .then(|| Error::other("connection reset by peer"))
        }),
    );
    let once = std::sync::atomic::AtomicBool::new(true);
    let second: Arc<dyn Engine> = Arc::new(storage::faulty::Faulty::new(
        inner.clone(),
        move |_, uri, _| {
            if uri.to_string() == "/j/TAIL.lock"
                && once.swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                let mover =
                    Store::<Config>::open(first.clone(), Uri::parse("/j").unwrap()).unwrap();
                mover.move_tail(5).unwrap();
            }
            None
        },
    ));
    let late = Store::<Config>::open(second, dir.clone()).unwrap();
    let _ = late.move_tail(3);
    let fresh = Store::<Config>::open(inner, dir).unwrap();
    assert_eq!(fresh.journal().read_tail().unwrap().0, 5);
    assert_eq!(names(&fresh), ["b1", "b2", "b3", "b4", "b5", "b6"]);
}

/// A commit's entry lands at 3, then other writers commit `n` entries and
/// move the tail to the head, 3 + `n`.  The delete it commits can't be
/// shown by the table, so only the rule tells: with `TAIL` at most 3 +
/// `LAG`, no entry was at 3 before (one is deleted only once `TAIL` is
/// more than `LAG` past it), so this one was folded in: committed.  One
/// more and it's uncertain.
#[test]
fn committed_while_tail_within_lag() {
    for (n, committed) in [(LAG as u8, true), (LAG as u8 + 1, false)] {
        let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
        let dir = Uri::parse("/j").unwrap();
        let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
        store.insert(branch("a", 1)).unwrap();
        store.insert(branch("b", 2)).unwrap();
        let engine = landing_then(&inner, "/j/3.bsup", move |e, _, _| {
            insert_and_move(e, 4, n);
            Ok(())
        });
        let store = Store::<Config>::open(engine, dir.clone()).unwrap();
        let r = store.delete("a", None);
        assert_eq!(store.journal().read_tail().unwrap().0, 3 + n as Id);
        if committed {
            r.unwrap();
        } else {
            assert_eq!(r.unwrap_err().to_string(), format!("/j/3.bsup: {FOLDED}"));
        }
        // Committed either way: the move read the entry.
        let fresh = Store::<Config>::open(inner, dir).unwrap();
        assert!(fresh.lookup("a").is_err());
    }
}

/// Entries are deleted only once the tail is more than `LAG` past them,
/// and only after `TAIL` is written: a move whose write of `TAIL` fails
/// deletes nothing, and no deleter can remove an entry within `LAG` of
/// the tail.
#[test]
fn entries_deleted_only_lag_below_tail() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    let n = 2 * LAG + 10;
    for i in 0..n {
        store.insert(branch(&format!("b{i}"), i as u8)).unwrap();
    }
    let all = (1..=n).collect::<Vec<_>>();
    // Within `LAG` of the new tail: nothing deleted.
    store.move_tail(LAG).unwrap();
    assert_eq!(entries(&*inner, &dir), all);
    // To `LAG` + 30: the entries below 30 go.
    store.move_tail(LAG + 30).unwrap();
    assert_eq!(entries(&*inner, &dir), all[29..]);
    // A move whose `TAIL` write fails deletes nothing.
    let failing: Arc<dyn Engine> = Arc::new(
        storage::faulty::Faulty::new(inner.clone(), |_, _, _| None).failing_writes(|u| {
            (u.to_string() == "/j/TAIL").then(|| Error::other("connection reset by peer"))
        }),
    );
    let mover = Store::<Config>::open(failing, dir.clone()).unwrap();
    mover.move_tail(n).unwrap_err();
    assert_eq!(store.journal().read_tail().unwrap().0, LAG + 30);
    assert_eq!(entries(&*inner, &dir), all[29..]);
    // The deleter refuses positions within `LAG` of the tail.
    assert_eq!(
        store.journal().delete_entries(30..=n).unwrap(),
        Vec::<Id>::new()
    );
    assert_eq!(entries(&*inner, &dir), all[29..]);
    // The table is whole throughout.
    let fresh = Store::<Config>::open(inner.clone(), dir.clone()).unwrap();
    assert_eq!(fresh.all().unwrap().len(), n as usize);
    store.move_tail(n).unwrap();
    assert_eq!(entries(&*inner, &dir), all[(n - LAG - 1) as usize..]);
    let fresh = Store::<Config>::open(inner, dir).unwrap();
    assert_eq!(fresh.all().unwrap().len(), n as usize);
}

/// A snapshot older than the base isn't used, though the entries after
/// it are there (a move keeps those within `LAG` of the tail): the file
/// at a position a move deleted may be a stale write, never committed.
#[test]
fn snapshot_below_base_unused() {
    let (engine, store) = mock_store();
    for i in 0..3 {
        store.insert(branch(&format!("b{i}"), i)).unwrap();
    }
    store.move_tail(3).unwrap();
    // A stale write at 2 where a Go move deleted the entry.
    engine.delete(&store.journal().uri(2)).unwrap();
    let stale = Action::encode_entry(&[Action::Add(branch("stale", 9))]).unwrap();
    engine
        .put_if_not_exists(&store.journal().uri(2), &stale)
        .unwrap();
    // A snapshot as of 1 (here, of an empty table) that a reader wrote
    // while the tail moved.
    let snap = Uri::parse("/j/snap.bsup").unwrap();
    let vals = vec![superdb::Value::Uint64(1)];
    storage::put(&*engine, &snap, &to_bsup(&vals).unwrap()).unwrap();
    let fresh = Store::<Config>::open(engine, Uri::parse("/j").unwrap()).unwrap();
    assert_eq!(names(&fresh), ["b0", "b1", "b2"]);
}

/// A commit whose entry the tail passed by more than `LAG`, and whose
/// reload to check the table fails, stays uncertain: the reload's error
/// isn't returned for the commit's (a caller would take it as definite).
#[test]
fn folded_reload_failure_is_uncertain() {
    let n = LAG as u8 + 1;
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    store.insert(branch("b", 2)).unwrap();
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let arm = failing.clone();
    let landing = landing_then(&inner, "/j/3.bsup", move |e, _, _| {
        insert_and_move(e, 4, n);
        arm.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    });
    let engine: Arc<dyn Engine> = Arc::new(
        storage::faulty::Faulty::new(landing, |_, _, _| None).failing_gets(move |_, uri| {
            (uri.to_string() == "/j/HEAD"
                && failing.swap(false, std::sync::atomic::Ordering::SeqCst))
            .then(|| Error::other("connection reset by peer"))
        }),
    );
    let store = Store::<Config>::open(engine, dir.clone()).unwrap();
    let e = store.insert(branch("c", 3)).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Uncertain, "{e}");
    assert_eq!(e.to_string(), format!("/j/3.bsup: {FOLDED}"));
}

/// A move's write of `TAIL` times out and is tried again, which lands;
/// the first request lands late, after another move took the tail further
/// and deleted the base the first one names.  The write is conditional on
/// the version the move read, so the late request fails and `TAIL` stays
/// (unconditional, as Go's, it set the old tail back, and every load
/// failed on the deleted base).
#[test]
fn delayed_tail_write_cant_move_tail_back() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    for i in 1..=10 {
        store.insert(branch(&format!("b{i}"), i)).unwrap();
    }
    store.move_tail(3).unwrap();
    type Held = (Vec<u8>, storage::Version);
    let held: Arc<Mutex<Option<Held>>> = Arc::new(Mutex::new(None));
    let hold = held.clone();
    let delayed: Arc<dyn Engine> = Arc::new(
        storage::faulty::Faulty::new(inner.clone(), |_, _, _| None).replacing(
            move |_, uri, data, version| {
                let mut h = hold.lock().unwrap();
                (uri.to_string() == "/j/TAIL" && h.is_none()).then(|| {
                    *h = Some((data.to_vec(), version.clone()));
                    Err(Error::new(
                        ErrorKind::Uncertain,
                        "/j/TAIL: write outcome unknown: request timed out",
                    ))
                })
            },
        ),
    );
    // A's first request is held; its retry lands.
    let a = Store::<Config>::open(delayed, dir.clone()).unwrap();
    a.move_tail(6).unwrap();
    assert_eq!(store.journal().read_tail().unwrap(), (6, 5));
    // B moves on, deleting 5.base.bsup.
    let b = Store::<Config>::open(inner.clone(), dir.clone()).unwrap();
    b.move_tail(9).unwrap();
    assert!(!inner.exists(&dir.join("5.base.bsup")).unwrap());
    // A's first request lands now.
    let (data, version) = held.lock().unwrap().take().unwrap();
    let e = inner
        .replace_if(&dir.join("TAIL"), &data, &version)
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Changed, "{e}");
    assert_eq!(store.journal().read_tail().unwrap(), (9, 8));
    let fresh = Store::<Config>::open(inner, dir).unwrap();
    assert_eq!(names(&fresh).len(), 10);
}

/// A move whose `TAIL` changed after it read it (by a writer that didn't
/// hold the lock: one removed by hand, or released by a late delete)
/// fails and deletes nothing.
#[test]
fn move_fails_if_tail_changed() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    for i in 1..=10 {
        store.insert(branch(&format!("b{i}"), i)).unwrap();
    }
    store.move_tail(3).unwrap();
    let racing: Arc<dyn Engine> = Arc::new(
        storage::faulty::Faulty::new(inner.clone(), |_, _, _| None).replacing(|e, uri, _, _| {
            // A move to 4 (base 3) by a writer without the lock lands
            // first.
            storage::put(e, uri, b"4 3").unwrap();
            None
        }),
    );
    let before = entries(&*inner, &dir);
    let a = Store::<Config>::open(racing, dir.clone()).unwrap();
    let e = a.move_tail(10).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Changed, "{e}");
    assert_eq!(store.journal().read_tail().unwrap(), (4, 3));
    assert!(inner.exists(&dir.join("2.base.bsup")).unwrap());
    // Nothing deleted (the base Go names is its to write).
    assert_eq!(entries(&*inner, &dir), before);
}

/// A put that lands but whose response is lost, after which more than
/// `LAG` commits and a move delete its entry and a stale writer puts
/// another there: the read back finds that one.  The insert committed
/// (the move folded it in), so it isn't retried (that failed with "key
/// already exists", and an update applied twice).
#[test]
fn lost_response_then_position_reused() {
    let n = LAG as u8 + 1;
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    let engine = landing_then(&inner, "/j/2.bsup", move |e, uri, _| {
        insert_and_move(e, 3, n);
        let stale = Action::encode_entry(&[Action::Add(branch("stale", 9))]).unwrap();
        e.put_if_not_exists(uri, &stale).unwrap();
        Err(storage::faulty::exists(uri))
    });
    let store = Store::<Config>::open(engine, dir.clone()).unwrap();
    store.insert(branch("c", 2)).unwrap();
    let fresh = Store::<Config>::open(inner, dir).unwrap();
    assert_eq!(fresh.lookup("c").unwrap().commit, Uuid([2; 16]));
    assert!(fresh.lookup("stale").is_err());
}

/// The same for an update, after which another writer updates the key
/// again: the first isn't applied a second time over the later one (a
/// lost update).  The table can't show it, so it's uncertain.
#[test]
fn lost_response_then_position_reused_update() {
    let n = LAG as u8 + 1;
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    store.insert(branch("a", 1)).unwrap();
    let engine = landing_then(&inner, "/j/2.bsup", move |e, uri, _| {
        let other = Store::<Config>::open(e.clone(), Uri::parse("/j").unwrap()).unwrap();
        other.update(branch("a", 7), None).unwrap();
        insert_and_move(e, 3, n);
        let stale = Action::encode_entry(&[Action::Add(branch("stale", 9))]).unwrap();
        e.put_if_not_exists(uri, &stale).unwrap();
        Err(storage::faulty::exists(uri))
    });
    let store = Store::<Config>::open(engine, dir.clone()).unwrap();
    let e = store.update(branch("a", 2), None).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Uncertain, "{e}");
    let fresh = Store::<Config>::open(inner, dir).unwrap();
    assert_eq!(fresh.lookup("a").unwrap().commit, Uuid([7; 16]));
}

/// A move whose `TAIL` write lands but is answered with a 412 (the
/// client retried the request after a 5xx or a lost connection, and the
/// first had landed) moved the tail: it succeeds and deletes the entries
/// it passed by more than `LAG` (it used to fail, leaving them for good).
#[test]
fn move_whose_tail_write_landed_succeeds() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    let n = LAG + 20;
    for i in 0..n {
        store.insert(branch(&format!("b{i}"), i as u8)).unwrap();
    }
    let retried: Arc<dyn Engine> = Arc::new(
        storage::faulty::Faulty::new(inner.clone(), |_, _, _| None).replacing(
            |e, uri, data, version| {
                Some(
                    e.replace_if(uri, data, version)
                        .and_then(|()| e.replace_if(uri, data, version)),
                )
            },
        ),
    );
    let a = Store::<Config>::open(retried, dir.clone()).unwrap();
    a.move_tail(n).unwrap();
    assert_eq!(store.journal().read_tail().unwrap(), (n, n - 1));
    assert_eq!(entries(&*inner, &dir), (n - LAG..=n).collect::<Vec<_>>());
}

/// The same, with the read back of `TAIL` failing: the move may have
/// landed, so it's uncertain, and nothing is deleted.
#[test]
fn move_with_unreadable_tail_after_412_is_uncertain() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    let n = LAG + 20;
    for i in 0..n {
        store.insert(branch(&format!("b{i}"), i as u8)).unwrap();
    }
    let landed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mark = landed.clone();
    let retried: Arc<dyn Engine> = Arc::new(
        storage::faulty::Faulty::new(inner.clone(), |_, _, _| None)
            .replacing(move |e, uri, data, version| {
                e.replace_if(uri, data, version).unwrap();
                mark.store(true, std::sync::atomic::Ordering::SeqCst);
                Some(Err(storage::changed(uri)))
            })
            .failing_gets(move |_, uri| {
                (uri.to_string() == "/j/TAIL" && landed.load(std::sync::atomic::Ordering::SeqCst))
                    .then(|| Error::other("connection reset by peer"))
            }),
    );
    let a = Store::<Config>::open(retried, dir.clone()).unwrap();
    let e = a.move_tail(n).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Uncertain, "{e}");
    assert_eq!(entries(&*inner, &dir), (1..=n).collect::<Vec<_>>());
}

/// Movers on the file engine with a tail lock that grants them all (one
/// broken, or removed by hand): `TAIL` never goes back, and the table
/// stays readable, as the conditional replace is atomic between them.
#[test]
fn file_movers_without_the_lock_keep_tail() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = Uri::parse(tmp.path().to_str().unwrap()).unwrap();
    let fs: Arc<dyn Engine> = Arc::new(FileSystem::new());
    let store = Store::<Config>::create(fs.clone(), dir.clone()).unwrap();
    let n: Id = 200;
    for i in 0..n {
        store.insert(branch(&format!("b{i}"), i as u8)).unwrap();
    }
    let lockless: Arc<dyn Engine> =
        Arc::new(storage::faulty::Faulty::new(fs.clone(), |_, uri, _| {
            uri.to_string().ends_with("TAIL.lock").then_some(Ok(()))
        }));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watch = {
        let (store, done) = (
            Store::<Config>::open(fs.clone(), dir.clone()).unwrap(),
            done.clone(),
        );
        std::thread::spawn(move || {
            let mut last = 0;
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                let (tail, _) = store.journal().read_tail().unwrap();
                assert!(tail >= last, "TAIL went back from {last} to {tail}");
                last = tail;
            }
        })
    };
    let movers: Vec<_> = (0..6)
        .map(|m| {
            let (engine, dir) = (lockless.clone(), dir.clone());
            std::thread::spawn(move || {
                let s = Store::<Config>::open(engine, dir).unwrap();
                for t in (2 + m..n).step_by(3) {
                    let _ = s.move_tail(t);
                }
            })
        })
        .collect();
    for m in movers {
        m.join().unwrap();
    }
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    watch.join().unwrap();
    let fresh = Store::<Config>::open(fs, dir).unwrap();
    assert_eq!(fresh.all().unwrap().len(), n as usize);
}

/// A move deletes the base files below the new base, among them one a
/// move that lost its `TAIL` write left behind, and keeps those at or
/// above it (a move in progress may have written one).
#[test]
fn move_deletes_orphaned_bases() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    for i in 1..=12 {
        store.insert(branch(&format!("b{i}"), i)).unwrap();
    }
    store.move_tail(3).unwrap();
    let orphan = dir.join("6.base.bsup");
    let ahead = dir.join("11.base.bsup");
    storage::put(&*inner, &orphan, b"").unwrap();
    storage::put(&*inner, &ahead, b"").unwrap();
    store.move_tail(9).unwrap();
    assert!(!inner.exists(&orphan).unwrap());
    assert!(!inner.exists(&dir.join("2.base.bsup")).unwrap());
    assert!(inner.exists(&dir.join("8.base.bsup")).unwrap());
    assert!(inner.exists(&ahead).unwrap());
    let fresh = Store::<Config>::open(inner, dir).unwrap();
    assert_eq!(names(&fresh).len(), 12);
}

/// A move whose listing of the journal fails still deletes the old base.
#[test]
fn move_deletes_old_base_without_a_listing() {
    let inner: Arc<dyn Engine> = Arc::new(MockEngine::new());
    let dir = Uri::parse("/j").unwrap();
    let store = Store::<Config>::create(inner.clone(), dir.clone()).unwrap();
    for i in 1..=12 {
        store.insert(branch(&format!("b{i}"), i)).unwrap();
    }
    store.move_tail(3).unwrap();
    let unlisted: Arc<dyn Engine> = Arc::new(
        storage::faulty::Faulty::new(inner.clone(), |_, _, _| None)
            .failing_lists(|_| Some(Error::other("lstat /j/x: no such file or directory"))),
    );
    Store::<Config>::open(unlisted, dir.clone())
        .unwrap()
        .move_tail(9)
        .unwrap();
    assert!(!inner.exists(&dir.join("2.base.bsup")).unwrap());
    assert!(inner.exists(&dir.join("8.base.bsup")).unwrap());
}

/// Moves on the file engine while other files come and go in the
/// journal's directory: each move's listing skips a file removed after
/// it was read, and the orphaned bases below the new base go.
#[test]
fn file_moves_with_directory_churn() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = Uri::parse(tmp.path().to_str().unwrap()).unwrap();
    let fs: Arc<dyn Engine> = Arc::new(FileSystem::new());
    let store = Store::<Config>::create(fs.clone(), dir.clone()).unwrap();
    let n: Id = 120;
    for i in 0..n {
        store.insert(branch(&format!("b{i}"), i as u8)).unwrap();
    }
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let churn = {
        let (path, done) = (tmp.path().to_path_buf(), done.clone());
        std::thread::spawn(move || {
            let mut i = 0u64;
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                let f = path.join(format!("churn-{}", i % 64));
                let _ = std::fs::write(&f, b"x");
                let _ = std::fs::remove_file(&f);
                i += 1;
            }
        })
    };
    for t in 2..n {
        // An orphan below the current base (`t - 1`).
        let orphan = dir.join(&format!("{}.base.bsup", t - 2));
        if t % 2 == 0 && t > 2 {
            storage::put(&*fs, &orphan, b"").unwrap();
        }
        store.move_tail(t + 1).unwrap();
        let bases: Vec<_> = fs
            .list(&dir)
            .unwrap()
            .into_iter()
            .filter(|i| i.name.ends_with(".base.bsup"))
            .map(|i| i.name)
            .collect();
        assert_eq!(bases, [format!("{t}.base.bsup")]);
    }
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    churn.join().unwrap();
    let fresh = Store::<Config>::open(fs, dir).unwrap();
    assert_eq!(fresh.all().unwrap().len(), n as usize);
}

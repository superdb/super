//! Tests of the S3 engine against rustfs (Go's S3 ztests use it too).
//! Each test starts its own server; without rustfs (see
//! `superdb_testutil::rustfs::find`) they pass without checking anything.

use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;

use superdb::Context as Sctx;
use superdb_dag::Which;
use superdb_runtime::context::Context;
use superdb_testutil::rustfs::{self, Rustfs};

use crate::storage::{
    Engine, ErrorKind, Router, S3Config, S3Engine, Scheme, SeekableReader, Uri, get, put,
};
use crate::write_tests::{create, key, objects, puller, values};
use crate::{Root, journal};

const BUCKET: &str = "bucket";

/// A rustfs with a bucket, and an engine for it.
fn server() -> Option<(Rustfs, Arc<S3Engine>)> {
    let Some(fs) = Rustfs::start() else {
        eprintln!("skipping: no rustfs (see superdb_testutil::rustfs)");
        return None;
    };
    fs.create_bucket(BUCKET);
    let engine = S3Engine::with_config(S3Config {
        endpoint: Some(fs.endpoint()),
        access_key: Some((rustfs::ACCESS_KEY.into(), fs.secret_key().into())),
        region: Some(rustfs::REGION.into()),
        retry: None,
    });
    Some((fs, Arc::new(engine)))
}

fn u(key: &str) -> Uri {
    Uri::parse(&format!("s3://{BUCKET}/{key}")).unwrap()
}

/// The multipart uploads in progress in the bucket.
fn uploads(fs: &Rustfs) -> usize {
    let body = fs.curl(&[], &format!("{BUCKET}?uploads")).unwrap();
    String::from_utf8_lossy(&body).matches("<Upload>").count()
}

/// Bytes that differ at every offset, so a read from the wrong offset
/// shows.
fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8 ^ (i / 251) as u8).collect()
}

#[test]
fn objects_round_trip() {
    let Some((_fs, e)) = server() else { return };
    let e = &*e;
    assert!(!e.exists(&u("a/x")).unwrap());
    let err = e.get(&u("a/x")).err().unwrap();
    assert_eq!(err.kind(), ErrorKind::NotExist);
    assert_eq!(err.to_string(), "file does not exist");
    put(e, &u("a/x"), b"hello").unwrap();
    assert!(e.exists(&u("a/x")).unwrap());
    assert_eq!(get(e, &u("a/x")).unwrap(), b"hello");
    assert_eq!(e.size(&u("a/x")).unwrap(), 5);
    // An empty object.
    put(e, &u("a/empty"), b"").unwrap();
    assert_eq!(get(e, &u("a/empty")).unwrap(), b"");
    // Replacing.
    put(e, &u("a/x"), b"bye").unwrap();
    assert_eq!(get(e, &u("a/x")).unwrap(), b"bye");
    // Replaced between opening and reading (as a journal's HEAD is): the
    // read takes the version it finds.
    let mut r = e.get(&u("a/x")).unwrap();
    put(e, &u("a/x"), b"BYE").unwrap();
    let mut b = Vec::new();
    r.read_to_end(&mut b).unwrap();
    assert_eq!(b, b"BYE");
    // Delete, and a missing object.
    e.delete(&u("a/x")).unwrap();
    assert_eq!(e.delete(&u("a/x")).unwrap_err().kind(), ErrorKind::NotExist);
    assert_eq!(e.size(&u("a/x")).unwrap_err().kind(), ErrorKind::NotExist);
}

#[test]
fn list_and_delete_by_prefix() {
    let Some((_fs, e)) = server() else { return };
    let e = &*e;
    for k in ["d/b", "d/a", "d/sub/x", "d/sub/y", "d/c/z", "dd/q", "d2"] {
        put(e, &u(k), k.as_bytes()).unwrap();
    }
    let names = |k: &str| -> Vec<(String, u64)> {
        e.list(&u(k))
            .unwrap()
            .into_iter()
            .map(|i| (i.name, i.size))
            .collect()
    };
    let want: Vec<(String, u64)> = vec![
        ("a".into(), 3),
        ("b".into(), 3),
        ("c".into(), 0),
        ("sub".into(), 0),
    ];
    assert_eq!(names("d"), want);
    assert_eq!(names("d/"), want);
    assert_eq!(names("nothing"), vec![]);
    let root: Vec<String> = e
        .list(&Uri::parse(&format!("s3://{BUCKET}")).unwrap())
        .unwrap()
        .into_iter()
        .map(|i| i.name)
        .collect();
    assert_eq!(root, ["d", "d2", "dd"]);
    // A prefix ends at a path element: d doesn't take dd or d2.
    e.delete_by_prefix(&u("d")).unwrap();
    assert_eq!(names("d"), vec![]);
    assert!(e.exists(&u("dd/q")).unwrap());
    assert!(e.exists(&u("d2")).unwrap());
    // A key itself, and a missing prefix.
    e.delete_by_prefix(&u("d2")).unwrap();
    assert!(!e.exists(&u("d2")).unwrap());
    e.delete_by_prefix(&u("missing")).unwrap();
    // The bucket's root, as Go's: everything.
    for root in [format!("s3://{BUCKET}"), format!("s3://{BUCKET}/")] {
        put(e, &u("r/x"), b"x").unwrap();
        e.delete_by_prefix(&Uri::parse(&root).unwrap()).unwrap();
        assert!(e.list(&Uri::parse(&root).unwrap()).unwrap().is_empty());
    }
}

/// Keys as Go's SDK takes them, or refused where object_store can't
/// address them.
#[test]
fn keys() {
    let Some((fs, e)) = server() else { return };
    let e = &*e;
    // No key: Go's SDK's validation error.
    for root in [format!("s3://{BUCKET}"), format!("s3://{BUCKET}/")] {
        let root = Uri::parse(&root).unwrap();
        let head = "InvalidParameter: 1 validation error(s) found.\n- minimum field size of 1, HeadObjectInput.Key.\n";
        let put_ = "InvalidParameter: 1 validation error(s) found.\n- minimum field size of 1, PutObjectInput.Key.\n";
        assert_eq!(e.get(&root).err().unwrap().to_string(), head);
        assert_eq!(e.exists(&root).unwrap_err().to_string(), head);
        assert_eq!(e.delete(&root).unwrap_err().to_string(), head);
        assert_eq!(e.put(&root).err().unwrap().to_string(), put_);
        assert_eq!(
            e.put_if_not_exists(&root, b"").unwrap_err().to_string(),
            put_
        );
    }
    // Keys object_store would rewrite.
    for k in ["x//y", "x/./y", "x/../y", "dir/", "a%01b"] {
        let uri = u(k);
        let want = format!(
            "{uri}: S3 key not supported: a key with an empty, \".\" or \"..\" segment, a trailing \"/\" or a control character"
        );
        assert_eq!(put(e, &uri, b"x").unwrap_err().to_string(), want, "{k}");
        assert_eq!(e.get(&uri).err().unwrap().to_string(), want, "{k}");
    }
    let listed = e
        .list(&Uri::parse(&format!("s3://{BUCKET}")).unwrap())
        .unwrap();
    assert!(listed.is_empty(), "{listed:?}");
    // Others pass through as they are.
    for k in ["a b/c", "é/ü", "x.y/.z", "~!@$&*()+=,;:"] {
        put(e, &u(k), k.as_bytes()).unwrap();
        assert_eq!(get(e, &u(k)).unwrap(), k.as_bytes(), "{k}");
        let body = fs.curl(&[], &format!("{BUCKET}/{}", encode(k))).expect(k);
        assert_eq!(body, k.as_bytes(), "{k}");
    }
}

/// `key` percent-encoded for a URL path, keeping its slashes.
fn encode(key: &str) -> String {
    key.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                (b as char).to_string()
            }
            b => format!("%{b:02X}"),
        })
        .collect()
}

#[test]
fn large_objects_upload_in_parts_and_read_by_range() {
    let Some((fs, e)) = server() else { return };
    let e = &*e;
    let data = pattern(23 << 20 | 12345);
    let mut w = e.put(&u("big")).unwrap();
    // Odd-sized writes, so parts are cut mid-write.
    for c in data.chunks(1_000_003) {
        w.write_all(c).unwrap();
    }
    assert!(!e.exists(&u("big")).unwrap(), "visible before close");
    w.close().unwrap();
    assert_eq!(uploads(&fs), 0);
    assert_eq!(e.size(&u("big")).unwrap(), data.len() as u64);
    assert!(get(e, &u("big")).unwrap() == data);

    let r = e.get(&u("big")).unwrap();
    assert_eq!(r.size().unwrap(), data.len() as u64);
    let mut buf = vec![0; 100_000];
    let off = 7 << 20;
    assert_eq!(r.read_at(&mut buf, off as u64).unwrap(), buf.len());
    assert!(buf == data[off..off + buf.len()]);
    // At the end, read_at returns what's left.
    let off = data.len() - 10;
    assert_eq!(r.read_at(&mut buf, off as u64).unwrap(), 10);
    assert_eq!(&buf[..10], &data[off..]);
    assert_eq!(r.read_at(&mut buf, data.len() as u64).unwrap(), 0);

    // Seeking, as BSUP and Parquet readers do.
    let mut s = SeekableReader::new(e.get(&u("big")).unwrap()).unwrap();
    let mut b = [0u8; 1000];
    s.read_exact(&mut b).unwrap();
    assert_eq!(&b[..], &data[..1000]);
    s.seek(SeekFrom::End(-1000)).unwrap();
    s.read_exact(&mut b).unwrap();
    assert_eq!(&b[..], &data[data.len() - 1000..]);
    s.seek(SeekFrom::Start(12 << 20)).unwrap();
    s.seek(SeekFrom::Current(5)).unwrap();
    s.read_exact(&mut b).unwrap();
    assert_eq!(&b[..], &data[(12 << 20) + 5..(12 << 20) + 1005]);
    assert_eq!(s.read(&mut []).unwrap(), 0);
    s.seek(SeekFrom::End(0)).unwrap();
    assert_eq!(s.read(&mut b).unwrap(), 0);
}

#[test]
fn dropped_writers_publish_nothing_and_abort_uploads() {
    let Some((fs, e)) = server() else { return };
    let e = &*e;
    put(e, &u("old"), b"old").unwrap();
    // Small: nothing was sent.
    let mut w = e.put(&u("old")).unwrap();
    w.write_all(b"new").unwrap();
    drop(w);
    // Large: parts were sent, and the upload is aborted.
    let mut w = e.put(&u("old")).unwrap();
    w.write_all(&pattern(12 << 20)).unwrap();
    assert_eq!(uploads(&fs), 1);
    w.abort();
    assert_eq!(uploads(&fs), 0);
    assert_eq!(get(e, &u("old")).unwrap(), b"old");
    let mut w = e.put(&u("new")).unwrap();
    w.write_all(&pattern(12 << 20)).unwrap();
    drop(w);
    assert_eq!(uploads(&fs), 0);
    assert!(!e.exists(&u("new")).unwrap());
}

#[test]
fn put_if_not_exists_is_exclusive() {
    let Some((_fs, e)) = server() else { return };
    let e = &*e;
    e.put_if_not_exists(&u("j/1"), b"first").unwrap();
    let err = e.put_if_not_exists(&u("j/1"), b"second").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Exists);
    assert_eq!(get(e, &u("j/1")).unwrap(), b"first");
    // Of many racing writers, one wins each key.
    for k in 2..6 {
        let key = format!("j/{k}");
        let wins: Vec<usize> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..16)
                .map(|i| {
                    let key = key.clone();
                    s.spawn(move || {
                        match e.put_if_not_exists(&u(&key), format!("{i}").as_bytes()) {
                            Ok(()) => Some(i),
                            Err(err) => {
                                assert_eq!(err.kind(), ErrorKind::Exists, "{err}");
                                None
                            }
                        }
                    })
                })
                .collect();
            hs.into_iter().filter_map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(wins.len(), 1, "{key}: {wins:?}");
        assert_eq!(get(e, &u(&key)).unwrap(), format!("{}", wins[0]).as_bytes());
    }
}

/// Go's S3 journal race (Go issues #2686 and #2546): of writers committing
/// to one branch at once, none loses a commit that it was told succeeded,
/// or overwrites another's, because journal entries are written with
/// `If-None-Match: *`.  (A writer that loses the race for the branch tip
/// ten times gives up with Go's "commit failed" error, as on files; that
/// commit isn't in the lake, which is what the writer was told.)
#[test]
fn concurrent_commits_to_one_branch_all_land() {
    let Some((_fs, e)) = server() else { return };
    let mut router = Router::new();
    router.set(Scheme::S3, e);
    let engine: Arc<dyn Engine> = Arc::new(router);
    let uri = u("lake");
    let root = Root::create(engine.clone(), uri.clone()).unwrap();
    create(&root, key(Which::Asc, &["x"]), 10);
    let (writers, loads) = (4, 8);
    let committed: Vec<String> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..writers)
            .map(|w| {
                let (engine, uri) = (engine.clone(), uri.clone());
                s.spawn(move || {
                    // Each writer has its own Root, as separate processes do.
                    let root = Root::open(engine, uri).unwrap();
                    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
                    let branch = table.open_branch_by_name("main").unwrap();
                    let mut committed = Vec::new();
                    for k in 0..loads {
                        let rctx = Context::new(Sctx::new());
                        let v = format!("{{x:{k},w:{w}}}");
                        match branch.load(&rctx, &mut puller(&rctx, &[&v]), "", "", "") {
                            Ok(_) => committed.push(v),
                            Err(e) => assert!(e.to_string().ends_with("commit failed"), "{e}"),
                        }
                    }
                    committed
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    assert!(committed.len() >= loads, "too few commits: {committed:?}");
    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
    assert_eq!(objects(&table).len(), committed.len());
    let tip = table.lookup_branch_by_name("main").unwrap().commit;
    assert_eq!(table.commits().path(tip).unwrap().len(), committed.len());
    let mut got = values(&table, "main");
    got.sort();
    let mut want = committed.clone();
    want.sort();
    assert_eq!(got, want);
    // The branch journal has an entry for the branch's creation and one
    // per commit, and no more: an overwritten entry would leave a commit
    // in the journal's count but not in the branch's history.
    let q = journal::Queue::open(
        engine.clone(),
        uri.join(&format!("{}", table.id())).join("branches"),
    )
    .unwrap();
    assert_eq!(q.read_head().unwrap() as usize, committed.len() + 1);
}

/// A journal on S3 whose entry writes land but report
/// [`ErrorKind::Exists`], as object_store's retry of a conditional put
/// whose response was lost does.
#[test]
fn lost_journal_responses() {
    let Some((_fs, e)) = server() else { return };
    journal::tests::check_lost_responses(e, u("lost"));
}

/// A journal on S3 whose writer stopped between an entry and `HEAD`.
#[test]
fn stale_journal_head() {
    let Some((_fs, e)) = server() else { return };
    journal::tests::check_stale_head(e, u("stale"));
}

/// A TCP proxy to `upstream` that cuts each connection once it has
/// relayed `limit` bytes of responses, as a server resetting long
/// downloads does.  Its threads last as long as the test's process.
fn cutting_proxy(upstream: u16, limit: usize) -> u16 {
    proxy(upstream, move |_| limit)
}

/// A TCP proxy to `upstream` that passes the first `limit(n)` bytes of the
/// response on connection `n` (counted from 0), then closes it.  It closes
/// a connection only once the server has answered, so the request it cut
/// was handled, even at a limit of 0.
fn proxy(upstream: u16, limit: impl Fn(usize) -> usize + Send + 'static) -> u16 {
    use std::net::{Shutdown, TcpListener, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for (i, client) in listener.incoming().enumerate() {
            let Ok(mut client) = client else { return };
            let limit = limit(i);
            std::thread::spawn(move || {
                let Ok(mut server) = TcpStream::connect(("127.0.0.1", upstream)) else {
                    return;
                };
                let (mut c, mut s) = (client.try_clone().unwrap(), server.try_clone().unwrap());
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut c, &mut s);
                    let _ = s.shutdown(Shutdown::Write);
                });
                let (mut sent, mut buf) = (0, vec![0; 16 << 10]);
                loop {
                    let n = match server.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n.min(limit - sent),
                    };
                    if client.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    sent += n;
                    if sent >= limit {
                        break;
                    }
                }
                let _ = client.shutdown(Shutdown::Both);
                let _ = server.shutdown(Shutdown::Both);
            });
        }
    });
    port
}

/// A conditional put whose response is lost (the server wrote the object,
/// and the connection closed before the response reached the client) is
/// retried by object_store (a lost connection before the response's head
/// is a failed request; see storage/s3_http.rs), and the retry finds the
/// object the first try wrote: the engine reports "exists", as its
/// contract says, and [`crate::storage::put_once`] reads the object back
/// and takes it as its own write.
///
/// (This test failed now and then when its proxy closed the connection as
/// soon as it opened: whether the first try reached the server was up to
/// the threads, and the test expected the put to succeed.  The proxy now
/// waits for the server's answer before it cuts.)
#[test]
fn lost_response_retried() {
    let Some((fs, _)) = server() else { return };
    let lossy = || {
        let port = proxy(fs.port(), |i| if i == 0 { 0 } else { usize::MAX });
        S3Engine::with_config(S3Config {
            endpoint: Some(format!("http://127.0.0.1:{port}")),
            access_key: Some((rustfs::ACCESS_KEY.into(), fs.secret_key().into())),
            region: Some(rustfs::REGION.into()),
            retry: None,
        })
    };
    let e = lossy().put_if_not_exists(&u("once"), b"data").unwrap_err();
    assert!(e.is_exists(), "{e}");
    let e = lossy();
    crate::storage::put_once(&e, &u("twice"), b"data").unwrap();
    assert_eq!(get(&e, &u("once")).unwrap(), b"data");
    assert_eq!(get(&e, &u("twice")).unwrap(), b"data");
}

/// An object stored with `Content-Encoding: gzip` reads as its stored
/// bytes, as Go's: the client doesn't ask for or decode compression.
#[test]
fn gzip_encoded_objects_read_as_stored() {
    let Some((fs, e)) = server() else { return };
    // gzip of "{x:1}\n".
    let gz: &[u8] = &[
        0x1f, 0x8b, 0x8, 0x0, 0x0, 0x0, 0x0, 0x0, 0x2, 0x3, 0xab, 0xae, 0xb0, 0x32, 0xac, 0xe5,
        0x2, 0x0, 0x68, 0x8e, 0xfe, 0xd9, 0x6, 0x0, 0x0, 0x0,
    ];
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("gz");
    std::fs::write(&f, gz).unwrap();
    fs.curl(
        &["-T", f.to_str().unwrap(), "-H", "Content-Encoding: gzip"],
        &format!("{BUCKET}/gz"),
    )
    .unwrap();
    assert_eq!(get(&*e, &u("gz")).unwrap(), gz);
    let mut all = Vec::new();
    e.get(&u("gz")).unwrap().read_to_end(&mut all).unwrap();
    assert_eq!(all, gz);
    assert_eq!(e.size(&u("gz")).unwrap(), gz.len() as u64);
}

/// A read whose connection breaks resumes from where it got to (Go's
/// reader does after a connection reset), here with object_store's own
/// retries off; and fails if the object was replaced meanwhile.
#[test]
fn reads_resume_after_broken_connections() {
    let Some((fs, e)) = server() else { return };
    let data = pattern(3 << 20);
    put(&*e, &u("big"), &data).unwrap();
    let port = cutting_proxy(fs.port(), 1 << 20);
    let cut = S3Engine::with_config(S3Config {
        endpoint: Some(format!("http://127.0.0.1:{port}")),
        access_key: Some((rustfs::ACCESS_KEY.into(), fs.secret_key().into())),
        region: Some(rustfs::REGION.into()),
        retry: Some(object_store::RetryConfig {
            max_retries: 0,
            ..Default::default()
        }),
    });
    assert_eq!(get(&cut, &u("big")).unwrap(), data);
    // Replaced after the read began: the resumed read fails.
    let mut r = cut.get(&u("big")).unwrap();
    let mut first = vec![0; 100_000];
    r.read_exact(&mut first).unwrap();
    assert_eq!(first, data[..100_000]);
    put(&*e, &u("big"), &pattern((3 << 20) + 1)).unwrap();
    let mut rest = Vec::new();
    let err = r.read_to_end(&mut rest).unwrap_err();
    assert_eq!(err.to_string(), "big: object changed while it was read");
    assert!(rest.len() < data.len(), "{}", rest.len());
}

/// A journal on S3 whose `HEAD` went back below its tail.
#[test]
fn journal_head_behind_tail() {
    let Some((_fs, e)) = server() else { return };
    journal::tests::check_head_behind_tail(e, u("behind"));
}

/// A conditional put S3 refuses (bad credentials) failed for sure; one
/// whose connection fails (after object_store's retries) may have landed:
/// [`ErrorKind::Uncertain`].
#[test]
fn put_if_not_exists_errors() {
    let Some((fs, _e)) = server() else { return };
    let engine = |endpoint: String, secret: &str| {
        S3Engine::with_config(S3Config {
            endpoint: Some(endpoint),
            access_key: Some((rustfs::ACCESS_KEY.into(), secret.into())),
            region: Some(rustfs::REGION.into()),
            retry: Some(object_store::RetryConfig {
                max_retries: 0,
                ..Default::default()
            }),
        })
    };
    let refused = engine(fs.endpoint(), "wrong")
        .put_if_not_exists(&u("x"), b"x")
        .unwrap_err();
    assert_ne!(refused.kind(), ErrorKind::Uncertain, "{refused}");
    assert_ne!(refused.kind(), ErrorKind::Exists, "{refused}");
    let port = cutting_proxy(fs.port(), 0);
    let cut = engine(format!("http://127.0.0.1:{port}"), fs.secret_key())
        .put_if_not_exists(&u("x"), b"x")
        .unwrap_err();
    assert_eq!(cut.kind(), ErrorKind::Uncertain, "{cut}");
}

/// A conditional replace lands only on the version read (`If-Match` on
/// the ETag): a late or stale one fails with `Changed`, as does one of a
/// deleted object.
#[test]
fn replace_if_on_etag() {
    let Some((_fs, e)) = server() else { return };
    let tail = u("j/TAIL");
    crate::storage::put(&*e, &tail, b"1 0").unwrap();
    let (b, v1) = e.get_versioned(&tail).unwrap();
    assert_eq!(b, b"1 0");
    e.replace_if(&tail, b"6 5", &v1).unwrap();
    let (b, v2) = e.get_versioned(&tail).unwrap();
    assert_eq!(b, b"6 5");
    e.replace_if(&tail, b"9 8", &v2).unwrap();
    // The first move's request, landing late.
    let late = e.replace_if(&tail, b"6 5", &v1).unwrap_err();
    assert_eq!(late.kind(), ErrorKind::Changed, "{late}");
    assert_eq!(crate::storage::get(&*e, &tail).unwrap(), b"9 8");
    let (_, v3) = e.get_versioned(&tail).unwrap();
    e.delete(&tail).unwrap();
    let gone = e.replace_if(&tail, b"10 9", &v3).unwrap_err();
    assert_eq!(gone.kind(), ErrorKind::Changed, "{gone}");
}

/// An engine whose requests go through a [`rustfs::counting_proxy`] to
/// `fs`.
fn counted(fs: &Rustfs) -> (S3Engine, Arc<rustfs::Counts>) {
    let (port, counts) = rustfs::counting_proxy(fs.port());
    let e = S3Engine::with_config(S3Config {
        endpoint: Some(format!("http://127.0.0.1:{port}")),
        access_key: Some((rustfs::ACCESS_KEY.into(), fs.secret_key().into())),
        region: Some(rustfs::REGION.into()),
        retry: None,
    });
    (e, counts)
}

/// `n` bytes of responses, with headroom for their heads.
fn slack(n: usize) -> usize {
    n + (64 << 10)
}

/// A whole object read in order streams in a few large ranged GETs, read
/// ahead; a reader that reads frame headers ahead of the frame bodies it
/// then goes back for (BSUP's seekable reader) asks for each byte once;
/// and a read of the end of an object (a footer) fetches little.
#[test]
fn sequential_reads_make_few_requests() {
    let Some((fs, e)) = server() else { return };
    let size = 40 << 20;
    let data = pattern(size);
    put(&*e, &u("big"), &data).unwrap();
    let (counted, counts) = counted(&fs);

    // Read in order, a little at a time.
    let mut r = counted.get(&u("big")).unwrap();
    let (mut got, mut buf) = (Vec::with_capacity(size), vec![0; 8 << 10]);
    loop {
        match r.read(&mut buf).unwrap() {
            0 => break,
            n => got.extend_from_slice(&buf[..n]),
        }
    }
    assert!(got == data);
    let (gets, bytes) = counts.take();
    assert!(gets <= 12, "{gets} GETs for a sequential read");
    assert!(bytes <= slack(size), "{bytes} bytes for a sequential read");

    // Frames of 1 MiB: each body is read after the next frame's header.
    let mut s = SeekableReader::new(counted.get(&u("big")).unwrap()).unwrap();
    let frame = 1 << 20;
    let (mut head, mut body) = ([0u8; 16], vec![0; frame]);
    s.read_exact(&mut head).unwrap();
    for off in (0..size).step_by(frame) {
        if off + frame < size {
            s.seek(SeekFrom::Start((off + frame) as u64)).unwrap();
            s.read_exact(&mut head).unwrap();
            assert_eq!(head[..], data[off + frame..off + frame + 16]);
        }
        s.seek(SeekFrom::Start(off as u64)).unwrap();
        s.read_exact(&mut body).unwrap();
        assert!(body == data[off..off + frame]);
    }
    let (gets, bytes) = counts.take();
    assert!(gets <= 16, "{gets} GETs for reading frames");
    assert!(bytes <= slack(size), "{bytes} bytes for reading frames");

    // A footer: the end's last bytes, then a little more before them.
    let r = counted.get(&u("big")).unwrap();
    let mut b = [0u8; 8];
    assert_eq!(r.read_at(&mut b, (size - 8) as u64).unwrap(), 8);
    assert_eq!(b[..], data[size - 8..]);
    let mut b = vec![0u8; 4000];
    assert_eq!(r.read_at(&mut b, (size - 4008) as u64).unwrap(), 4000);
    assert!(b == data[size - 4008..size - 8]);
    let (gets, bytes) = counts.take();
    assert_eq!(gets, 1, "GETs for a footer");
    assert!(bytes <= slack(256 << 10), "{bytes} bytes for a footer");
}

/// An object larger than a reader's cache (64 MiB), read by several
/// cursors at once, each in order (BSUP's decoding threads, Parquet's
/// columns), or sparsely (a stride of small reads): every read finishes,
/// each byte is fetched about once, and sparse reads fetch only the
/// blocks they read, a GET each.  (Blocks a reader waits for aren't
/// dropped for room before it takes them, and read-ahead no reader came
/// for ages out.)
#[test]
fn large_objects_read_by_many_cursors_and_sparsely() {
    use superdb::bsup::ReadAt;
    let Some((fs, e)) = server() else { return };
    let size = 96 << 20;
    let data = pattern(size);
    put(&*e, &u("big"), &data).unwrap();
    let (counted, counts) = counted(&fs);

    // Round-robin cursors, each reading its part 64 KiB at a time.
    for cursors in [8, 16] {
        let r = counted.get(&u("big")).unwrap();
        let part = size / cursors;
        let mut buf = vec![0; 64 << 10];
        for off in (0..part).step_by(buf.len()) {
            for c in 0..cursors {
                let at = c * part + off;
                assert_eq!(r.read_at(&mut buf, at as u64).unwrap(), buf.len());
                assert!(buf == data[at..at + buf.len()], "{cursors} cursors at {at}");
            }
        }
        let (gets, bytes) = counts.take();
        // Each cursor's window grows from 128 KiB.
        assert!(gets <= 12 * cursors, "{gets} GETs for {cursors} cursors");
        assert!(
            bytes <= slack(size + (2 << 20)),
            "{bytes} bytes for {cursors} cursors"
        );
    }

    // Threads, each reading its part in order, at once.
    let r = counted.get(&u("big")).unwrap().shared().unwrap();
    let part = size / 12;
    std::thread::scope(|s| {
        for c in 0..12 {
            let (r, data) = (&r, &data);
            s.spawn(move || {
                let mut buf = vec![0; 100_000];
                let mut at = c * part;
                while at < (c + 1) * part {
                    let n = buf.len().min((c + 1) * part - at);
                    r.read_exact_at(&mut buf[..n], at as u64).unwrap();
                    assert!(buf[..n] == data[at..at + n], "thread {c} at {at}");
                    at += n;
                }
            });
        }
    });
    let (gets, bytes) = counts.take();
    assert!(gets <= 12 * 12, "{gets} GETs for 12 threads");
    assert!(
        bytes <= slack(size + (2 << 20)),
        "{bytes} bytes for 12 threads"
    );

    // Small reads a stride apart: their blocks, and a GET, each.
    for stride in [1 << 20, 3 << 19] {
        let r = counted.get(&u("big")).unwrap().shared().unwrap();
        let mut buf = vec![0; 4096];
        let mut reads = 0;
        for at in (0..size - buf.len()).step_by(stride) {
            r.read_exact_at(&mut buf, at as u64).unwrap();
            assert!(buf == data[at..at + buf.len()], "stride {stride} at {at}");
            reads += 1;
        }
        let (gets, bytes) = counts.take();
        assert_eq!(gets, reads, "GETs for a stride of {stride}");
        assert!(
            bytes <= reads * ((16 << 10) + 2048),
            "{bytes} bytes for a stride of {stride}"
        );
    }
}

/// A read that doesn't follow on from one before it (a column chunk of
/// Parquet, a frame a zone map picked) fetches only its own blocks, even
/// near blocks already cached: no gap between them is filled.
#[test]
fn reads_that_skip_fetch_only_their_blocks() {
    use superdb::bsup::ReadAt;
    let Some((fs, e)) = server() else { return };
    let size = 32 << 20;
    let data = pattern(size);
    put(&*e, &u("big"), &data).unwrap();
    let (counted, counts) = counted(&fs);
    let r = counted.get(&u("big")).unwrap().shared().unwrap();
    // Chunks of 300 KiB, 1 MiB apart: each one GET of its blocks.
    let mut buf = vec![0; 300 << 10];
    let (mut reads, mut blocks) = (0, 0);
    // (Not at 0: a read of an object's start is taken to be sequential.)
    for at in (1 << 20..size - buf.len()).step_by(1 << 20) {
        r.read_exact_at(&mut buf, at as u64).unwrap();
        assert!(buf == data[at..at + buf.len()]);
        reads += 1;
        blocks += (at + buf.len() - 1) / (8 << 10) - at / (8 << 10) + 1;
    }
    let (gets, bytes) = counts.take();
    assert_eq!(gets, reads, "GETs for chunks");
    assert!(
        bytes <= blocks * (8 << 10) + reads * 2048,
        "{bytes} bytes for chunks"
    );
}

/// A fetch whose task panics fails the reads waiting for it, instead of
/// leaving them waiting.
#[test]
fn reads_see_a_panicked_fetch_as_an_error() {
    let Some((_fs, e)) = server() else { return };
    let key = format!("x-{}", crate::storage::PANIC_IN_FETCH);
    put(&*e, &u(&key), &pattern(100_000)).unwrap();
    let mut r = e.get(&u(&key)).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut b = Vec::new();
        tx.send(r.read_to_end(&mut b).map_err(|e| e.to_string()))
            .unwrap();
    });
    // A hang is the failure; a minute is far more than the read needs.
    let got = rx.recv_timeout(std::time::Duration::from_secs(60));
    let err = got.expect("the read finished").unwrap_err();
    assert!(err.contains("read task failed"), "{err}");
}

#[test]
fn table_name_races_on_s3() {
    let Some((_fs, e)) = server() else { return };
    let mut router = Router::new();
    router.set(Scheme::S3, e);
    crate::root::tests::race_table_names(Arc::new(router), u("lake"), 4);
}

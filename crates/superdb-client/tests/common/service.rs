//! The Rust client against a service: every `Database` call, events,
//! auth method, and the `db` format, driven through a `super db serve`
//! on a free port, with its lake and `HOME` in a temporary directory.
//! The Go CLI, attached to the same service, checks what the client did.
//!
//! The server is Go's (`go_service.rs` here) or Rust's (`super`'s
//! `tests/serve_clients.rs`), so the two must behave alike.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use superdb::Value;
use superdb_client::dbio;
use superdb_client::{Connection, Event};
use superdb_compiler::optimizer::sortkey::SortKey;
use superdb_compiler::srcfiles;
use superdb_dag::{Uuid, Which};
use superdb_db::database::{CommitMessage, Database};
use superdb_runtime::context::Context;
use superdb_runtime::vio::{Puller, VecPuller};
use superdb_sio::Writer as _;
use superdb_vector::{Any, unlabel};

/// The Go `super` to compare with, if `$SUPER` names one.
pub fn go_super() -> Option<PathBuf> {
    match std::env::var_os("SUPER") {
        Some(s) => Some(PathBuf::from(s)),
        None => {
            eprintln!("SUPER isn't set: not testing against Go's service");
            None
        }
    }
}

/// A Go service on a temporary lake, killed when dropped.
struct Service {
    go: PathBuf,
    child: Child,
    url: String,
    home: PathBuf,
    _tmp: tempfile::TempDir,
}

impl Service {
    /// Starts `serve db serve` (Go's `super` or Rust's) on a temporary
    /// lake, for Go's `super` at `go` to check.
    fn start(go: &Path, serve: &Path) -> Service {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let lake = tmp.path().join("lake");
        let portfile = tmp.path().join("port");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&lake).unwrap();
        let child = Command::new(serve)
            .args(["db", "serve", "-l=localhost:0", "-log.level=warn"])
            .arg(format!("-portfile={}", portfile.display()))
            .arg(&lake)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env_remove("SUPER_DB")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut svc = Service {
            go: go.to_path_buf(),
            child,
            url: String::new(),
            home,
            _tmp: tmp,
        };
        let start = Instant::now();
        loop {
            if let Ok(port) = std::fs::read_to_string(&portfile) {
                let port = port.trim();
                if !port.is_empty() {
                    svc.url = format!("http://localhost:{port}");
                    break;
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "super db serve didn't start"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        svc
    }

    /// Runs Go's `super db -attach <url>` with `args`, returning whether it
    /// succeeded, its standard output and its standard error.
    fn cli(&self, args: &[&str]) -> (bool, String, String) {
        let out = Command::new(&self.go)
            .args(["db", "-attach", &self.url])
            .args(args)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env_remove("SUPER_DB")
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }

    /// The standard output of a Go CLI command that must succeed.
    fn ok(&self, args: &[&str]) -> String {
        let (ok, stdout, stderr) = self.cli(args);
        assert!(ok, "super db {args:?}: {stderr}");
        stdout
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn ctx() -> Arc<Context> {
    Context::new(superdb::Context::new())
}

/// A puller of the values in the SUP text `sup`.
fn values(ctx: &Arc<Context>, sup: &str) -> VecPuller {
    let vals: Vec<Value> = superdb::sup::Reader::new(&ctx.sctx, sup.as_bytes())
        .map(|v| v.unwrap())
        .collect();
    VecPuller::new(
        superdb_vector::from_values(&ctx.sctx, &vals)
            .into_iter()
            .collect(),
    )
}

fn message(body: &str) -> CommitMessage {
    CommitMessage {
        author: "tester".into(),
        body: body.into(),
        meta: String::new(),
    }
}

/// What a query returned: each batch's label and values, and each
/// channel end, in order.
#[derive(Debug, Default)]
struct Results {
    batches: Vec<(String, Vec<Value>)>,
    ends: Vec<String>,
}

impl Results {
    fn sup(&self) -> Vec<String> {
        self.batches
            .iter()
            .flat_map(|(_, vals)| vals.iter().map(superdb::sup::format_value))
            .collect()
    }
}

fn pull_all(p: &mut dyn Puller) -> Results {
    let mut r = Results::default();
    while let Some(vec) = p.pull(false).unwrap() {
        let (inner, label) = unlabel(&vec);
        match inner {
            Some(v) => r
                .batches
                .push((label.to_string(), superdb_vector::to_values(v).unwrap())),
            None => r.ends.push(label.to_string()),
        }
    }
    r
}

fn query(conn: &Connection, ctx: &Arc<Context>, q: &str) -> Results {
    let mut res = conn.query(ctx, &srcfiles::plain(q)).unwrap();
    pull_all(&mut res)
}

fn query_sup(conn: &Connection, q: &str) -> Vec<String> {
    query(conn, &ctx(), q).sup()
}

/// Formats the results of `q` in the `db` format.
fn db_format(conn: &Connection, q: &str, head: &str) -> String {
    let ctx = ctx();
    let mut res = conn.query(&ctx, &srcfiles::plain(q)).unwrap();
    let mut w = dbio::Writer::new(
        Vec::new(),
        dbio::WriterOpts {
            head: head.into(),
            color: false,
        },
    );
    while let Some(vec) = res.pull(false).unwrap() {
        if let (Some(v), _) = unlabel(&vec) {
            for val in superdb_vector::to_values(v).unwrap() {
                w.write(&val).unwrap();
            }
        }
    }
    w.close().unwrap();
    String::from_utf8(w.into_inner()).unwrap()
}

/// Every `Database` call through the Rust client against the service
/// `serve` runs, checked with Go's CLI.
pub fn database_calls(go: &Path, serve: &Path) {
    let svc = Service::start(go, serve);
    let conn = Connection::new(&format!("{}/", svc.url));
    assert_eq!(conn.host_url(), svc.url);
    let ctx = ctx();

    // Status, version and auth.
    conn.ping().unwrap();
    let version = conn.version().unwrap();
    // The version of the server's `super`.
    let serve_version = Command::new(serve).arg("-version").output().unwrap();
    let serve_version = String::from_utf8(serve_version.stdout).unwrap();
    assert!(
        serve_version.contains(&version),
        "{version} vs {serve_version}"
    );
    let method = conn.auth_method().unwrap();
    assert_eq!(method.kind, "");
    assert_eq!(method.auth0, None);
    // Without auth, the service's anonymous identity.
    let ident = conn.auth_identity().unwrap();
    assert_eq!(ident.user_id, "user_000000000000000000000000001");
    assert_eq!(ident.tenant_id, "tenant_000000000000000000000000001");

    // Tables.
    let t1 = conn
        .create_table(
            &ctx,
            "t1",
            &vec![SortKey::new(Which::Desc, vec!["a".into()])],
            1_000_000,
            20_000,
            None,
            false,
        )
        .unwrap();
    let err = conn
        .create_table(&ctx, "t1", &vec![], 1, 1, None, false)
        .unwrap_err();
    assert!(err.is_exists(), "{err}");
    assert_eq!(err.to_string(), "table exists");
    let sctx = superdb::Context::new();
    let typ = superdb::sup::parse_type(&sctx, "{x:int64,y:string|null}").unwrap();
    let sql = conn
        .create_table(&ctx, "sql", &vec![], 1_000, 100, Some(&typ), true)
        .unwrap();
    // A table of a type, not SQL.
    let typed = superdb::sup::parse_type(&sctx, "{x:int64}").unwrap();
    conn.create_table(&ctx, "typed", &vec![], 1_000, 100, Some(&typed), false)
        .unwrap();
    let quoted = conn
        .create_table(&ctx, "a'b\\c", &vec![], 1_000, 100, None, false)
        .unwrap();
    // A type with named types in it, which the service needs declared.
    let v = superdb::sup::Reader::new(&sctx, "type foo={x:int64}\n{a:{x:1}::foo}".as_bytes())
        .next()
        .unwrap()
        .unwrap();
    let named = v.typ(&sctx);
    conn.create_table(&ctx, "named", &vec![], 1_000, 100, Some(&named), false)
        .unwrap();
    let ls = svc.ok(&["ls"]);
    assert!(
        ls.contains(&format!(
            "t1 {t1} key a order desc objectcap 1000000 framecap 20000\n"
        )),
        "{ls}"
    );
    assert!(
        ls.contains(&format!(
            "sql {sql} unsorted objectcap 1000 framecap 100 columns (x int64 not null, y string)\n"
        )),
        "{ls}"
    );
    assert!(ls.contains(" type {x:int64}\n"), "{ls}");
    assert!(ls.contains(" type {a:foo}\n"), "{ls}");
    // The db format of the tables matches Go's.
    assert_eq!(db_format(&conn, "from :tables | sort name", ""), {
        let mut lines: Vec<&str> = ls.lines().collect();
        lines.sort();
        lines.iter().map(|l| format!("{l}\n")).collect::<String>()
    });

    // Table IDs by name and ID.
    assert_eq!(conn.table_id(&ctx, "t1").unwrap(), t1);
    assert_eq!(conn.table_id(&ctx, &t1.to_string()).unwrap(), t1);
    assert_eq!(conn.table_id(&ctx, &format!("0x{}", hex(&t1))).unwrap(), t1);
    // Go's lookup puts the name in quotes without escaping it, so it
    // can't find this one.
    assert_eq!(conn.table_id(&ctx, "a'b\\c").unwrap(), quoted);
    let err = conn.table_id(&ctx, "nope").unwrap_err();
    assert_eq!(err.to_string(), "\"nope\": table not found");
    assert!(err.is_not_exist());
    let (ok, _, stderr) = svc.cli(&["drop", "-f", "nope"]);
    assert!(!ok);
    assert_eq!(stderr.trim_end(), err.to_string());

    // Load, with a commit message Go's CLI shows.
    let msg = "héllo <wörld> & \"friends\"\n\nsecond paragraph";
    let c1 = conn
        .load(
            &ctx,
            t1,
            "main",
            &mut values(&ctx, "{a:1} {a:2} {a:3}"),
            &message(msg),
        )
        .unwrap();
    let log = svc.ok(&["log", "-use", "t1"]);
    assert!(
        log.contains(&format!("commit {c1} (HEAD -> main)\n")),
        "{log}"
    );
    assert!(log.contains("Author: tester\n"), "{log}");
    assert!(
        log.contains("    héllo <wörld> & \"friends\"\n\n    second paragraph\n"),
        "{log}"
    );
    // The db format of the log matches Go's.
    assert_eq!(db_format(&conn, "from 't1'@'main':log", "main"), log);
    assert_eq!(conn.commit_object(&ctx, t1, "main").unwrap(), c1);
    let err = conn.commit_object(&ctx, t1, "nob").unwrap_err();
    assert_eq!(err.to_string(), "branch not found");
    assert!(err.is_not_exist());

    // Query results, with the service's progress.
    let mut res = conn
        .query(&ctx, &srcfiles::plain("from t1 | sort a"))
        .unwrap();
    let r = pull_all(&mut res);
    assert_eq!(r.sup(), ["{a:1}", "{a:2}", "{a:3}"]);
    assert!(r.batches.iter().all(|(l, _)| l == "main"));
    assert_eq!(r.ends, ["main"]);
    let p = res.progress();
    // The Rust runtime doesn't meter its scans yet, so its service
    // reports no progress (see superdb_db::exec::RunningQuery::progress).
    if serve == go {
        assert_eq!(p.values_scanned, 3, "{p:?}");
        assert_eq!(p.frames_scanned, 1, "{p:?}");
        assert!(p.bytes_scanned > 0);
    }
    res.close().unwrap();

    // Channels: each output is labeled and ended.
    let r = query(
        &conn,
        &ctx,
        "from t1 | fork ( sort a | output x ) ( count() | output y )",
    );
    let mut labels: Vec<_> = r
        .batches
        .iter()
        .map(|(l, v)| {
            (
                l.clone(),
                v.iter().map(superdb::sup::format_value).collect::<Vec<_>>(),
            )
        })
        .collect();
    labels.sort();
    assert_eq!(
        labels,
        [
            (
                "x".to_string(),
                vec!["{a:1}".into(), "{a:2}".into(), "{a:3}".into()]
            ),
            ("y".to_string(), vec!["3".to_string()])
        ]
    );
    let mut ends = r.ends.clone();
    ends.sort();
    assert_eq!(ends, ["x", "y"]);

    // Query args.
    let mut res = conn
        .query_with_args(
            &ctx,
            &srcfiles::plain("values args"),
            Some(&["x".into(), "y z".into()]),
        )
        .unwrap();
    assert_eq!(pull_all(&mut res).sup(), [r#"["x","y z"]"#]);
    let mut res = conn
        .query_with_args(&ctx, &srcfiles::plain("values args"), Some(&[]))
        .unwrap();
    assert_eq!(pull_all(&mut res).sup(), ["[]"]);

    // A query that doesn't compile fails as in Go's CLI, with the errors
    // placed in the source.
    for q in ["from t1 | x := ", "from nope | values a/0"] {
        let err = conn.query(&ctx, &srcfiles::plain(q)).err().unwrap();
        let (ok, _, stderr) = svc.cli(&["-c", q]);
        assert!(!ok);
        assert_eq!(err.to_string(), stderr.trim_end_matches('\n'), "{q}");
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("q.spq");
    std::fs::write(&file, "from t1\n| x := ").unwrap();
    let inputs = vec![srcfiles::Input::File {
        name: file.to_str().unwrap().into(),
    }];
    let err = conn.query(&ctx, &inputs).err().unwrap();
    let (_, _, stderr) = svc.cli(&["-I", file.to_str().unwrap()]);
    assert_eq!(err.to_string(), stderr.trim_end_matches('\n'));

    // Closing a query early, and dropping one.
    let mut res = conn.query(&ctx, &srcfiles::plain("from t1")).unwrap();
    assert!(res.pull(true).unwrap().is_none());
    res.close().unwrap();
    drop(conn.query(&ctx, &srcfiles::plain("from t1")).unwrap());

    // Branches: create, load, merge, delete.
    conn.create_branch(&ctx, t1, "dev", c1).unwrap();
    let err = conn.create_branch(&ctx, t1, "dev", c1).unwrap_err();
    assert!(err.is_exists(), "{err}");
    assert_eq!(err.to_string(), "branch exists");
    // The service lists branches in a varying order (port/DIVERGENCES.md).
    assert_eq!(
        sorted_lines(&svc.ok(&["ls", "t1"])),
        sorted_lines(&format!("t1@main commit {c1}\nt1@dev commit {c1}\n"))
    );
    assert_eq!(
        sorted_lines(&db_format(&conn, "from 't1':branches", "dev")),
        sorted_lines(&format!("t1@main commit {c1}\nt1@dev commit {c1} (HEAD)\n"))
    );
    let c2 = conn
        .load(&ctx, t1, "dev", &mut values(&ctx, "{a:4}"), &message("dev"))
        .unwrap();
    assert_eq!(conn.commit_object(&ctx, t1, "dev").unwrap(), c2);
    let merge = conn
        .merge_branch(&ctx, t1, "dev", "main", &message("merge"))
        .unwrap();
    assert_eq!(conn.commit_object(&ctx, t1, "main").unwrap(), merge);
    assert_eq!(query_sup(&conn, "from t1 | count()"), ["4"]);
    // Go's client can't delete a branch ("TBD remote.RemoveBranch").
    conn.remove_branch(&ctx, t1, "dev").unwrap();
    assert_eq!(svc.ok(&["ls", "t1"]), format!("t1@main commit {merge}\n"));
    let err = conn.remove_branch(&ctx, t1, "dev").unwrap_err();
    assert!(err.is_not_exist(), "{err}");

    // Revert the merge.
    conn.revert(&ctx, t1, "main", merge, &message("revert"))
        .unwrap();
    assert_eq!(query_sup(&conn, "from t1 | count()"), ["3"]);

    // The db format of the objects matches Go's.
    let objects = db_format(&conn, "from t1@main:objects", "");
    assert_eq!(objects, svc.ok(&["-f", "db", "-c", "from t1@main:objects"]));
    assert!(
        objects.contains(" bytes 3 records\n   min 1 max 3\n"),
        "{objects}"
    );

    // Compact two objects into one, then delete it.
    let t2 = conn
        .create_table(&ctx, "t2", &vec![], 1_000_000, 20_000, None, false)
        .unwrap();
    conn.load(&ctx, t2, "main", &mut values(&ctx, "{a:1}"), &message(""))
        .unwrap();
    conn.load(
        &ctx,
        t2,
        "main",
        &mut values(&ctx, "{a:2} {a:3}"),
        &message(""),
    )
    .unwrap();
    let ids = object_ids(&conn, "t2");
    assert_eq!(ids.len(), 2);
    conn.compact(&ctx, t2, "main", &ids, &message("compact"))
        .unwrap();
    let ids = object_ids(&conn, "t2");
    assert_eq!(ids.len(), 1);
    assert_eq!(query_sup(&conn, "from t2 | count()"), ["3"]);
    conn.delete_where(&ctx, t2, "main", "a==2", &message("dw"))
        .unwrap();
    assert_eq!(query_sup(&conn, "from t2 | sort a"), ["{a:1}", "{a:3}"]);
    let ids = object_ids(&conn, "t2");
    conn.delete(&ctx, t2, "main", &ids, &message("delete"))
        .unwrap();
    assert!(query_sup(&conn, "from t2").is_empty());
    let err = conn
        .delete(&ctx, t2, "main", &[Uuid([7; 16])], &message(""))
        .unwrap_err();
    assert!(err.to_string().starts_with("status code "), "{err}");

    // Rename.
    conn.rename_table(&ctx, t2, "t2b").unwrap();
    assert_eq!(conn.table_id(&ctx, "t2b").unwrap(), t2);
    assert_eq!(
        conn.rename_table(&ctx, t2, "").unwrap_err().to_string(),
        "no table name provided"
    );

    // Vacate and vacuum, dry runs first.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64;
    let vacated = conn.vacate(&ctx, "t1", now, true).unwrap();
    assert!(!vacated.is_empty());
    let vacuumed = conn.vacuum(&ctx, "t1", "main", true).unwrap();
    let go_vacuum = svc.ok(&["vacuum", "-dryrun", "-use", "t1"]);
    assert!(
        go_vacuum.contains(&format!("would vacuum {} object", vacuumed.len())),
        "{go_vacuum}"
    );
    assert_eq!(conn.vacuum(&ctx, "t1", "main", false).unwrap(), vacuumed);
    assert_eq!(query_sup(&conn, "from t1 | count()"), ["3"]);

    // Load errors.
    let err = conn
        .load(&ctx, t1, "nob", &mut values(&ctx, "{a:1}"), &message(""))
        .unwrap_err();
    let (_, _, stderr) = {
        let mut c = Command::new(go);
        c.args(["db", "-attach", &svc.url, "load", "-use", "t1@nob", "-"])
            .env("HOME", &svc.home)
            .env("USERPROFILE", &svc.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn().unwrap();
        use std::io::Write;
        child.stdin.take().unwrap().write_all(b"{a:1}\n").unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.success(),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    assert_eq!(err.to_string(), stderr.trim_end());
    assert!(err.is_not_exist(), "{err}");
    // An input that fails fails the load with its own error.
    struct Failing;
    impl Puller for Failing {
        fn pull(&mut self, _: bool) -> superdb_runtime::error::Result<Option<Any>> {
            Err(superdb_runtime::error::Error::new("bad input"))
        }
    }
    let err = conn
        .load(&ctx, t1, "main", &mut Failing, &message(""))
        .unwrap_err();
    assert_eq!(err.to_string(), "bad input");
    // An empty load is the service's error.
    let err = conn
        .load(&ctx, t1, "main", &mut VecPuller::new(vec![]), &message(""))
        .unwrap_err();
    assert_eq!(err.to_string(), "status code 400: no records in request");
    // A canceled context stops a load and a query.
    let canceled = superdb_runtime::context::Context::new(superdb::Context::new());
    canceled.cancel();
    let err = conn
        .load(
            &canceled,
            t1,
            "main",
            &mut values(&canceled, "{a:9}"),
            &message(""),
        )
        .unwrap_err();
    assert_eq!(err.to_string(), "context canceled");
    let mut res = conn.query(&canceled, &srcfiles::plain("from t1")).unwrap();
    assert_eq!(res.pull(false).err().unwrap().message(), "context canceled");
    assert_eq!(query_sup(&conn, "from t1 | count()"), ["3"]);

    // Drop.
    conn.remove_table(&ctx, t1).unwrap();
    assert!(conn.table_id(&ctx, "t1").is_err());
    let err = conn.remove_table(&ctx, t1).unwrap_err();
    assert_eq!(err.to_string(), "table not found");
    assert!(err.is_not_exist());
}

fn sorted_lines(s: &str) -> Vec<String> {
    let mut lines: Vec<String> = s.lines().map(String::from).collect();
    lines.sort();
    lines
}

fn hex(id: &Uuid) -> String {
    id.0.iter().map(|b| format!("{b:02x}")).collect()
}

fn object_ids(conn: &Connection, table: &str) -> Vec<Uuid> {
    let r = query(
        conn,
        &ctx(),
        &format!("from {table}@main:objects | values id"),
    );
    r.batches
        .iter()
        .flat_map(|(_, v)| v.iter())
        .map(|v| match v {
            Value::Uuid(b) => Uuid(*b),
            v => panic!("not a uuid: {v:?}"),
        })
        .collect()
}

/// The event stream of the service `serve` runs.
pub fn events(go: &Path, serve: &Path) {
    let svc = Service::start(go, serve);
    let conn = Connection::new(&svc.url);
    let ctx = ctx();
    let mut events = conn.subscribe_events().unwrap();
    let id = conn
        .create_table(&ctx, "e t", &vec![], 1_000, 100, None, false)
        .unwrap();
    let head = conn.commit_object(&ctx, id, "main").unwrap();
    conn.create_branch(&ctx, id, "b x", head).unwrap();
    let commit = conn
        .load(&ctx, id, "main", &mut values(&ctx, "{a:1}"), &message(""))
        .unwrap();
    conn.remove_table(&ctx, id).unwrap();
    let mut got = Vec::new();
    for _ in 0..4 {
        got.push(events.recv().unwrap().unwrap());
    }
    use superdb_client::api::{EventBranch, EventBranchCommit, EventTable};
    assert_eq!(
        got,
        vec![
            (
                "table-new".into(),
                Event::Table(EventTable { table_id: id })
            ),
            (
                "branch-update".into(),
                Event::Branch(EventBranch {
                    table_id: id,
                    branch: "b x".into()
                })
            ),
            (
                "branch-commit".into(),
                Event::BranchCommit(EventBranchCommit {
                    commit_id: commit,
                    table_id: id,
                    branch: "main".into(),
                    parent: String::new(),
                })
            ),
            (
                "table-delete".into(),
                Event::Table(EventTable { table_id: id })
            ),
        ]
    );
}

/// A query's first values arrive before it ends: the scanner returns
/// what it has read rather than wait for more.
pub fn query_stream_is_incremental(go: &Path, serve: &Path) {
    let svc = Service::start(go, serve);
    let conn = Connection::new(&svc.url);
    let ctx = ctx();
    let id = conn
        .create_table(&ctx, "s", &vec![], 1_000, 100, None, false)
        .unwrap();
    for i in 0..3 {
        conn.load(
            &ctx,
            id,
            "main",
            &mut values(&ctx, &format!("{{a:{i}}}")),
            &message(""),
        )
        .unwrap();
    }
    let r = query(&conn, &ctx, "from s | sort a");
    assert_eq!(r.sup(), ["{a:0}", "{a:1}", "{a:2}"]);
    // A large result comes back in more than one batch.
    let big = conn
        .create_table(&ctx, "big", &vec![], 1_000_000, 100, None, false)
        .unwrap();
    let vals: String = (0..30000).map(|i| format!("{{b:{i}}}\n")).collect();
    conn.load(&ctx, big, "main", &mut values(&ctx, &vals), &message(""))
        .unwrap();
    let r = query(&conn, &ctx, "from big");
    assert_eq!(r.sup().len(), 30000);
    assert!(r.batches.len() > 1, "{}", r.batches.len());
}

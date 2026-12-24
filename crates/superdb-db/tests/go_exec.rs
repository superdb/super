//! Queries against an attached database, against Go's `super`: scripts of
//! SQL statements (CREATE TABLE, DROP TABLE, INSERT and queries),
//! compaction and delete-where through the query compiler, `Local`'s
//! queries and table stats.
//!
//! Each script runs through Go's `super db -s -c` on one lake and through
//! Rust's [`exec`] on a twin; their outputs must match (but for times and
//! IDs), and then Go reads both lakes and must see the same tables, values,
//! data objects and commit messages.
//!
//! The tests run `$SUPER` (the pinned Go `super`) with `HOME` and the
//! lakes in a temporary directory.  Without `$SUPER` they check nothing.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use superdb_compiler::parser::parse_text;
use superdb_dag::Uuid;
use superdb_db::compiler::{ChildContext, Compiler};
use superdb_db::database::{CommitMessage, Database};
use superdb_db::dbid::{Committish, parse_id};
use superdb_db::exec::{self, Engine, Environment, QueryCompiler};
use superdb_db::storage::{FileSystem, Uri};
use superdb_db::{Root, api};
use superdb_runtime::context::Context;
use superdb_runtime::vio::{Puller, VecPuller};
use superdb_sio::Writer as _;
use superdb_vector::{Any, from_values, to_values, unlabel};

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

/// Go's `super` with `HOME` in a temporary directory, and lakes there.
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
        go
    }

    fn home(&self) -> PathBuf {
        self.tmp.path().join("home")
    }

    /// A lake made by Go.
    fn lake(&self, name: &str) -> Lake<'_> {
        let lake = Lake {
            go: self,
            path: self.tmp.path().join(name),
        };
        let out = self.cmd(&["db", "init", "-q", lake.path.to_str().unwrap()], "");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        lake
    }

    /// A lake made by Rust.
    fn rust_lake(&self, name: &str) -> Lake<'_> {
        let path = self.tmp.path().join(name);
        let engine: Arc<dyn superdb_db::storage::Engine> = Arc::new(FileSystem::new());
        Root::create(engine, Uri::parse(path.to_str().unwrap()).unwrap()).unwrap();
        Lake { go: self, path }
    }

    fn cmd(&self, args: &[&str], stdin: &str) -> Output {
        use std::io::Write;
        let mut child = Command::new(&self.bin)
            .args(args)
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env_remove("SUPER_DB")
            .env("SUPERDB_USER", "tester")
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

    /// Go's `super -s -c script` (no database), as Rust's script output
    /// is: its output lines and its error.
    fn script(&self, script: &str) -> Run {
        run_of(self.cmd(&["-s", "-c", script], ""))
    }
}

/// The output of a script: its "main" output as SUP lines (without type
/// declarations) and its error, if it failed.
#[derive(Debug, PartialEq)]
struct Run {
    lines: Vec<String>,
    err: Option<String>,
}

fn run_of(out: Output) -> Run {
    let lines = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with("type "))
        .map(String::from)
        .collect();
    let err = if out.status.success() {
        None
    } else {
        Some(
            String::from_utf8(out.stderr)
                .unwrap()
                .trim_end()
                .to_string(),
        )
    };
    Run { lines, err }
}

impl Run {
    /// The run with times and IDs (other than the nil UUID) masked.
    fn masked(&self) -> Run {
        Run {
            lines: self.lines.iter().map(|l| mask(l)).collect(),
            err: self.err.clone(),
        }
    }
}

/// A lake in Go's temporary directory.
struct Lake<'a> {
    go: &'a Go,
    path: PathBuf,
}

impl Lake<'_> {
    fn try_db_in(&self, stdin: &str, args: &[&str]) -> Output {
        let mut all = vec!["db", "-attach", self.path.to_str().unwrap()];
        all.extend_from_slice(args);
        self.go.cmd(&all, stdin)
    }

    fn db_in(&self, stdin: &str, args: &[&str]) -> String {
        let out = self.try_db_in(stdin, args);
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

    /// Go's `super db -s -c script` on this lake.
    fn script(&self, script: &str) -> Run {
        run_of(self.try_db_in("", &["-s", "-c", script]))
    }

    /// The values of a query's `-s` output, without type declarations.
    fn lines(&self, query: &str) -> Vec<String> {
        self.db(&["-s", "-c", query])
            .lines()
            .filter(|l| !l.starts_with("type "))
            .map(String::from)
            .collect()
    }

    /// Go loads `data` into `table`.
    fn load(&self, table: &str, data: &str) {
        self.db_in(data, &["load", "-q", "-i", "sup", "-use", table, "-"]);
    }

    /// The lake opened by Rust.
    fn root(&self) -> Arc<Root> {
        let engine: Arc<dyn superdb_db::storage::Engine> = Arc::new(FileSystem::new());
        Arc::new(Root::open(engine, Uri::parse(self.path.to_str().unwrap()).unwrap()).unwrap())
    }

    /// The lake as a Rust `Database`, with the real query compiler.
    fn local(&self) -> api::Local {
        api::Local::from_root(self.root(), &exec::new_compiler_for_db)
    }

    /// What Go sees of the lake: its tables and, for each, its values, data
    /// objects and commit messages (IDs, times and sizes masked).
    fn state(&self) -> Vec<String> {
        let mut out = self
            .lines("from :tables | sort name | values {name,sortkeys,objectcap,framecap,type,sql}");
        let names = self.lines("from :tables | sort name | values name");
        for name in names {
            let t = name.trim_matches('"');
            out.push(format!("table {t}"));
            out.extend(self.lines(&format!("from {t}")));
            out.extend(self.lines(&format!("from {t}:objects | values {{count,min,max}}")));
            out.extend(
                self.lines(&format!(
                    "from {t}:log | message.is_ok() | values {{author,message,meta}}"
                ))
                .iter()
                .map(|m| mask(m)),
            );
        }
        out
    }
}

/// Runs `script` through Rust's exec in `env`.
fn rust_script(env: Environment, script: &str) -> Run {
    let comp = QueryCompiler::new(env);
    let ast = match parse_text(script) {
        Ok(ast) => ast,
        Err(e) => {
            return Run {
                lines: Vec::new(),
                err: Some(e.to_string()),
            };
        }
    };
    let rctx = rctx();
    let qctx = ChildContext::new(&rctx);
    let q = match comp.new_query(qctx.ctx(), &ast, 0) {
        Ok(q) => q,
        Err(e) => {
            return Run {
                lines: Vec::new(),
                err: Some(e.to_string()),
            };
        }
    };
    let mut q: Box<dyn Puller> = q;
    drain(&mut *q)
}

/// The "main" output of `q` as SUP lines, as Go's `-s` writes it, and its
/// error.
fn drain(q: &mut dyn Puller) -> Run {
    let mut out = Vec::new();
    let mut w = superdb_sio::supio::Writer::new(
        &mut out,
        superdb_sio::supio::WriterOpts {
            pretty: 0,
            superfused: false,
            color: false,
        },
    );
    let mut err = None;
    loop {
        match q.pull(false) {
            Ok(Some(vec)) => {
                if matches!(vec, Any::Control(_)) {
                    continue;
                }
                let (Some(vec), label) = unlabel(&vec) else {
                    continue;
                };
                if label == "main" || label.is_empty() {
                    for v in to_values(vec).unwrap() {
                        w.write(&v).unwrap();
                    }
                }
            }
            Ok(None) => break,
            Err(e) => {
                err = Some(e.message().to_string());
                break;
            }
        }
    }
    let _ = q.pull(true);
    w.close().unwrap();
    drop(w);
    Run {
        lines: String::from_utf8(out)
            .unwrap()
            .lines()
            .filter(|l| !l.starts_with("type "))
            .map(String::from)
            .collect(),
        err,
    }
}

fn rctx() -> Arc<Context> {
    Context::new(superdb::Context::new())
}

/// `s` with UUIDs (but the nil UUID), times in status records and data
/// object sizes masked.
fn mask(s: &str) -> String {
    let mut out = String::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if i + 36 <= b.len() && is_uuid(&b[i..i + 36]) {
            if b[i..i + 36].iter().all(|&c| c == b'0' || c == b'-') {
                out.push_str(&s[i..i + 36]);
            } else {
                out.push_str("<id>");
            }
            i += 36;
            continue;
        }
        for key in ["start:", "end:"] {
            if s[i..].starts_with(key) && (i == 0 || b[i - 1] == b',' || b[i - 1] == b'{') {
                let rest = &s[i + key.len()..];
                if let Some(n) = rest.find(',') {
                    out.push_str(key);
                    out.push_str("<time>");
                    i += key.len() + n;
                }
            }
        }
        if s[i..].starts_with(" in ") {
            let rest = &s[i + 4..];
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0 && rest[digits..].starts_with(" data bytes") {
                out.push_str(" in <size> data bytes");
                i += 4 + digits + " data bytes".len();
                continue;
            }
        }
        let c = s[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

fn is_uuid(s: &[u8]) -> bool {
    s.iter().enumerate().all(|(k, &c)| match k {
        8 | 13 | 18 | 23 => c == b'-',
        _ => c.is_ascii_hexdigit(),
    })
}

/// Rust's environment for the lake at `lake` (Go's
/// `NewCompilerForDB`).
fn db_env(lake: &Lake) -> Environment {
    Environment::new(Engine::Remote, Some(lake.root()))
}

/// Scripts that don't scan tables, so that Rust can run them before the
/// runtime has its database operators.  Each runs on fresh lakes.
const SCRIPTS: &[&str] = &[
    // CREATE TABLE and INSERT of SQL VALUES, SELECT and SuperSQL values.
    "CREATE TABLE t (a int64 NOT NULL, b string) ORDER BY a;
     INSERT INTO t VALUES (2,'x'),(1,'y');
     values 1,2;
     INSERT INTO t SELECT 3 AS a, 'q' AS b;
     INSERT INTO t values {a:5,b:'v'}, {a:4};
     INSERT INTO t (b, a) VALUES ('w', 6);
     INSERT INTO t (a) VALUES (7)",
    // Desc and nested sort keys, a SUPER TABLE, IF NOT EXISTS.
    "CREATE TABLE d (r {x:int64,y:string}, n int32) ORDER BY r.x DESC, n;
     CREATE SUPER TABLE s int64 ORDER BY this;
     CREATE TABLE IF NOT EXISTS d (z int64);
     CREATE TABLE u;
     INSERT INTO d VALUES ({x:1,y:'a'}, 3), ({x:9,y:'b'}, 1);
     INSERT INTO s values 3, 1, 2;
     INSERT INTO u values 1, 'two', {three:3};
     INSERT INTO u (x, y) VALUES (1, 2), (3, 4);
     INSERT INTO u (k) SELECT 'v' AS v",
    // Declarations in scope for every statement.
    "type port = uint16;
     const N = 10;
     CREATE TABLE p (port port NOT NULL, n int64);
     INSERT INTO p VALUES (80, N), (443, N+1);
     values N",
    // An empty INSERT commits nothing.
    "CREATE TABLE e (a int64); INSERT INTO e SELECT 1 AS a WHERE false; values 'after'",
    // DROP TABLE.
    "CREATE TABLE t (a int64); DROP TABLE t; DROP TABLE IF EXISTS t; DROP TABLE IF EXISTS nope",
    "CREATE TABLE t (a int64); DROP TABLE t; DROP TABLE t; values 'not reached'",
    // Errors, each ending the script.
    "CREATE TABLE t (a int64); CREATE TABLE t (b int64); values 'not reached'",
    "CREATE TABLE HEAD (a int64)",
    "CREATE TABLE t (a int64) ORDER BY a+1",
    "CREATE TABLE t (a int64) ORDER BY a NULLS FIRST",
    "CREATE TABLE t (a int64, a string)",
    "CREATE TABLE t (a nosuchtype)",
    "CREATE TABLE t (a int64 NOT NULL, b string); INSERT INTO t (b) VALUES ('z')",
    "CREATE TABLE t (a int64 NOT NULL, b string); INSERT INTO t VALUES (NULL, 'z')",
    "CREATE TABLE t (a int64, b string); INSERT INTO t (b, b) VALUES ('z', 'y')",
    "CREATE TABLE t (a int64, b string); INSERT INTO t (c) VALUES (1)",
    "CREATE TABLE t (a int64, b string); INSERT INTO t VALUES (1, 'x', 'extra')",
    "CREATE TABLE t (a int64, b string); INSERT INTO t VALUES ('x', 'y')",
    "CREATE TABLE t (a int64); INSERT INTO t values {a:'x'}",
    "CREATE TABLE t (a int64); INSERT INTO t values 1",
    "CREATE TABLE t (a int64); INSERT INTO t (a) values 1",
    "CREATE TABLE t (a int64); INSERT INTO t (a) values error('boom')",
    "CREATE SUPER TABLE s int64; INSERT INTO s (a) VALUES (1)",
    "INSERT INTO nope VALUES (1)",
    "values 1; from nosuch; values 'not reached'",
    "values 1; values 2 | output other; values 3",
    // Statement text after multi-byte characters, and comments.
    "values 'héllo wörld'; -- a comment\n values 'ünïcode' /* inline */ ; values 3",
    // Columns of union, complex, named and other primitive types.
    "CREATE TABLE t (a int64|string, b [int64], c {x:ip}, d timestamp);
     INSERT INTO t VALUES (1, [1,2], {x:'1.2.3.4'}, '2024-01-01T00:00:00Z'), ('s', NULL, NULL, NULL);
     INSERT INTO t (b) VALUES ([3])",
    "type r = {a:int64,b:string};
     CREATE SUPER TABLE s r;
     INSERT INTO s (b, a) VALUES ('z', 1);
     INSERT INTO s VALUES (2, 'x');
     INSERT INTO s values {a:3,b:'y'}::r",
    "CREATE TABLE t (a int64 NOT NULL, b int64); INSERT INTO t VALUES (1)",
    "type r = {a:int64,b:string}; CREATE SUPER TABLE s r; INSERT INTO s (a) VALUES (1)",
    "CREATE TABLE t (a int64|string NOT NULL); INSERT INTO t VALUES (NULL)",
    "CREATE TABLE t (a [int64]); INSERT INTO t VALUES (['x'])",
    "CREATE TABLE t (a int64, b string); INSERT INTO t VALUES (1, 'x'), ('bad', 'y')",
    "CREATE TABLE t (a int64) ORDER BY b; INSERT INTO t VALUES (2), (1)",
    "CREATE TABLE t (a int64); INSERT INTO t VALUES (1); DROP TABLE t; INSERT INTO t VALUES (2)",
    "CREATE TABLE t (a int64); INSERT INTO t SELECT * FROM (VALUES (5), (6)) AS v(a)",
    "CREATE TABLE t (a int64); INSERT INTO t values 1, {a:2}",
    "CREATE SUPER TABLE s {a:int64} ORDER BY a; INSERT INTO s values {a:1}, {a:'x'}",
    "CREATE TABLE t (a int64); INSERT INTO t VALUES (1) | values 2",
];

#[test]
fn scripts_match_go() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    for (k, script) in SCRIPTS.iter().enumerate() {
        let g = go.lake(&format!("g{k}"));
        let r = go.lake(&format!("r{k}"));
        let mut gr = g.script(script).masked();
        let rr = rust_script(db_env(&r), script).masked();
        if script.starts_with("CREATE TABLE HEAD") {
            // The rules for table names are newer than the pinned Go
            // (port/DIVERGENCES.md, "db: table folders").
            let (old, new) = (
                r#"table cannot be named "HEAD""#,
                r#"invalid table name "HEAD": name is reserved"#,
            );
            assert_eq!(gr.err.as_deref(), Some(old));
            gr.err = Some(new.into());
            let quoted = |s: &str| s.replace('"', "\\\"");
            gr.lines[0] = gr.lines[0].replace(&quoted(old), &quoted(new));
        }
        if std::env::var_os("SHOW").is_some() {
            eprintln!("{script}\n{gr:#?}\n{:#?}", g.state());
        }
        assert_eq!(gr, rr, "script {script:?}");
        assert_eq!(g.state(), r.state(), "lakes after {script:?}");
    }
}

/// A lake made by Rust runs Go's scripts the same, and Go reads it.
#[test]
fn scripts_on_rust_made_lake() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let script = SCRIPTS[0];
    let g = go.lake("g");
    let r = go.rust_lake("r");
    assert_eq!(
        g.script(script).masked(),
        rust_script(db_env(&r), script).masked()
    );
    assert_eq!(g.state(), r.state());
}

/// Without a database, query statements run and the others fail, as with
/// Go's `super -c`.
#[test]
fn scripts_without_database() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    for script in [
        "values 3; values 4",
        "const x = 5; values x; values x+1",
        "values 1; CREATE TABLE z (a int64); values 2",
        "DROP TABLE z",
        "INSERT INTO z VALUES (1)",
        "values 1; values 1 | nosuchop",
    ] {
        let env = Environment::new(Engine::Local, None);
        assert_eq!(
            go.script(script).masked(),
            rust_script(env, script).masked(),
            "{script:?}"
        );
    }
}

/// Go's scripts that scan tables (and Go's `from t` after Rust's INSERT).
#[test]
fn scripts_that_scan_tables() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    for script in [
        "CREATE TABLE t (a int64 NOT NULL, b string) ORDER BY a;
         INSERT INTO t VALUES (2,'x'),(1,'y');
         from t;
         INSERT INTO t SELECT a+10 AS a, b FROM t;
         SELECT * FROM t ORDER BY a DESC;
         from t | count()",
        "CREATE TABLE src (x int64); CREATE TABLE dst (y int64);
         INSERT INTO src VALUES (1), (2), (3);
         INSERT INTO dst SELECT x*2 FROM src WHERE x > 1;
         from dst",
        "from :tables | count()",
    ] {
        let g = go.lake("g");
        let r = go.lake("r");
        let gr = g.script(script).masked();
        let rr = rust_script(db_env(&r), script).masked();
        assert_eq!(gr, rr, "script {script:?}");
        assert_eq!(g.state(), r.state());
        std::fs::remove_dir_all(&g.path).unwrap();
        std::fs::remove_dir_all(&r.path).unwrap();
    }
}

/// `Local` runs scripts and plain queries through the real compiler, each
/// in a context of its own.
#[test]
fn local_queries() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let g = go.lake("g");
    let r = go.lake("r");
    let script =
        "CREATE TABLE t (a int64) ORDER BY a; INSERT INTO t VALUES (3), (1); values 'done'";
    let db = r.local();
    let ctx = rctx();
    let mut res = db
        .query(&ctx, &superdb_compiler::srcfiles::plain(script))
        .unwrap();
    let rr = drain(&mut *res).masked();
    assert_eq!(g.script(script).masked(), rr);
    // The query's pull(true) didn't cancel the caller's context.
    assert!(ctx.err().is_ok());
    assert_eq!(g.state(), r.state());
    // A plain query, with args.
    let args = vec!["a".to_string(), "b".to_string()];
    let mut res = db
        .query_with_args(
            &ctx,
            &superdb_compiler::srcfiles::plain("values args"),
            Some(&args),
        )
        .unwrap();
    let out = drain(&mut *res);
    assert_eq!(out.lines, vec![r#"["a","b"]"#]);
    assert!(ctx.err().is_ok());
    // A compile error, as Go's.
    let e = match db.query(&ctx, &superdb_compiler::srcfiles::plain("from nosuch")) {
        Err(e) => e.to_string(),
        Ok(_) => panic!("from nosuch compiled"),
    };
    assert_eq!(g.script("from nosuch").err.unwrap(), e);
}

/// `Local`'s queries of tables (the CLI's `super db -c` and the
/// service's queries).
#[test]
fn local_table_queries() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let g = go.lake("g");
    g.db(&["create", "-q", "-orderby", "x", "t"]);
    g.load("t", "{x:2}\n{x:1}\n{x:3,s:\"c\"}\n");
    let db = g.local();
    let ctx = rctx();
    for q in [
        "from t",
        "from t | x > 1",
        "from t | count()",
        "from :tables | values name",
        "from t:objects | values count",
        "from t@main:log | count()",
    ] {
        let mut res = db
            .query(&ctx, &superdb_compiler::srcfiles::plain(q))
            .unwrap();
        let rr = drain(&mut *res);
        assert_eq!(g.script(q), rr, "{q}");
    }
}

/// Compaction through the real compiler on a Go-made lake: Go reads the
/// result, and it matches Go's own compaction of a twin lake.
#[test]
fn compact_through_compiler() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    for (t, orderby) in [("a", "x:asc"), ("d", "x:desc"), ("n", ""), ("k", "x,s")] {
        let g = go.lake(&format!("g{t}"));
        let r = go.lake(&format!("r{t}"));
        // Overlapping loads, with runs of equal keys, missing keys and
        // values of several types.
        let data = r#"{x:1,s:"a"}
{x:2,s:"b"}
{x:2,s:"c"}
{s:"nokey"}
{x:3}
{x:"str"}
{x:4,s:"d"}
{x:4}
{x:9}
"#;
        for lake in [&g, &r] {
            let mut args = vec!["create", "-q", "-objectcap", "5", "-framecap", "2"];
            if !orderby.is_empty() {
                args.extend(["-orderby", orderby]);
            }
            args.push(t);
            lake.db(&args);
            for _ in 0..3 {
                lake.load(t, data);
            }
            // A load that overlaps nothing.
            lake.load(t, "{x:100}\n{x:101}\n");
        }
        let ids = |l: &Lake| l.lines(&format!("from {t}:objects | values id"));
        let go_ids = ids(&g);
        let mut args = vec!["compact", "-q", "-use", t];
        args.extend(go_ids.iter().map(String::as_str));
        g.db(&args);
        let db = r.local();
        let ctx = rctx();
        let id = db.table_id(&ctx, t).unwrap();
        let rs_ids: Vec<Uuid> = ids(&r).iter().map(|s| parse_id(s).unwrap()).collect();
        let msg = CommitMessage {
            author: "tester".into(),
            body: String::new(),
            meta: String::new(),
        };
        db.compact(&ctx, id, "main", &rs_ids, &msg).unwrap();
        if orderby.is_empty() {
            // Go's scanner pushes a vector per frame, so the writer cuts
            // the objects of a keyless table at other places (object
            // counts may differ; port/P4-PLAN.md, decision 5).  The values
            // are the same, in the same order.
            assert_eq!(g.lines(&format!("from {t}")), r.lines(&format!("from {t}")));
            continue;
        }
        // Equal keys from different objects may merge in another order;
        // the values, data objects and messages are the same, and the
        // keys come in the same order.
        let (gs, rs) = (g.state(), r.state());
        let sorted = |mut v: Vec<String>| {
            v.sort();
            v
        };
        assert_eq!(sorted(gs), sorted(rs), "{t}");
        let keys = |l: &Lake| l.lines(&format!("from {t} | values ok(x)"));
        assert_eq!(keys(&g), keys(&r), "{t}");
        // The objects, in order: each holds a run of sorted keys.
        let objects = |l: &Lake| l.lines(&format!("from {t}:objects | values {{count,min,max}}"));
        assert_eq!(objects(&g), objects(&r), "{t}");
    }
}

/// Compacting objects loaded out of key order: Go's scanner orders the
/// objects by key range in place, so its commit message lists them in
/// that order, not in write order.
#[test]
fn compact_message_order() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let cases: &[(&str, &[&str])] = &[
        (
            "x",
            &[
                "{x:1}\n{s:1}\n{x:null}\n",
                "{x:2}\n{x:null,s:2}\n",
                "{x:0}\n",
            ],
        ),
        (
            "x:desc",
            &[
                "{x:1}\n{s:1}\n{x:null}\n",
                "{x:2}\n{x:null,s:2}\n",
                "{x:0}\n",
            ],
        ),
        (
            "x",
            &["{x:\"b\"}\n{x:3}\n", "{x:1.5}\n", "{x:\"a\"}\n{x:0}\n"],
        ),
    ];
    for (k, (orderby, loads)) in cases.iter().enumerate() {
        let g = go.lake(&format!("g{k}"));
        let r = go.lake(&format!("r{k}"));
        for lake in [&g, &r] {
            lake.db(&["create", "-q", "-orderby", orderby, "t"]);
            for data in *loads {
                lake.load("t", data);
            }
        }
        let go_ids = g.lines("from t:objects | values id");
        let mut args = vec!["compact", "-q", "-use", "t"];
        args.extend(go_ids.iter().map(String::as_str));
        g.db(&args);
        let db = r.local();
        let ctx = rctx();
        let id = db.table_id(&ctx, "t").unwrap();
        let rs_ids: Vec<Uuid> = r
            .lines("from t:objects | values id")
            .iter()
            .map(|s| parse_id(s).unwrap())
            .collect();
        let msg = CommitMessage {
            author: "tester".into(),
            body: String::new(),
            meta: String::new(),
        };
        db.compact(&ctx, id, "main", &rs_ids, &msg).unwrap();
        let log = |l: &Lake| -> Vec<String> {
            l.lines("from t:log | message.is_ok() | values message")
                .iter()
                .map(|m| mask(m))
                .collect()
        };
        assert_eq!(log(&g), log(&r), "{orderby} {loads:?}");
        let objects = |l: &Lake| l.lines("from t:objects | values {count,min,max}");
        assert_eq!(objects(&g), objects(&r), "{orderby} {loads:?}");
    }
}

/// The real compiler, but its first delete query loads `data` into the
/// table, as a concurrent writer would between the delete's read of the
/// branch and its commit, so the commit retries once.
struct LoadOnFirstDelete {
    inner: Arc<dyn Compiler>,
    root: Arc<Root>,
    data: &'static str,
    deletes: AtomicUsize,
}

impl Compiler for LoadOnFirstDelete {
    fn new_query(
        &self,
        rctx: &Arc<Context>,
        ast: &superdb_compiler::parser::AST,
        parallelism: usize,
    ) -> superdb_db::Result<Box<dyn superdb_db::compiler::Query>> {
        self.inner.new_query(rctx, ast, parallelism)
    }

    fn new_delete_query(
        &self,
        rctx: &Arc<Context>,
        ast: &superdb_compiler::parser::AST,
        head: &Committish,
    ) -> superdb_db::Result<Box<dyn superdb_db::compiler::DeleteQuery>> {
        if self.deletes.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
            let ctx = crate::rctx();
            let vals: Vec<superdb::Value> = self
                .data
                .lines()
                .map(|l| superdb::sup::parse_value(&ctx.sctx, l).unwrap())
                .collect();
            let mut p = VecPuller::new(from_values(&ctx.sctx, &vals).into_iter().collect());
            let id = parse_id(&head.table).unwrap();
            self.root
                .open_table(id)
                .unwrap()
                .open_branch_by_name("main")
                .unwrap()
                .load(&ctx, &mut p, "tester", "", "")
                .unwrap();
        }
        self.inner.new_delete_query(rctx, ast, head)
    }

    fn new_object_scanner(
        &self,
        rctx: &Arc<Context>,
        table: Uuid,
        objects: &[superdb_db::commits::DataObject],
    ) -> superdb_db::Result<superdb_runtime::vio::BoxPuller> {
        self.inner.new_object_scanner(rctx, table, objects)
    }
}

/// Delete-where through the real compiler on a Go-made lake, with a load
/// between the delete's read of the branch and its commit, so the delete
/// compiles its filter again from the same AST and commits on the retry.
#[test]
fn delete_where_through_compiler() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let g = go.lake("g");
    let r = go.lake("r");
    const DATA: &str = r#"{x:1}
{x:2}
{x:3,s:"c"}
{x:"str"}
{s:"nokey"}
{x:4.5}
"#;
    for lake in [&g, &r] {
        lake.db(&["create", "-q", "-objectcap", "3", "-orderby", "x", "t"]);
        lake.load("t", DATA);
        lake.load("t", DATA);
    }
    // Go's side: the concurrent load, then the delete.
    g.load("t", DATA);
    g.db(&["delete", "-q", "-use", "t", "-where", "x > 2"]);
    let root = r.root();
    let comp = LoadOnFirstDelete {
        inner: exec::new_compiler_for_db(&root),
        root: root.clone(),
        data: DATA,
        deletes: AtomicUsize::new(0),
    };
    let id = root.table_id("t").unwrap();
    let branch = root
        .open_table(id)
        .unwrap()
        .open_branch_by_name("main")
        .unwrap();
    let ast = parse_text("x > 2").unwrap();
    let ctx = rctx();
    branch
        .delete_where(&ctx, &comp, &ast, "tester", "", "")
        .unwrap();
    assert_eq!(
        comp.deletes.load(AtomicOrdering::SeqCst),
        2,
        "the delete retried once"
    );
    assert_eq!(g.lines("from t"), r.lines("from t"));
    // Nothing left to delete: Go's error.
    let e = branch
        .delete_where(&ctx, &comp, &ast, "tester", "", "")
        .unwrap_err();
    let out = g.try_db_in("", &["delete", "-use", "t", "-where", "x > 2"]);
    assert_eq!(
        String::from_utf8_lossy(&out.stderr).trim_end(),
        e.to_string()
    );
}

/// A delete query compiles from a copy of the AST, so the same AST
/// compiles again (as a retried commit compiles it), and its errors are
/// Go's.
#[test]
fn delete_query_copies_ast() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let g = go.lake("g");
    g.db(&["create", "-q", "-orderby", "x", "t"]);
    g.load("t", "{x:1}\n{x:2}\n");
    let root = g.root();
    let comp = QueryCompiler::new(Environment::new(Engine::Remote, Some(root.clone())));
    let id = root.table_id("t").unwrap();
    let commit = root.commit_object(id, "main").unwrap();
    let head = Committish {
        table: id.to_string(),
        branch: commit.to_string(),
    };
    let ast = parse_text("x > 1").unwrap();
    let before = format!("{:?}", ast.parsed());
    let ctx = rctx();
    let first = comp
        .new_delete_query(&ctx, &ast, &head)
        .err()
        .map(|e| e.to_string());
    let second = comp
        .new_delete_query(&ctx, &ast, &head)
        .err()
        .map(|e| e.to_string());
    assert_eq!(first, None);
    assert_eq!(second, None);
    assert_eq!(before, format!("{:?}", ast.parsed()));
    // Not a single filter, as Go reports it.
    let ast = parse_text("x > 1 | head 1").unwrap();
    let e = comp.new_delete_query(&ctx, &ast, &head).err().unwrap();
    let out = g.try_db_in("", &["delete", "-use", "t", "-where", "x > 1 | head 1"]);
    assert_eq!(
        String::from_utf8_lossy(&out.stderr).trim_end(),
        e.to_string()
    );
}

/// Table and branch stats (Go's `GetTableStats`, which the service
/// reports) of a Go-made lake: the objects' total size and, for a time
/// key, the span of times.
#[test]
fn table_stats() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let g = go.lake("g");
    g.db(&[
        "create",
        "-q",
        "-orderby",
        "ts:desc",
        "-objectcap",
        "2",
        "ts",
    ]);
    g.load(
        "ts",
        "{ts:2024-01-02T00:00:00Z}\n{ts:2024-01-01T00:00:00Z}\n{ts:2024-01-03T00:00:00.5Z}\n",
    );
    g.db(&["create", "-q", "-orderby", "x", "n"]);
    g.load("n", "{x:1}\n{x:2}\n");
    g.db(&["create", "-q", "plain"]);
    g.load("plain", "1\n2\n");
    // An object whose max is null: Go decodes the null as a time and
    // reports {ts:1970-01-01T00:00:00Z,dur:1704067200000000001}; Rust
    // reports no span (see DIVERGENCES.md).
    g.db(&["create", "-q", "-orderby", "ts", "nullmax"]);
    g.load("nullmax", "{ts:2024-01-01T00:00:00Z}\n{ts:null}\n");
    assert_eq!(
        g.lines("from nullmax:objects | values max"),
        ["null"],
        "nullmax's object has a null max"
    );
    let root = g.root();
    for (t, span) in [
        (
            "ts",
            Some(exec::stats::NanoSpan {
                ts: 1_704_067_200_000_000_000,
                dur: 2 * 86_400_000_000_000 + 500_000_001,
            }),
        ),
        ("n", None),
        ("plain", None),
        ("nullmax", None),
    ] {
        let table = root.open_table(root.table_id(t).unwrap()).unwrap();
        let branch = table.open_branch_by_name("main").unwrap();
        let snap = table.snapshot(branch.commit()).unwrap();
        let size: i64 = g.lines(&format!("from {t}:objects | sum(size)"))[0]
            .parse()
            .unwrap();
        let stats = exec::stats::table_stats(&table, &*snap);
        assert_eq!(stats, exec::stats::TableStats { size, span }, "{t}");
        assert_eq!(exec::stats::branch_stats(&branch, &*snap), stats, "{t}");
    }
    // Marshaled as Go's.
    let sctx = superdb::Context::new();
    let stats = exec::stats::TableStats {
        size: 7,
        span: Some(exec::stats::NanoSpan { ts: 1, dur: 2 }),
    };
    let v = superdb::marshal::marshal(&sctx, &stats).unwrap();
    assert_eq!(
        superdb::sup::format_value(&v),
        "{size:7,span:{ts:1970-01-01T00:00:00.000000001Z,dur:2}}"
    );
}

//! The lake's write path against Go's `super`.
//!
//! Each test makes twin lakes: Go's `super db` does an operation on one
//! and Rust does the same operation on the other, and then Go's and Rust's
//! `super` must see, each in its own lake, the same values, data objects (but for their IDs and
//! sizes, which may differ; port/P4-PLAN.md, decision 5) and commit
//! messages.  Some tests mix writes by the CLI and the library in one lake,
//! including concurrent loads into one branch.
//!
//! Go runs delete-where and compaction through its query compiler, which
//! comes to Rust's lake with P4-4a and P4-5; here a stand-in
//! [`Compiler`] scans data objects directly and filters with a Rust
//! predicate equivalent to the Go filter.
//!
//! The tests run `$SUPER` (the pinned Go `super`) with `HOME` and the
//! lakes in a temporary directory.  Without `$SUPER` they check nothing.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use superdb::Value;
use superdb_compiler::optimizer::sortkey::{SortKey, SortKeys};
use superdb_compiler::parser::AST;
use superdb_dag::{Uuid, Which};
use superdb_db::commits::{DataObject, View};
use superdb_db::compiler::{Compiler, DeleteQuery, Query};
use superdb_db::data::sort_objects;
use superdb_db::database::{CommitMessage, Database, Progress};
use superdb_db::dbid::{Committish, parse_id};
use superdb_db::storage::{Engine, FileSystem, Uri};
use superdb_db::writer::sort_comparator;
use superdb_db::{Error, Root, Table, api};
use superdb_runtime::context::Context;
use superdb_runtime::vio::{BoxPuller, Puller, VecPuller};
use superdb_vector::{Any, from_values};

/// Rust's `super`.
const RUST: &str = env!("CARGO_BIN_EXE_super");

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

    /// A lake for Go's `super`.
    fn lake(&self, name: &str) -> Lake<'_> {
        self.lake_of(self.bin.clone(), name)
    }

    /// A lake for Rust's `super`.
    fn rust_lake(&self, name: &str) -> Lake<'_> {
        self.lake_of(RUST.into(), name)
    }

    fn lake_of(&self, bin: PathBuf, name: &str) -> Lake<'_> {
        let lake = Lake {
            go: self,
            bin,
            path: self.tmp.path().join(name),
        };
        let out = self.run(
            &lake.bin,
            &["db", "init", "-q", lake.path.to_str().unwrap()],
            "",
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        lake
    }

    fn run(&self, bin: &Path, args: &[&str], stdin: &str) -> Output {
        use std::io::Write;
        let mut child = Command::new(bin)
            .args(args)
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env_remove("SUPER_DB")
            // Go's default commit author, as the Rust tests give it.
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
}

/// A lake in Go's temporary directory.
struct Lake<'a> {
    go: &'a Go,
    /// The `super` that makes and reads the lake.
    bin: PathBuf,
    path: PathBuf,
}

impl Lake<'_> {
    /// Runs `super db -attach <lake> args...` with `stdin`.
    fn try_db_in(&self, stdin: &str, args: &[&str]) -> Output {
        let mut all = vec!["db", "-attach", self.path.to_str().unwrap()];
        all.extend_from_slice(args);
        self.go.run(&self.bin, &all, stdin)
    }

    /// The same, returning its standard output and failing the test if it
    /// fails.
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

    /// The standard error of a `super db` command that must fail.
    fn db_err(&self, args: &[&str]) -> String {
        let out = self.try_db_in("", args);
        assert!(!out.status.success(), "super db {args:?} succeeded");
        String::from_utf8(out.stderr).unwrap()
    }

    /// Loads `data` into `commitish` with the lake's `super`, returning the new commit.
    fn load(&self, commitish: &str, data: &str) -> Uuid {
        commit_id(&self.db_in(data, &["load", "-use", commitish, "-"]))
    }

    /// The values of a query's `-s` output, without type declarations, in
    /// Go's order.
    fn lines(&self, query: &str) -> Vec<String> {
        self.db(&["-s", "-c", query])
            .lines()
            .filter(|l| !l.starts_with("type ") && !l.starts_with("scope "))
            .map(String::from)
            .collect()
    }

    /// The lake opened by Rust.
    fn root(&self) -> Arc<Root> {
        let engine: Arc<dyn Engine> = Arc::new(FileSystem::new());
        Arc::new(Root::open(engine, Uri::parse(self.path.to_str().unwrap()).unwrap()).unwrap())
    }

    /// The lake as a Rust [`Database`], with the stand-in compiler.
    fn local(&self, pred: Pred) -> api::Local {
        let pred = Arc::new(pred);
        api::Local::from_root(self.root(), &move |root| {
            Arc::new(ScanCompiler {
                root: root.clone(),
                pred: pred.clone(),
            })
        })
    }

    /// What the lake's `super` sees of table `t` at `rev`: its values in order, its data
    /// objects' counts and key ranges in order, and its commit messages
    /// with IDs and sizes masked.
    fn state(&self, t: &str, rev: &str) -> State {
        State {
            values: self.lines(&format!("from {t}@{rev}")),
            objects: self.lines(&format!(
                "from {t}@{rev}:objects | values {{count,min,max}}"
            )),
            messages: self
                .lines(&format!(
                    "from {t}:log | message.is_ok() | values {{author,message,meta}}"
                ))
                .iter()
                .map(|m| mask(m))
                .collect(),
        }
    }
}

#[derive(Debug, PartialEq)]
struct State {
    values: Vec<String>,
    objects: Vec<String>,
    messages: Vec<String>,
}

/// `s` with UUIDs and data object sizes masked.
fn mask(s: &str) -> String {
    let mut out = String::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if i + 36 <= b.len() && is_uuid(&s[i..i + 36]) {
            out.push_str("<id>");
            i += 36;
            continue;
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

fn is_uuid(s: &str) -> bool {
    s.bytes().enumerate().all(|(k, c)| match k {
        8 | 13 | 18 | 23 => c == b'-',
        _ => c.is_ascii_hexdigit(),
    })
}

/// The commit ID in `super db load`'s or `delete`'s output, `<id>
/// committed`.
fn commit_id(out: &str) -> Uuid {
    let word = out.split_whitespace().next().unwrap_or_default();
    Uuid::parse(word).unwrap_or_else(|| panic!("no commit in {out:?}"))
}

/// A Rust filter standing in for a Go delete-where filter: true for the
/// values to delete.
type Pred = Box<dyn Fn(&Value) -> bool + Send + Sync>;

/// A stand-in for the query compiler (P4-4a/P4-5): its delete query
/// filters every data object at the commit with a Rust predicate, and
/// its object scanner merges objects by sorting their values stably.
struct ScanCompiler {
    root: Arc<Root>,
    pred: Arc<Pred>,
}

/// The values of a data object.
fn read_object(table: &Table, o: &superdb_db::data::Object) -> Vec<Value> {
    let mut b = Vec::new();
    table.open_object(o).unwrap().read_to_end(&mut b).unwrap();
    let mut r = superdb::bsup::Reader::new(&b[..]);
    let mut vals = Vec::new();
    while let Some(v) = r.next_value().unwrap() {
        vals.push(v);
    }
    vals
}

struct Results {
    puller: VecPuller,
    deleted: Vec<Uuid>,
    /// Canceled by pull(true), as a runtime query cancels its context.
    ctx: Arc<Context>,
}

impl Puller for Results {
    fn pull(&mut self, done: bool) -> superdb_runtime::Result<Option<Any>> {
        if done {
            self.ctx.cancel();
        }
        self.puller.pull(done)
    }
}

impl Query for Results {
    fn progress(&self) -> Progress {
        Progress::default()
    }
}

impl DeleteQuery for Results {
    fn deletion_set(&self) -> Vec<Uuid> {
        self.deleted.clone()
    }
}

fn puller(rctx: &Context, vals: &[Value]) -> VecPuller {
    VecPuller::new(from_values(&rctx.sctx, vals).into_iter().collect())
}

impl Compiler for ScanCompiler {
    fn new_query(&self, _: &Arc<Context>, _: &AST, _: usize) -> superdb_db::Result<Box<dyn Query>> {
        Err(Error::other("queries need the compiler (P4-4a)"))
    }

    fn new_delete_query(
        &self,
        rctx: &Arc<Context>,
        _: &AST,
        head: &Committish,
    ) -> superdb_db::Result<Box<dyn DeleteQuery>> {
        let id = match parse_id(&head.table) {
            Ok(id) => id,
            Err(_) => self.root.table_id(&head.table)?,
        };
        let table = self.root.open_table(id)?;
        let commit = parse_id(&head.branch)?;
        let mut objects = superdb_db::commits::to_objects(&table.snapshot(commit)?.select_all());
        sort_objects(&mut objects, table.order());
        let mut keep = Vec::new();
        let mut deleted = Vec::new();
        for o in &objects {
            let vals = read_object(&table, o);
            if vals.iter().any(|v| (self.pred)(v)) {
                deleted.push(o.id);
                keep.extend(vals.into_iter().filter(|v| !(self.pred)(v)));
            }
        }
        Ok(Box::new(Results {
            puller: puller(rctx, &keep),
            deleted,
            ctx: rctx.clone(),
        }))
    }

    fn new_object_scanner(
        &self,
        rctx: &Arc<Context>,
        table: Uuid,
        objects: &[DataObject],
    ) -> superdb_db::Result<BoxPuller> {
        let table = self.root.open_table(table)?;
        let mut objects = superdb_db::commits::to_objects(objects);
        sort_objects(&mut objects, table.order());
        let vals: Vec<Value> = objects
            .iter()
            .flat_map(|o| read_object(&table, o))
            .collect();
        let vec = from_values(&rctx.sctx, &vals).unwrap();
        let mut cmp = sort_comparator(rctx, &table.config.sort_keys);
        let keys = cmp.eval(&vec);
        let mut index: Vec<u32> = (0..vals.len() as u32).collect();
        index.sort_by(|&a, &b| cmp.compare(&keys, a, &keys, b));
        let sorted: Vec<Value> = index.iter().map(|&k| vals[k as usize].clone()).collect();
        Ok(Box::new(puller(rctx, &sorted)))
    }
}

fn rctx() -> Arc<Context> {
    Context::new(superdb::Context::new())
}

/// A puller of the values of SUP text `sup`.
fn sup_puller(rctx: &Context, sup: &str) -> VecPuller {
    let vals: Vec<Value> = superdb::sup::Reader::new(&rctx.sctx, sup.as_bytes())
        .map(Result::unwrap)
        .collect();
    puller(rctx, &vals)
}

fn msg(author: &str, body: &str, meta: &str) -> CommitMessage {
    CommitMessage {
        author: author.into(),
        body: body.into(),
        meta: meta.into(),
    }
}

/// The commit message Go's `super db` gives by default in the tests.
fn dm() -> CommitMessage {
    msg("tester", "", "")
}

fn no_pred() -> Pred {
    Box::new(|_| false)
}

/// Rust loads `data` into branch `branch` of table `t`.
fn rust_load(db: &api::Local, t: &str, branch: &str, data: &str, m: &CommitMessage) -> Uuid {
    let ctx = rctx();
    let id = db.table_id(&ctx, t).unwrap();
    db.load(&ctx, id, branch, &mut sup_puller(&ctx, data), m)
        .unwrap()
}

/// Values of many types and with and without the sort key `x`, in no
/// order, for the loads.
const DATA: &str = r#"
{x:3,s:"c"}
{x:1,s:"a"}
{x:2,s:"b"}
{x:5}
{s:"nokey"}
{x:null}
{x:4.5}
{x:"str"}
{x:2,s:"b2"}
7
{x:-1,y:[1,2]}
{x:2,s:"b3"}
{x:10::uint8}
{x:1::(int64|string)}
{x:1.5::float32}
{x:3,z:{a:1}}
{x:{a:1}}
{x:2024-01-02T00:00:00Z}
"#;

fn int_data(n: usize, start: usize) -> String {
    (start..start + n)
        .map(|k| format!("{{x:{},s:\"v{k}\"}}\n", (k * 7919) % 101))
        .collect()
}

/// Creates table `t` in both lakes, Go in `go` and Rust in `rs`.
fn create_both(
    go: &Lake,
    rs: &Lake,
    t: &str,
    keys: &[(&str, Which)],
    objectcap: u64,
    framecap: u64,
) {
    let orderby: Vec<String> = keys
        .iter()
        .map(|(k, o)| format!("{k}:{}", if *o == Which::Asc { "asc" } else { "desc" }))
        .collect();
    let (oc, fc) = (objectcap.to_string(), framecap.to_string());
    let mut args = vec!["create", "-q", "-objectcap", &oc, "-framecap", &fc];
    let orderby = orderby.join(",");
    if !keys.is_empty() {
        args.extend(["-orderby", &orderby]);
    }
    args.push(t);
    go.db(&args);
    let sort_keys: SortKeys = keys
        .iter()
        .map(|(k, o)| SortKey::new(*o, k.split('.').map(String::from).collect()))
        .collect();
    let db = rs.local(no_pred());
    db.create_table(&rctx(), t, &sort_keys, objectcap, framecap, None, false)
        .unwrap();
}

#[test]
fn load_sort_and_cut() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let (g, r) = (go.lake("g"), go.rust_lake("r"));
    type TableSpec<'a> = (&'a str, &'a [(&'a str, Which)], u64, u64);
    let tables: &[TableSpec] = &[
        ("asc", &[("x", Which::Asc)], 4, 2),
        ("desc", &[("x", Which::Desc)], 4, 3),
        ("none", &[], 5, 2),
        ("two", &[("x", Which::Asc), ("s", Which::Desc)], 100, 0),
        ("nested", &[("x.a", Which::Asc)], 3, 1),
        ("big", &[("x", Which::Asc)], 1000, 7),
    ];
    for (t, keys, oc, fc) in tables {
        create_both(&g, &r, t, keys, *oc, *fc);
    }
    let db = r.local(no_pred());
    for (t, ..) in tables {
        // A key of one named type sorts natively in Go and loses its name
        // in the key range of a table with one sort key (and keeps it with
        // two, or among keys of other types).
        let named = "type port=int64\n{x:3::port}\n{x:1::port}\n{x:2::port}\n";
        let floats = "{x:2.5}\n{x:-1.}\n{x:NaN}\n{x:+Inf}\n";
        let strs = "{x:\"b\"}\n{x:\"a\"}\n{x:\"c\"}\n";
        for data in [DATA, &int_data(40, 0), named, floats, strs] {
            g.load(t, data);
            rust_load(&db, t, "main", data, &dm());
        }
        // Equal keys of different objects, and objects with equal bounds,
        // are in an order that depends on the objects' IDs.
        let [gs, rs] = [&g, &r].map(|lake| {
            let mut s = lake.state(t, "main");
            s.values.sort();
            s.objects.sort();
            s
        });
        assert_eq!(gs, rs, "table {t}");
    }
    // Load messages, with an author and meta given.
    g.db_in(
        DATA,
        &[
            "load", "-use", "asc", "-user", "u", "-message", "", "-meta", "{a:1}", "-",
        ],
    );
    rust_load(&db, "asc", "main", DATA, &msg("u", "", "{a:1}"));
    let (gs, rs) = (g.state("asc", "main"), r.state("asc", "main"));
    assert_eq!(gs.messages[0], rs.messages[0]);
}

#[test]
fn load_errors_and_bad_meta() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let r = go.rust_lake("r");
    create_both(&go.lake("g"), &r, "t", &[("x", Which::Asc)], 10, 10);
    let db = r.local(no_pred());
    let ctx = rctx();
    let id = db.table_id(&ctx, "t").unwrap();
    // Nothing to load.
    let e = db
        .load(&ctx, id, "main", &mut VecPuller::new(vec![]), &dm())
        .unwrap_err();
    assert_eq!(e.to_string(), "empty transaction");
    let e = db
        .load(
            &ctx,
            id,
            "main",
            &mut sup_puller(&ctx, "1"),
            &msg("", "", "{a:"),
        )
        .unwrap_err();
    assert!(
        e.to_string()
            .starts_with("cannot parse SUP string \"{a:\": "),
        "{e}"
    );
    let e = db
        .load(&ctx, id, "nope", &mut sup_puller(&ctx, "1"), &dm())
        .unwrap_err();
    assert_eq!(e.to_string(), "\"nope\": branch not found");
    // Nothing was committed or left behind.
    assert_eq!(r.lines("from t | count()"), vec!["0"]);
    assert_eq!(r.lines("from t:log | message.is_ok() | count()"), vec!["0"]);
}

#[test]
fn typed_tables_cast() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let (g, r) = (go.lake("g"), go.rust_lake("r"));
    // A SuperSQL table type, from `create -type`, and SQL tables, from
    // CREATE TABLE; Go makes the tables in both lakes and Rust loads into
    // its lake's.
    for lake in [&g, &r] {
        lake.db(&[
            "create",
            "-q",
            "-orderby",
            "x",
            "-type",
            "{x:int64,s:string}",
            "typed",
        ]);
        lake.db(&[
            "-c",
            "create table sql (x int64 not null, s string, n int64); create table u (x int64, y int64 | string)",
        ]);
    }
    let db = r.local(no_pred());
    let cases: &[(&str, &str)] = &[
        ("typed", "{x:2,s:\"b\"}\n{x:\"1\",s:\"a\"}\n"),
        ("sql", "{x:2}\n{x:1,s:\"a\",n:null}\n{x:\"3\"}\n"),
        ("u", "{x:1,y:2}\n{x:null,y:\"s\"}\n{y:1}\n{}\n"),
    ];
    for (t, data) in cases {
        g.load(t, data);
        rust_load(&db, t, "main", data, &dm());
        assert_eq!(
            g.lines(&format!("from {t}")),
            r.lines(&format!("from {t}")),
            "{t}"
        );
        assert_eq!(
            g.lines(&format!("from {t}:objects | values {{count,min,max,type}}")),
            r.lines(&format!("from {t}:objects | values {{count,min,max,type}}")),
            "{t}"
        );
    }
    // Values that can't be cast fail the load with Go's error, and nothing
    // is committed.
    let bad: &[(&str, &str)] = &[
        ("typed", "{x:1,s:\"a\"}\n{x:\"no\",s:\"b\"}\n"),
        ("typed", "{x:1,s:\"a\",extra:1}\n"),
        ("typed", "{x:1}\n"),
        ("sql", "{s:\"a\"}\n"),
        ("sql", "{x:null}\n"),
        ("sql", "{x:1,q:2}\n"),
        ("u", "{y:1.5}\n"),
        ("u", "{y:true}\n"),
        ("typed", "1\n"),
    ];
    for (t, data) in bad {
        let go_err = g.try_db_in(data, &["load", "-use", t, "-"]);
        assert!(!go_err.status.success());
        let go_err = String::from_utf8(go_err.stderr).unwrap();
        let ctx = rctx();
        let id = db.table_id(&ctx, t).unwrap();
        let e = db
            .load(&ctx, id, "main", &mut sup_puller(&ctx, data), &dm())
            .unwrap_err();
        assert_eq!(go_err.trim_end(), e.to_string(), "{t} {data}");
    }
    for (t, _) in cases {
        assert_eq!(
            g.lines(&format!("from {t}")),
            r.lines(&format!("from {t}")),
            "{t}"
        );
    }
}

/// Loads of values that several members of a union in the table's type
/// fit, which Go refuses (port/DIVERGENCES.md, "cast: best fit in a union").
#[test]
fn typed_tables_union_best_fit() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let r = go.rust_lake("r");
    let cases = [
        (
            "a",
            "{a:int8|string}",
            "{a:1}",
            "{a:1::int8::(int8|string)}",
        ),
        (
            "b",
            "{a:option(int32|bool)|string}",
            "{a:some(1)}",
            "{a:some(1::int32::(int32|bool))::(string|option(int32|bool))}",
        ),
    ];
    for (t, typ, _, _) in cases {
        r.db(&["create", "-q", "-type", typ, t]);
    }
    let db = r.local(no_pred());
    for (t, typ, data, want) in cases {
        rust_load(&db, t, "main", data, &dm());
        assert_eq!(
            r.lines(&format!("from {t}")),
            vec![want],
            "{data} into {typ}"
        );
    }
}

#[test]
fn delete_and_delete_where() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let (g, r) = (go.lake("g"), go.rust_lake("r"));
    create_both(&g, &r, "t", &[("x", Which::Asc)], 3, 2);
    // Go's `x > 2`: numbers greater than 2 (comparisons of other types
    // are false).
    let pred: Pred = Box::new(|v| {
        let n = match v.field("x").map(Value::under) {
            Some(Value::Int64(n)) => *n as f64,
            Some(Value::Uint8(n)) => *n as f64,
            Some(Value::Float64(n)) => *n,
            Some(Value::Float32(n)) => *n as f64,
            _ => return false,
        };
        n > 2.0
    });
    let db = r.local(pred);
    let ctx = rctx();
    let id = db.table_id(&ctx, "t").unwrap();
    let more = int_data(20, 0);
    for data in [DATA, &more, DATA] {
        g.load("t", data);
        rust_load(&db, "t", "main", data, &dm());
    }
    // Delete an object by ID.
    let go_ids = g.lines("from t:objects | count==20 | values id");
    let rs_ids = r.lines("from t:objects | count==20 | values id");
    assert_eq!(go_ids.len(), 1);
    g.db(&["delete", "-use", "t", &go_ids[0]]);
    db.delete(&ctx, id, "main", &[parse_id(&rs_ids[0]).unwrap()], &dm())
        .unwrap();
    assert_eq!(g.state("t", "main"), r.state("t", "main"));
    // Delete by a filter.
    g.db(&["delete", "-use", "t", "-where", "x > 2"]);
    db.delete_where(&ctx, id, "main", "x > 2", &dm()).unwrap();
    // Go's scan pulls the values kept a frame at a time, and the writer
    // cuts objects at the object cap after a pull, so Go writes more and
    // smaller objects than the stand-in scan, which pulls them at once.
    let (gs, rs) = (g.state("t", "main"), r.state("t", "main"));
    assert_eq!(gs.values, rs.values);
    let deleted = |s: &State| s.messages[0].split("added").next().unwrap().to_string();
    assert_eq!(deleted(&gs), deleted(&rs));
    assert_eq!(gs.messages[1..], rs.messages[1..]);
    let total = |l: &Lake| l.lines("from t:objects | sum(count)");
    assert_eq!(total(&g), total(&r));
    // A filter that matches nothing is an empty transaction.
    let e = db
        .delete_where(&ctx, id, "main", "x > 2", &dm())
        .unwrap_err();
    let go_err = g.db_err(&["delete", "-use", "t", "-where", "x > 2"]);
    assert_eq!(go_err.trim_end(), e.to_string());
    // A data object that isn't there, and one deleted twice in one
    // commit (Go deletes it twice; see port/DIVERGENCES.md).
    let missing = Uuid::parse("00000000-0000-0000-0000-000000000001").unwrap();
    let e = db.delete(&ctx, id, "main", &[missing], &dm()).unwrap_err();
    let go_err = g.db_err(&["delete", "-use", "t", &missing.to_string()]);
    assert_eq!(go_err.trim_end(), e.to_string());
    let rs_ids = r.lines("from t:objects | values id");
    let first = parse_id(&rs_ids[0]).unwrap();
    db.delete(&ctx, id, "main", &[first, first], &dm()).unwrap();
    assert_eq!(
        r.lines("from t:objects | count()"),
        vec![(rs_ids.len() - 1).to_string()]
    );
    // Deleting 12 objects lists 11 of them in the message, then "...".
    let ids: Vec<Uuid> = r
        .lines("from t:objects | values id")
        .iter()
        .map(|s| parse_id(s).unwrap())
        .collect();
    for k in 0..13 {
        rust_load(&db, "t", "main", &format!("{{x:{k}}}"), &dm());
    }
    let all: Vec<Uuid> = r
        .lines("from t:objects | values id")
        .iter()
        .map(|s| parse_id(s).unwrap())
        .collect();
    assert!(all.len() >= 13 + ids.len());
    db.delete(&ctx, id, "main", &all[..12], &dm()).unwrap();
    let last = &r.lines("from t:log | message.is_ok() | head 1 | values message")[0];
    assert_eq!(
        last.matches("data bytes").count(),
        11,
        "{last} {:?}",
        r.lines("from t:log | message.is_ok() | values message")
    );
    assert!(last.ends_with("data bytes\\n  ...\\n\""), "{last}");
}

#[test]
fn branch_merge_revert() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let (g, r) = (go.lake("g"), go.rust_lake("r"));
    create_both(&g, &r, "t", &[("x", Which::Desc)], 4, 2);
    let db = r.local(no_pred());
    let ctx = rctx();
    let id = db.table_id(&ctx, "t").unwrap();
    let main = db.commit_object(&ctx, id, "main").unwrap();
    // A branch of an empty main.
    g.db(&["branch", "-use", "t", "-q", "empty"]);
    db.create_branch(&ctx, id, "empty", main).unwrap();
    let go_c1 = g.load("t", DATA);
    let rs_c1 = rust_load(&db, "t", "main", DATA, &dm());
    g.db(&["branch", "-use", "t", "-q", "child"]);
    let tip = db.commit_object(&ctx, id, "main").unwrap();
    db.create_branch(&ctx, id, "child", tip).unwrap();
    let e = db.create_branch(&ctx, id, "child", tip).unwrap_err();
    let go_err = g.db_err(&["branch", "-use", "t", "child"]);
    assert_eq!(go_err.trim_end(), e.to_string());
    let data2 = int_data(10, 0);
    g.load("t@child", &data2);
    rust_load(&db, "t", "child", &data2, &dm());
    // Delete an object on main, then merge child into main.
    let data3 = int_data(10, 50);
    g.load("t", &data3);
    rust_load(&db, "t", "main", &data3, &dm());
    let go_del = g.lines("from t:objects | count==10 | values id");
    let rs_del = r.lines("from t:objects | count==10 | values id");
    g.db(&["delete", "-use", "t", &go_del[0]]);
    db.delete(&ctx, id, "main", &[parse_id(&rs_del[0]).unwrap()], &dm())
        .unwrap();
    g.db(&["merge", "-use", "t@child", "-q", "main"]);
    db.merge_branch(&ctx, id, "child", "main", &dm()).unwrap();
    for b in ["main", "child", "empty"] {
        assert_eq!(g.state("t", b), r.state("t", b), "branch {b}");
    }
    // Merging again has nothing to merge.
    let e = db
        .merge_branch(&ctx, id, "child", "main", &dm())
        .unwrap_err();
    let go_err = g.db_err(&["merge", "-use", "t@child", "main"]);
    assert_eq!(go_err.trim_end(), e.to_string());
    // Merging a branch into itself is an empty merge.
    let e = db
        .merge_branch(&ctx, id, "main", "main", &dm())
        .unwrap_err();
    let go_err = g.db_err(&["merge", "-use", "t@main", "-f", "main"]);
    assert_eq!(go_err.trim_end(), e.to_string());
    // Revert the first load on main, then revert the revert.
    let out = g.db(&["revert", "-use", "t", &go_c1.to_string()]);
    let go_rev = Uuid::parse(out.split_whitespace().last().unwrap()).unwrap();
    let rs_rev = db.revert(&ctx, id, "main", rs_c1, &dm()).unwrap();
    assert_eq!(
        mask(&g.state("t", "main").messages[0]),
        mask(&r.state("t", "main").messages[0])
    );
    assert_eq!(g.state("t", "main"), r.state("t", "main"));
    g.db(&["revert", "-use", "t", &go_rev.to_string()]);
    db.revert(&ctx, id, "main", rs_rev, &dm()).unwrap();
    assert_eq!(g.state("t", "main"), r.state("t", "main"));
    // Reverting a commit that isn't there.
    let nope = Uuid::parse("00000000-0000-0000-0000-000000000002").unwrap();
    let e = db.revert(&ctx, id, "main", nope, &dm()).unwrap_err();
    let go_err = g.db_err(&["revert", "-use", "t", &nope.to_string()]);
    assert_eq!(go_err.trim_end(), e.to_string());
    // Delete branches.
    g.db(&["branch", "-use", "t", "-q", "-d", "child"]);
    db.remove_branch(&ctx, id, "child").unwrap();
    let e = db.remove_branch(&ctx, id, "child").unwrap_err();
    let go_err = g.db_err(&["branch", "-use", "t", "-d", "child"]);
    assert_eq!(go_err.trim_end(), e.to_string());
    let branches = |l: &Lake| {
        let mut v = l.lines("from t:branches | values branch.name");
        v.sort();
        v
    };
    assert_eq!(branches(&g), branches(&r));
}

#[test]
fn merge_delete_conflict() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let r = go.rust_lake("r");
    create_both(&go.lake("g"), &r, "t", &[("x", Which::Asc)], 4, 2);
    let db = r.local(no_pred());
    let ctx = rctx();
    let id = db.table_id(&ctx, "t").unwrap();
    rust_load(&db, "t", "main", DATA, &dm());
    let tip = db.commit_object(&ctx, id, "main").unwrap();
    db.create_branch(&ctx, id, "child", tip).unwrap();
    let obj = parse_id(&r.lines("from t:objects | head 1 | values id")[0]).unwrap();
    // Both branches delete the same object: Go merges a second delete,
    // which leaves main unreadable (port/DIVERGENCES.md); Rust refuses.
    db.delete(&ctx, id, "main", &[obj], &dm()).unwrap();
    db.delete(&ctx, id, "child", &[obj], &dm()).unwrap();
    let e = db
        .merge_branch(&ctx, id, "child", "main", &dm())
        .unwrap_err();
    assert_eq!(
        e.to_string(),
        format!("error merging \"child\" into \"main\": delete conflict: {obj}")
    );
    // The child adds an object the parent deletes: a delete conflict in
    // the other direction.
    let before = r.lines("from t | count()");
    db.merge_branch(&ctx, id, "main", "child", &dm())
        .unwrap_err();
    assert_eq!(r.lines("from t | count()"), before);
}

#[test]
fn compact() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let (g, r) = (go.lake("g"), go.rust_lake("r"));
    for (t, order) in [("a", Which::Asc), ("d", Which::Desc)] {
        create_both(&g, &r, t, &[("x", order)], 5, 2);
        let db = r.local(no_pred());
        let ctx = rctx();
        let id = db.table_id(&ctx, t).unwrap();
        // Overlapping loads, with runs of equal keys.
        let data = "{x:1}\n{x:2}\n{x:2}\n{x:2}\n{x:3}\n{x:4}\n{x:4}\n{x:9}\n";
        for _ in 0..3 {
            g.load(t, data);
            rust_load(&db, t, "main", data, &dm());
        }
        let go_ids = g.lines(&format!("from {t}:objects | values id"));
        let rs_ids: Vec<Uuid> = r
            .lines(&format!("from {t}:objects | values id"))
            .iter()
            .map(|s| parse_id(s).unwrap())
            .collect();
        let mut args = vec!["compact", "-use", t, "-q"];
        args.extend(go_ids.iter().map(String::as_str));
        g.db(&args);
        db.compact(&ctx, id, "main", &rs_ids, &dm()).unwrap();
        let (gs, rs) = (g.state(t, "main"), r.state(t, "main"));
        assert_eq!(gs.objects, rs.objects, "{t}");
        assert_eq!(gs.messages, rs.messages, "{t}");
        // Equal keys from different objects may merge in another order;
        // the values are the same.
        let sorted = |mut v: Vec<String>| {
            v.sort();
            v
        };
        assert_eq!(sorted(gs.values), sorted(rs.values), "{t}");
        // Too few objects.
        let e = db
            .compact(&ctx, id, "main", &rs_ids[..1], &dm())
            .unwrap_err();
        let go_err = g.db_err(&["compact", "-use", t, &go_ids[0]]);
        assert_eq!(go_err.trim_end(), e.to_string());
    }
}

#[test]
fn tables_create_rename_drop() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let (g, r) = (go.lake("g"), go.rust_lake("r"));
    let db = r.local(no_pred());
    let ctx = rctx();
    g.db(&["create", "-q", "-orderby", "a.b:desc", "t1"]);
    g.db(&["create", "-q", "t2"]);
    let keys = vec![SortKey::new(Which::Desc, vec!["a".into(), "b".into()])];
    let t1 = db
        .create_table(&ctx, "t1", &keys, 0, 0, None, false)
        .unwrap();
    db.create_table(&ctx, "t2", &SortKeys::new(), 0, 0, None, false)
        .unwrap();
    let tables = |l: &Lake| {
        let mut v = l.lines(
            "from :tables | values {name,layout:sort_keys,objectcap:object_cap,framecap:frame_cap}",
        );
        v.sort();
        v
    };
    assert_eq!(tables(&g), tables(&r));
    // The pinned Go's error for HEAD is from before the rules for table
    // names (port/DIVERGENCES.md, "db: table folders").
    let exists = "t1: table already exists";
    for (name, go_want, want) in [
        ("t1", exists, exists),
        (
            "HEAD",
            r#"table cannot be named "HEAD""#,
            r#"invalid table name "HEAD": name is reserved"#,
        ),
    ] {
        assert_eq!(g.db_err(&["create", name]).trim_end(), go_want);
        let e = db
            .create_table(&ctx, name, &SortKeys::new(), 0, 0, None, false)
            .unwrap_err();
        assert_eq!(e.to_string(), want);
    }
    g.db(&["rename", "t1", "t3"]);
    db.rename_table(&ctx, t1, "t3").unwrap();
    let go_err = g.db_err(&["rename", "t2", "t3"]);
    let t2 = db.table_id(&ctx, "t2").unwrap();
    assert_eq!(
        go_err.trim_end(),
        db.rename_table(&ctx, t2, "t3").unwrap_err().to_string()
    );
    assert_eq!(tables(&g), tables(&r));
    rust_load(&db, "t3", "main", DATA, &dm());
    g.db(&["drop", "-f", "t3"]);
    db.remove_table(&ctx, t1).unwrap();
    assert_eq!(tables(&g), tables(&r));
    assert!(!r.path.join(t1.to_string()).exists());
    // A table named by its ID.
    assert_eq!(db.table_id(&ctx, &t2.to_string()).unwrap(), t2);
    assert_eq!(
        db.table_id(&ctx, "t1").unwrap_err().to_string(),
        "t1: table not found"
    );
}

#[test]
fn vacate_and_vacuum() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let (g, r) = (go.lake("g"), go.rust_lake("r"));
    create_both(&g, &r, "t", &[("x", Which::Asc)], 2, 2);
    let db = r.local(no_pred());
    let ctx = rctx();
    let id = db.table_id(&ctx, "t").unwrap();
    for k in 1..=4 {
        let data = format!("{{x:{k}}}\n{{x:{}}}\n", k + 10);
        let m = format!("commit{k}");
        g.db_in(&data, &["load", "-use", "t", "-message", &m, "-q", "-"]);
        rust_load(&db, "t", "main", &data, &msg("tester", &m, ""));
    }
    // Delete an object so vacuum has something to remove.
    let go_del = g.lines("from t:objects | min==1 | values id");
    let rs_del = r.lines("from t:objects | min==1 | values id");
    g.db(&["delete", "-use", "t", "-q", &go_del[0]]);
    db.delete(&ctx, id, "main", &[parse_id(&rs_del[0]).unwrap()], &dm())
        .unwrap();
    // Vacuum: dry run, then for real.
    let go_dry = g.db(&["vacuum", "-use", "t", "-dryrun"]);
    let rs_dry = db.vacuum(&ctx, "t", "main", true).unwrap();
    assert_eq!(go_dry.trim_end(), "would vacuum 1 object");
    assert_eq!(rs_dry, vec![parse_id(&rs_del[0]).unwrap()]);
    g.db(&["vacuum", "-use", "t", "-f"]);
    assert_eq!(db.vacuum(&ctx, "t", "main", false).unwrap(), rs_dry);
    assert!(db.vacuum(&ctx, "t", "main", false).unwrap().is_empty());
    assert_eq!(
        r.db(&["vacuum", "-use", "t", "-dryrun"]).trim_end(),
        "would vacuum 0 objects"
    );
    assert_eq!(g.state("t", "main"), r.state("t", "main"));
    // A branch keeps the history of its commits, so vacate fails.
    g.db(&["branch", "-use", "t", "-q", "b1"]);
    let tip = db.commit_object(&ctx, id, "main").unwrap();
    db.create_branch(&ctx, id, "b1", tip).unwrap();
    let data = "{x:100}\n";
    g.load("t@b1", data);
    rust_load(&db, "t", "b1", data, &dm());
    g.load("t", data);
    rust_load(&db, "t", "main", data, &dm());
    let now = i64::MAX;
    let go_err = g.db_err(&["vacate", "-use", "t", "-f"]);
    let e = db.vacate(&ctx, "t", now, false).unwrap_err();
    assert_eq!(go_err.trim_end(), e.to_string());
    g.db(&["branch", "-use", "t", "-q", "-d", "b1"]);
    db.remove_branch(&ctx, id, "b1").unwrap();
    // Vacate: dry run, then for real.
    let go_dry = g.db(&["vacate", "-use", "t", "-dryrun"]);
    let rs_dry = db.vacate(&ctx, "t", now, true).unwrap();
    assert_eq!(
        go_dry.trim_end(),
        format!("would vacate {} commits", rs_dry.len())
    );
    let rs_done = db.vacate(&ctx, "t", now, false).unwrap();
    assert_eq!(rs_done, rs_dry);
    g.db(&["vacate", "-use", "t", "-f"]);
    assert_eq!(g.state("t", "main"), r.state("t", "main"));
    // Go and Rust go on writing the vacated lake.
    let go_err = g.db_err(&["vacate", "-use", "t", "-f"]);
    assert_eq!(
        go_err.trim_end(),
        db.vacate(&ctx, "t", now, false).unwrap_err().to_string()
    );
    r.load("t", "{x:200}\n");
    rust_load(&db, "t", "main", "{x:201}\n", &dm());
    assert_eq!(r.lines("from t | tail 2"), vec!["{x:200}", "{x:201}"]);
    assert_eq!(r.lines("from t:log | message.is_ok() | count()"), vec!["3"]);
}

#[test]
fn cli_and_library_in_one_lake() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let l = go.rust_lake("l");
    l.db(&["create", "-q", "-orderby", "x", "-objectcap", "3", "t"]);
    let db = l.local(Box::new(|v| matches!(v.field("x"), Some(Value::Int64(1)))));
    let ctx = rctx();
    let id = db.table_id(&ctx, "t").unwrap();
    l.load("t", "{x:3}\n{x:1}\n");
    rust_load(&db, "t", "main", "{x:2}\n{x:1}\n", &dm());
    l.db(&["branch", "-use", "t", "-q", "b"]);
    rust_load(&db, "t", "b", "{x:4}\n", &dm());
    l.load("t@b", "{x:5}\n");
    db.merge_branch(&ctx, id, "b", "main", &dm()).unwrap();
    db.delete_where(&ctx, id, "main", "x == 1", &dm()).unwrap();
    l.db(&["delete", "-use", "t", "-q", "-where", "x == 2"]);
    let ids: Vec<Uuid> = l
        .lines("from t:objects | values id")
        .iter()
        .map(|s| parse_id(s).unwrap())
        .collect();
    db.compact(&ctx, id, "main", &ids, &dm()).unwrap();
    assert_eq!(l.lines("from t"), vec!["{x:3}", "{x:4}", "{x:5}"]);
    assert_eq!(
        l.lines("from t:objects | values {count,min,max}"),
        vec!["{count:3::uint64,min:3,max:5}"]
    );
}

#[test]
fn concurrent_loads() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let l = go.rust_lake("l");
    l.db(&["create", "-q", "-orderby", "x", "t"]);
    let n = 6;
    std::thread::scope(|s| {
        // The CLI and two writers in this process load into main at once.
        s.spawn(|| {
            for k in 0..n {
                l.load("t", &format!("{{x:{k},w:\"cli\"}}\n"));
            }
        });
        for w in 0..2 {
            let db = l.local(no_pred());
            s.spawn(move || {
                for k in 0..n {
                    rust_load(
                        &db,
                        "t",
                        "main",
                        &format!("{{x:{k},w:\"rust{w}\"}}\n"),
                        &dm(),
                    );
                }
            });
        }
    });
    assert_eq!(l.lines("from t | count()"), vec![(3 * n).to_string()]);
    assert_eq!(
        l.lines("from t:log | message.is_ok() | count()"),
        vec![(3 * n).to_string()]
    );
    for w in ["cli", "rust0", "rust1"] {
        assert_eq!(
            l.lines(&format!("from t | w==\"{w}\" | count()")),
            vec![n.to_string()]
        );
    }
}

#[test]
fn lookups_through_database() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let l = go.rust_lake("l");
    l.db(&["create", "-q", "t"]);
    let db = l.local(no_pred());
    let ctx = rctx();
    let id = db.table_id(&ctx, "t").unwrap();
    assert_eq!(db.commit_object(&ctx, id, "main").unwrap(), Uuid::default());
    let c = rust_load(&db, "t", "main", "1\n", &msg("a", "m", ""));
    assert_eq!(db.commit_object(&ctx, id, "main").unwrap(), c);
    // Queries need the compiler.
    assert!(api::lookup_table_by_name(&db, "t").is_err());
    assert!(api::is_remote("http://x") && !api::is_remote(l.path.to_str().unwrap()));
    let _ = Path::new("");
}

#[test]
fn delete_where_races_cli_loads() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let l = go.rust_lake("l");
    l.db(&["create", "-q", "-orderby", "x", "t"]);
    let db = l.local(Box::new(
        |v| matches!(v.field("w"), Some(Value::String(w)) if w == "del"),
    ));
    let ctx = rctx();
    let id = db.table_id(&ctx, "t").unwrap();
    let rounds = 8;
    std::thread::scope(|s| {
        s.spawn(|| {
            for k in 0..30 {
                l.load("t", &format!("{{x:{k},w:\"cli\"}}\n"));
            }
        });
        // Go's delete-where fails when its commit is retried
        // (port/DIVERGENCES.md); Rust's retries.
        for k in 0..rounds {
            rust_load(
                &db,
                "t",
                "main",
                &format!("{{x:{k},w:\"del\"}}\n{{x:{k},w:\"keep\"}}\n"),
                &dm(),
            );
            db.delete_where(&ctx, id, "main", "w=='del'", &dm())
                .unwrap();
        }
    });
    assert_eq!(l.lines("from t | w==\"del\" | count()"), vec!["0"]);
    // Some deletes had to retry.
    eprintln!(
        "retried: {:?}",
        l.lines("from t:log | retries > 0 | count()")
    );
    assert_eq!(
        l.lines("from t | w==\"keep\" | count()"),
        vec![rounds.to_string()]
    );
    assert_eq!(l.lines("from t | w==\"cli\" | count()"), vec!["30"]);
}

#[test]
fn vacuum_keeps_objects_of_other_branches() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let (g, r) = (go.lake("g"), go.rust_lake("r"));
    let db = r.local(no_pred());
    let ctx = rctx();
    for lake in [&g, &r] {
        lake.db(&["create", "-q", "vc"]);
    }
    g.load("vc", "{x:1}\n");
    let id = db.table_id(&ctx, "vc").unwrap();
    let tip = rust_load(&db, "vc", "main", "{x:1}\n", &dm());
    g.db(&["branch", "-use", "vc", "-q", "child"]);
    db.create_branch(&ctx, id, "child", tip).unwrap();
    let go_obj = &g.lines("from vc:objects | values id")[0];
    let rs_obj = parse_id(&r.lines("from vc:objects | values id")[0]).unwrap();
    g.db(&["delete", "-use", "vc", "-q", go_obj]);
    db.delete(&ctx, id, "main", &[rs_obj], &dm()).unwrap();
    // Go deletes the object the child still holds (port/DIVERGENCES.md).
    g.db(&["vacuum", "-use", "vc", "-f"]);
    let e = g.db_err(&["-c", "from vc@child"]);
    assert!(e.contains("file does not exist"), "{e}");
    // Rust keeps it.
    assert!(db.vacuum(&ctx, "vc", "main", true).unwrap().is_empty());
    assert!(db.vacuum(&ctx, "vc", "main", false).unwrap().is_empty());
    assert_eq!(r.lines("from vc@child"), ["{x:1}"]);
    // Once no branch holds it, it goes.
    db.remove_branch(&ctx, id, "child").unwrap();
    assert_eq!(db.vacuum(&ctx, "vc", "main", false).unwrap(), [rs_obj]);
    assert_eq!(
        r.db(&["vacuum", "-use", "vc", "-dryrun"]).trim_end(),
        "would vacuum 0 objects"
    );
}

#[test]
fn sql_named_union_columns() {
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin);
    let (g, r) = (go.lake("g"), go.rust_lake("r"));
    for lake in [&g, &r] {
        lake.db(&[
            "-c",
            "type u = int64|string; create table t (x u, z u not null)",
        ]);
    }
    let db = r.local(no_pred());
    let data = "{x:1,z:2}\n{x:\"s\",z:\"q\"}\n{z:1}\n";
    g.load("t", data);
    rust_load(&db, "t", "main", data, &dm());
    let q = "from t | values {v:this,t:typeof(this)}";
    // The nullable column x has type u, as the NOT NULL column z keeps it;
    // Go's denull rips the name off x (port/DIVERGENCES.md).
    assert_eq!(
        r.lines(q),
        [
            "{v:{x:1::u,z:2::u},t:<{x:u,z:u}>}",
            "{v:{x:\"s\"::u,z:\"q\"::u},t:<{x:u,z:u}>}",
            "{v:{x:null,z:1::u},t:<{x:null,z:u}>}",
        ]
    );
    assert_eq!(
        g.lines(q),
        [
            "{v:{x:1,z:2::u},t:<{x:int64,z:u}>}",
            "{v:{x:\"s\",z:\"q\"::u},t:<{x:string,z:u}>}",
            "{v:{x:null,z:1::u},t:<{x:null,z:u}>}",
        ]
    );
}

/// SUP values of many types for the vector writer: records whose fields
/// repeat (dict and const vectors when read back from BSUP), unions,
/// options, sets and maps of several elements, enums, named types, errors,
/// type values and more, with the sort keys of `vector_loads` present,
/// missing, null and of other types, or, if `uniform`, with an integer
/// key `n` and a string key `s` in every value.
fn mixed_vectors(n: usize, uniform: bool) -> String {
    let mut out = String::from("type port=uint16\n");
    for k in 0..n {
        let x = match k % 11 {
            0 => "\"str\"".to_string(),
            1 => "null".to_string(),
            2 => format!("{}.5", k % 13),
            _ => format!("{}", (k * 7919) % 97),
        };
        let s = format!("\"s{}\"", k % 5);
        let ts = format!("2024-01-01T00:00:{:02}Z", (k * 31) % 41);
        let v = match k % 9 {
            0 => format!("{{x:{x},s:{s},ts:{ts},a:[{k},{}],tag:\"same\"}}", k + 1),
            1 => format!(
                "{{x:{x},s:{s},u:{}::(int64|string)}}",
                if k % 2 == 0 {
                    format!("{k}")
                } else {
                    format!("\"u{k}\"")
                }
            ),
            2 => format!(
                "{{x:{x},s:{s},set:set[{},{},1],m:map{{\"b\":{k},\"a\":2}}}}",
                k % 3,
                k % 4
            ),
            3 => format!(
                "{{x:{x},s:{s},o:{},e:\"b\"::enum(a,b,c)}}",
                if k % 2 == 0 {
                    format!("some({k})")
                } else {
                    "none::int64".to_string()
                }
            ),
            4 => format!(
                "{{x:{x},s:{s},p:{}::port,err:error(\"bad {}\"),t:<int64>}}",
                k % 100,
                k % 3
            ),
            5 => format!(
                "{{x:{x},s:{s},ip:10.0.0.{},net:10.{}.0.0/16,id:00000000-0000-0000-0000-0000000000{:02}}}",
                k % 250,
                k % 200,
                k % 100
            ),
            6 => format!(
                "{{s:{s},nested:{{r:[{{a:{k},b:\"x\"}},{{a:{},b:null}}],f:{k}.25,b:0x{:02x},ok:{}}}}}",
                k + 1,
                k % 256,
                k % 2 == 0
            ),
            7 => format!(
                "{{x:{x},s:{s},d:{}s,one:set[{k}],m1:map{{{k}:\"v\"}}}}",
                k % 60
            ),
            _ => format!("{{s:{s},k:{k}}}"),
        };
        let v = if uniform {
            format!("{{n:{},q:{}::port,{}", (k * 7919) % 1013, k % 50, &v[1..])
        } else if k % 9 == 8 {
            format!("{k}")
        } else {
            v
        };
        out.push_str(&v);
        out.push('\n');
    }
    out
}

/// A BSUP file of column frames of 700 values each, made by Go from the
/// SUP `sup`.
/// Values whose keys are named: a constant `c`, a few strings `d`, and
/// ports `p`, `q` and `r.a`, which Go's column writer makes const and dict
/// vectors in 700-value frames.
fn named_keys(n: usize) -> String {
    let mut out = String::from("type port=uint16\ntype nm=string\n");
    for k in 0..n {
        out += &format!(
            "{{c:\"a\"::nm,d:\"v{}\"::nm,p:80::port,q:{}::port,r:{{a:{}::port}}}}\n",
            k % 3,
            k % 5,
            k % 7
        );
    }
    out
}

fn bsup_file(go: &Go, name: &str, sup: &str) -> PathBuf {
    let file = go.tmp.path().join(format!("{name}.bsup"));
    let src = go.tmp.path().join(format!("{name}.sup"));
    std::fs::write(&src, sup).unwrap();
    let out = go.run(
        &go.bin,
        &[
            "-i",
            "sup",
            "-framecap",
            "700",
            "-f",
            "bsup",
            "-o",
            file.to_str().unwrap(),
            src.to_str().unwrap(),
        ],
        "",
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    file
}

#[test]
fn vector_loads() {
    // Rust loads BSUP read as vectors (dict, const, union, dynamic and
    // other vectors, in several batches) and Go reads the same as from its
    // own load of the file: the writer gathers frames from vectors.
    let Some(bin) = go_super() else { return };
    let go = Go::new(bin.clone());
    let (g, r) = (go.lake("g"), go.rust_lake("r"));
    let mixed = bsup_file(&go, "mixed", &mixed_vectors(5000, false));
    let uniform = bsup_file(&go, "uniform", &mixed_vectors(5000, true));
    let named = bsup_file(&go, "named", &named_keys(5000));
    type TableSpec<'a> = (&'a str, &'a [(&'a str, Which)], u64, u64, &'a Path);
    let tables: &[TableSpec] = &[
        ("x", &[("x", Which::Asc)], 1800, 300, &mixed),
        ("s", &[("s", Which::Desc)], 2000, 0, &mixed),
        ("ts", &[("ts", Which::Desc)], 100_000, 450, &mixed),
        ("p", &[("p", Which::Asc)], 1000, 1000, &mixed),
        ("none", &[], 1500, 400, &mixed),
        (
            "two",
            &[("s", Which::Asc), ("x", Which::Desc)],
            100_000,
            600,
            &mixed,
        ),
        // Single keys of one type, which sort natively.
        ("ndesc", &[("n", Which::Desc)], 1700, 500, &uniform),
        ("nasc", &[("n", Which::Asc)], 100_000, 500, &uniform),
        ("sasc", &[("s", Which::Asc)], 1200, 700, &uniform),
        ("qasc", &[("q", Which::Asc)], 1300, 700, &uniform),
        // Named keys read as const and dict vectors keep their names in
        // object min/max, as Go's comparator path keeps them.
        ("nc", &[("c", Which::Asc)], 1900, 500, &named),
        ("nd", &[("d", Which::Asc)], 1900, 500, &named),
        ("np", &[("p", Which::Desc)], 100_000, 500, &named),
        ("nq", &[("q", Which::Desc)], 1300, 500, &named),
        ("nr", &[("r.a", Which::Asc)], 1300, 500, &named),
    ];
    let db = r.local(no_pred());
    for (t, keys, oc, fc, file) in tables {
        create_both(&g, &r, t, keys, *oc, *fc);
        g.db(&["load", "-use", t, file.to_str().unwrap()]);
        let ctx = rctx();
        let id = db.table_id(&ctx, t).unwrap();
        let f = std::fs::File::open(file).unwrap();
        let mut reader = superdb_runtime::bsupio::Reader::new(
            &ctx,
            superdb_sio::anyio::Input::from_seekable(f),
            superdb_runtime::bsupio::Pushdown::default(),
        )
        .unwrap();
        db.load(&ctx, id, "main", &mut reader, &dm()).unwrap();
        let (gs, rs) = (g.state(t, "main"), r.state(t, "main"));
        assert_eq!(gs.values.len(), 5000, "table {t}");
        assert_eq!(gs.values, rs.values, "table {t}");
        assert_eq!(gs.objects, rs.objects, "table {t}");
    }
}

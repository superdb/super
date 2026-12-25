//! The Rust compiler against Go's on queries over an attached database
//! (PORT.md's `--diff-dag` for P4-5): Go's and Rust's `super db` each make a
//! lake with the same data, and for each query `$SUPER db compile -attach
//! <lake> -dag -f bsup` (plain, with `-O`, with `-P 2`, and with
//! `-describe`) must agree with the Rust compiler given its lake through
//! superdb-db's `Root`: the same DAG (or describe value) or the same error
//! message, once the IDs of Go's tables and commits are replaced by those of
//! Rust's.
//!
//! Go runs with `HOME` and the lake in a temporary directory.  Without
//! `$SUPER` the test reports that it skipped and passes.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use superdb::Value;
use superdb_compiler::compiler::{self, CatalogRef, Environment};
use superdb_compiler::{describe, parser};
use superdb_db::Root;
use superdb_db::storage::{Engine, FileSystem, Uri};

/// Rust's `super`.
const RUST: &str = env!("CARGO_BIN_EXE_super");

/// A `super` (Go's or Rust's) with `HOME` and a lake in a temporary directory.
struct Go {
    bin: PathBuf,
    tmp: tempfile::TempDir,
    /// Go's SUPER_FUSEINPUT.
    fuse_input: bool,
}

impl Go {
    fn new(bin: impl Into<PathBuf>) -> Go {
        let go = Go {
            bin: bin.into(),
            tmp: tempfile::tempdir().unwrap(),
            fuse_input: false,
        };
        std::fs::create_dir_all(go.home()).unwrap();
        let lake = go.lake();
        go.ok("", &["db", "init", "-q", lake.to_str().unwrap()]);
        go
    }

    fn home(&self) -> PathBuf {
        self.tmp.path().join("home")
    }

    fn lake(&self) -> PathBuf {
        self.tmp.path().join("lake")
    }

    fn run(&self, stdin: &str, args: &[&str]) -> Output {
        use std::io::Write;
        let mut child = Command::new(&self.bin)
            .args(args)
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env_remove("SUPER_DB")
            .env("SUPER_FUSEINPUT", if self.fuse_input { "1" } else { "" })
            .current_dir(self.tmp.path())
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

    fn ok(&self, stdin: &str, args: &[&str]) -> String {
        let out = self.run(stdin, args);
        assert!(
            out.status.success(),
            "super {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    /// `super db -attach <lake> args...`.
    fn db(&self, stdin: &str, args: &[&str]) -> String {
        let lake = self.lake();
        let mut all = vec!["db", "-attach", lake.to_str().unwrap()];
        all.extend_from_slice(args);
        self.ok(stdin, &all)
    }

    fn root(&self) -> Arc<Root> {
        let engine: Arc<dyn Engine> = Arc::new(FileSystem::new());
        Arc::new(Root::open(engine, Uri::File(self.lake())).unwrap())
    }

    /// The IDs of the lake's tables and of the tips of their branches, in
    /// the order of the names.
    fn ids(&self) -> Vec<String> {
        let q = "from :branches | sort table.name, branch.name \
                 | values f'{table.id}', f'{branch.commit}'";
        self.db("", &["-f", "line", "-c", q])
            .lines()
            .map(String::from)
            .collect()
    }

    /// `super db compile` of `query` in `mode`: Go's BSUP value or error.
    fn compile(&self, mode: Mode, query: &str) -> Result<Value, String> {
        let lake = self.lake();
        let mut args = vec![
            "db",
            "compile",
            "-attach",
            lake.to_str().unwrap(),
            "-dag",
            "-f",
            "bsup",
        ];
        match mode {
            Mode::Dag => {}
            Mode::Optimized => args.push("-O"),
            Mode::Parallel => args.extend(["-P", "2"]),
            Mode::Parallel3 => args.extend(["-P", "3"]),
            Mode::Describe => args.push("-describe"),
        }
        args.push(query);
        let out = self.run("", &args);
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned());
        }
        superdb::bsup::Reader::new(&out.stdout[..])
            .next_value()
            .map_err(|e| format!("reading Go's BSUP: {e}"))?
            .ok_or_else(|| "no value from Go".to_string())
    }
}

/// The IDs of Go's tables and commits with those of Rust's, both as UUIDs
/// and as bytes in hexadecimal.
struct Ids(Vec<(String, String)>);

impl Ids {
    fn new(go: &Go, rust: &Go) -> Ids {
        let (g, r) = (go.ids(), rust.ids());
        assert_eq!(g.len(), r.len());
        let pairs = g.into_iter().zip(r);
        Ids(pairs
            .flat_map(|(g, r)| [(g.replace('-', ""), r.replace('-', "")), (g, r)])
            .filter(|(g, _)| g.chars().any(|c| c != '0' && c != '-'))
            .collect())
    }

    fn to_go(&self, s: &str) -> String {
        self.0
            .iter()
            .fold(s.to_string(), |s, (g, r)| s.replace(r, g))
    }

    fn to_rust(&self, s: &str) -> String {
        self.0
            .iter()
            .fold(s.to_string(), |s, (g, r)| s.replace(g, r))
    }
}

#[derive(Clone, Copy, Debug)]
enum Mode {
    Dag,
    Optimized,
    Parallel,
    Parallel3,
    Describe,
}

const MODES: [Mode; 5] = [
    Mode::Dag,
    Mode::Optimized,
    Mode::Parallel,
    Mode::Parallel3,
    Mode::Describe,
];

/// The Rust compiler's value or error for `query` in `mode` on `root`.
fn rust_compile(root: &Arc<Root>, mode: Mode, query: &str) -> Result<Value, String> {
    rust_compile_env(root, mode, query, false)
}

fn rust_compile_env(
    root: &Arc<Root>,
    mode: Mode,
    query: &str,
    fuse_input: bool,
) -> Result<Value, String> {
    let env = Environment {
        db: Some(CatalogRef(root.clone())),
        fuse_input,
        ..Default::default()
    };
    let ast = parser::parse_text(query).map_err(|e| format!("{e}\n"))?;
    let mut main = compiler::analyze(&ast, &env, false).map_err(|e| format!("{e}\n"))?;
    let sctx = superdb::Context::new();
    match mode {
        Mode::Dag => {}
        Mode::Optimized => compiler::optimize(&mut main, &env, 0).map_err(|e| format!("{e}\n"))?,
        Mode::Parallel => compiler::optimize(&mut main, &env, 2).map_err(|e| format!("{e}\n"))?,
        Mode::Parallel3 => compiler::optimize(&mut main, &env, 3).map_err(|e| format!("{e}\n"))?,
        Mode::Describe => {
            let info = describe::analyze_dag(&main, &env).map_err(|e| format!("{e}\n"))?;
            return superdb::marshal::marshal(&sctx, &info).map_err(|e| e.to_string());
        }
    }
    main.to_value().map_err(|e| e.to_string())
}

/// Sorts the projections in `v`, which Go builds from a map and so emits
/// in random order (as in dag_corpus.rs).
fn sort_projections(v: &mut Value) {
    match v {
        Value::Record(fields) => {
            for (name, f) in fields.iter_mut() {
                if let (
                    "projection" | "type_projection" | "assert_projection",
                    Value::Array(_, vals),
                ) = (name.as_str(), &mut *f)
                {
                    vals.sort_by_cached_key(|v| v.to_string());
                } else {
                    sort_projections(f);
                }
            }
        }
        Value::Array(_, vals) | Value::Set(_, vals) => vals.iter_mut().for_each(sort_projections),
        Value::Union(_, x) => sort_projections(x),
        _ => {}
    }
}

/// Sorts the paths of every fork and the sources of a describe value in
/// `v`: Go lists the tables a glob or regexp matches in map order, which
/// varies from run to run, and Rust in name order (port/DIVERGENCES.md).
/// Used only for queries that match more than one table.
fn sort_fork_paths(v: &mut Value) {
    match v {
        Value::Record(fields) => {
            let is_fork = fields
                .iter()
                .any(|(n, f)| n == "kind" && *f == Value::String("ForkOp".into()));
            for (name, f) in fields.iter_mut() {
                sort_fork_paths(f);
                if (is_fork && name == "paths" || name == "sources")
                    && let Value::Array(_, vals) = f
                {
                    vals.sort_by_cached_key(|v| v.to_string());
                }
            }
        }
        Value::Array(_, vals) | Value::Set(_, vals) => vals.iter_mut().for_each(sort_fork_paths),
        Value::Union(_, x) => sort_fork_paths(x),
        _ => {}
    }
}

fn load(go: &Go, table: &str, data: &str) {
    go.db(data, &["load", "-q", "-use", table, "-"]);
}

/// Makes the lake the queries run on.
fn make_lake(go: &Go) {
    go.db("", &["create", "-q", "-orderby", "ts", "asc"]);
    go.db("", &["create", "-q", "-orderby", "ts:desc", "desc"]);
    go.db("", &["create", "-q", "-orderby", "host,ts", "multi"]);
    go.db("", &["create", "-q", "empty"]);
    go.db("", &["create", "-q", "-orderby", "id", "logs1"]);
    go.db("", &["create", "-q", "-orderby", "id", "logs2"]);
    load(go, "asc", "{ts:1,x:1} {ts:2,x:2}");
    load(go, "asc", "{ts:3,x:\"three\"}");
    go.db("", &["branch", "-q", "-use", "asc", "dev"]);
    load(go, "asc@dev", "{ts:4,y:4.5}");
    load(go, "desc", "{ts:1,s:\"a\"} {ts:5,s:\"b\"}");
    load(go, "multi", "{host:\"a\",ts:1} {host:\"b\",ts:2}");
    load(go, "logs1", "{id:1,msg:\"hi\"}");
    load(go, "logs2", "{id:2,msg:\"there\",n:1}");
    // The tables of the compiler ztests that need `super db`
    // (compiler/ztests and compiler/semantic/ztests), under the names
    // their queries use below.
    for args in [
        &["-orderby", "ts", "test"][..],
        &["-orderby", "s:asc", "tests"],
        &["-orderby", "a", "testa"],
        &["-orderby", "ts:asc", "ASC"],
        &["-orderby", "ts:desc", "DESC"],
        &["table"],
        &["-orderby", "ts", "table-ts"],
        &["foo.bar"],
        &["-orderby", "likes:desc", "people"],
        &["-orderby", "flavor:desc", "fruits"],
        &["sample"],
        &["Delta"],
    ] {
        let mut all = vec!["create", "-q"];
        all.extend_from_slice(args);
        go.db("", &all);
    }
    load(go, "foo.bar", "{a:1}");
    load(
        go,
        "people",
        "{name:\"morgan\",age:61,likes:\"tart\"} {name:\"quinn\",age:14,likes:\"sweet\",note:\"many kids enjoy sweets\"}",
    );
    load(
        go,
        "fruits",
        "{name:\"apple\",color:\"red\",flavor:\"tart\"} {name:\"dates\",color:\"brown\",flavor:\"sweet\",note:\"in season\"}",
    );
    load(
        go,
        "sample",
        "{ts:2020-04-21T22:40:30.06852324Z,s:\"Delta-rootstock\",v:1}",
    );
}

/// The queries, with `$COMMIT` for the commit at the tip of `asc`'s main
/// and `$TABLE` for `asc`'s ID.  Those marked true match more than one
/// table.
const QUERIES: &[(&str, bool)] = &[
    ("from asc", false),
    ("from asc@dev", false),
    ("from 'asc'@main", false),
    ("from asc@$COMMIT", false),
    ("from '$TABLE'", false),
    ("from \"$TABLE\"@dev", false),
    ("from desc", false),
    ("from multi", false),
    ("from empty", false),
    ("from nosuch", false),
    ("from asc@nosuch", false),
    ("from asc:objects", false),
    ("from asc@dev:objects", false),
    ("from asc@$COMMIT:objects", false),
    ("from asc:log", false),
    ("from asc:rawlog", false),
    ("from asc:partitions", false),
    ("from asc:branches", false),
    ("from asc:bogus", false),
    ("from :tables", false),
    ("from :branches", false),
    ("from :bogus", false),
    ("from asc | where ts > 1", false),
    ("from asc | where ts >= 2 and ts < 5", false),
    ("from asc | where 2 <= ts", false),
    ("from desc | where ts == 3", false),
    ("from desc | where ts > 1 or ts < 0", false),
    ("from multi | where host == \"a\"", false),
    ("from multi | where host == \"a\" and ts > 1", false),
    ("from empty | where ts > 1", false),
    ("from asc | where x == 1", false),
    ("from asc | where x == 2 | count()", false),
    ("from asc | where y > 1", false),
    ("from asc@dev | where y > 1", false),
    ("from asc | count() by ts", false),
    ("from asc | count() by x", false),
    ("from desc | sum(ts) by s", false),
    ("from asc | sort ts | head 2", false),
    ("from asc | sort ts desc", false),
    ("from desc | sort ts desc | head 1", false),
    ("from asc | put y:=1 | sort ts", false),
    ("from asc | fork (where ts > 1) (count())", false),
    ("from asc | fork (pass) (pass)", false),
    ("fork (from asc) (from desc) | put foo:=\"bar\"", false),
    ("from asc | values x", false),
    ("from asc | x", false),
    ("from asc | search x", false),
    ("from asc | from desc", false),
    ("from asc*", false),
    ("from logs*", true),
    ("from /^logs/", true),
    ("from /^logs1$/", false),
    ("from /nomatch/", false),
    ("from nomatch*", false),
    ("from logs* | count()", true),
    ("select * from asc", false),
    ("select ts from asc where ts > 1", false),
    ("select s, count(*) as c from desc group by s", false),
    ("select * from asc a join desc d on a.ts = d.ts", false),
    ("select * from asc order by ts", false),
    ("with t as (select * from multi) select * from t", false),
    ("values get(asc, 1)", false),
    ("values get(\"asc@dev\", 1)", false),
    ("values get(\"asc@$COMMIT\", 1)", false),
    ("values get(nosuch, 1)", false),
    ("values get(\"asc@nosuch\", 1)", false),
    ("values put(asc, {ts:9})", false),
    ("values put(asc, {ts:9}) | values deref(this)", false),
    ("values put(asc, {ts:\"a\"})", false),
    ("values put(\"asc@$COMMIT\", {ts:9})", false),
    ("values put(empty, {ts:9})", false),
    ("values deref(1)", false),
    ("values {ts:1} | load asc", false),
    (
        "values {ts:1} | load asc@dev (author me message msg meta m)",
        false,
    ),
    ("values {ts:1} | load asc (commit dev)", false),
    ("values {ts:1} | load '$TABLE'", false),
    ("values {ts:1} | load nosuch", false),
    ("let q = materialized (from asc) from q", false),
    (
        "type port = uint16 from asc | fork (output main) (values \"bar\" | output secondary)",
        false,
    ),
    ("from asc | sum(this)", false),
    ("from multi | put host:=1", false),
    ("from multi | rename h:=host", false),
    ("from multi | drop ts", false),
    ("from multi | count() by host", false),
    ("", false),
    // The compiler ztests' queries (tables renamed where two tests use
    // one name with different sort keys).
    ("values (from test@main:objects)", false),
    ("values (from :tables)", false),
    ("values (from test:branches)", false),
    ("values (from test)", false),
    ("const TABLE = \"test\" from f\"{TABLE}\"", false),
    ("const TABLE = 3.14 from f\"{TABLE}\"", false),
    ("const FILE = 127.0.0.1 from f\"{FILE}\"", false),
    ("const URL = true from f\"{URL}\"", false),
    ("from foo.bar", false),
    (
        "from fruits | join (from people) on left.flavor=right.likes | values {...left,eater:right.name} | sort name",
        false,
    ),
    (
        "from sample | s==\"Delta-rootstock\" | load Delta@main (author \"Diane\")",
        false,
    ),
    ("from test | count() by y", false),
    ("from test | count()", false),
    ("from tests | union(s) by n:=len(s)", false),
    (
        "from test | where true | join (from test | where true) on left.a=right.b",
        false,
    ),
    ("from ASC | cut x:=ts,ts:=1", false),
    ("from DESC | cut x:=ts,ts:=1", false),
    ("from test | x==1", false),
    ("from testa | sort | head", false),
    ("from testa | sort a | head 3", false),
    ("from testa | sort b | tail 3", false),
    ("from testa | top", false),
    ("from testa | top 3 a", false),
    ("from testa | top 3 b desc", false),
    (
        "from test | cut ts, y, z | put x := y | rename y := z",
        false,
    ),
    ("from test | cut ts, foo:=x | uniq", false),
    ("from test | drop x | uniq", false),
    ("from test | count() by y, ts:=bucket(ts, 1h)", false),
    ("from test | put x:=y | countdistinct(x) by y | uniq", false),
    ("from test | put x:=foo | rename foo:=boo | uniq", false),
    ("from test | put a:=1 | tail", false),
    ("from test | sort | uniq", false),
    ("from test | sort x | uniq", false),
    ("from test | uniq", false),
    ("from test | values {ts:ts,x:y}", false),
    ("from test | values {ts:ts,x:y} | sort ts", false),
    ("select ts, x from test", false),
    ("from test | values {y:ts} | sort y", false),
    ("from test | values {...this,x:1}", false),
    ("from test | values {ts:ts}, {ts:ts}", false),
    ("from 'table-ts' | x=='hello' or x==1.0 | values a", false),
    ("from 'table-ts' | x > 1 and y <= 1.0", false),
    ("from 'table-ts' | x=='hello' or x!=1.0", false),
    ("from table", false),
    // Go's describe panics on these (port/DIVERGENCES.md).
    ("from asc | switch ts case 1 (pass) case 2 (pass)", false),
    (
        "from asc | switch ts case 1 (count() by x | output a) case 2 (sort ts desc | output b)",
        false,
    ),
    (
        "fork (values 1 | output a) (values 2 | output a) (values 3 | output b) (values 4 | output b)",
        false,
    ),
];

/// Queries on which Go panics and Rust doesn't (port/DIVERGENCES.md),
/// with their modes and a part of Rust's value.
const GO_PANICS: &[(&str, &str, &str)] = &[
    (
        "Describe",
        "from asc | switch ts case 1 (count() by x | output a) case 2 (sort ts desc | output b)",
        "{name:\"a\",aggregation_keys:[[\"x\"]],sort:[]::[{order:string,path:[string]}]},{name:\"b\",aggregation_keys:[]::[[string]],sort:[{order:\"desc\",path:[\"ts\"]}]}",
    ),
    (
        "Describe",
        "from asc | switch ts case 1 (pass) case 2 (pass)",
        "channels:[{name:\"main\",aggregation_keys:[]::[[string]],sort:[]",
    ),
    (
        "Describe",
        "fork (values 1 | output a) (values 2 | output a) (values 3 | output b) (values 4 | output b)",
        "{name:\"b\",aggregation_keys:[]::[[string]],sort:[]",
    ),
    (
        "Describe",
        "from tests | union(s) by n:=len(s)",
        "aggregation_keys:[[\"n\"]]",
    ),
    (
        "Describe",
        "from test | count() by y, ts:=bucket(ts, 1h)",
        "aggregation_keys:[[\"y\"],[\"ts\"]]",
    ),
];

#[test]
fn db_dags_match_go() {
    let Some(bin) = std::env::var_os("SUPER").map(PathBuf::from) else {
        eprintln!("SKIPPED dag_db::db_dags_match_go: SUPER is not set");
        return;
    };
    let (go, rust) = (Go::new(bin), Go::new(RUST));
    make_lake(&go);
    make_lake(&rust);
    let ids = Ids::new(&go, &rust);
    let root = rust.root();
    let table = root.table_id("asc").unwrap();
    let commit = root.commit_object(table, "main").unwrap();
    let mut mismatches = Vec::new();
    let mut same = 0;
    let mut errors = 0;
    for (q, multi) in QUERIES {
        let q = q
            .replace("$COMMIT", &commit.to_string())
            .replace("$TABLE", &table.to_string());
        for mode in MODES {
            let g = go
                .compile(mode, &ids.to_go(&q))
                .map_err(|e| ids.to_rust(&e));
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                rust_compile(&root, mode, &q)
            }))
            .unwrap_or_else(|_| Err("Rust panicked".into()));
            match (g, r) {
                (Ok(mut g), Ok(mut r)) => {
                    sort_projections(&mut g);
                    sort_projections(&mut r);
                    if *multi {
                        sort_fork_paths(&mut g);
                        sort_fork_paths(&mut r);
                    }
                    let (g, r) = (ids.to_rust(&g.to_string()), r.to_string());
                    if g == r {
                        same += 1;
                    } else {
                        mismatches.push(format!(
                            "{mode:?} {q:?}: different values\n  go:   {g}\n  rust: {r}"
                        ));
                    }
                }
                (Err(g), Err(r)) if g == r => {
                    if std::env::var_os("DAG_DB_VERBOSE").is_some() {
                        eprintln!("same error: {mode:?} {q:?}: {g:?}");
                    }
                    errors += 1
                }
                (Err(g), Ok(r))
                    if g.starts_with("panic:")
                        && GO_PANICS.iter().any(|(m, pq, want)| {
                            *m == format!("{mode:?}") && *pq == q && r.to_string().contains(want)
                        }) =>
                {
                    errors += 1
                }
                (Err(g), r) if g.starts_with("panic:") => {
                    mismatches.push(format!(
                        "{mode:?} {q:?}: Go panics: {}\n  rust: {r:?}",
                        g.lines().next().unwrap()
                    ));
                }
                (g, r) => mismatches.push(format!("{mode:?} {q:?}:\n  go:   {g:?}\n  rust: {r:?}")),
            }
        }
    }
    eprintln!(
        "dag_db: {} comparisons: {same} same values, {errors} same errors, {} mismatches",
        QUERIES.len() * MODES.len(),
        mismatches.len()
    );
    assert!(same > 0);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// Rust lists the tables a glob matches in name order (Go in map order).
#[test]
fn glob_tables_in_name_order() {
    let go = Go::new(RUST);
    for name in ["t3", "t1", "t2"] {
        go.db("", &["create", "-q", name]);
    }
    let root = go.root();
    let ids: Vec<String> = ["t1", "t2", "t3"]
        .iter()
        .map(|n| root.table_id(n).unwrap().to_string())
        .collect();
    let v = rust_compile(&root, Mode::Dag, "from t*")
        .unwrap()
        .to_string();
    let pos: Vec<usize> = ids.iter().map(|id| v.find(id.as_str()).unwrap()).collect();
    assert!(pos.windows(2).all(|w| w[0] < w[1]), "{v}");
}

/// With SUPER_FUSEINPUT, a fuse follows each table scan
/// (compiler/semantic/ztests/super_fuseinput.yaml).
#[test]
fn fuse_input_matches_go() {
    let Some(bin) = std::env::var_os("SUPER").map(PathBuf::from) else {
        eprintln!("SKIPPED dag_db::fuse_input_matches_go: SUPER is not set");
        return;
    };
    let (mut go, rust) = (Go::new(bin), Go::new(RUST));
    for lake in [&go, &rust] {
        lake.db("", &["create", "-q", "table"]);
        lake.db("", &["create", "-q", "-orderby", "ts", "t2"]);
        load(lake, "t2", "{ts:1}");
    }
    let ids = Ids::new(&go, &rust);
    go.fuse_input = true;
    let root = rust.root();
    for q in [
        "from table",
        "from t2 | where ts > 1",
        "fork (from table) (from t2)",
    ] {
        for mode in MODES {
            let g = go.compile(mode, q).map(|mut v| {
                sort_projections(&mut v);
                ids.to_rust(&v.to_string())
            });
            let r = rust_compile_env(&root, mode, q, true).map(|mut v| {
                sort_projections(&mut v);
                v.to_string()
            });
            assert_eq!(g, r, "{mode:?} {q:?}");
        }
    }
}

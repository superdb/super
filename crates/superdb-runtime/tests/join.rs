//! Joins on the Rust runtime checked against Go's `super`.
//!
//! Each case joins two files, L.sup and R.sup.  Its query is compiled by
//! Go (`super compile`, as the ztest runner does) and run on the Rust
//! runtime, and its output is compared with Go running the query itself.
//! A join's output order depends on which side ends first (the side it
//! builds its table from), so outputs are compared as sorted lines.
//!
//! Every case must succeed in Go.  Cases where the port fixes a Go bug
//! give their expected output (see [`DIVERGENT`]).
//!
//! These tests need Go's `super`: set SUPER to its path.  Without it,
//! they pass without checking anything.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_vector::{to_values, unlabel};

/// Rows with keys of mixed types (int64, float64, int32, string, null,
/// arrays, records, a missing key), duplicate keys, and deep values.
const L: &str = r#"{k:1,a:1}
{k:1.,a:2}
{k:"1",a:3}
{a:4}
{k:null,a:5}
{k:[1,2],a:6}
{k:1,a:7}
{k:{x:{y:[{z:1}]}},a:8}
{k:2,a:9}
{k:1::int32,a:10}
"#;

const R: &str = r#"{k:1.,b:1}
{k:1,b:2}
{k:null,b:3}
{k:[1,2],b:4}
{b:5}
{k:1::int32,b:6}
{k:1,b:7}
{k:{x:{y:[{z:1}]}},b:8}
{k:3,b:9}
{k:"x",b:10}
"#;

/// Inputs of one type each, for SQL, whose checker needs static types.
const LS: &str = r#"{k:1,a:1}
{k:2,a:2}
{k:2,a:3}
{k:4,a:4}
{k:5,a:5}
"#;

const RS: &str = r#"{k:2,b:1}
{k:3,b:2}
{k:6,b:3}
{k:5,b:4}
{k:5,b:5}
"#;

/// Option keys, which match keys equal to their payloads (a none only a
/// none), union keys, named or not, which match their members' values,
/// and super values.
const LO: &str = r#"{id:1,x?:1,z:5}
{id:2,x?:none::int64,z:5}
{id:3,x?:3,z:6}
type foo = int64|string
{id:4,x:1::foo,z:5}
{id:5,x:"s"::foo,z:5}
{id:6,x:2::(int64|string),z:7}
"#;

const RO: &str = r#"{y:1,w:5}
{y?:none::int64,w:5}
{y:3,w:6}
{y:"s",w:5}
{y:2,w:8}
"#;

/// (query, L, R, dynamic).
const CASES: &[(&str, &str, &str, bool)] = &[
    // Pipe joins: hash joins on an equality, nested loop joins otherwise.
    (
        "from L.sup | inner join (from R.sup) on left.k=right.k",
        L,
        R,
        true,
    ),
    (
        "from L.sup | left join (from R.sup) on left.k=right.k",
        L,
        R,
        true,
    ),
    (
        "from L.sup | right join (from R.sup) on left.k=right.k",
        L,
        R,
        true,
    ),
    (
        "from L.sup | anti join (from R.sup) on left.k=right.k",
        L,
        R,
        true,
    ),
    (
        "from L.sup | join (from R.sup) on left.k=right.k",
        L,
        R,
        true,
    ),
    (
        "from L.sup | inner join (from R.sup) on left.a<right.b",
        L,
        R,
        true,
    ),
    (
        "from L.sup | left join (from R.sup) on left.a>right.b",
        L,
        R,
        true,
    ),
    (
        "from L.sup | right join (from R.sup) on left.a>right.b",
        L,
        R,
        true,
    ),
    (
        "from L.sup | anti join (from R.sup) on left.a>right.b",
        L,
        R,
        true,
    ),
    (
        "from L.sup | inner join (from R.sup) on left.a==right.b or left.a<right.b",
        L,
        R,
        true,
    ),
    ("from L.sup | cross join (from R.sup)", L, R, true),
    // Several keys, combined into one tuple key.
    (
        "from L.sup | join (from R.sup) on left.k=right.k and left.a=right.b",
        L,
        R,
        true,
    ),
    (
        "from L.sup | left join (from R.sup) on left.k=right.k and left.a=right.b",
        L,
        R,
        true,
    ),
    ("from L.sup | join (from R.sup) using (k)", L, R, true),
    ("from L.sup | left join (from R.sup) using (k)", L, R, true),
    // Keys of expressions.
    (
        "from L.sup | join (from R.sup) on left.a=right.b",
        L,
        R,
        true,
    ),
    (
        "from L.sup | join (from R.sup) on left.k.x=right.k.x",
        L,
        R,
        true,
    ),
    // An empty side.
    (
        "from L.sup | left join (from R.sup) on left.k=right.k",
        L,
        "",
        true,
    ),
    (
        "from L.sup | right join (from R.sup) on left.k=right.k",
        L,
        "",
        true,
    ),
    (
        "from L.sup | anti join (from R.sup) on left.k=right.k",
        L,
        "",
        true,
    ),
    (
        "from L.sup | inner join (from R.sup) on left.k=right.k",
        "",
        R,
        true,
    ),
    (
        "from L.sup | left join (from R.sup) on left.a<right.b",
        L,
        "",
        true,
    ),
    (
        "from L.sup | right join (from R.sup) on left.a<right.b",
        "",
        R,
        true,
    ),
    ("from L.sup | cross join (from R.sup)", L, "", true),
    // Options and unions.
    (
        "from L.sup | left join (from R.sup) on left.x=right.y",
        LO,
        RO,
        true,
    ),
    (
        "from L.sup | right join (from R.sup) on left.x=right.y",
        LO,
        RO,
        true,
    ),
    (
        "from L.sup | anti join (from R.sup) on left.x=right.y",
        LO,
        RO,
        true,
    ),
    (
        "from L.sup | left join (from R.sup) on left.x=right.y and left.z=right.w",
        LO,
        RO,
        true,
    ),
    (
        "from L.sup | join (from R.sup) on {a:left.x}={a:right.y}",
        LO,
        RO,
        true,
    ),
    (
        "from L.sup | join (from R.sup) on left.x==right.y",
        LO,
        RO,
        true,
    ),
    // SQL joins.
    (
        "select * from L.sup l join R.sup r on l.k=r.k",
        LS,
        RS,
        false,
    ),
    (
        "select * from L.sup l left join R.sup r on l.k=r.k",
        LS,
        RS,
        false,
    ),
    (
        "select * from L.sup l right join R.sup r on l.k=r.k",
        LS,
        RS,
        false,
    ),
    (
        "select * from L.sup l join R.sup r using (k)",
        LS,
        RS,
        false,
    ),
    (
        "select * from L.sup l left join R.sup r using (k)",
        LS,
        RS,
        false,
    ),
    (
        "select * from L.sup l join R.sup r on l.k<r.k",
        LS,
        RS,
        false,
    ),
    (
        "select * from L.sup l left join R.sup r on l.k>r.k",
        LS,
        RS,
        false,
    ),
    ("select * from L.sup l cross join R.sup r", LS, RS, false),
    (
        "select * from L.sup l, R.sup r where l.k=r.k",
        LS,
        RS,
        false,
    ),
    (
        "select l.a from L.sup l anti join R.sup r on l.k=r.k",
        LS,
        RS,
        false,
    ),
    (
        "select * from L.sup l full join R.sup r on l.k=r.k",
        LS,
        RS,
        false,
    ),
    (
        "select * from L.sup l full join R.sup r on l.k>r.k",
        LS,
        RS,
        false,
    ),
];

/// Cases whose expected output differs from Go's because the port fixes
/// a Go bug (see DIVERGENCES.md): (query, sorted expected lines).
const DIVERGENT: &[(&str, &[&str])] = &[
    // Go's full joins drop the unmatched rows of one side (hash join) or
    // both (nested loop join).
    (
        "select * from L.sup l full join R.sup r on l.k=r.k",
        &[
            "{k:1,a:1,k_1:null,b:null}",
            "{k:2,a:2,k_1:2,b:1}",
            "{k:2,a:3,k_1:2,b:1}",
            "{k:4,a:4,k_1:null,b:null}",
            "{k:5,a:5,k_1:5,b:4}",
            "{k:5,a:5,k_1:5,b:5}",
            "{k:null,a:null,k_1:3,b:2}",
            "{k:null,a:null,k_1:6,b:3}",
        ],
    ),
    (
        "select * from L.sup l full join R.sup r on l.k>r.k",
        &[
            "{k:1,a:1,k_1:null,b:null}",
            "{k:2,a:2,k_1:null,b:null}",
            "{k:2,a:3,k_1:null,b:null}",
            "{k:4,a:4,k_1:2,b:1}",
            "{k:4,a:4,k_1:3,b:2}",
            "{k:5,a:5,k_1:2,b:1}",
            "{k:5,a:5,k_1:3,b:2}",
            "{k:null,a:null,k_1:5,b:4}",
            "{k:null,a:null,k_1:5,b:5}",
            "{k:null,a:null,k_1:6,b:3}",
        ],
    ),
    // Go's hash join matches only keys of the same type and matches missing
    // keys.
    (
        "from L.sup | inner join (from R.sup) on left.k=right.k",
        &[
            "{left:{k:1,a:1},right:{k:1,b:2}}",
            "{left:{k:1,a:1},right:{k:1,b:7}}",
            "{left:{k:1,a:1},right:{k:1.,b:1}}",
            "{left:{k:1,a:1},right:{k:1::int32,b:6}}",
            "{left:{k:1,a:7},right:{k:1,b:2}}",
            "{left:{k:1,a:7},right:{k:1,b:7}}",
            "{left:{k:1,a:7},right:{k:1.,b:1}}",
            "{left:{k:1,a:7},right:{k:1::int32,b:6}}",
            "{left:{k:1.,a:2},right:{k:1,b:2}}",
            "{left:{k:1.,a:2},right:{k:1,b:7}}",
            "{left:{k:1.,a:2},right:{k:1.,b:1}}",
            "{left:{k:1.,a:2},right:{k:1::int32,b:6}}",
            "{left:{k:1::int32,a:10},right:{k:1,b:2}}",
            "{left:{k:1::int32,a:10},right:{k:1,b:7}}",
            "{left:{k:1::int32,a:10},right:{k:1.,b:1}}",
            "{left:{k:1::int32,a:10},right:{k:1::int32,b:6}}",
            "{left:{k:[1,2],a:6},right:{k:[1,2],b:4}}",
            "{left:{k:{x:{y:[{z:1}]}},a:8},right:{k:{x:{y:[{z:1}]}},b:8}}",
        ],
    ),
    (
        "from L.sup | left join (from R.sup) on left.k=right.k",
        &[
            "{left:{a:4}}",
            "{left:{k:\"1\",a:3}}",
            "{left:{k:1,a:1},right:{k:1,b:2}}",
            "{left:{k:1,a:1},right:{k:1,b:7}}",
            "{left:{k:1,a:1},right:{k:1.,b:1}}",
            "{left:{k:1,a:1},right:{k:1::int32,b:6}}",
            "{left:{k:1,a:7},right:{k:1,b:2}}",
            "{left:{k:1,a:7},right:{k:1,b:7}}",
            "{left:{k:1,a:7},right:{k:1.,b:1}}",
            "{left:{k:1,a:7},right:{k:1::int32,b:6}}",
            "{left:{k:1.,a:2},right:{k:1,b:2}}",
            "{left:{k:1.,a:2},right:{k:1,b:7}}",
            "{left:{k:1.,a:2},right:{k:1.,b:1}}",
            "{left:{k:1.,a:2},right:{k:1::int32,b:6}}",
            "{left:{k:1::int32,a:10},right:{k:1,b:2}}",
            "{left:{k:1::int32,a:10},right:{k:1,b:7}}",
            "{left:{k:1::int32,a:10},right:{k:1.,b:1}}",
            "{left:{k:1::int32,a:10},right:{k:1::int32,b:6}}",
            "{left:{k:2,a:9}}",
            "{left:{k:[1,2],a:6},right:{k:[1,2],b:4}}",
            "{left:{k:null,a:5}}",
            "{left:{k:{x:{y:[{z:1}]}},a:8},right:{k:{x:{y:[{z:1}]}},b:8}}",
        ],
    ),
    (
        "from L.sup | right join (from R.sup) on left.k=right.k",
        &[
            "{left:{k:1,a:1},right:{k:1,b:2}}",
            "{left:{k:1,a:1},right:{k:1,b:7}}",
            "{left:{k:1,a:1},right:{k:1.,b:1}}",
            "{left:{k:1,a:1},right:{k:1::int32,b:6}}",
            "{left:{k:1,a:7},right:{k:1,b:2}}",
            "{left:{k:1,a:7},right:{k:1,b:7}}",
            "{left:{k:1,a:7},right:{k:1.,b:1}}",
            "{left:{k:1,a:7},right:{k:1::int32,b:6}}",
            "{left:{k:1.,a:2},right:{k:1,b:2}}",
            "{left:{k:1.,a:2},right:{k:1,b:7}}",
            "{left:{k:1.,a:2},right:{k:1.,b:1}}",
            "{left:{k:1.,a:2},right:{k:1::int32,b:6}}",
            "{left:{k:1::int32,a:10},right:{k:1,b:2}}",
            "{left:{k:1::int32,a:10},right:{k:1,b:7}}",
            "{left:{k:1::int32,a:10},right:{k:1.,b:1}}",
            "{left:{k:1::int32,a:10},right:{k:1::int32,b:6}}",
            "{left:{k:[1,2],a:6},right:{k:[1,2],b:4}}",
            "{left:{k:{x:{y:[{z:1}]}},a:8},right:{k:{x:{y:[{z:1}]}},b:8}}",
            "{right:{b:5}}",
            "{right:{k:\"x\",b:10}}",
            "{right:{k:3,b:9}}",
            "{right:{k:null,b:3}}",
        ],
    ),
    (
        "from L.sup | anti join (from R.sup) on left.k=right.k",
        &[
            "{left:{a:4}}",
            "{left:{k:\"1\",a:3}}",
            "{left:{k:2,a:9}}",
            "{left:{k:null,a:5}}",
        ],
    ),
    (
        "from L.sup | join (from R.sup) on left.k=right.k",
        &[
            "{left:{k:1,a:1},right:{k:1,b:2}}",
            "{left:{k:1,a:1},right:{k:1,b:7}}",
            "{left:{k:1,a:1},right:{k:1.,b:1}}",
            "{left:{k:1,a:1},right:{k:1::int32,b:6}}",
            "{left:{k:1,a:7},right:{k:1,b:2}}",
            "{left:{k:1,a:7},right:{k:1,b:7}}",
            "{left:{k:1,a:7},right:{k:1.,b:1}}",
            "{left:{k:1,a:7},right:{k:1::int32,b:6}}",
            "{left:{k:1.,a:2},right:{k:1,b:2}}",
            "{left:{k:1.,a:2},right:{k:1,b:7}}",
            "{left:{k:1.,a:2},right:{k:1.,b:1}}",
            "{left:{k:1.,a:2},right:{k:1::int32,b:6}}",
            "{left:{k:1::int32,a:10},right:{k:1,b:2}}",
            "{left:{k:1::int32,a:10},right:{k:1,b:7}}",
            "{left:{k:1::int32,a:10},right:{k:1.,b:1}}",
            "{left:{k:1::int32,a:10},right:{k:1::int32,b:6}}",
            "{left:{k:[1,2],a:6},right:{k:[1,2],b:4}}",
            "{left:{k:{x:{y:[{z:1}]}},a:8},right:{k:{x:{y:[{z:1}]}},b:8}}",
        ],
    ),
    (
        "from L.sup | join (from R.sup) on left.k=right.k and left.a=right.b",
        &[
            "{left:{k:1,a:1},right:{k:1.,b:1}}",
            "{left:{k:1,a:7},right:{k:1,b:7}}",
            "{left:{k:1.,a:2},right:{k:1,b:2}}",
            "{left:{k:{x:{y:[{z:1}]}},a:8},right:{k:{x:{y:[{z:1}]}},b:8}}",
        ],
    ),
    (
        "from L.sup | left join (from R.sup) on left.k=right.k and left.a=right.b",
        &[
            "{left:{a:4}}",
            "{left:{k:\"1\",a:3}}",
            "{left:{k:1,a:1},right:{k:1.,b:1}}",
            "{left:{k:1,a:7},right:{k:1,b:7}}",
            "{left:{k:1.,a:2},right:{k:1,b:2}}",
            "{left:{k:1::int32,a:10}}",
            "{left:{k:2,a:9}}",
            "{left:{k:[1,2],a:6}}",
            "{left:{k:null,a:5}}",
            "{left:{k:{x:{y:[{z:1}]}},a:8},right:{k:{x:{y:[{z:1}]}},b:8}}",
        ],
    ),
    (
        "from L.sup | join (from R.sup) using (k)",
        &[
            "{left:{k:1,a:1},right:{k:1,b:2}}",
            "{left:{k:1,a:1},right:{k:1,b:7}}",
            "{left:{k:1,a:1},right:{k:1.,b:1}}",
            "{left:{k:1,a:1},right:{k:1::int32,b:6}}",
            "{left:{k:1,a:7},right:{k:1,b:2}}",
            "{left:{k:1,a:7},right:{k:1,b:7}}",
            "{left:{k:1,a:7},right:{k:1.,b:1}}",
            "{left:{k:1,a:7},right:{k:1::int32,b:6}}",
            "{left:{k:1.,a:2},right:{k:1,b:2}}",
            "{left:{k:1.,a:2},right:{k:1,b:7}}",
            "{left:{k:1.,a:2},right:{k:1.,b:1}}",
            "{left:{k:1.,a:2},right:{k:1::int32,b:6}}",
            "{left:{k:1::int32,a:10},right:{k:1,b:2}}",
            "{left:{k:1::int32,a:10},right:{k:1,b:7}}",
            "{left:{k:1::int32,a:10},right:{k:1.,b:1}}",
            "{left:{k:1::int32,a:10},right:{k:1::int32,b:6}}",
            "{left:{k:[1,2],a:6},right:{k:[1,2],b:4}}",
            "{left:{k:{x:{y:[{z:1}]}},a:8},right:{k:{x:{y:[{z:1}]}},b:8}}",
        ],
    ),
    (
        "from L.sup | left join (from R.sup) using (k)",
        &[
            "{left:{a:4}}",
            "{left:{k:\"1\",a:3}}",
            "{left:{k:1,a:1},right:{k:1,b:2}}",
            "{left:{k:1,a:1},right:{k:1,b:7}}",
            "{left:{k:1,a:1},right:{k:1.,b:1}}",
            "{left:{k:1,a:1},right:{k:1::int32,b:6}}",
            "{left:{k:1,a:7},right:{k:1,b:2}}",
            "{left:{k:1,a:7},right:{k:1,b:7}}",
            "{left:{k:1,a:7},right:{k:1.,b:1}}",
            "{left:{k:1,a:7},right:{k:1::int32,b:6}}",
            "{left:{k:1.,a:2},right:{k:1,b:2}}",
            "{left:{k:1.,a:2},right:{k:1,b:7}}",
            "{left:{k:1.,a:2},right:{k:1.,b:1}}",
            "{left:{k:1.,a:2},right:{k:1::int32,b:6}}",
            "{left:{k:1::int32,a:10},right:{k:1,b:2}}",
            "{left:{k:1::int32,a:10},right:{k:1,b:7}}",
            "{left:{k:1::int32,a:10},right:{k:1.,b:1}}",
            "{left:{k:1::int32,a:10},right:{k:1::int32,b:6}}",
            "{left:{k:2,a:9}}",
            "{left:{k:[1,2],a:6},right:{k:[1,2],b:4}}",
            "{left:{k:null,a:5}}",
            "{left:{k:{x:{y:[{z:1}]}},a:8},right:{k:{x:{y:[{z:1}]}},b:8}}",
        ],
    ),
    (
        "from L.sup | join (from R.sup) on left.k.x=right.k.x",
        &["{left:{k:{x:{y:[{z:1}]}},a:8},right:{k:{x:{y:[{z:1}]}},b:8}}"],
    ),
    (
        "from L.sup | join (from R.sup) on {a:left.x}={a:right.y}",
        &[
            "type foo=int64|string",
            "{left:{id:2,x?:none::int64,z:5},right:{y?:none::int64,w:5}}",
            "{left:{id:4,x:1::foo,z:5},right:{y:1,w:5}}",
            "{left:{id:5,x:\"s\"::foo,z:5},right:{y:\"s\",w:5}}",
            "{left:{id:6,x:2::(int64|string),z:7},right:{y:2,w:8}}",
        ],
    ),
];

fn go_super() -> Option<PathBuf> {
    std::env::var_os("SUPER")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// A directory holding L.sup and R.sup, removed when dropped.
struct Dir(PathBuf);

impl Dir {
    fn new(l: &str, r: &str) -> Dir {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("superdb-join-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("L.sup"), l).unwrap();
        std::fs::write(dir.join("R.sup"), r).unwrap();
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs `super` with `args` in `dir`.  Returns its standard output or, if
/// it fails, its standard error in `Err`.
fn run_go(sup: &Path, dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let mut child = Command::new(sup)
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("running super");
    drop(child.stdin.take().unwrap().write_all(b""));
    let out = child.wait_with_output().unwrap();
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim_end().to_string());
    }
    Ok(out.stdout)
}

/// Runs `main` on the Rust runtime with L.sup and R.sup holding `l` and
/// `r`.
fn run_rust(main: &dag::Main, l: &str, r: &str) -> Result<Vec<String>, String> {
    let mut env = Environment::new();
    env.add_source("L.sup", l.as_bytes().to_vec());
    env.add_source("R.sup", r.as_bytes().to_vec());
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let mut q = Query::new(&rctx, Arc::new(env), main).map_err(|e| e.to_string())?;
    let mut f = superdb::sup::Formatter::new();
    let mut out = Vec::new();
    while let Some(vec) = q.pull(false).map_err(|e| e.to_string())? {
        if let (Some(vec), _) = unlabel(&vec) {
            for v in to_values(vec).map_err(|e| e.to_string())? {
                out.extend(f.format(&v).lines().map(String::from));
            }
        }
    }
    Ok(out)
}

fn sorted(mut lines: Vec<String>) -> Vec<String> {
    lines.sort();
    lines
}

fn check(sup: &Path, query: &str, l: &str, r: &str, dynamic: bool) -> Result<(), String> {
    let ctx = format!("query: {query}\nL: {l}\nR: {r}");
    let dir = Dir::new(l, r);
    let mode: &[&str] = if dynamic { &["-dynamic"] } else { &[] };
    let run: Vec<&str> = mode.iter().copied().chain(["-s", "-c", query]).collect();
    let go = run_go(sup, &dir.0, &run).map_err(|e| format!("Go fails: {e}\n{ctx}"))?;
    let go = sorted(
        String::from_utf8(go)
            .unwrap()
            .lines()
            .map(String::from)
            .collect(),
    );
    let compile: Vec<&str> = ["compile", "-dag", "-O", "-P", "1"]
        .into_iter()
        .chain(mode.iter().copied())
        .chain(["-f", "bsup", query])
        .collect();
    let bsup =
        run_go(sup, &dir.0, &compile).map_err(|e| format!("Go fails to compile: {e}\n{ctx}"))?;
    let main = dag::Main::from_bsup(&bsup).expect("reading DAG");
    let got = run_rust(&main, l, r).map(sorted);
    let want = match DIVERGENT.iter().find(|(q, _)| *q == query) {
        Some((_, want)) => want.iter().map(|s| s.to_string()).collect(),
        None => go.clone(),
    };
    match got {
        Ok(got) if got == want => Ok(()),
        got => Err(format!(
            "{ctx}\nwant: {want:#?}\ngot:  {got:#?}\nGo:   {go:#?}"
        )),
    }
}

#[test]
fn joins_match_go() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set: skipping");
        return;
    };
    let next = AtomicUsize::new(0);
    let failures = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                while let Some(&(q, l, r, dynamic)) =
                    CASES.get(next.fetch_add(1, Ordering::Relaxed))
                {
                    if let Err(e) = check(&sup, q, l, r, dynamic) {
                        failures.lock().unwrap().push(e);
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Go's full joins really do differ, so the divergent cases check
/// something.
#[test]
fn divergent_cases_differ_from_go() {
    let Some(sup) = go_super() else {
        return;
    };
    for (query, want) in DIVERGENT {
        let dir = Dir::new(LS, RS);
        let go = run_go(&sup, &dir.0, &["-s", "-c", query]).unwrap();
        let go = sorted(
            String::from_utf8(go)
                .unwrap()
                .lines()
                .map(String::from)
                .collect(),
        );
        let want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
        assert_ne!(go, want, "{query}");
    }
}

/// Compiles `query` to a DAG with Go (`-dynamic`).  Compiling runs no
/// query, so it can't hang as running one can.
fn compile_dynamic(sup: &Path, query: &str) -> Arc<dag::Main> {
    let dir = Dir::new("", "");
    let args = [
        "compile", "-dag", "-O", "-P", "1", "-dynamic", "-f", "bsup", query,
    ];
    let bsup = run_go(sup, &dir.0, &args).unwrap_or_else(|e| panic!("{query}: {e}"));
    Arc::new(dag::Main::from_bsup(&bsup).expect("reading DAG"))
}

/// Joins over both branches of one fork (PORT.md's pullRace case), on an
/// input that spans many batches, so the fork's router feeds both sides
/// of the join at once.  Without the race, the join would read one side
/// to its end while the router waits to send to the other, and hang.
///
/// The outputs are computed here (and match Go's), but Go doesn't run
/// these queries, since it can hang on them (it hung on the `head 1` case
/// for over 35 minutes under load).
#[test]
fn joins_over_one_fork() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set: skipping");
        return;
    };
    const N: usize = 300_000;
    let input: String = (0..N).map(|i| format!("{{x:{i}}}\n")).collect();
    let cases = [
        (
            "fork (pass) (pass) | join on left.x=right.x | count()",
            "300000",
        ),
        (
            "fork (pass) (where x>=250000) | join on left.x=right.x | count()",
            "50000",
        ),
        (
            "fork (where x>=250000) (pass) | join on left.x=right.x | count()",
            "50000",
        ),
        (
            "fork (pass) (where x<1000) | left join on left.x=right.x | count()",
            "300000",
        ),
        (
            "fork (where x<1000) (pass) | right join on left.x=right.x | count()",
            "300000",
        ),
        (
            "fork (pass) (where x<1000) | anti join on left.x=right.x | count()",
            "299000",
        ),
        (
            "fork (pass) (where x<3) | join on left.x<right.x | count()",
            "3",
        ),
        (
            "fork (where x<3) (pass) | join on left.x>right.x | count()",
            "3",
        ),
        (
            "fork (pass) (pass) | join on left.x=right.x | head 1 | count()",
            "1",
        ),
        (
            "fork (pass) (pass) | join on left.x=right.x | head 0 | count()",
            "0",
        ),
        (
            "fork (pass) (where x<3) | join on left.x<right.x | head 5 | count()",
            "3",
        ),
        (
            "fork (pass) (pass) | join on left.x=right.x | where left.x=123456 | values right.x",
            "123456",
        ),
    ];
    for (query, want) in cases {
        let query = format!("from L.sup | {query}");
        let main = compile_dynamic(&sup, &query);
        for _ in 0..3 {
            assert_eq!(run_rust(&main, &input, "").unwrap(), [want], "{query}");
        }
    }
}

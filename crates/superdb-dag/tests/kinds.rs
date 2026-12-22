//! Round-trips DAGs with the kinds that the ztest corpus (see corpus.rs)
//! doesn't produce: operators that need a database, HTTP and robot scans,
//! and a few operators no ztest query uses.
//!
//! `DeleteScan`, `DeleterScan`, and `BadExpr` can't be produced with
//! `super compile` (only `super db delete -where` builds the first two, and
//! the semantic pass rejects a query with a `BadExpr`), so they're checked
//! with a DAG written by hand as Go would marshal it, which `super` turns
//! into BSUP.
//!
//! Without SUPER these tests skip, loudly.

mod common;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use common::{count_kinds, round_trip, super_cmd};
use superdb::bsup::Reader;
use superdb_dag::{Expr, Main, MainExpr, Op};

/// Runs `super` with `args`.  For a `super db` subcommand, `db` is the
/// database, passed with `-attach` so the attached database (see
/// `super db attach`) is never used.
fn run(cmd: &str, args: &[&str], db: Option<&Path>, stdin: &[u8]) -> Vec<u8> {
    let mut args: Vec<&str> = args.to_vec();
    if let Some(db) = db {
        assert_eq!(args[0], "db");
        args.splice(2..2, ["-attach", db.to_str().unwrap()]);
    }
    let mut child = Command::new(cmd)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("can't run {cmd}: {e}"));
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{cmd} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// Compiles each query, plain and optimized, round-trips its DAG, and
/// returns the kinds seen.
fn check(cmd: &str, db: Option<&Path>, queries: &[&str]) -> BTreeMap<String, usize> {
    let compile: &[&str] = if db.is_some() {
        &["db", "compile"]
    } else {
        &["compile"]
    };
    let mut kinds = BTreeMap::new();
    for q in queries {
        for mode in ["-dag", "-O"] {
            let mut args = compile.to_vec();
            args.extend(["-dynamic", mode, "-f", "bsup", q]);
            let go = run(cmd, &args, db, b"");
            let rust = round_trip(&go).unwrap_or_else(|e| panic!("{q} ({mode}): {e}"));
            let v = Reader::new(rust.as_slice()).next_value().unwrap().unwrap();
            count_kinds(&v, &mut kinds);
        }
    }
    kinds
}

fn assert_kinds(kinds: &BTreeMap<String, usize>, want: &[&str]) {
    for k in want {
        assert!(kinds.contains_key(*k), "no {k} in {kinds:?}");
    }
}

#[test]
fn without_database() {
    let Some(cmd) = super_cmd("the DAG kinds test") else {
        return;
    };
    let kinds = check(
        &cmd,
        None,
        &[
            "values 1 | count",
            "values {a:1} | debug a",
            "values 1 | skip 1",
            "from 'http://localhost:1/x' (method 'POST' headers {a:['b','c'],d:[]::[string]} body 'x')",
            "from 'http://localhost:1/x'",
            "values {f:'a'} | from f'{f}.json'",
            "values {f:'a'} | from f'http://h/{f}' (method 'POST' headers {a:[f]} body f)",
        ],
    );
    assert_kinds(
        &kinds,
        &["CountOp", "DebugOp", "SkipOp", "HTTPScan", "RobotScan"],
    );
}

/// Go sorts a map's entries by each key's encoding, which starts with its
/// length, so shorter keys come first.
#[test]
fn map_order() {
    let Some(cmd) = super_cmd("the DAG map order test") else {
        return;
    };
    check(
        &cmd,
        None,
        &[
            "from 'http://h/x' (headers {zz:['1'],a:['2'],mmm:['3']})",
            "from 'http://h/x' (headers {aa:['x'],b:['y']})",
        ],
    );
    let go = run(
        &cmd,
        &[
            "compile",
            "-dynamic",
            "-dag",
            "-f",
            "bsup",
            "from 'http://h/x' (headers {zz:['1'],a:['2'],mmm:['3']})",
        ],
        None,
        b"",
    );
    let dag = Main::from_bsup(&go).unwrap();
    let Op::HTTPScan(scan) = &dag.body[0] else {
        panic!("{:?}", dag.body[0])
    };
    let headers = superdb_dag::marshal::marshal(&Op::HTTPScan(scan.clone())).unwrap();
    let Some(superdb::Value::Map(_, _, entries)) = headers.field("headers") else {
        panic!("{headers:?}")
    };
    let keys: Vec<String> = entries.iter().map(|(k, _)| format!("{k:?}")).collect();
    assert_eq!(
        keys,
        [r#"String("a")"#, r#"String("zz")"#, r#"String("mmm")"#]
    );
}

#[test]
fn with_database() {
    let Some(cmd) = super_cmd("the DAG database kinds test") else {
        return;
    };
    let db = std::env::temp_dir().join(format!("superdb-dag-kinds-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&db);
    run(&cmd, &["db", "init", db.to_str().unwrap()], None, b"");
    run(
        &cmd,
        &["db", "create", "-q", "-orderby", "x", "T"],
        Some(&db),
        b"",
    );
    run(
        &cmd,
        &["db", "load", "-q", "-use", "T", "-"],
        Some(&db),
        b"{x:1}",
    );
    let kinds = check(
        &cmd,
        Some(&db),
        &[
            "from T",
            "from T@main | where x==1",
            "from :tables",
            "from T:branches",
            "from T@main:objects",
            "values {x:2} | load T",
        ],
    );
    std::fs::remove_dir_all(&db).unwrap();
    assert_kinds(
        &kinds,
        &[
            "TableScan",
            "ListerScan",
            "SlicerOp",
            "SeqScan",
            "DBMetaScan",
            "TableMetaScan",
            "CommitMetaScan",
            "LoadOp",
        ],
    );
}

/// The DAG Go's marshaler would write for a body of a DeleteScan and a
/// DeleterScan whose `where` is a BadExpr.
const DELETE: &str = r#"{
    types: 0x,
    funcs: []::[{kind:string,tag:string,name:string,params:[string],expr:null}],
    materialized_defs: []::[{kind:string,name:string,body:[null]}],
    body: [
        {kind:"DeleteScan",id:01a26afc-9441-70d0-a133-c970d073c0c1,commit:01a26afc-945a-78a7-b640-d71cb922a5e9},
        {kind:"DeleterScan",table:01a26afc-9441-70d0-a133-c970d073c0c1,where:{kind:"BadExpr"},key_pruner:null},
        {kind:"OutputOp",name:"main"}
    ]
}"#;

#[test]
fn delete_scans() {
    let Some(cmd) = super_cmd("the DAG delete scans test") else {
        return;
    };
    let go = run(&cmd, &["-f", "bsup", "-"], None, DELETE.as_bytes());
    round_trip(&go).unwrap();
    let dag = Main::from_bsup(&go).unwrap();
    let kinds: Vec<&str> = dag.body.iter().map(Op::kind).collect();
    assert_eq!(kinds, ["DeleteScan", "DeleterScan", "OutputOp"]);
    let Op::DeleterScan(d) = &dag.body[1] else {
        panic!()
    };
    assert_eq!(d.table.to_string(), "01a26afc-9441-70d0-a133-c970d073c0c1");
}

/// The value Go's marshaler would write for a `MainExpr`, which Go builds
/// (for `super.Eval` and the like) but never serializes.  Its parts are
/// taken from the DAG of `fn f(x): x+1 values f(1)`.
const MAIN_EXPR: &str = r#"{
    types: 0x,
    funcs: [{kind:"FuncDef",tag:"0",name:"f",params:["x"],expr:{kind:"BinaryExpr",op:"+",lhs:{kind:"ThisExpr",chain:[{ID:"x",Noneish:false,Nullish:false}]},rhs:{kind:"PrimitiveExpr",value:"1"}}}],
    materialized_defs: []::[{kind:string,name:string,body:[null]}],
    expr: {kind:"CallExpr",tag:"0",args:[{kind:"PrimitiveExpr",value:"1"}]}
}"#;

#[test]
fn main_expr() {
    let Some(cmd) = super_cmd("the DAG MainExpr test") else {
        return;
    };
    let go = run(&cmd, &["-f", "bsup", "-"], None, MAIN_EXPR.as_bytes());
    let go = Reader::new(go.as_slice()).next_value().unwrap().unwrap();
    let e: MainExpr = superdb::from_value(&go).unwrap();
    assert_eq!(superdb_dag::marshal::marshal(&e).unwrap(), go);
    let Some(Expr::CallExpr(call)) = &e.expr else {
        panic!("{:?}", e.expr)
    };
    assert_eq!(call.tag, "0");
    assert_eq!(e.funcs[0].name, "f");
}

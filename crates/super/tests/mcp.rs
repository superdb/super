//! The MCP server (`super db mcp` and `super db serve -mcp`): its
//! responses against Go's, byte for byte, over the stdio transport and
//! the Streamable HTTP transport, and its stopping on SIGINT while idle
//! (which Go doesn't do until its input ends; see port/DIVERGENCES.md).
//!
//! Every server runs on a temporary lake with a temporary `HOME`, and an
//! HTTP server listens on a random port of 127.0.0.1.  The comparisons
//! take Go's `super` from `$SUPER` and check nothing without it.  Table
//! and commit IDs and the servers' versions are masked.

// The fixture makes symlinks (which Windows allows only with Developer
// Mode or as administrator), and tests use fifos and SIGINT, so this is
// Unix-only.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn rust_super() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_super"))
}

fn go_super() -> Option<PathBuf> {
    match std::env::var_os("SUPER") {
        Some(s) if !s.is_empty() => Some(PathBuf::from(s)),
        _ => {
            eprintln!("SUPER isn't set: not testing against Go");
            None
        }
    }
}

/// The version `bin` reports (e.g., in an MCP initialize result).
fn version(bin: &Path) -> String {
    let out = Command::new(bin).arg("-version").output().unwrap();
    let s = String::from_utf8(out.stdout).unwrap();
    s.trim().strip_prefix("Version: ").unwrap().to_string()
}

/// The files the servers read: data to load and include files, at the
/// same paths for both servers so their messages are the same.
struct Files {
    dir: tempfile::TempDir,
}

impl Files {
    fn new() -> Files {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::write(p.join("data.sup"), "{a:1,b:\"x\"}\n{a:2}\n").unwrap();
        std::fs::write(p.join("data.csv"), "a;b\n1;x\n2;y\n").unwrap();
        std::fs::write(p.join("trunc.json"), "{\"a\":1}\n{\"a\":").unwrap();
        let inc = p.join("inc");
        std::fs::create_dir_all(inc.join("sub")).unwrap();
        std::fs::write(inc.join("a.spq"), "const x = 1\n").unwrap();
        std::fs::write(inc.join("sub/b.spq"), "fn inc(v): v+1\n").unwrap();
        std::fs::write(inc.join("bad.spq"), "from (\n").unwrap();
        std::fs::write(inc.join("notes.txt"), "const y = 2\n").unwrap();
        std::fs::write(inc.join("load.spq"), "op ld(): ( load t )\n").unwrap();
        std::os::unix::fs::symlink(p.join("data.sup"), inc.join("escape.spq")).unwrap();
        std::os::unix::fs::symlink("a.spq", inc.join("alias.spq")).unwrap();
        // Absolute links inside the include directory, which Go's os.Root
        // rejects, relative links, a loop and a dangling link.
        std::os::unix::fs::symlink(inc.join("a.spq"), inc.join("abs.spq")).unwrap();
        std::os::unix::fs::symlink(inc.join("sub"), inc.join("absdir")).unwrap();
        std::os::unix::fs::symlink("../a.spq", inc.join("sub/up.spq")).unwrap();
        std::os::unix::fs::symlink("sub", inc.join("dirlink")).unwrap();
        std::os::unix::fs::symlink("sub/", inc.join("dirslash")).unwrap();
        std::os::unix::fs::symlink("loop.spq", inc.join("loop.spq")).unwrap();
        std::os::unix::fs::symlink("nope.spq", inc.join("dangling.spq")).unwrap();
        std::os::unix::fs::symlink("../../a.spq", inc.join("sub/out.spq")).unwrap();
        Files { dir }
    }

    fn path(&self, name: &str) -> String {
        self.dir.path().join(name).display().to_string()
    }

    fn include_dir(&self) -> String {
        self.path("inc")
    }
}

/// A tools/call message with request ID `id`.
fn call(id: u32, name: &str, args: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{name}","arguments":{args}}}}}"#
    )
}

/// JSON-quotes `s`.
fn q(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The messages compared (except those whose responses show serde_json's
/// differences from Go; see [`json_unlike_go`]), in order: the protocol's methods and errors,
/// then each tool's arguments and errors, which build up a lake.
fn messages(files: &Files) -> Vec<String> {
    let mut m: Vec<String> = [
        // initialize and the protocol.
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":"str-id","method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":1.50,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":"\u2028\ud800x","method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":10,"method":"nope/nope"}"#,
        r#"{"jsonrpc":"2.0","id":11}"#,
        r#"{"jsonrpc":"1.0","id":12,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":17,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":19,"method":"tools/call","params":{"name":"nope"}}"#,
        r#"{"jsonrpc":"2.0","id":21,"method":"tools/call","params":{"name":"health"}}"#,
        r#"{"jsonrpc":"2.0","id":22,"method":"notifications/cancelled","params":{"requestId":99}}"#,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let calls: &[(&str, String)] = &[
        ("list_tables", "{}".into()),
        ("list_tables", "null".into()),
        // create_table.
        ("create_table", "{}".into()),
        ("create_table", r#"{"table":7}"#.into()),
        ("create_table", r#"[1]"#.into()),
        ("create_table", r#"{"table":"t"}"#.into()),
        ("create_table", r#"{"table":"t"}"#.into()),
        (
            "create_table",
            r#"{"table":"t","if_not_exists":true}"#.into(),
        ),
        (
            "create_table",
            r#"{"table":"u","if_not_exists":"yes"}"#.into(),
        ),
        (
            "create_table",
            r#"{"table":"typed","type":"{ts:time,n:int64,s:string}","orderby":"ts:desc"}"#.into(),
        ),
        ("create_table", r#"{"table":"x","type":"{a:"}"#.into()),
        ("create_table", r#"{"table":"x","orderby":"a:up"}"#.into()),
        (
            "create_table",
            r#"{"table":"x","orderby":"a:asc:desc"}"#.into(),
        ),
        ("create_table", r#"{"table":"x","orderby":",a"}"#.into()),
        ("create_table", r#"{"table":"csv"}"#.into()),
        ("create_table", r#"{"table":"empty"}"#.into()),
        ("list_tables", "{}".into()),
        // load.
        ("load", "{}".into()),
        ("load", r#"{"table":"t"}"#.into()),
        ("load", r#"{"table":"t","data":"{a:1}","path":"x"}"#.into()),
        (
            "load",
            r#"{"table":"t","data":"{a:1}","format":"parquet"}"#.into(),
        ),
        (
            "load",
            r#"{"table":"t","data":"{a:1}","delim":";;"}"#.into(),
        ),
        (
            "load",
            r#"{"table":"t","data":"{a:1}","delim":"\""}"#.into(),
        ),
        ("load", r#"{"table":"t","data":"{a:1}","delim":";"}"#.into()),
        ("load", r#"{"table":"nope","data":"{a:1}"}"#.into()),
        (
            "load",
            r#"{"table":"t","data":"{a:1,b:[1,2]}\n{a:2,b:\"s\"}\n{a:3,c:1.5}","message":"m1"}"#
                .into(),
        ),
        (
            "load",
            r#"{"table":"t","data":"{a:","format":"sup"}"#.into(),
        ),
        (
            "load",
            r#"{"table":"t","data":"[1,","format":"json"}"#.into(),
        ),
        (
            "load",
            r#"{"table":"t","data":"{a:1}","branch":"nope"}"#.into(),
        ),
        (
            "load",
            r#"{"table":"typed","data":"{ts:2025-01-01T00:00:00Z,n:1,s:\"a\"}"}"#.into(),
        ),
        (
            "load",
            format!(r#"{{"table":"t","path":{}}}"#, q(&files.path("data.sup"))),
        ),
        (
            "load",
            format!(
                r#"{{"table":"csv","path":{},"format":"csv","delim":";"}}"#,
                q(&files.path("data.csv"))
            ),
        ),
        (
            "load",
            format!(
                r#"{{"table":"t","path":{},"format":"json"}}"#,
                q(&files.path("trunc.json"))
            ),
        ),
        (
            "load",
            format!(r#"{{"table":"t","path":{}}}"#, q(&files.path("nope.sup"))),
        ),
        ("load", r#"{"table":"t","path":"stdio:stdin"}"#.into()),
        ("load", r#"{"table":"t","path":"-"}"#.into()),
        // describe_table.
        ("describe_table", "{}".into()),
        ("describe_table", r#"{"table":"t"}"#.into()),
        ("describe_table", r#"{"table":"t","form":"fused"}"#.into()),
        ("describe_table", r#"{"table":"t","form":"other"}"#.into()),
        ("describe_table", r#"{"table":"typed"}"#.into()),
        ("describe_table", r#"{"table":"csv"}"#.into()),
        ("describe_table", r#"{"table":"empty"}"#.into()),
        ("describe_table", r#"{"table":"nope"}"#.into()),
        // query.
        ("query", "{}".into()),
        ("query", r#"{"query":"  "}"#.into()),
        ("query", r#"{"query":"from t | sort this"}"#.into()),
        (
            "query",
            r#"{"query":"from t | sort this","format":"sup"}"#.into(),
        ),
        (
            "query",
            r#"{"query":"from t | sort this | cut a","format":"csv"}"#.into(),
        ),
        (
            "query",
            r#"{"query":"from t | sort this | cut a","format":"tsv"}"#.into(),
        ),
        (
            "query",
            r#"{"query":"from t | sort this","format":"csv"}"#.into(),
        ),
        (
            "query",
            r#"{"query":"from t | sort this | fuse","format":"table"}"#.into(),
        ),
        ("query", r#"{"query":"values 1, 2","format":"csv"}"#.into()),
        (
            "query",
            r#"{"query":"values {a:\"x\\ny\",bb:\"tab\\there\",c:{d:1}}","format":"table"}"#.into(),
        ),
        (
            "query",
            r#"{"query":"values 'line one', 2, {a:1}","format":"line"}"#.into(),
        ),
        (
            "query",
            r#"{"query":"from t | sort this","format":"bsup"}"#.into(),
        ),
        ("query", r#"{"query":"values 1,2,3,4","limit":2}"#.into()),
        (
            "query",
            r#"{"query":"values 1,2,3,4","limit":1,"format":"sup"}"#.into(),
        ),
        ("query", r#"{"query":"values 1","limit":0}"#.into()),
        ("query", r#"{"query":"values 1","limit":1.5}"#.into()),
        ("query", r#"{"query":"values 1","limit":"5"}"#.into()),
        ("query", r#"{"query":"values 1","structured":1}"#.into()),
        (
            "query",
            r#"{"query":"values 1,{a:<html>&}","structured":true}"#.into(),
        ),
        (
            "query",
            r#"{"query":"values 1,2,3","structured":true,"limit":2}"#.into(),
        ),
        (
            "query",
            r#"{"query":"values 1","structured":true,"format":"sup"}"#.into(),
        ),
        (
            "query",
            r#"{"query":"from t | where a > 100","structured":true}"#.into(),
        ),
        ("query", r#"{"query":"from t | where a > 100"}"#.into()),
        ("query", r#"{"query":"from nope"}"#.into()),
        ("query", r#"{"query":"from t |"}"#.into()),
        ("query", r#"{"query":"values 1/0"}"#.into()),
        ("query", r#"{"query":"values 1e400"}"#.into()),
        ("query", r#"{"query":"CREATE TABLE q1"}"#.into()),
        (
            "query",
            r#"{"query":"CREATE TABLE q2; DROP TABLE q1"}"#.into(),
        ),
        ("query", r#"{"query":"values 1 | load t"}"#.into()),
        ("query", r#"{"query":"values 1","include":"a.spq"}"#.into()),
        ("query", r#"{"query":"values 1","include":[1]}"#.into()),
        (
            "query",
            r#"{"query":"from t | count()","format":"sup"}"#.into(),
        ),
        (
            "query",
            r#"{"query":"from :tables | sort name | cut name"}"#.into(),
        ),
        (
            "query",
            r#"{"query":"from t:log | count()","format":"sup"}"#.into(),
        ),
        // health, drop_table.
        ("health", "{}".into()),
        ("drop_table", "{}".into()),
        ("drop_table", r#"{"table":"nope"}"#.into()),
        ("drop_table", r#"{"table":"nope","if_exists":true}"#.into()),
        ("drop_table", r#"{"table":"q2"}"#.into()),
        ("list_tables", "{}".into()),
    ];
    for (k, (name, args)) in calls.iter().enumerate() {
        m.push(call(100 + k as u32, name, args));
    }
    m
}

/// The messages compared for a read-only server.
fn read_only_messages() -> Vec<String> {
    let mut m = vec![
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#
            .to_string(),
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#.to_string(),
    ];
    let calls: &[(&str, &str)] = &[
        ("query", r#"{"query":"values 1"}"#),
        ("query", r#"{"query":"CREATE TABLE t"}"#),
        ("query", r#"{"query":"DROP TABLE t"}"#),
        ("query", r#"{"query":"values 1 | load t"}"#),
        ("query", r#"{"query":"INSERT INTO t VALUES (1)"}"#),
        ("query", r#"{"query":"from t | delete"}"#),
        ("query", r#"{"query":"from ("}"#),
        ("query", r#"{"query":"op w(): ( load t ) values 1 | w()"}"#),
        ("load", r#"{"table":"t","data":"{a:1}"}"#),
        ("create_table", r#"{"table":"t"}"#),
        ("drop_table", r#"{"table":"t"}"#),
        ("health", "{}"),
    ];
    for (k, (name, args)) in calls.iter().enumerate() {
        m.push(call(100 + k as u32, name, args));
    }
    m
}

/// The messages compared for a server with an include directory.
fn include_messages() -> Vec<String> {
    let mut m = vec![
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#
            .to_string(),
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#.to_string(),
    ];
    let calls: &[(&str, &str)] = &[
        ("query", r#"{"query":"values x","include":["a.spq"]}"#),
        (
            "query",
            r#"{"query":"values inc(x)","include":"a.spq, sub/b.spq"}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":"a.spq,,sub/b.spq,"}"#,
        ),
        ("query", r#"{"query":"values y","include":["notes.txt"]}"#),
        ("query", r#"{"query":"values x","include":["alias.spq"]}"#),
        ("query", r#"{"query":"values 1","include":["bad.spq"]}"#),
        ("query", r#"{"query":"values 1","include":["nope.spq"]}"#),
        ("query", r#"{"query":"values 1","include":["../data.sup"]}"#),
        ("query", r#"{"query":"values 1","include":["/etc/passwd"]}"#),
        ("query", r#"{"query":"values 1","include":["escape.spq"]}"#),
        ("query", r#"{"query":"values 1","include":["sub"]}"#),
        ("query", r#"{"query":"values 1","include":["."]}"#),
        ("query", r#"{"query":"values 1","include":[""]}"#),
        ("query", r#"{"query":"values 1","include":[null,"a.spq"]}"#),
        ("query", r#"{"query":"values 1","include":{"a":1}}"#),
        ("query", r#"{"query":"values 1","include":null}"#),
        ("query", r#"{"query":"values 1","include":7}"#),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","a.spq/"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","a.spq/."]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","a.spq//"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","a.spq/.."]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","a.spq/../a.spq"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","sub/"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","sub/."]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","sub/./b.spq"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","sub//b.spq"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","./a.spq"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","sub/../a.spq"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","sub/b.spq/.."]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","abs.spq"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","absdir/b.spq"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","sub/up.spq"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","dirlink/b.spq"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","dirlink/"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","dirslash"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","dirslash/b.spq"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","loop.spq"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","dangling.spq"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","sub/out.spq"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","sub/nope/x.spq"]}"#,
        ),
        (
            "query",
            r#"{"query":"values inc(x)","include":["a.spq","a.spq/x"]}"#,
        ),
    ];
    for (k, (name, args)) in calls.iter().enumerate() {
        m.push(call(100 + k as u32, name, args));
    }
    m
}

/// `s` with IDs (UUIDs, and 0x followed by 32 hex digits) and
/// `versions` masked.
fn normalize(s: &str, versions: &[String]) -> String {
    let mut s = s.to_string();
    // Longest first, since one version can be a prefix of the other.
    let mut versions: Vec<&String> = versions.iter().collect();
    versions.sort_by_key(|v| std::cmp::Reverse(v.len()));
    for v in versions {
        s = s.replace(v.as_str(), "<version>");
    }
    let b = s.as_bytes();
    let is_uuid = |w: &[u8]| {
        w.len() >= 36
            && w[..36].iter().enumerate().all(|(j, &c)| match j {
                8 | 13 | 18 | 23 => c == b'-',
                _ => c.is_ascii_hexdigit(),
            })
    };
    let is_hex_id = |w: &[u8]| {
        w.len() >= 34 && w.starts_with(b"0x") && w[2..34].iter().all(u8::is_ascii_hexdigit)
    };
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        if is_uuid(&b[i..]) {
            out.push_str("<id>");
            i += 36;
            continue;
        }
        if is_hex_id(&b[i..]) {
            out.push_str("<id>");
            i += 34;
            continue;
        }
        let c = s[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// Runs `bin db mcp flags lake` on a new lake with `messages` on its
/// standard input, one per line, and returns its standard output's lines
/// and its standard error.
fn run_stdio(bin: &Path, flags: &[&str], messages: &[String]) -> (Vec<String>, String) {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let lake = tmp.path().join("lake");
    let st = Command::new(bin)
        .args(["db", "init", "-q"])
        .arg(&lake)
        .env("HOME", &home)
        .env_remove("SUPER_DB")
        .status()
        .unwrap();
    assert!(st.success());
    let mut child = Command::new(bin)
        .args(["db", "mcp", "-user", "tester"])
        .args(flags)
        .arg(&lake)
        .env("HOME", &home)
        .env_remove("SUPER_DB")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = messages.join("\n");
    input.push('\n');
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || {
        stdin.write_all(input.as_bytes()).unwrap();
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    assert!(out.status.success(), "{}: {:?}", bin.display(), out);
    let stdout = String::from_utf8(out.stdout).unwrap();
    (
        stdout.lines().map(str::to_string).collect(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

/// Compares Go's and Rust's stdio responses to `messages`.  Tool calls
/// run in order on a worker while other requests are answered at once,
/// so the responses are compared in sorted order.
fn compare_stdio(go: &Path, flags: &[&str], messages: &[String]) {
    let versions = [version(go), version(&rust_super())];
    let norm = |lines: Vec<String>| {
        let mut v: Vec<String> = lines.iter().map(|l| normalize(l, &versions)).collect();
        v.sort();
        v
    };
    let (g, ge) = run_stdio(go, flags, messages);
    let (r, re) = run_stdio(&rust_super(), flags, messages);
    assert_eq!(ge, re, "standard error");
    let (g, r) = (norm(g), norm(r));
    let diffs: Vec<String> = g
        .iter()
        .zip(r.iter())
        .filter(|(a, b)| a != b)
        .map(|(a, b)| format!("--- go\n{a}\n--- rust\n{b}\n"))
        .collect();
    assert!(
        diffs.is_empty() && g.len() == r.len(),
        "{} of {} responses differ ({} vs {} lines):\n{}",
        diffs.len(),
        g.len(),
        g.len(),
        r.len(),
        diffs.join("\n")
    );
}

#[test]
fn stdio_like_go() {
    let Some(go) = go_super() else { return };
    let files = Files::new();
    compare_stdio(&go, &[], &messages(&files));
}

#[test]
fn stdio_read_only_like_go() {
    let Some(go) = go_super() else { return };
    compare_stdio(&go, &["-readonly"], &read_only_messages());
}

#[test]
fn stdio_include_like_go() {
    let Some(go) = go_super() else { return };
    let files = Files::new();
    let dir = files.include_dir();
    compare_stdio(&go, &["-include", &dir], &include_messages());
}

/// Requests that serde_json treats differently than Go's encoding/json
/// (see port/DIVERGENCES.md), with their responses.
#[test]
fn json_unlike_go() {
    let error = |id: &str, code: i32, msg: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":{code},"message":{}}}}}"#,
            q(msg)
        )
    };
    let parse_error = |msg: &str| error("null", -32700, &format!("parse error: {msg}"));
    let cases: &[(&str, String)] = &[
        (
            r#"null"#,
            parse_error(
                r#"invalid type: null, expected a JSON-RPC request object at line 1 column 4"#,
            ),
        ),
        (
            r#""ping""#,
            parse_error(
                r#"invalid type: string "ping", expected a JSON-RPC request object at line 1 column 6"#,
            ),
        ),
        (
            r#"[1,2]"#,
            error("null", -32600, r#"batches are not supported"#),
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"ping""#,
            parse_error(r#"EOF while parsing an object at line 1 column 39"#),
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"} x"#,
            parse_error(r#"trailing characters at line 1 column 42"#),
        ),
        (
            r#"{"jsonrpc":"2.0",,}"#,
            parse_error(r#"key must be a string at line 1 column 18"#),
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":tru}"#,
            parse_error(r#"expected ident at line 1 column 53"#),
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":7}"#,
            parse_error(r#"invalid type: integer `7`, expected a string at line 1 column 34"#),
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"ping","method":"nope"}"#,
            parse_error(r#"duplicate field `method` at line 1 column 48"#),
        ),
        (r#"{"JSONRPC":"2.0","ID":1,"Method":"ping"}"#, String::new()),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
            error(
                "1",
                -32602,
                r#"invalid params: EOF while parsing a value at line 1 column 0"#,
            ),
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":null}"#,
            error(
                "1",
                -32602,
                r#"invalid params: EOF while parsing a value at line 1 column 0"#,
            ),
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":1}}"#,
            error(
                "1",
                -32602,
                r#"invalid params: invalid type: integer `1`, expected a string at line 1 column 9"#,
            ),
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"query","arguments":{"query":"values '\ud800'"}}}"#,
            error(
                "1",
                -32602,
                r#"invalid params: unexpected end of hex escape at line 1 column 53"#,
            ),
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"query","arguments":{"Query":"values 1"}}}"#,
            error("1", -32602, r#"invalid arguments: query is required"#),
        ),
        (
            "{\"jsonrpc\":\"2.0\",\"id\":\"\u{2028}\",\"method\":\"ping\"}",
            "{\"jsonrpc\":\"2.0\",\"id\":\"\u{2028}\",\"result\":{}}".into(),
        ),
        (
            r#"{"jsonrpc":"2.0","id":{"a" : [1, 2]},"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":{"a" : [1, 2]},"result":{}}"#.into(),
        ),
    ];
    for (msg, want) in cases {
        let (got, stderr) = run_stdio(&rust_super(), &[], &[msg.to_string()]);
        assert_eq!(got.join("\n"), *want, "{msg}");
        assert_eq!(stderr, "", "{msg}");
    }
}

/// The command's errors before it serves, and its help.
#[test]
fn command_errors_like_go() {
    let Some(go) = go_super() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("file");
    std::fs::write(&file, "").unwrap();
    let nolake = tmp.path().join("nolake");
    let cases: Vec<Vec<String>> = vec![
        vec![],
        vec!["a".into(), "b".into()],
        vec!["http://127.0.0.1:1".into()],
        vec!["-log.path=stdout".into(), "x".into()],
        vec!["-include=nosuch".into(), "x".into()],
        vec![format!("-include={}", file.display()), "x".into()],
        vec![nolake.display().to_string()],
        vec![format!("{}/", nolake.display())],
        vec!["-h".into()],
    ];
    let run = |bin: &Path, args: &[String]| {
        let out = Command::new(bin)
            .args(["db", "mcp"])
            .args(args)
            .current_dir(tmp.path())
            .env("HOME", tmp.path())
            .env_remove("SUPER_DB")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        format!(
            "{:?}\n{}\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };
    for args in &cases {
        let (g, r) = (run(&go, args), run(&rust_super(), args));
        assert_eq!(g, r, "super db mcp {args:?}");
    }
}

/// A Go `super db serve` on a temporary lake, killed when dropped.
struct Server {
    child: Child,
    port: u16,
    _tmp: tempfile::TempDir,
}

impl Server {
    fn start(bin: &Path, flags: &[&str]) -> Server {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let portfile = tmp.path().join("port");
        let child = Command::new(bin)
            .args(["db", "serve", "-l=127.0.0.1:0"])
            .arg(format!("-portfile={}", portfile.display()))
            .arg(format!("-log.path={}", tmp.path().join("log").display()))
            .args(flags)
            .arg(tmp.path().join("lake"))
            .env("HOME", &home)
            .env_remove("SUPER_DB")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        let port = loop {
            if let Some(p) = std::fs::read_to_string(&portfile)
                .ok()
                .and_then(|s| s.trim().parse().ok())
            {
                break p;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "serve didn't start"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        Server {
            child,
            port,
            _tmp: tmp,
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Go's net/http `bufferBeforeChunkingSize`: a handler's response that's
/// longer is sent chunked, and a shorter one with a Content-Length.
const BUFFER_BEFORE_CHUNKING: usize = 2048;

/// Sends one HTTP/1.1 request on a new connection and returns the
/// response's status line, the headers compared (Content-Type, Allow,
/// X-Content-Type-Options) and its body, unchunked.  Whether the body
/// was chunked depends on its length, which depends on the server's
/// version (in an initialize result), so it isn't compared between
/// servers: it's checked against net/http's rule here instead.
fn request(port: u16, method: &str, headers: &[(&str, &str)], body: &[u8]) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut req =
        format!("{method} /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req += &format!("{k}: {v}\r\n");
    }
    req += &format!("Content-Length: {}\r\n\r\n", body.len());
    let mut msg = req.into_bytes();
    msg.extend_from_slice(body);
    s.write_all(&msg).unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).unwrap();
    let end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("end of headers");
    let head = std::str::from_utf8(&buf[..end]).unwrap();
    let mut lines = head.split("\r\n");
    let mut out = format!("{}\n", lines.next().unwrap());
    let mut chunked = false;
    let mut content_length = None;
    for l in lines {
        let (k, v) = l.split_once(':').unwrap();
        let (k, v) = (k.to_ascii_lowercase(), v.trim());
        match k.as_str() {
            "transfer-encoding" => {
                assert_eq!(v, "chunked");
                chunked = true;
            }
            "content-length" => content_length = Some(v.parse::<usize>().unwrap()),
            "content-type" | "allow" | "x-content-type-options" => {
                out += &format!("{k}: {v}\n");
            }
            _ => {}
        }
    }
    let mut body = buf[end + 4..].to_vec();
    if chunked {
        let mut un = Vec::new();
        let mut rest = &body[..];
        loop {
            let i = rest.windows(2).position(|w| w == b"\r\n").unwrap();
            let n = usize::from_str_radix(std::str::from_utf8(&rest[..i]).unwrap(), 16).unwrap();
            if n == 0 {
                break;
            }
            un.extend_from_slice(&rest[i + 2..i + 2 + n]);
            rest = &rest[i + 2 + n + 2..];
        }
        body = un;
    }
    // net/http's rule, for both servers: a body longer than its buffer
    // is chunked, any other has its length.
    assert_eq!(
        chunked,
        body.len() > BUFFER_BEFORE_CHUNKING,
        "port {port}: {method} with a body of {} bytes: chunked {chunked}",
        body.len()
    );
    if !chunked {
        assert_eq!(content_length, Some(body.len()), "port {port}: {method}");
    }
    out.push('\n');
    out.push_str(&String::from_utf8_lossy(&body));
    out
}

/// An HTTP request compared: (method, headers, body).
type Req = (&'static str, Vec<(&'static str, &'static str)>, String);

/// Compares Go's and Rust's HTTP responses to `reqs`, sent in order.
fn compare_http(go: &Path, flags: &[&str], reqs: &[Req]) {
    let versions = [version(go), version(&rust_super())];
    let g = Server::start(go, flags);
    let r = Server::start(&rust_super(), flags);
    let mut diffs = Vec::new();
    for (method, headers, body) in reqs {
        let gr = normalize(
            &request(g.port, method, headers, body.as_bytes()),
            &versions,
        );
        let rr = normalize(
            &request(r.port, method, headers, body.as_bytes()),
            &versions,
        );
        if gr != rr {
            diffs.push(format!(
                "=== {method} {headers:?} {body}\n--- go\n{gr}\n--- rust\n{rr}\n"
            ));
        }
    }
    assert!(
        diffs.is_empty(),
        "{} of {} responses differ:\n{}",
        diffs.len(),
        reqs.len(),
        diffs.join("\n")
    );
}

fn posts(messages: Vec<String>) -> Vec<Req> {
    messages.into_iter().map(|m| ("POST", vec![], m)).collect()
}

/// The transport's own responses: methods, origins, protocol versions,
/// batches, notifications and empty bodies.
fn transport_requests() -> Vec<Req> {
    let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.to_string();
    vec![
        ("GET", vec![("Accept", "text/event-stream")], String::new()),
        ("DELETE", vec![], String::new()),
        ("PUT", vec![], ping.clone()),
        ("OPTIONS", vec![], String::new()),
        (
            "POST",
            vec![("Origin", "http://evil.example")],
            ping.clone(),
        ),
        (
            "POST",
            vec![("Origin", "http://localhost:3000")],
            ping.clone(),
        ),
        (
            "POST",
            vec![("MCP-Protocol-Version", "2025-06-18")],
            ping.clone(),
        ),
        (
            "POST",
            vec![("MCP-Protocol-Version", "2025-03-26")],
            ping.clone(),
        ),
        (
            "POST",
            vec![("MCP-Protocol-Version", "2000-01-01")],
            ping.clone(),
        ),
        ("POST", vec![], format!("[{ping}]")),
        ("POST", vec![], format!("  \n[{ping}]")),
        (
            "POST",
            vec![],
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.into(),
        ),
        ("POST", vec![], format!(" {ping}\n\n")),
        ("POST", vec![("Accept", "text/plain")], ping),
    ]
}

#[test]
fn http_like_go() {
    let Some(go) = go_super() else { return };
    let files = Files::new();
    let mut reqs = transport_requests();
    reqs.extend(posts(messages(&files)));
    compare_http(&go, &["-mcp"], &reqs);
}

#[test]
fn http_cors_like_go() {
    let Some(go) = go_super() else { return };
    compare_http(
        &go,
        &["-mcp", "-cors.origin=http://localhost:3000"],
        &transport_requests(),
    );
}

#[test]
fn http_read_only_like_go() {
    let Some(go) = go_super() else { return };
    compare_http(&go, &["-mcp.readonly"], &posts(read_only_messages()));
}

#[test]
fn http_include_like_go() {
    let Some(go) = go_super() else { return };
    let files = Files::new();
    let flag = format!("-mcp.include={}", files.include_dir());
    compare_http(&go, &[&flag], &posts(include_messages()));
}

#[test]
fn http_disabled_like_go() {
    let Some(go) = go_super() else { return };
    let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.to_string();
    compare_http(
        &go,
        &[],
        &[("POST", vec![], ping.clone()), ("GET", vec![], ping)],
    );
}

/// SIGINT stops `super db mcp` while it waits for its client, whose
/// standard input stays open.  (Go's server waits for another line
/// before it notices; see port/DIVERGENCES.md.)
#[test]
fn sigint_stops_idle_stdio_server() {
    let tmp = tempfile::tempdir().unwrap();
    let lake = tmp.path().join("lake");
    let st = Command::new(rust_super())
        .args(["db", "init", "-q"])
        .arg(&lake)
        .env("HOME", tmp.path())
        .status()
        .unwrap();
    assert!(st.success());
    let mut child = Command::new(rust_super())
        .args(["db", "mcp"])
        .arg(&lake)
        .env("HOME", tmp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A response shows the server is serving.
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut buf = [0u8; 64];
    let n = stdout.read(&mut buf).unwrap();
    assert_eq!(
        &buf[..n],
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n".as_slice()
    );
    // SAFETY: kill(2) on the child this test started.
    unsafe {
        libc::kill(child.id() as i32, libc::SIGINT);
    }
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if start.elapsed() > Duration::from_secs(30) {
            let _ = child.kill();
            panic!("super db mcp didn't stop on SIGINT");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(stdin);
    assert_eq!(status.code(), Some(1));
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(stderr, "");
}

/// A notifications/cancelled for a pending tool call cancels it, and the
/// call gets no response, while later requests are answered.
#[test]
fn cancel_pending_call() {
    let tmp = tempfile::tempdir().unwrap();
    let lake = tmp.path().join("lake");
    let st = Command::new(rust_super())
        .args(["db", "init", "-q"])
        .arg(&lake)
        .env("HOME", tmp.path())
        .status()
        .unwrap();
    assert!(st.success());
    // A FIFO a load reads (the stdio transport allows local paths),
    // which blocks it until the test writes the FIFO: the load blocks
    // the worker, so the query, which is canceled while queued, never
    // runs.
    let fifo = tmp.path().join("fifo");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: mkfifo(3) with a valid path.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let mut child = Command::new(rust_super())
        .args(["db", "mcp"])
        .arg(&lake)
        .env("HOME", tmp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let msgs = [
        call(1, "create_table", r#"{"table":"t"}"#),
        call(
            2,
            "load",
            &format!(
                r#"{{"table":"t","format":"line","path":{}}}"#,
                q(&fifo.display().to_string())
            ),
        ),
        call(3, "query", r#"{"query":"values 3"}"#),
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}}"#.into(),
        r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#.into(),
    ];
    for m in &msgs {
        stdin.write_all(m.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
    }
    // The ping's response comes while the load blocks, maybe after the
    // create_table's.
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut stdout, &mut line).unwrap();
        assert!(!line.is_empty(), "no ping response: {lines:?}");
        let done = line.starts_with(r#"{"jsonrpc":"2.0","id":4,"#);
        lines.push(line);
        if done {
            break;
        }
    }
    assert_eq!(
        lines.last().unwrap(),
        "{\"jsonrpc\":\"2.0\",\"id\":4,\"result\":{}}\n"
    );
    // Unblock the load.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&fifo)
        .unwrap()
        .write_all(b"done\n")
        .unwrap();
    drop(stdin);
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    for l in rest.lines() {
        lines.push(format!("{l}\n"));
    }
    let mut ids: Vec<&str> = lines
        .iter()
        .map(|l| &l[..l.find(",\"result\"").unwrap()])
        .collect();
    // The create_table and ping responses may come in either order.
    ids[..2].sort();
    assert_eq!(
        ids,
        [
            r#"{"jsonrpc":"2.0","id":1"#,
            r#"{"jsonrpc":"2.0","id":4"#,
            r#"{"jsonrpc":"2.0","id":2"#
        ],
        "{lines:?}"
    );
    assert!(lines[2].contains(r#"\"values\": 1"#), "{}", lines[2]);
    let status = child.wait().unwrap();
    assert!(status.success());
}

/// A cancel of a request ID that two pending tool calls share cancels the
/// later call (whose entry replaced the earlier one's), and the earlier
/// call still responds: each call reads its own canceled flag, as Go's
/// does.  Checked against Go too when `$SUPER` is set.
#[test]
fn cancel_with_duplicate_ids() {
    let mut bins = vec![rust_super()];
    bins.extend(go_super());
    for bin in &bins {
        let lines = duplicate_id_cancel(bin);
        let mut ids: Vec<&str> = lines
            .iter()
            .map(|l| &l[..l.find(",\"result\"").unwrap()])
            .collect();
        // The create_table and ping responses may come in either order.
        ids[..2].sort();
        assert_eq!(
            ids,
            [
                r#"{"jsonrpc":"2.0","id":0"#,
                r#"{"jsonrpc":"2.0","id":9"#,
                r#"{"jsonrpc":"2.0","id":1"#
            ],
            "{}: {lines:?}",
            bin.display()
        );
        // The response is the load's, which committed.
        assert!(
            lines[2].contains(r#"\"values\": 1"#),
            "{}: {}",
            bin.display(),
            lines[2]
        );
    }
}

/// Runs `bin db mcp` with a load from a FIFO and a query sharing request
/// ID 1, then a cancel of ID 1, and returns its responses.
fn duplicate_id_cancel(bin: &Path) -> Vec<String> {
    let tmp = tempfile::tempdir().unwrap();
    let lake = tmp.path().join("lake");
    let st = Command::new(bin)
        .args(["db", "init", "-q"])
        .arg(&lake)
        .env("HOME", tmp.path())
        .env_remove("SUPER_DB")
        .status()
        .unwrap();
    assert!(st.success());
    let fifo = tmp.path().join("fifo");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: mkfifo(3) with a valid path.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let mut child = Command::new(bin)
        .args(["db", "mcp"])
        .arg(&lake)
        .env("HOME", tmp.path())
        .env_remove("SUPER_DB")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let msgs = [
        call(0, "create_table", r#"{"table":"t"}"#),
        call(
            1,
            "load",
            &format!(
                r#"{{"table":"t","format":"line","path":{}}}"#,
                q(&fifo.display().to_string())
            ),
        ),
        call(1, "query", r#"{"query":"values 3"}"#),
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#.into(),
        r#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#.into(),
    ];
    // One write, as in the report that found the bug.
    let mut input = msgs.join("\n");
    input.push('\n');
    stdin.write_all(input.as_bytes()).unwrap();
    // The ping's response shows the cancel has been handled (messages
    // are read in order) while the load blocks on the FIFO.
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut stdout, &mut line).unwrap();
        assert!(
            !line.is_empty(),
            "{}: no ping response: {lines:?}",
            bin.display()
        );
        let done = line.starts_with(r#"{"jsonrpc":"2.0","id":9,"#);
        lines.push(line);
        if done {
            break;
        }
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(&fifo)
        .unwrap()
        .write_all(b"done\n")
        .unwrap();
    drop(stdin);
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    lines.extend(rest.lines().map(|l| format!("{l}\n")));
    assert!(child.wait().unwrap().success());
    lines
}

/// A load of truncated data reports the values read before the error
/// (Go reports only the values of the reader's batches before the one
/// that failed; see port/DIVERGENCES.md).
#[test]
fn truncated_load_counts_values_read() {
    let msgs = [
        call(1, "create_table", r#"{"table":"t"}"#),
        call(2, "load", r#"{"table":"t","data":"{a:1}\n{a:2}\n{a:"}"#),
        call(3, "load", r#"{"table":"t","data":"{\"a\":1}\n{\"a\":"}"#),
        call(4, "query", r#"{"query":"from t | count()"}"#),
    ];
    let (lines, stderr) = run_stdio(&rust_super(), &[], &msgs);
    assert_eq!(stderr, "");
    let text = |i: usize| lines[i].split("\"text\":").nth(1).unwrap().to_string();
    assert!(
        text(1).starts_with(r#""load: unexpected end of data after 2 values (is the data truncated or not in format \"auto\"?)""#),
        "{}",
        lines[1]
    );
    assert!(text(2).contains("after 1 value "), "{}", lines[2]);
    // Nothing was committed.
    assert!(text(3).starts_with(r#""0""#), "{}", lines[3]);
}

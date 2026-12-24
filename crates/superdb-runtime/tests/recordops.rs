//! The record-shaping operators (`put`, `drop`, `rename`, `cut`) and the
//! record expressions they share (record literals, spreads, and put's
//! merge of nested records) on the Rust runtime, checked against Go's
//! `super`.
//!
//! Each query is compiled by Go (`super compile -dynamic`, as the ztest
//! runner does for a dynamic test) and run on the Rust runtime, and its
//! output is compared line for line with Go running the query itself.
//! Inputs of random records span many batches (the readers batch 100
//! values), so a batch holds values of many types: nested records, maps
//! with string keys, unions, named types, nulls, errors, and values that
//! aren't records, with fields in random orders.
//!
//! Where the port fixes a Go bug, the case gives its expected output (see
//! [`DIVERGENT`] and port/DIVERGENCES.md).
//!
//! These tests need Go's `super`: set SUPER to its path.  Without it,
//! they pass without checking anything.  SUPER_TEST_SCALE=full checks
//! more random inputs.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_vector::{to_values, unlabel};

fn go_super() -> Option<PathBuf> {
    std::env::var_os("SUPER")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Runs `super` with `args` and `input` on standard input.  Returns its
/// standard output or, if it fails, its standard error in `Err`.
fn run_go(sup: &Path, args: &[&str], input: &str) -> Result<String, String> {
    let mut child = Command::new(sup)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("running super");
    // `super compile` doesn't read its input, so write it on a thread of
    // its own and ignore a broken pipe.
    let mut stdin = child.stdin.take().unwrap();
    let input = input.as_bytes().to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim_end().to_string());
    }
    Ok(String::from_utf8(out.stdout).unwrap())
}

/// Go's DAG for `query` on standard input.
fn compile(sup: &Path, query: &str) -> Result<dag::Main, String> {
    let args = [
        "compile",
        "-dag",
        "-O",
        "-P",
        "1",
        "-dynamic",
        "-i",
        "sup",
        "-f",
        "bsup",
        query,
        "stdio:stdin",
    ];
    let out = Command::new(sup)
        .args(args)
        .output()
        .expect("running super");
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim_end().to_string());
    }
    Ok(dag::Main::from_bsup(&out.stdout).expect("reading DAG"))
}

/// Runs `main` on `input` on the Rust runtime and returns its output as
/// SUP lines, or the error it fails with.
fn run_rust(main: &dag::Main, input: &str) -> Result<Vec<String>, String> {
    let mut env = Environment::new();
    env.add_source("stdio:stdin", input.as_bytes().to_vec());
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

/// Cases whose expected output differs from Go's because the port fixes
/// a Go bug (see port/DIVERGENCES.md): (query, input, expected lines).
const DIVERGENT: &[(&str, &str, &[&str])] = &[
    // rename with a computed field name: Go crashes.  These are the
    // cases of Go's own runtime/sam/op/ztests/rename-dynamic-field.yaml,
    // which Go skips, plus errors and a name that isn't a string.
    (
        "rename this[target] := src",
        "{target:\"foo\",src:\"bar\"} {target:\"fool\",src:\"baz\"}",
        &[
            "{target:\"foo\",foo:\"bar\"}",
            "{target:\"fool\",fool:\"baz\"}",
        ],
    ),
    (
        "rename dst := this[target]",
        "{target:\"a\",a:\"bar\"} {target:\"b\",b:\"baz\"}",
        &["{target:\"a\",dst:\"bar\"}", "{target:\"b\",dst:\"baz\"}"],
    ),
    (
        "rename this[foo][\"c\"] := this[bar][\"d\"]",
        "{foo:\"a\",bar:\"b\"}",
        &[
            "error({message:\"rename: cannot rename b.d to a.c (differ in b vs a)\",on:{foo:\"a\",bar:\"b\"}})",
        ],
    ),
    (
        "rename this[foo][\"c\"] := this[foo][\"a\"][\"b\"]",
        "{foo:\"a\"}",
        &[
            "error({message:\"rename: left-hand side and right-hand side must have the same depth (a.a.b vs a.c)\",on:{foo:\"a\"}})",
        ],
    ),
    (
        "rename this[k] := a",
        "{k:error(\"boom\"),a:1} {k:{x:1},a:1} {k:\"a\",a:1} {a:2}",
        &[
            "error({message:\"rename: boom\",on:{k:error(\"boom\"),a:1}})",
            "{k:{x:1},\"{x:1}\":1}",
            "{k:\"a\",a:1}",
            "error({message:\"rename: no such field k\",on:{a:2}})",
        ],
    ),
    // ... and in unions, where Go leaves the values unchanged, the
    // members that aren't records are unchanged too.
    (
        "rename this[k] := a",
        "{k:\"c\",a:1}::({k:string,a:int64}|int64) 1::({k:string,a:int64}|int64)",
        &[
            "{k:\"c\",c:1}::(int64|{k:string,c:int64})",
            "1::(int64|{k:string,a:int64})",
        ],
    ),
    // ... where a member without the field gives an error, as a record
    // outside a union does.
    (
        "rename this[k] := a",
        "{a:1}::({a:int64}|{a:int64,k:string})",
        &["error({message:\"rename: no such field k\",on:{a:1}::({a:int64}|{a:int64,k:string})})"],
    ),
    // ... where every record member with the field is renamed, at the top
    // level as nested and as for a static rename ...
    (
        "rename this[k] := a",
        "{a:1,k:\"b\"}::({a:int64}|{a:int64,k:string})",
        &["{b:1,k:\"b\"}::({b:int64}|{b:int64,k:string})"],
    ),
    (
        "rename x[x.k] := x.a",
        "{x:{a:1,k:\"b\"}::({a:int64}|{a:int64,k:string})}",
        &["{x:{b:1,k:\"b\"}::({b:int64}|{b:int64,k:string})}"],
    ),
    // ... where an error wraps the value with its union type, as for a
    // static rename ...
    (
        "rename this[k] := b",
        "{a:1,b:2,k:\"a\"}::(int64|{a:int64,b:int64,k:string})",
        &[
            "error({message:\"rename: duplicate field: \\\"a\\\"\",on:{a:1,b:2,k:\"a\"}::(int64|{a:int64,b:int64,k:string})})",
        ],
    ),
    // ... and where rows of a member get different renames, each gets the
    // union with its own renames.
    (
        "rename this[k] := a",
        "{a:1,k:\"b\"}::(int64|{a:int64,k:string}) {a:2,k:\"c\"}::(int64|{a:int64,k:string})",
        &[
            "{b:1,k:\"b\"}::(int64|{b:int64,k:string})",
            "{c:2,k:\"c\"}::(int64|{c:int64,k:string})",
        ],
    ),
    // ... and where the record holding the field is a union member that
    // isn't a record, or isn't there, the value is unchanged, as for a
    // static path.
    (
        "rename x[x.k] := x.a",
        "{x:{k:\"c\",a:1}::({k:string,a:int64}|int64)} {x:1::({k:string,a:int64}|int64)} {x:1} {y:1} {x:{a:1}}",
        &[
            "{x:{k:\"c\",c:1}::(int64|{k:string,c:int64})}",
            "{x:1::(int64|{k:string,a:int64})}",
            "{x:1}",
            "{y:1}",
            "error({message:\"rename: no such field k\",on:{x:{a:1}}})",
        ],
    ),
    // ... where a nested union's members with no values get their types
    // renamed too, so a value's type doesn't depend on its neighbors ...
    (
        "rename x[x.b] := x.a",
        "{x:map{\"a\":\"v\",\"b\":\"k\"}::({a:int64,k:string}|{a:int64}|map{string:string})} {x:{a:1,k:\"z\"}::({a:int64,k:string}|{a:int64}|map{string:string})}",
        &[
            "{x:map{\"b\":\"k\",\"k\":\"v\"}::({k:int64}|{a:int64,k:string}|map{string:string})}",
            "error({message:\"rename: no such field b\",on:{x:{a:1,k:\"z\"}::({a:int64}|{a:int64,k:string}|map{string:string})}})",
        ],
    ),
    // ... and where some rows get errors (here a duplicate key) and others
    // different renames.
    (
        "rename y[x.k] := y.a",
        "{x:{a:2,k:\"b\"}::({a:int64,k:string}|{a:int64}|map{string:string}),y:{a:2}::({a:int64,k:string}|{a:int64}|map{string:string})} {x:{a:0,k:\"b\"}::({a:int64,k:string}|{a:int64}|map{string:string}),y:map{\"a\":\"v\",\"b\":\"k\"}::({a:int64,k:string}|{a:int64}|map{string:string})} {x:{a:1}::({a:int64,k:string}|{a:int64}|map{string:string}),y:{a:3}::({a:int64,k:string}|{a:int64}|map{string:string})}",
        &[
            "{x:{a:2,k:\"b\"}::({a:int64}|{a:int64,k:string}|map{string:string}),y:{b:2}::({b:int64}|{b:int64,k:string}|map{string:string})}",
            "error({message:\"rename: duplicate field: \\\"b\\\"\",on:{x:{a:0,k:\"b\"}::({a:int64}|{a:int64,k:string}|map{string:string}),y:map{\"a\":\"v\",\"b\":\"k\"}::({a:int64}|{a:int64,k:string}|map{string:string})}})",
            "error({message:\"rename: no such field k\",on:{x:{a:1}::({a:int64}|{a:int64,k:string}|map{string:string}),y:{a:3}::({a:int64}|{a:int64,k:string}|map{string:string})}})",
        ],
    ),
    // ... and on maps, where the key is renamed as for a static path.
    (
        "rename this[n] := a",
        "map{\"n\":\"c\",\"a\":\"v\"}",
        &["map{\"c\":\"v\",\"n\":\"c\"}"],
    ),
    // rename that renames nothing: Go drops the name of the record's
    // type.
    (
        "rename c:=x",
        "type foo={a:int64}\n{a:1}::foo",
        &["type foo={a:int64}", "{a:1}::foo"],
    ),
    // rename in a nested record of a named type: Go renames nothing.
    (
        "rename x.c:=x.a",
        "type foo={a:int64,b:int64}\n{x:{a:1,b:2}::foo} {y:1}",
        &["{x:{c:1,b:2}}", "{y:1}"],
    ),
    // A rename that changes nothing in a map keeps its type, where Go
    // narrows the type of the map's values.
    (
        "rename x.c:=x.a",
        "map{\"a\":{},\"x\":1::(int64|string)}",
        &["map{\"a\":{},\"x\":1}::map{string:int64|string|{}}"],
    ),
    // Records in unions: Go's put fails on them, and drop and rename
    // leave them unchanged.
    (
        "put c:=1",
        "{a:1,b:2}::({a:int64,b:int64}|int64) 1::({a:int64,b:int64}|int64)",
        &[
            "{a:1,b:2,c:1}",
            "error({message:\"put: not a record\",on:1::(int64|{a:int64,b:int64})})",
        ],
    ),
    (
        "put c:=1",
        "map{\"a\":1}::(map{string:int64}|int64)",
        &["map{\"a\":1,\"c\":1}"],
    ),
    (
        "drop a",
        "{a:1,b:2}::({a:int64,b:int64}|int64) 1::({a:int64,b:int64}|int64) {a:1}::({a:int64}|int64)",
        &[
            "{b:2}::(int64|{b:int64})",
            "1::(int64|{b:int64})",
            "{}::(int64|{})",
        ],
    ),
    (
        "drop x.a",
        "{x:{a:1,b:2}::({a:int64,b:int64}|int64)} {x:2::({a:int64,b:int64}|int64)}",
        &["{x:{b:2}::(int64|{b:int64})}", "{x:2::(int64|{b:int64})}"],
    ),
    (
        "rename c:=a",
        "{a:1,b:2}::({a:int64,b:int64}|int64) 1::({a:int64,b:int64}|int64)",
        &[
            "{c:1,b:2}::(int64|{c:int64,b:int64})",
            "1::(int64|{c:int64,b:int64})",
        ],
    ),
    (
        "rename x.c:=x.a",
        "{x:{a:1,b:2}::({a:int64,b:int64}|int64)} {x:3::({a:int64,b:int64}|int64)}",
        &[
            "{x:{c:1,b:2}::(int64|{c:int64,b:int64})}",
            "{x:3::(int64|{c:int64,b:int64})}",
        ],
    ),
    (
        "rename x.b:=x.a",
        "{x:{a:1,b:2}::({a:int64,b:int64}|int64)} {x:3::({a:int64,b:int64}|int64)}",
        &[
            "error({message:\"rename: duplicate field: \\\"b\\\"\",on:{x:{a:1,b:2}::(int64|{a:int64,b:int64})}})",
            "{x:3::(int64|{a:int64,b:int64})}",
        ],
    ),
];

/// Checks `query` on `input` against Go, or against [`DIVERGENT`], and
/// returns a description of the difference, if any.
fn check(sup: &Path, query: &str, input: &str) -> Option<String> {
    let want: Vec<String> = match DIVERGENT
        .iter()
        .find(|(q, i, _)| *q == query && *i == input)
    {
        Some((_, _, lines)) => lines.iter().map(|s| s.to_string()).collect(),
        None => match run_go(
            sup,
            &["-dynamic", "-i", "sup", "-s", "-c", query, "-"],
            input,
        ) {
            Ok(out) => out.lines().map(String::from).collect(),
            Err(err) => return Some(format!("{query:?}: Go fails: {err}")),
        },
    };
    let main = match compile(sup, query) {
        Ok(main) => main,
        Err(err) => return Some(format!("{query:?}: compile error {err}")),
    };
    let got = match run_rust(&main, input) {
        Ok(got) => got,
        Err(err) => return Some(format!("{query:?}: Rust error {err}")),
    };
    if got.len() == want.len() && got.iter().zip(&want).all(|(g, w)| same_line(w, g)) {
        return None;
    }
    let at = got
        .iter()
        .zip(&want)
        .position(|(g, w)| !same_line(w, g))
        .unwrap_or(got.len().min(want.len()));
    let line = |v: &[String]| v.get(at).cloned().unwrap_or_else(|| "<end>".into());
    let inputs: Vec<&str> = input.lines().collect();
    Some(format!(
        "{query:?}: line {at} of {} (want) vs {} (got)\n  want {}\n  got  {}\n  input line {}",
        want.len(),
        got.len(),
        line(&want),
        line(&got),
        inputs.get(at).unwrap_or(&"?"),
    ))
}

/// Reports whether `got` is the line `want`, where Go formats an empty
/// container at the top level without its type decorator (a Go bug the
/// Rust formatter fixes: see "SUP: an empty container at the top level
/// loses its type" in port/DIVERGENCES.md).
fn same_line(want: &str, got: &str) -> bool {
    if want == got {
        return true;
    }
    ["map{}", "[]", "set[]"]
        .iter()
        .any(|empty| want == *empty && got.starts_with(&format!("{empty}::")))
}

/// Checks each of `queries` on `input` and fails with every difference.
fn check_all(queries: &[&str], input: &str) {
    let Some(sup) = go_super() else {
        return;
    };
    let failures: Vec<String> = std::thread::scope(|s| {
        let handles: Vec<_> = queries
            .iter()
            .map(|q| s.spawn(|| check(&sup, q, input)))
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().unwrap())
            .collect()
    });
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A deterministic pseudo-random sequence.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.below(of.len() as u64) as usize]
    }
}

/// The field names of random records.  Queries use most of them.
const NAMES: &[&str] = &["a", "b", "c", "s", "x", "y", "k"];

/// The type declarations at the head of a random input.
const DECLS: &str =
    "type port=uint16\ntype rec={a:int64,b:string}\ntype inner={x:int64,y:int64}\ntype skey=string";

/// What random inputs hold besides plain records, primitives, maps,
/// arrays, errors, and unions and named types of primitives.
#[derive(Clone, Copy)]
struct Shapes {
    /// Records of named types, at the top level and nested.
    named_records: bool,
    /// Records in unions, at the top level and nested.
    record_unions: bool,
}

/// What [`Shapes`] the operators handle as Go does.  Go leaves records in
/// unions unchanged (and put fails on them), rename skips nested records
/// of named types and drops the name of a record it doesn't change; the
/// port fixes these (see port/DIVERGENCES.md), and [`go_bugs`] checks
/// them.
const LIKE_GO: Shapes = Shapes {
    named_records: true,
    record_unions: false,
};

/// A generator of random values.
struct Gen {
    r: Rng,
    shapes: Shapes,
}

impl Gen {
    /// A random value nested at most `depth` more levels.
    fn value(&mut self, depth: u32) -> String {
        let r = &mut self.r;
        let n = if depth == 0 { 9 } else { 16 };
        match r.below(n) {
            0 => r.below(5).to_string(),
            1 => format!("\"{}\"", r.pick(NAMES)),
            2 => "null".into(),
            3 => format!("{}::port", r.below(5)),
            4 => format!("{}::(int64|string)", r.below(5)),
            5 => format!("\"u{}\"::(int64|string)", r.below(3)),
            6 => format!("error(\"e{}\")", r.below(3)),
            7 => format!("{}.5", r.below(3)),
            8 => format!("[{}]", r.below(3)),
            12 => self.map(depth - 1),
            13 if self.shapes.named_records => {
                format!("{{a:{},b:\"{}\"}}::rec", r.below(3), r.pick(NAMES))
            }
            14 if self.shapes.named_records => {
                format!("{{x:{},y:{}}}::inner", r.below(3), r.below(3))
            }
            15 if self.shapes.record_unions => {
                let rec = format!("{{x:{},y:{}}}", r.below(3), r.below(3));
                format!("{rec}::({{x:int64,y:int64}}|int64)")
            }
            _ => self.record(depth - 1),
        }
    }

    /// A random record of up to five distinct fields in random order.
    fn record(&mut self, depth: u32) -> String {
        let mut names: Vec<&str> = NAMES.to_vec();
        let n = self.r.below(6) as usize;
        let mut fields = Vec::new();
        for _ in 0..n {
            let name = names.remove(self.r.below(names.len() as u64) as usize);
            fields.push(format!("{name}:{}", self.value(depth)));
        }
        format!("{{{}}}", fields.join(","))
    }

    /// A random map with string keys (sometimes a named string type), or,
    /// rarely, a map with keys that aren't strings.
    fn map(&mut self, depth: u32) -> String {
        if self.r.below(8) == 0 {
            return format!("map{{{}:{}}}", self.r.below(3), self.r.below(3));
        }
        let named = self.r.below(4) == 0;
        let mut names: Vec<&str> = NAMES.to_vec();
        let n = 1 + self.r.below(4) as usize;
        let mut entries = Vec::new();
        // One shape of values per map (whose values of different types
        // make a union).
        let shape = self.r.below(3);
        for _ in 0..n {
            let name = names.remove(self.r.below(names.len() as u64) as usize);
            let key = if named {
                format!("\"{name}\"::skey")
            } else {
                format!("\"{name}\"")
            };
            let val = match shape {
                0 => self.r.below(5).to_string(),
                1 => format!("{{x:{},y:{}}}", self.r.below(3), self.r.below(3)),
                _ if depth > 0 => format!("{{x:{}}}", self.value(0)),
                _ => self.r.below(5).to_string(),
            };
            entries.push(format!("{key}:{val}"));
        }
        format!("map{{{}}}", entries.join(","))
    }
}

/// `n` random top-level values, mostly records, after the declarations.
fn random_input(n: usize, seed: u64, shapes: Shapes) -> String {
    let mut g = Gen {
        r: Rng(seed),
        shapes,
    };
    let mut lines = vec![DECLS.to_string()];
    for _ in 0..n {
        let line = match g.r.below(12) {
            0 => g.value(2),
            1 => g.map(2),
            _ => g.record(3),
        };
        lines.push(line);
    }
    lines.join("\n")
}

/// The queries run over random inputs.
const RANDOM_QUERIES: &[&str] = &[
    // put
    "put a:=1",
    "put z:=1",
    "put a:=b",
    "put b:=a, a:=b",
    "put s.x:=1",
    "put s.x:=a, s.z:=b",
    "put s.k.y:=a",
    "put s:={z:1}",
    "put s:={x:a,z:{y:1}}",
    "put a:=s.x",
    "put x:=null",
    "put a:=missing",
    "put c:=error(\"bad\")",
    "put s:={...s, z:1}",
    "put y:={...s}",
    "a:=1",
    "s.x:=b",
    // drop
    "drop a",
    "drop z",
    "drop a, b",
    "drop s.x",
    "drop s.x, s.y",
    "drop s.k.y, a",
    "drop s, s.x",
    "drop s.x, s",
    "drop x.x, x.y, s.k",
    // cut
    "cut a",
    "cut a, s.x",
    "cut s.x, s.y, a",
    "cut z",
    "cut s.k.y",
    // record expressions
    "values {...this, z:1}",
    "values {...s}",
    "values {...s, ...x}",
    "values {a, z:{...s, w:a}}",
    "values {...this, a:s, s:a}",
    "values {...x, ...s, k:1}",
];

/// The rename queries run over random inputs, which have no records of
/// named types (see [`LIKE_GO`]).
const RENAME_QUERIES: &[&str] = &[
    "rename z:=a",
    "rename b:=a",
    "rename s.z:=s.x",
    "rename s.y:=s.x",
    "rename c:=a, s.y:=s.x",
    "rename x.z:=x.x, a:=c",
    "rename s.k.z:=s.k.y",
    "rename a:=a",
    "rename a:=b, b:=a",
    "rename this[\"s\"][\"q\"]:=s.x",
];

#[test]
fn random_records() {
    // 1,200 values: twelve batches.
    let input = random_input(1200, 0x5eed, LIKE_GO);
    check_all(RANDOM_QUERIES, &input);
}

#[test]
fn random_records_other_seed() {
    if superdb_testutil::scale() != superdb_testutil::Scale::Full {
        return;
    }
    let input = random_input(1200, 77, LIKE_GO);
    check_all(RANDOM_QUERIES, &input);
}

#[test]
fn random_renames() {
    let shapes = Shapes {
        named_records: false,
        ..LIKE_GO
    };
    for &seed in superdb_testutil::scaled(&[0x5eed][..], &[0x5eed, 77]) {
        let input = random_input(1200, seed, shapes);
        check_all(RENAME_QUERIES, &input);
    }
}

/// Inputs with records of named types and records in unions, where the
/// port differs from Go (see [`LIKE_GO`]), so only the Rust runtime runs
/// them: every query must succeed, and an operator that renames nothing
/// must give its input.
#[test]
fn random_all_shapes() {
    let Some(sup) = go_super() else {
        return;
    };
    let shapes = Shapes {
        named_records: true,
        record_unions: true,
    };
    let input = random_input(1200, 99, shapes);
    let queries = RANDOM_QUERIES.iter().chain(RENAME_QUERIES);
    for query in queries.chain(&["rename z:=w", "drop w.z", "rename x.w:=x.v"]) {
        let main = compile(&sup, query).unwrap_or_else(|e| panic!("{query}: {e}"));
        let out = run_rust(&main, &input).unwrap_or_else(|e| panic!("{query}: {e}"));
        assert!(out.len() > 1000, "{query}: {} values", out.len());
    }
    let pass = compile(&sup, "pass").unwrap();
    let want = run_rust(&pass, &input).unwrap();
    for query in ["rename z:=w", "drop w.z", "rename x.w:=x.v", "rename a:=a"] {
        let got = run_rust(&compile(&sup, query).unwrap(), &input).unwrap();
        assert!(got == want, "{query} changes values");
    }
}

/// Computed renames on unions whose members have no values, or aren't
/// records, or don't have the paths, which Go leaves unchanged as the port
/// does.
#[test]
fn computed_renames_on_unions() {
    let Some(sup) = go_super() else {
        return;
    };
    let failures: Vec<String> = [
        ("rename this[k] := a", "1::(int64|{a:int64})"),
        ("rename this[k] := a", "1::(map{string:string}|int64)"),
        (
            "rename this[k] := a",
            "1::(int64|{a:int64}) 2::(int64|{a:int64})",
        ),
        // A value that isn't renamed keeps its union's name.
        ("rename this[k] := a", "type u=(int64|{a:int64}) 3::u"),
        (
            "rename x[x.k] := x.a",
            "type u=(int64|{a:int64}) 3::u {a:1}::u",
        ),
    ]
    .iter()
    .filter_map(|(query, input)| check(&sup, query, input))
    .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Computed renames on random values of a union, at the top level and
/// nested, whose rows get different renames (including to names already
/// there, which are errors), none, or errors, so a union's member becomes
/// several vectors: each value must come out as it does on its own, so
/// its result doesn't depend on its neighbors.  (Go crashes on computed
/// renames, so this doesn't run Go.)
#[test]
fn random_computed_renames() {
    let Some(sup) = go_super() else {
        return;
    };
    let queries = [
        "rename this[b] := a",
        "rename this[k] := a",
        "rename x[x.b] := x.a",
        "rename x[x.k] := x.a",
        "rename y[x.k] := y.a",
    ];
    for seed in [21, 22, 99] {
        let mut r = Rng(seed);
        let rows: Vec<String> = (0..300)
            .map(|_| match r.below(3) {
                0 => union_value(&mut r),
                _ => format!("{{x:{},y:{}}}", union_value(&mut r), union_value(&mut r)),
            })
            .collect();
        let input = rows.join("\n");
        for query in queries {
            let main = compile(&sup, query).unwrap();
            let alone: Vec<String> = rows
                .iter()
                .flat_map(|row| run_rust(&main, row).unwrap())
                .collect();
            let batch = run_rust(&main, &input).unwrap();
            assert_eq!(batch.len(), alone.len(), "{query} (seed {seed})");
            for (k, (b, a)) in batch.iter().zip(&alone).enumerate() {
                assert_eq!(b, a, "{query} (seed {seed}) on {}", rows[k]);
            }
        }
    }
}

/// A random value of a union of records, an integer and a map, whose
/// string fields name fields that may or may not be there.
fn union_value(r: &mut Rng) -> String {
    const UNION: &str =
        "({a:int64,b:string}|{a:int64,k:string}|{a:int64}|int64|map{string:string})";
    const NAMES: &[&str] = &["a", "b", "k", "c", "d"];
    let n = r.below(3);
    let value = match r.below(5) {
        0 => format!("{{a:{n},b:\"{}\"}}", r.pick(NAMES)),
        1 => format!("{{a:{n},k:\"{}\"}}", r.pick(NAMES)),
        2 => format!("{{a:{n}}}"),
        3 => n.to_string(),
        _ => format!("map{{\"a\":\"v\",\"b\":\"{}\"}}", r.pick(NAMES)),
    };
    format!("{value}::{UNION}")
}

/// Edge cases checked against Go: values that aren't records, nulls,
/// errors, missing and none values, nesting, maps, and field order.
#[test]
fn edge_cases() {
    let input = r#"type port=uint16
type rec={a:int64,b:string}
type skey=string
{a:1,b:2}
{b:2,a:1}
{a:{b:{c:1}},d:1}
{a:{b:{c:1}}}
{}
1
"s"
null
error("e")
[1,2]
map{"a":1,"b":2}
map{1:2}
{a:null,b:{c:null}}
{a:error("x")}
{a:1::port,b:"x"}
{a:1,b:"x"}::rec
{s:{a:1,b:"x"}::rec}
{s:map{"a":{c:1},"b":{c:2}}}
{s:map{"a"::skey:1}}
{a:[{b:1}]}"#;
    check_all(
        &[
            "put a:=1",
            "put a.b.c:=2",
            "put a.b:=null",
            "put a:=none",
            "put a:=this",
            "put s.a.c:=1",
            "put s:={c:3}",
            "put a:=missing, z:=1",
            "put z:=a, y:=b, a:=1",
            "drop a",
            "drop a.b.c",
            "drop a.b.c, d",
            "drop s.a.c",
            "drop s.a",
            "drop a.b, a",
            "drop b, a",
            "cut a",
            "cut a.b.c",
            "cut b, a",
            "cut s.a.c",
            "values {...this}",
            "values {...a}",
            "values {...s, ...s.a}",
            "values {a:{...a, z:1}, ...this}",
            "values {z:a?.b}",
            "values {...this, a:none}",
        ],
        input,
    );
    // Without the records of named types, where the port's rename
    // differs from Go's (see DIVERGENT).
    let input: Vec<&str> = input.lines().filter(|l| !l.contains("::rec")).collect();
    check_all(
        &[
            "rename x:=a",
            "rename a.x:=a.b",
            "rename s.x:=s.a",
            "rename s.b:=s.a",
            "rename a:=b",
            "rename a.b.x:=a.b.c, d:=a",
        ],
        &input.join("\n"),
    );
}

/// The cases of [`DIVERGENT`] give their expected output, which isn't
/// Go's.
#[test]
fn go_bugs() {
    let Some(sup) = go_super() else {
        return;
    };
    let mut failures = Vec::new();
    for (query, input, want) in DIVERGENT {
        let go = run_go(
            &sup,
            &["-dynamic", "-i", "sup", "-s", "-c", query, "-"],
            input,
        );
        if let Ok(out) = go
            && out.lines().eq(want.iter().copied())
        {
            failures.push(format!("{query:?}: Go gives the expected output"));
        }
        failures.extend(check(&sup, query, input));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Paths as long as the parser allows (it takes 10,000 levels) on values
/// as deeply nested, on a thread with a small stack.  Each query runs at
/// an eighth of that depth too, and must make no more than about eight
/// times as many allocations, of about eight times as many bytes, at
/// full depth: a query whose memory grows with the square of the depth
/// (as put's did, at 4.8 GB for this test) allocates far more.  Bytes
/// count as well as allocations since a structure grown by doubling, as
/// a cache per level was, makes few allocations of many bytes.  What
/// reading the input and counting allocate is left out (it grows faster
/// than the depth too, but it isn't the operators').  Counting
/// allocations, unlike timing, doesn't depend on the machine.  (Go's put
/// is quadratic in the depth, so this doesn't run Go.)
#[test]
#[cfg_attr(
    feature = "single-thread",
    ignore = "a 3,200-level cut overflows a test thread's stack when every operator runs on it"
)]
fn deep_paths() {
    let Some(sup) = go_super() else {
        return;
    };
    for op in ["put", "drop", "rename", "cut"] {
        // Go can't encode the DAG of a cut much over 3,300 levels deep:
        // its BSUP encoder takes 10,000 levels, and the record expression
        // takes three a level.
        let large = if op == "cut" { 3200 } else { 9000 };
        let small = large / 8;
        let s = deep_path_allocations(&sup, op, small)
            .minus(deep_path_allocations(&sup, "pass", small));
        let l = deep_path_allocations(&sup, op, large)
            .minus(deep_path_allocations(&sup, "pass", large));
        assert!(
            l.count <= s.count * 9 + 1000 && l.bytes <= s.bytes * 9 + 100_000,
            "{op}: {small} and {large} levels make {s:?} and {l:?}"
        );
    }
}

/// The query for [`deep_paths`] of `op` (put, drop, rename, cut or pass)
/// on a path `depth` levels deep.  It ends with `count(this)` rather than
/// `count()`, for which the optimizer would remove a cut.
fn deep_path_query(op: &str, depth: usize) -> String {
    let path = vec!["a"; depth].join(".");
    let op = match op {
        "put" => format!("put {path}:=2"),
        "drop" => format!("drop {path}"),
        "rename" => format!("rename {}.b:={path}", vec!["a"; depth - 1].join(".")),
        "cut" => format!("cut {path}"),
        _ => "pass".to_string(),
    };
    format!("{op} | count(this)")
}

/// Runs the [`deep_path_query`] of `op` and `depth` on a value nested
/// `depth` levels deep, and returns the allocations running it made.
/// The runtime runs a query on threads of its own, so allocations are
/// counted for the whole process, which runs only [`deep_path_child`].
fn deep_path_allocations(sup: &Path, op: &str, depth: usize) -> Allocations {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "deep_path_child", "--ignored", "--nocapture"])
        .env("SUPER", sup)
        .env("DEEP_PATH", format!("{op} {depth}"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout
        .lines()
        .find_map(|l| l.strip_prefix("allocations "))
        .unwrap_or_else(|| {
            panic!(
                "{op} at depth {depth}: {stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
    let (count, bytes) = line.split_once(' ').unwrap();
    Allocations {
        count: count.parse().unwrap(),
        bytes: bytes.parse().unwrap(),
    }
}

/// For [`deep_path_allocations`], which sets DEEP_PATH to the operator
/// and the depth: runs the query on a thread with a 1 MiB stack and
/// prints the allocations it made.
#[test]
#[ignore]
fn deep_path_child() {
    let (Some(sup), Ok(spec)) = (go_super(), std::env::var("DEEP_PATH")) else {
        return;
    };
    let (op, depth) = spec.split_once(' ').unwrap();
    let depth: usize = depth.parse().unwrap();
    let input = format!("{}1{}", "{a:".repeat(depth), "}".repeat(depth));
    let main = compile(&sup, &deep_path_query(op, depth)).unwrap();
    let start = allocations();
    let out = std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(move || run_rust(&main, &input))
        .unwrap()
        .join()
        .unwrap();
    let end = allocations();
    assert_eq!(out, Ok(vec!["1".to_string()]), "{op} at depth {depth}");
    println!(
        "allocations {} {}",
        end.count - start.count,
        end.bytes - start.bytes
    );
}

/// Counts the allocations made by the process and the bytes they ask for
/// (as superdb-compiler's tests/optimizer_limits.rs counts them for a
/// thread).
struct CountingAlloc;

/// The number of allocations (and reallocations) made, and the bytes they
/// asked for.
#[derive(Clone, Copy, Debug)]
struct Allocations {
    count: u64,
    bytes: u64,
}

impl Allocations {
    /// The allocations of `self` beyond those of `base`.
    fn minus(self, base: Allocations) -> Allocations {
        Allocations {
            count: self.count.saturating_sub(base.count),
            bytes: self.bytes.saturating_sub(base.bytes),
        }
    }
}

static COUNT: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);

fn allocations() -> Allocations {
    Allocations {
        count: COUNT.load(Ordering::Relaxed),
        bytes: BYTES.load(Ordering::Relaxed),
    }
}

fn count_allocation(bytes: usize) {
    COUNT.fetch_add(1, Ordering::Relaxed);
    BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_allocation(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count_allocation(size);
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

//! JSON input gets the same results as the same text read as SUP.  The
//! JSON reader builds Go's fused vectors: super vectors whose values have
//! the fused type, with each value's own type as its subtype, and records
//! with a super field for a field some of their values lack.  SUP input
//! has each value's own type.  Every operator and function must see the
//! values as they are, so these queries over the same text give the same
//! output either way: field order, record positions, fields a value
//! lacks, grouping keys and the values shown in errors included.
//!
//! Stateful operators (uniq, distinct, sort, top, joins, aggregates)
//! are run at small `-inputcap` too, so that values they compare are in
//! different vectors.
//!
//! The input is read from stdin, so the static type checker (which runs on
//! files) doesn't reject queries for the types of one form or the other.

use std::collections::BTreeMap;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

const INPUTS: &[&str] = &[
    r##"{"c":{"x":1,"y":2},"g":1,"a":[1,2],"s":"x"}
{"c":{"y":3,"x":4},"g":1,"a":["b",{"q":1,"r":2}],"s":"c"}
{"c":{"z":5},"g":2,"a":[{"r":1,"q":2}],"s":"zz"}
{"c":3,"d":1,"g":2}
{"a":1,"c":2,"g":1,"s":"a"}
{"c":{"b":0},"g":1}
{"c":{"k1":1,"b":true},"g":1}
{"c":1,"g":2}
{"c":{"k1":2,"b":false},"g":1}
{"c":null,"g":3}
{"c":[{"y":1,"x":2},{"x":3}],"g":3}
"##,
    r##"{"c":3,"d":1,"s":"d"}
{"a":1,"c":2,"s":"d"}
{"x":[1,2],"c":{"y":1,"x":2}}
{"c":{"x":1},"x":[3]}
"##,
    r##"{"a":[{"y":1,"x":2},{"x":3}],"m":{"p":[1,"a"],"q":null},"n":1}
{"a":[],"m":{"q":{"z":[{"b":1,"a":2}]}},"n":"x"}
{"a":[[1],[{"b":2,"a":1}]],"m":null}
{"m":{"q":1,"p":2},"n":[1,{"b":1,"a":2}]}
"##,
    r##"{"a":1}
100
100
{"b":2}
"##,
    r##"{"a":1}
null
{"b":null}
{"b":null,"a":2}
null
"##,
];

const QUERIES: &[&str] = &[
    r##"values this"##,
    r##"values c"##,
    r##"values c ?? 1"##,
    r##"values this[0], this[1], this[-1]"##,
    r##"values this[s]"##,
    r##"values this[0:1]"##,
    r##"values c[0], c[1], c[-1]"##,
    r##"values c[0:1]"##,
    r##"values a[0], a[1], a[-1]"##,
    r##"values a[0:1]"##,
    r##"values c + 1"##,
    r##"values -c"##,
    r##"values not c"##,
    r##"values c and true"##,
    r##"values c == c"##,
    r##"values c < 1"##,
    r##"values c in [{x:1,y:2}]"##,
    r##"values [c]"##,
    r##"values {c}"##,
    r##"values set[c]"##,
    r##"values [c][0]"##,
    r##"values c.x"##,
    r##"values c?.x"##,
    r##"values typeof(c)"##,
    r##"values typeof(this)"##,
    r##"values kind(c)"##,
    r##"values has(c, "x")"##,
    r##"values is_error(c.x)"##,
    r##"values len(c)"##,
    r##"values cast(c, <string>)"##,
    r##"values cast(c, <string>)"##,
    r##"values coalesce(c.x, 0)"##,
    r##"values coalesce(c, 1)"##,
    r##"values is(c, <int64>)"##,
    r##"values c::string"##,
    r##"values keys(c)"##,
    r##"values grep('x', c)"##,
    r##"values grep('x', this)"##,
    r##"values map(a, lambda x: x)"##,
    r##"values map(a, lambda x: [x])"##,
    r##"unnest a"##,
    r##"unnest a"##,
    r##"values a | unnest this"##,
    r##"values hash(c)"##,
    r##"values flatten(c)"##,
    r##"values upper(s)"##,
    r##"values c != null ? c : 1"##,
    r##"values case when c is not null then c else 1 end"##,
    r##"aggregate union(c) by g | sort this"##,
    r##"aggregate collect(c) by g | sort this"##,
    r##"aggregate any(c) by g | sort this"##,
    r##"aggregate count() by c | sort this"##,
    r##"aggregate min(c), max(c) by g | sort this"##,
    r##"aggregate c:=union(c) | values len(c)"##,
    r##"distinct c | sort this"##,
    r##"sort c"##,
    r##"sort this"##,
    r##"sort -r c"##,
    r##"top 3 c"##,
    r##"cut c"##,
    r##"cut c.x"##,
    r##"drop c"##,
    r##"drop c.x"##,
    r##"rename cc:=c"##,
    r##"put z:=c"##,
    r##"fuse"##,
    r##"fork ( sort c, g ) ( sort c, g ) | merge c, g"##,
    r##"search x"##,
    r##"? 1"##,
    r##"where c==1"##,
    r##"where c.x==1"##,
    r##"where grep('x', this)"##,
    r##"select c"##,
    r##"select c, count() as n group by c order by c"##,
    r##"select c[1] as x"##,
    r##"select this[0] as x"##,
    r##"switch c case 1 ( values 1 ) default ( values c ) | sort this"##,
    r##"values {...c}"##,
    r##"values {...this}"##,
    r##"values [...a]"##,
    r##"values json_stringify(c)"##,
    r##"values json_stringify(this)"##,
    r##"values nest_dotted(this)"##,
    r##"values unflatten(flatten(this))"##,
    r##"values under(c)"##,
    r##"values is_error(c)"##,
    r##"values error(c)"##,
    r##"values c::(int64|string|{x:int64,y:int64})"##,
    r##"values strftime("%Y", c)"##,
    r##"values join([s], ",")"##,
    r##"values split(s, "")"##,
    r##"values [unnest a | sort this]"##,
    r##"select x[1] as y"##,
    r##"select x[1]"##,
    r##"values this[d]"##,
    r##"values this["c"], this["d"]"##,
    r##"values m"##,
    r##"values m ?? 0"##,
    r##"values m.q ?? 0"##,
    r##"values a[0] ?? 0"##,
    r##"values n ?? 0"##,
    r##"values n[1]"##,
    r##"values this[2]"##,
    r##"aggregate collect(m) | values len(collect)"##,
    r##"aggregate count() by m | sort this"##,
    r##"aggregate count() by n | sort this"##,
    r##"sort m"##,
    r##"sort n"##,
    r##"values [m, n]"##,
    r##"values {m, n}"##,
    r##"values m.p[0], m.p[-1]"##,
    r##"uniq"##,
    r##"uniq -c"##,
    r##"distinct b"##,
    r##"distinct c"##,
    r##"distinct this"##,
    r##"distinct typeof(this)"##,
    r##"top 2 this"##,
    r##"top -r 3 c"##,
    r##"sort -r this"##,
    r##"sort a"##,
    r##"head 2"##,
    r##"tail 2"##,
    r##"aggregate collect(c)"##,
    r##"aggregate collect(this)"##,
    r##"aggregate union(this)"##,
    r##"aggregate d1:=dcount(c), d2:=dcount(this)"##,
    r##"aggregate m1:=min(c), m2:=max(c), m3:=min(a), m4:=max(a)"##,
    r##"aggregate avg(a), sum(a)"##,
    r##"aggregate fuse(this)"##,
    r##"aggregate count() by this | sort this"##,
    r##"aggregate count() by typeof(this) | sort this"##,
    r##"aggregate collect(this) by g | sort this"##,
    r##"aggregate collect_map(map{g:c})"##,
    r##"join (values {c:1,z:2}, {c:{x:1,y:2},z:3}, {c:2,z:4}) on left.c=right.c | sort this"##,
    r##"join (values {g:1,z:2}, {g:2,z:4}) on left.g=right.g | sort this"##,
    r##"fork ( pass ) ( pass ) | sort this"##,
    r##"fork ( sort c ) ( sort c ) | merge c"##,
    r##"values {c} | uniq -c"##,
    r##"values c | uniq -c"##,
    r##"values c | distinct this"##,
];

/// Queries expected to fail (parse, compile or run) on both sides.  Any
/// other query that fails on both sides tests nothing, so it fails the
/// test.
const EXPECTED_ERRORS: &[&str] = &[];

/// Queries whose results may differ in type but not in value.  A slice
/// of a list of JSON input has the type of the elements it holds, as in
/// Go (`runtime/ztests/expr/defuse-empty-list.yaml`), while the same list
/// read as SUP has the union type of all of its elements, which its
/// slices keep: `[{y:1,x:2}]` from JSON, `[{y:1,x:2}]::[{x:int64}|...]`
/// from SUP.  These are compared with their type decorators removed, so
/// their values, errors and field orders still must match.
const SAME_VALUES: &[&str] = &[
    r##"values this[0:1]"##,
    r##"values c[0:1]"##,
    r##"values a[0:1]"##,
];

/// `sup` with each `::<type>` decorator removed: `::` and what follows
/// it up to the `,`, `}`, `]` or `)` that closes the value (or the end
/// of the line), skipping brackets inside the type.
fn strip_decorators(sup: &str) -> String {
    let mut out = String::with_capacity(sup.len());
    let mut rest = sup;
    while let Some(i) = rest.find("::") {
        out.push_str(&rest[..i]);
        let mut depth = 0i32;
        let mut end = rest.len();
        for (k, c) in rest[i + 2..].char_indices() {
            match c {
                '[' | '{' | '(' | '<' => depth += 1,
                ']' | '}' | ')' | '>' if depth > 0 => depth -= 1,
                ',' | ']' | '}' | ')' | '\n' if depth == 0 => {
                    end = i + 2 + k;
                    break;
                }
                _ => {}
            }
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// Runs `query` and returns its output (with its errors and exit status)
/// and whether it succeeded.
fn run(query: &str, format: &str, cap: &str, input: &str) -> (String, bool) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_super"))
        .args(["-s", "-i", format, "-inputcap", cap, "-c", query, "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run super");
    let mut stdin = child.stdin.take().expect("stdin");
    let input = input.as_bytes().to_vec();
    // Write on a thread so that output can't fill its pipe while input
    // is written, and ignore a broken pipe: super may exit (e.g., on a
    // parse error) before it reads its input.
    let writer = std::thread::spawn(move || match stdin.write_all(&input) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => panic!("write stdin: {e}"),
        _ => {}
    });
    let out = child.wait_with_output().expect("wait for super");
    writer.join().expect("stdin writer");
    let text = format!(
        "{}{}exit {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
        out.status.code().unwrap_or(-1)
    );
    (text, out.status.success())
}

#[test]
fn strips_decorators() {
    assert_eq!(
        strip_decorators("[{y:1,x:2}]::[{x:int64}|{y:int64,x:int64}]\n[1]::[int64|string]\n"),
        "[{y:1,x:2}]\n[1]\n"
    );
    assert_eq!(
        strip_decorators("{a:[]::[int64],b:1::(int64|string)}"),
        "{a:[],b:1}"
    );
    assert_eq!(strip_decorators("error({on:[1]::[x]})"), "error({on:[1]})");
}

/// How the results of `query` over `input` (number `i`) read as SUP and as
/// JSON differ, if they do.
fn compare(cap: &str, i: usize, input: &str, query: &str) -> Option<String> {
    let (sup, sup_ok) = run(query, "sup", cap, input);
    let (json, json_ok) = run(query, "json", cap, input);
    if !sup_ok && !json_ok && !EXPECTED_ERRORS.contains(&query) {
        return Some(format!(
            "-inputcap {cap}, input {i}, query {query:?} fails on both sides:\n{sup}"
        ));
    }
    if SAME_VALUES.contains(&query) {
        return (strip_decorators(&sup) != strip_decorators(&json)).then(|| {
            format!(
                "-inputcap {cap}, input {i}, query {query:?} (types ignored)\n-i sup:\n{sup}\n-i json:\n{json}"
            )
        });
    }
    (sup != json).then(|| {
        format!("-inputcap {cap}, input {i}, query {query:?}\n-i sup:\n{sup}\n-i json:\n{json}")
    })
}

#[test]
fn json_input_same_as_sup() {
    // Small batches (-inputcap) put a run of values, or the rows with a
    // key, in different vectors of JSON input, some fused and some not.
    let mut cases = Vec::new();
    for cap in ["0", "1", "2", "3"] {
        for (i, input) in INPUTS.iter().enumerate() {
            cases.extend(QUERIES.iter().map(|query| (cap, i, *input, *query)));
        }
    }
    let next = AtomicUsize::new(0);
    let failures = Mutex::new(BTreeMap::new());
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                loop {
                    let k = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&(cap, i, input, query)) = cases.get(k) else {
                        return;
                    };
                    if let Some(diff) = compare(cap, i, input, query) {
                        failures.lock().unwrap().insert(k, diff);
                    }
                }
            });
        }
    });
    let failures: Vec<String> = failures.into_inner().unwrap().into_values().collect();
    assert!(
        failures.is_empty(),
        "{} queries differ:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

// super exits on a parse error without reading its input, so writing an
// input larger than a pipe holds gets a broken pipe, which run ignores.
#[test]
fn run_survives_early_exit() {
    let input = "{\"a\":1}\n".repeat(1 << 19);
    let (out, ok) = run("values (", "json", "0", &input);
    assert!(!ok);
    assert!(out.contains("parse error"), "{out}");
}

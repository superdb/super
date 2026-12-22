//! Functions that need only the types of their arguments (typeof, kind,
//! is, ...) over projected scans, which load no more than those types
//! need: for typeof and kind, not even the tags of unions and options.
//!
//! Each query runs over a file and over the same file through `values
//! this`, which needs all of every value.  The results must be the same.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

fn run(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_super"))
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .stdin(Stdio::null())
        .output()
        .expect("run super");
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), s)
}

/// The BSUP files an input is written as, each with the arguments and the
/// query that write it.  The last three hold super values.
const FILES: &[(&str, &[&str], &str)] = &[
    ("cols.bsup", &[], "pass"),
    ("small.bsup", &["-framecap", "2"], "pass"),
    ("rows.bsup", &["-rows"], "pass"),
    ("fused.bsup", &[], "fuse"),
    ("super.bsup", &[], "superfuse"),
    (
        "nested.bsup",
        &[],
        "superfuse | values {a:this,b:[this],c:some(this),d:{a:this}}",
    ),
    ("any.bsup", &[], "values {a:this::any,b:{a:this::any}}"),
];

fn write(dir: &Path, input: &str) {
    fs::write(dir.join("in.sup"), input).unwrap();
    for (file, args, query) in FILES {
        let mut a = vec!["-dynamic", "-f", "bsup", "-o", file];
        a.extend(*args);
        a.extend(["-c", query, "in.sup"]);
        let (ok, out) = run(dir, &a);
        assert!(ok, "writing {file}: {out}\n{input}");
    }
}

/// Runs `query` over each file in `dir`, projected and whole, and returns
/// the differences.
fn check(dir: &Path, query: &str) -> Vec<String> {
    let mut failures = Vec::new();
    for (file, ..) in FILES {
        let projected = format!("from {file} | {query}");
        let whole = format!("from {file} | values this | {query}");
        let got = run(dir, &["-dynamic", "-s", "-c", &projected]);
        let want = run(dir, &["-dynamic", "-s", "-c", &whole]);
        if got != want {
            failures.push(format!(
                "{projected}\n  projected: {got:?}\n  whole:     {want:?}"
            ));
        }
    }
    failures
}

/// Checks `queries` over `input`, a few at a time.
fn check_all(input: &str, queries: &[String]) -> Vec<String> {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), input);
    let dir = tmp.path();
    std::thread::scope(|s| {
        let threads: Vec<_> = queries
            .chunks(queries.len().div_ceil(4).max(1))
            .map(|qs| s.spawn(move || qs.iter().flat_map(|q| check(dir, q)).collect::<Vec<_>>()))
            .collect();
        threads
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect()
    })
}

fn assert_same(input: &str, queries: &[&str]) {
    let queries: Vec<String> = queries.iter().map(|q| q.to_string()).collect();
    let failures = check_all(input, &queries);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Is finds what a type assertion does, including inside unions, options
/// and named types, and for errors and missing values, and the type may
/// come from the input.
#[test]
fn is_over_type_only_values() {
    assert_same(
        r#"type U=int64|string
{a?:1,u:1::(int64|string),n:1::U,e:error("x"),t:<int64>}
{a?:none::int64,u:"x"::(int64|string),n:"y"::U,e:error({a:1}),t:<string>}
{a:null,u:[1,"a"],n:{x:1},e:1,t:<U>}
error("y")
[1]
3
"#,
        &[
            "values {a:is(a,<int64>),u:is(u,<string>),n:is(n,<string>),m:is(m.x,<int64>)}",
            "values {o:is(a,<option(int64)>),u:is(u,<int64|string>),n:is(n,typename(\"U\")),e:is(e,<error(string)>)}",
            "values is(this,<error(string)>)",
            "values is(this,<[int64]>)",
            "where is(u,<string>) | count()",
            "where is(u,<string>) | values u",
            "where !is(this,<int64>) | values a",
            "count() by is(n,<string>) | sort this",
            "values {i:is(u,t)}",
            "values {i:is(u,typeof(a))}",
            "values {i:is(t,t)}",
            "values {i:is(a,u)}",
            "values {i:is(u,<int64>),u}",
            "values {i:is(u,<int64>),k:kind(u),t:typeof(this)}",
            "values {i:is(under(u),<int64>),j:is(under(n),<string>)}",
        ],
    );
}

/// Super values are defused before is and under see them, which downcasts
/// arrays, sets and maps in them, and decodes `any` values.
#[test]
fn types_of_super_values() {
    assert_same(
        r#"{a:[1],b:map{"k":1},c:set[1],x:<int64>,y:1}
{a:["s"],b:map{"k":"v"},c:set["s"],x:3,y?:none::int64}
{a:[1,"s"],b:{k:1},c:[],x:<{a:int64}>}
[1]
["s"]
"#,
        &[
            "values {a:is(a,<[int64]>),b:is(b,<map{string:int64}>),c:is(c,<set[string]>),d:is(c,<[none]>)}",
            "values {a:is(a.a,<[string]>),b:is(d.a.a,<[int64]>),c:is(c,<{a:[int64]}>)}",
            "values is(this,<[int64]>)",
            "values is(a,<[string]>)",
            "values is(b,<[int64]>)",
            "values typeof(under(a))",
            "values typeof(under(this))",
            "values typeof(a),typeof(b),typeof(c),typeof(this)",
            "values kind(a),kind(b),kind(x),kind(a.x),kind(this)",
            "values supertypeof(a),supertypeof(this)",
            "put t:=kind(x) | count()",
            "where is(a,<[int64]>) | count()",
            "fuse(this)",
            "superfuse(a)",
        ],
    );
}

/// The type of a union or an option of super values is that of the defused
/// value, so it depends on the tags.
#[test]
fn types_of_unions_of_super_values() {
    assert_same(
        r#"{u:super(1::(int64|string),<int64>)::(super(int64|string)|null),o?:super(1::(int64|string),<int64>)}
{u:null::(super(int64|string)|null),o?:none::super(int64|string)}
{u:super("x"::(int64|string),<string>)::(super(int64|string)|null),o?:super("x"::(int64|string),<string>)}
"#,
        &[
            "values typeof(u)",
            "values typeof(o)",
            "values {u:kind(u),o:kind(o)}",
            "values {u:is(u,<int64>),o:is(o,<string>)}",
            "count() by typeof(this) | sort this",
        ],
    );
}

/// A path through a map names one of its keys, which are data.
#[test]
fn types_through_a_map() {
    assert_same(
        "{b:map{\"b\":5},c:1}\n{b:map{\"b\":\"s\",\"d\":1},c:2}\n",
        &[
            "values {t:typeof(this),i:is(b.b,<int64>)}",
            "values {t:typeof(this),u:typeof(b.b)}",
            "values is(under(this).b.b,<int64>)",
            "values typeof(under(this).b.b)",
            "values {t:typeof(this),k:kind(b)}",
            "put a:=typeof(this) | values typeof(b.b)",
        ],
    );
}

/// Drop, put and rename change the values in a union or an option, and so
/// its type, and drop may leave a union's members the same type, whose
/// vectors are then merged.  They also defuse the values they pass through.
#[test]
fn types_after_changing_a_union() {
    assert_same(
        r#"{a:{b:1,c:"p"}::({b:int64,c:string}|{c:string}),o?:{b:1,c:2}}
{a:{c:"x"}::({b:int64,c:string}|{c:string}),o?:none::{b:int64,c:int64}}
"#,
        &[
            "drop a.b | values typeof(a)",
            "drop a.b | values typeof(this)",
            "drop a.b | values kind(a)",
            "drop a.b | values is(a,<{c:string}>)",
            "drop a.b | where is(a,<{c:string}>) | count()",
            "drop o.b | values typeof(o)",
            "rename a.z:=a.b | values typeof(a)",
            "rename a.z:=a.c | values typeof(this)",
            "rename o.z:=o.b | values typeof(o)",
            "put a.z:=1 | values typeof(a)",
            "put a.z:=1 | put t:=typeof(a) | count()",
            "put t:=kind(a) | count()",
            "put o.z:=1 | values typeof(o)",
            "put this[\"a\"].z:=1 | values typeof(a)",
            "put z:=1 | values typeof(b),typeof(a),typeof(c)",
            "drop b | values typeof(d),kind(c)",
            "fork (drop a.b) (pass) | count() by typeof(a) | sort this",
        ],
    );
}

/// A field that some records lack has a union with missing in a fused
/// file, and a path to it gives missing for them.
#[test]
fn types_of_missing_fields() {
    assert_same(
        "{a:1}\n{a:2,d:{c:1}}\n{a:{d:1}}\n",
        &[
            "values typeof(d)",
            "values kind(d)",
            "values typeof(a.d),kind(a.d)",
            "count() by typeof(d) | sort this",
            "values is(d,<{c:int64}>)",
            "fuse(d)",
            "values typeof(this)",
        ],
    );
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }

    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
        xs[self.below(xs.len())]
    }
}

const NAMES: &[&str] = &["a", "b", "c", "d"];

/// A random type and some values of it.
fn random_type(r: &mut Rng, depth: usize) -> (String, Vec<String>) {
    let leaf = depth >= 3;
    match r.below(if leaf { 5 } else { 13 }) {
        0 | 1 => ("int64".into(), vec!["1".into(), "2".into()]),
        2 => ("string".into(), vec!["\"x\"".into(), "\"y\"".into()]),
        3 => ("null".into(), vec!["null".into()]),
        4 => (
            "type".into(),
            vec!["<int64>".into(), "<{a:int64}>".into(), "<string>".into()],
        ),
        5..=7 => {
            let n = 1 + r.below(3);
            let fields: Vec<(String, bool, Vec<String>)> = (0..n)
                .map(|_| {
                    let (t, v) = random_type(r, depth + 1);
                    (t, r.below(4) == 0, v)
                })
                .collect();
            let typ: Vec<String> = fields
                .iter()
                .zip(NAMES)
                .map(|((t, opt, _), name)| format!("{name}{}:{t}", if *opt { "?" } else { "" }))
                .collect();
            let vals = (0..2)
                .map(|_| {
                    let vs: Vec<String> = fields
                        .iter()
                        .zip(NAMES)
                        .map(|((t, opt, vs), name)| {
                            let v = &vs[r.below(vs.len())];
                            match opt {
                                true if r.below(2) == 0 => format!("{name}?:none::({t})"),
                                true => format!("{name}?:{v}"),
                                false => format!("{name}:{v}"),
                            }
                        })
                        .collect();
                    format!("{{{}}}", vs.join(","))
                })
                .collect();
            (format!("{{{}}}", typ.join(",")), vals)
        }
        8 | 9 => {
            let (t, vs) = random_type(r, depth + 1);
            let (u, us) = random_type(r, depth + 1);
            if t == u || t.contains('|') || u.contains('|') || t == "null" && u == "null" {
                return (t, vs);
            }
            let typ = format!("{t}|{u}");
            let vals = vs
                .iter()
                .chain(&us)
                .map(|v| format!("{v}::({typ})"))
                .collect();
            (typ, vals)
        }
        10 => {
            let (t, vs) = random_type(r, depth + 1);
            (format!("[{t}]"), vec![format!("[{}]", vs.join(","))])
        }
        11 => {
            let (t, vs) = random_type(r, depth + 1);
            (
                format!("map{{string:{t}}}"),
                vec![
                    format!("map{{\"a\":{}}}", vs[0]),
                    format!("map{{\"b\":{}}}", vs[vs.len() - 1]),
                ],
            )
        }
        _ => {
            let (t, vs) = random_type(r, depth + 1);
            (
                format!("error({t})"),
                vs.iter().map(|v| format!("error({v})")).collect(),
            )
        }
    }
}

fn random_path(r: &mut Rng) -> String {
    match r.below(8) {
        0 => "this".into(),
        1..=4 => r.pick(NAMES).into(),
        5 | 6 => format!("{}.{}", r.pick(NAMES), r.pick(NAMES)),
        _ => format!("{}.{}.{}", r.pick(NAMES), r.pick(NAMES), r.pick(NAMES)),
    }
}

fn random_field(r: &mut Rng) -> String {
    match r.below(2) {
        0 => r.pick(NAMES).into(),
        _ => format!("{}.{}", r.pick(NAMES), r.pick(NAMES)),
    }
}

fn random_test(r: &mut Rng, types: &[String]) -> String {
    let p = random_path(r);
    let val = match r.below(6) {
        0 => format!("under({p})"),
        1 => format!("under({p}).{}", r.pick(NAMES)),
        2 => format!("under(under({p}))"),
        _ => p.clone(),
    };
    match r.below(9) {
        0 | 1 => format!("typeof({val})"),
        2 => format!("kind({val})"),
        3 => format!("supertypeof({val})"),
        4 => p,
        5 => format!("is({val},typeof({}))", random_path(r)),
        _ => format!("is({val},<{}>)", types[r.below(types.len())]),
    }
}

fn random_query(r: &mut Rng, types: &[String]) -> String {
    let mut q = String::new();
    for _ in 0..r.below(3) {
        q += &match r.below(6) {
            0 | 1 => format!("drop {} | ", random_field(r)),
            2 => {
                let f = r.pick(NAMES);
                format!("rename {f}.z:={f}.{} | ", r.pick(NAMES))
            }
            3 => format!("put {}:=1 | ", random_field(r)),
            4 => format!("put z:={} | ", random_test(r, types)),
            _ => format!(
                "where is({},<{}>) | ",
                random_path(r),
                types[r.below(types.len())]
            ),
        };
    }
    q + &match r.below(6) {
        0 => "count()".into(),
        1 => format!("count() by t:={} | sort this", random_test(r, types)),
        2 => format!("fuse({})", random_path(r)),
        3 => format!("values {}", random_test(r, types)),
        _ => format!(
            "values {{x:{},y:{}}}",
            random_test(r, types),
            random_test(r, types)
        ),
    }
}

#[test]
fn random_type_queries() {
    let seeds = superdb_testutil::scaled(4, 60);
    let queries_per_seed = superdb_testutil::scaled(16, 60);
    // TYPE_DEMAND_SEED reruns a seed a failure printed.
    let (base, seeds) = match std::env::var("TYPE_DEMAND_SEED") {
        Ok(s) => (s.parse::<u64>().expect("TYPE_DEMAND_SEED"), 1),
        Err(_) => (0x51ab_1e5e_ed00_0001, seeds),
    };
    let mut failures = Vec::new();
    for i in 0..seeds {
        let seed = (base ^ (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)) | 1;
        let mut r = Rng(seed);
        let mut types = vec!["int64".to_string(), "string".to_string(), "type".into()];
        let mut input = String::new();
        for _ in 0..2 + r.below(4) {
            let mut fields = Vec::new();
            for name in &NAMES[..1 + r.below(NAMES.len())] {
                let (t, vs) = random_type(&mut r, 1);
                types.push(t);
                fields.push((name, vs));
            }
            for _ in 0..1 + r.below(3) {
                let vs: Vec<String> = fields
                    .iter()
                    .map(|(name, vs)| format!("{name}:{}", vs[r.below(vs.len())]))
                    .collect();
                input += &format!("{{{}}}\n", vs.join(","));
            }
        }
        if r.below(2) == 0 {
            input += &random_type(&mut r, 1).1[0];
            input += "\n";
        }
        let queries: Vec<String> = (0..queries_per_seed)
            .map(|_| random_query(&mut r, &types))
            .collect();
        for f in check_all(&input, &queries) {
            failures.push(format!("seed {seed}, input:\n{input}{f}"));
        }
        if failures.len() > 5 {
            break;
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

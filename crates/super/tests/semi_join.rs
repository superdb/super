//! Filters on the rows of refs, which are rewritten as semi-joins (see
//! `semantic/semijoin.rs` in superdb-compiler).
//!
//! Each predicate p runs as `where p` and, so that it isn't rewritten, as
//! `values {v:this,p:p} | where p | values v`.  The results must be the same.

use std::path::Path;
use std::process::Command;

fn run(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_super"))
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .output()
        .expect("run super");
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    (out.status.success(), text.into_owned())
}

fn must(dir: &Path, args: &[&str]) -> String {
    let (ok, out) = run(dir, args);
    assert!(ok, "super {args:?}: {out}");
    out
}

/// Tables, each with its sort key and the values of each of its loads.
const TABLES: &[(&str, &str, &[&str])] = &[
    (
        "plain",
        "k",
        &["{k:'a',x:1,t:'hello'}, {k:'b',x:2,t:'bye'}, {k:'c',x:3,t:'hello again',n:3}"],
    ),
    ("desc", "k:desc", &["{k:'a',x:1}, {k:'b',x:2}"]),
    (
        "mixed",
        "k",
        &[
            "{k:1,x:1}, {k:2::int32,x:2}, {k:'a',x:1}, {k:'b',x:5}",
            "{k:1::int32,x:3}, {k:3,x:1}",
        ],
    ),
    (
        "nested",
        "a.b",
        &["{a:{b:'a'},x:1}, {a:{b:'b',c:1},x:2}, {a:5,x:1}"],
    ),
    ("named", "k", &["{k:'a'::myid,x:1}, {k:'b'::myid,x:2}"]),
    ("some", "k", &["{k:'a'::myid,x:1}, {k:'b',x:2}, {k:3,x:1}"]),
    ("options", "k", &["{k?:'a',x:1}, {k:'b',x:2}, {k:'a',x:2}"]),
    (
        "unions",
        "k",
        &["{k:'a'::(string|int64),x:1}, {k:1::(string|int64),x:2}"],
    ),
    (
        "missing",
        "k",
        &["{k:'a',x:1}, {x:1}, {k:null,x:1}, {k:error('b'),x:1}"],
    ),
    (
        "values",
        "k",
        &[
            "{k:'a',x:1}, {k:'b',x:'one'}, {k:'c',x:null}, {k:'d',x:error('e')}, {k:'e'}, {k:'f',x?:1}",
        ],
    ),
    ("empty", "k", &[]),
    // Rows that deref doesn't find, alone and among some that it does.
    ("fused", "a.b", &["{a:{b:'a'},x:1}, {a:5,x:1} | fuse"]),
    (
        "partly",
        "a.b",
        &[
            "{a:{b:'a'},x:1}",
            "{a:some({b:'b'}),x:1}, {a:{b:'c'}::any,x:1}",
        ],
    ),
    (
        "supers",
        "a.b",
        &["{a:{b:'a'}::super({b:string}),x:1}, {a:{b:'b',c:1},x:2}"],
    ),
    ("option", "k", &["some({k:'a',x:1})", "{k:'b',x:1}"]),
    ("any", "k", &["{k:'a',x:1}::any, {k:'b',x:2}"]),
    ("map", "k", &["map{'k':'a','x':'b'}"]),
    ("maps", "a.b", &["{a:map{'b':'a'},x:1}, {a:{b:'b'},x:1}"]),
];

/// Tests of the row D (a deref or resolve of r).
const TESTS: &[&str] = &[
    "D?.x==1",
    "D?.x!=1",
    "D?.x>1",
    "D?.x::string=='1'",
    "D?.x is null",
    "D is null",
    "!(D?.x==1)",
    "is_error(D)",
    "is_error(D?.x)",
    "kind(D)=='record'",
    "typeof(D?.x)==<int64>",
    "is(D?.x,<int64>)",
    "under(D)?.x==1",
    "(D?.x ?? 1)==1",
    "(D?.k ?? 'a')=='a'",
    "D?.x in [1,2]",
    "D?.x==1 or D?.x==2",
    "D?.k<'b'",
    "D?.k==r",
    "grep('hello',D?.t)",
    "len(D)==2",
    "case when is_error(D) then true else D?.x==1 end",
    "[D][0]?.x==1",
    "f(D)",
    "h(D)",
    "g(r)",
    "up(D?.x ?? 0)>10",
    "id==1",
    "id>1 or D?.x==1",
];

const DECLS: &str = "type myid=string fn f(p): (p?.x==1) \
    fn g(p): (deref(p)?.x==1) fn h(p): (is_error(p) or p?.x==1) \
    fn up(p): (case when p<1 then 10 else up(p-1)+1 end)";

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }

    /// The predicates of one or more adjacent wheres.
    fn predicates(&mut self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for _ in 0..1 + self.below(3) {
            let row = self.pick(&["deref(r)", "resolve(r)"]);
            let test = format!("({})", self.pick(TESTS).replace('D', row));
            match out.last_mut() {
                Some(p) if self.below(3) > 0 => *p = format!("{p} and {test}"),
                _ => out.push(test),
            }
        }
        out
    }
}

/// The filters of `predicates` as wheres.
fn wheres(predicates: &[String]) -> String {
    predicates.iter().map(|p| format!(" | where {p}")).collect()
}

/// The filters of `predicates` in a form that isn't rewritten.
fn plain(predicates: &[String]) -> String {
    predicates
        .iter()
        .map(|p| format!(" | values {{v:this,p:({p})}} | where p | values v"))
        .collect()
}

#[test]
fn semi_joins_match_filters() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = |args: &[&str]| must(dir, &[&["db", "-attach", "lake"], args].concat());
    must(dir, &["db", "init", "-q", "lake"]);
    let mut ids = Vec::new();
    for (name, key, loads) in TABLES {
        db(&["create", "-q", "-orderby", key, name]);
        for vals in *loads {
            let query = format!("type myid=string values {vals}");
            must(dir, &["-f", "bsup", "-o", "in.bsup", "-c", &query]);
            db(&["load", "-q", "-use", name, "in.bsup"]);
        }
        let query = format!("from :tables | where name=='{name}' | values id");
        ids.push(db(&["-f", "line", "-c", &query]).trim().to_string());
    }
    let mut rng = Rng(0x5e31_1014);
    let cases: Vec<(String, Vec<String>)> = (0..600)
        .map(|_| {
            let id = &ids[rng.below(ids.len())];
            let (key_type, keys) = match rng.below(4) {
                0 => ("int64", ["1", "2", "3", "9"]),
                _ => ("string", ["'a'", "'b'", "'c'", "'zz'"]),
            };
            let refs: Vec<String> = (1..=4)
                .map(|i| format!("{{id:{i},r:{}::ref({id},{key_type})}}", rng.pick(&keys)))
                .collect();
            let input = format!("{DECLS} values {}", refs.join(", "));
            (input, rng.predicates())
        })
        .collect();
    let check = |(input, p): &(String, Vec<String>)| {
        let query = format!("{input}{}", wheres(p));
        let plain = format!("{input}{}", plain(p));
        let run = |args: &[&str]| run(dir, &[&["db", "-attach", "lake"], args].concat());
        let (ok, got) = run(&["-s", "-c", &query]);
        if !ok {
            // The predicate has a type error for this table.
            return 0;
        }
        let want = run(&["-s", "-c", &plain]);
        assert_eq!((ok, got), want, "{query}");
        let (_, dag) = run(&["compile", "-dag", "-C", &query]);
        dag.contains(" in materialized") as usize
    };
    let rewritten: usize = std::thread::scope(|s| {
        let threads: Vec<_> = cases
            .chunks(cases.len().div_ceil(8))
            .map(|c| s.spawn(move || c.iter().map(check).sum::<usize>()))
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).sum()
    });
    assert!(rewritten > 60, "only {rewritten} filters were rewritten");
}

/// Queries that write rows into the table that their filters' refs are to.
/// Each runs on a table of its own, once with wheres and once in the form
/// that isn't rewritten.
#[test]
fn semi_joins_match_filters_after_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut rng = Rng(0x7e5_7ed5);
    let cases: Vec<(usize, &str, Vec<String>)> = (0..48)
        .map(|n| {
            let write = rng.pick(&[
                "values {k:'new',x:1} | values put(T,this)",
                "values {k:'new',x:1} | load T",
                "values {k:'new',x:1} | values put(other,this)",
            ]);
            (n, write, rng.predicates())
        })
        .collect();
    let check = |lake: &str, (n, write, p): &(usize, &str, Vec<String>)| {
        let run_on = |table: String, filters: String| {
            let run = |args: &[&str]| run(dir, &[&["db", "-attach", lake], args].concat());
            let db = |args: &[&str]| {
                let (ok, out) = run(args);
                assert!(ok, "super db {args:?}: {out}");
                out
            };
            db(&["create", "-q", "-orderby", "k", &table]);
            let rows = format!("values {{k:'a',x:1}}, {{k:'b',x:2}} | load {table}");
            db(&["-s", "-c", &rows]);
            let query = format!("from :tables | where name=='{table}' | values id");
            let id = db(&["-f", "line", "-c", &query]).trim().to_string();
            let write = write.replace("(T", &format!("({table}"));
            let write = write.replace("load T", &format!("load {table}"));
            let r = format!("ref({id},string)");
            let query = format!(
                "{DECLS} {write} | head 1 | values ['a'::{r},'b'::{r},'new'::{r},'zz'::{r}] \
                 | unnest this | values {{id:1,r:this}}{filters}"
            );
            let (ok, out) = run(&["-s", "-c", &query]);
            let out = out.replace(&id, "ID");
            (query, ok, out)
        };
        let (query, ok, got) = run_on(format!("w{n}"), wheres(p));
        if ok {
            let (_, ok, want) = run_on(format!("p{n}"), plain(p));
            assert_eq!((true, got), (ok, want), "{query}");
        }
        ok as usize
    };
    let ran: usize = std::thread::scope(|s| {
        let threads: Vec<_> = cases
            .chunks(cases.len().div_ceil(8))
            .enumerate()
            .map(|(k, c)| {
                // Each thread has its own lake since commits that contend
                // for a lake's journal can fail.
                s.spawn(move || {
                    let lake = format!("lake{k}");
                    let lake = lake.as_str();
                    must(dir, &["db", "init", "-q", lake]);
                    must(
                        dir,
                        &[
                            "db", "-attach", lake, "create", "-q", "-orderby", "k", "other",
                        ],
                    );
                    c.iter().map(|c| check(lake, c)).sum::<usize>()
                })
            })
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).sum()
    });
    assert!(ran > 24, "only {ran} queries ran");
}

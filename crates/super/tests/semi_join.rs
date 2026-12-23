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
    "id==1",
    "id>1 or D?.x==1",
];

const DECLS: &str = "type myid=string fn f(p): (p?.x==1) \
    fn g(p): (deref(p)?.x==1) fn h(p): (is_error(p) or p?.x==1)";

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

    fn predicate(&mut self) -> String {
        let n = 1 + self.below(3);
        let tests: Vec<String> = (0..n)
            .map(|_| {
                let row = self.pick(&["deref(r)", "resolve(r)"]);
                format!("({})", self.pick(TESTS).replace('D', row))
            })
            .collect();
        tests.join(" and ")
    }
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
    let cases: Vec<(String, String)> = (0..600)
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
            (input, rng.predicate())
        })
        .collect();
    let check = |(input, p): &(String, String)| {
        let query = format!("{input} | where {p}");
        let plain = format!("{input} | values {{v:this,p:({p})}} | where p | values v");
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

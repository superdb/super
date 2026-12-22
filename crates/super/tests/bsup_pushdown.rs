//! A query over a BSUP file gets the same results as over the same values
//! in SUP.  The compiler pushes a scan's filter and projection into a scan
//! of BSUP files and drops the `where`, so the BSUP reader must apply
//! them (it loads column frames through the vector loader); a SUP file is
//! read as values with the `where` kept.  The BSUP files are written with
//! column frames, row frames, and frames of a few values each, so a
//! filter can drop whole frames.  With `$SUPER` set, Go's results over
//! the BSUP files are compared too.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

const INPUT: &str = r#"{a:1,b:{c:"x",d:[1,2]},u:1::(int64|string)}
{a:2,b:{c:"y",d:[3]},u:"s"::(int64|string)}
{a:3,b:null}
{x?:{a:1,b:2}}
{x?:none::{a:int64,b:int64}}
{a:4,b:{c:"x",d:[]::[int64]},u:"t"::(int64|string),m:map{"k":1}}
{a:5,s:set[1,2],e:"red"::enum(red,green)}
{a:"six",b:{c:"z",d:[6]}}
{a:7,n:{p:{q:7}}}
{a:8,n:{p:{q:"eight"}},t:<int64>}
"#;

const QUERIES: &[&str] = &[
    "where is(u,<string>)",
    "where a==2",
    "where a>=2 | values b",
    "where a>1 | count()",
    "where b.c==\"x\" | values a",
    "where x?.a==1",
    "where true",
    "where false",
    "where n.p.q==7 | values n",
    "where is(a,<string>) | values {a,b}",
    "where !is_error(u) | values u",
    "where a%2==0 | values {a,x}",
    "where len(b.d)>0 | values b.d",
    "where e==\"red\"::enum(red,green)",
    "where t==<int64>",
    "where a>2 and b is not null | values b.c",
    "where m[\"k\"]==1 | values a",
    "where 2 in s",
    "values a",
    "values b.c",
    "values typeof(this)",
    "count()",
    "where a>100",
];

fn run(bin: &Path, dir: &Path, home: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(bin)
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .stdin(Stdio::null())
        .output()
        .expect("run super");
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), s)
}

/// Runs each of `queries` over `input` (SUP) and over it written as BSUP
/// three ways, and compares the results, and Go's over the BSUP files if
/// `go` is given.  Returns the failures.
fn check(input: &str, queries: &[&str], go: Option<&Path>) -> Vec<String> {
    let rust = Path::new(env!("CARGO_BIN_EXE_super"));
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let home = dir.join("home");
    fs::create_dir(&home).unwrap();
    fs::write(dir.join("in.sup"), input).unwrap();
    let writes: &[(&str, &[&str])] = &[
        ("cols.bsup", &[]),
        ("small.bsup", &["-framecap", "2"]),
        ("rows.bsup", &["-rows"]),
    ];
    for (file, flags) in writes {
        let mut args = flags.to_vec();
        args.extend(["-o", file, "-c", "from in.sup"]);
        let (ok, out) = run(rust, dir, &home, &args);
        assert!(ok, "writing {file}: {out}");
    }
    let mut failures = Vec::new();
    for q in queries {
        let want = run(
            rust,
            dir,
            &home,
            &["-dynamic", "-s", "-c", &format!("from in.sup | {q}")],
        );
        for (file, _) in writes {
            let query = format!("from {file} | {q}");
            let got = run(rust, dir, &home, &["-dynamic", "-s", "-c", &query]);
            if got != want {
                failures.push(format!(
                    "{query}\n  over SUP: {want:?}\n  got:      {got:?}"
                ));
            }
            if let Some(go) = go {
                let gowant = run(go, dir, &home, &["-dynamic", "-s", "-c", &query]);
                if got != gowant {
                    failures.push(format!("{query}\n  Go:   {gowant:?}\n  Rust: {got:?}"));
                }
            }
        }
    }
    failures
}

#[test]
fn bsup_pushdown_matches_sup() {
    let go = std::env::var_os("SUPER").map(std::path::PathBuf::from);
    let failures = check(INPUT, QUERIES, go.as_deref());
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A field of an error is the whole error, so a projection into an error
/// must load all of it, and a type-only projection must not leave its
/// values unloaded.  Go's loader projects into the error's values, giving
/// `error({c:1})` and panicking on the type-only cases, so Go isn't
/// compared (see port/DIVERGENCES.md).
#[test]
fn bsup_errors_match_sup() {
    let input = r#"{a:error({c:1,d:2})}
{c:error({a:1,b:2})}
{a:error({a:[1],b:2})}
error({c:1,d:2})
{a:1,e:error({x:"s",y:{z:2}})}
"#;
    let queries = &[
        "values a.c",
        "values a.a",
        "values a.(int64)",
        "values c.a",
        "values c.a.(string)",
        "values e.y.z",
        "values typeof(a.c)",
        "values i8",
        "where is_error(a) | values a",
        "count()",
    ];
    let failures = check(input, queries, None);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Projecting through an option in the records of a named union.  Go's
/// loader keeps the option's type as written when the projection changes
/// its values' type, and merging the union's members then panics
/// ("vector.Any is *vector.Record, not *vector.Int"), so Go isn't compared
/// (see port/DIVERGENCES.md).
#[test]
fn bsup_option_in_named_union_matches_sup() {
    let input = r#"type A={k:int64,r?:{id:int64,o:{l:string}}}
type B={k:string,r?:{id:int64,o:{l:string}}}
type Event=A|B
{k:1,r?:{id:7,o:{l:"x"}}}::"A"::Event
{k:"s",r?:{id:8,o:{l:"y"}}}::"B"::Event
{k:2}::"A"::Event
{k:"t"}::"B"::Event
"#;
    let queries = &["values r?.o", "values r?.id", "values r?.o.l", "count()"];
    let failures = check(input, queries, None);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

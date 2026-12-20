//! Put and rename over projected scans.  Put wraps a value that isn't a
//! record in an error, and rename wraps a record whose field it renames to
//! is already there, so the scan must load all of those values even when
//! the query needs few of their fields (see port/DIVERGENCES.md, "put and
//! rename over projected scans").  Go's scans load only the fields the
//! query needs, so its put reports `on:null` or a projected value (or
//! panics on a type-only one), and its rename misses the collision.
//!
//! Each query runs over a file and over the same file through `values
//! this`, which needs all of every value, so the scan loads them whole.
//! The results must be the same.  BSUP (column frames, small frames and
//! row frames) and Parquet take projections.  SUP and JSON are here too:
//! on main their readers load all of every value, but the JSON reader in
//! review takes projections.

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

/// Writes `input` (SUP) to `dir` as the files named in `files`, each
/// written by `super` with the arguments given.
fn write(dir: &Path, input: &str, files: &[(&str, &[&str])]) {
    fs::write(dir.join("in.sup"), input).unwrap();
    for (file, args) in files {
        let mut a = args.to_vec();
        a.extend(["-o", file, "in.sup"]);
        let (ok, out) = run(dir, &a);
        assert!(ok, "writing {file}: {out}");
    }
}

/// The files mixed values (records and others) are written as.
const MIXED: &[(&str, &[&str])] = &[
    ("cols.bsup", &["-f", "bsup"]),
    ("small.bsup", &["-f", "bsup", "-framecap", "2"]),
    ("rows.bsup", &["-f", "bsup", "-rows"]),
    ("in.json", &["-f", "json"]),
    ("copy.sup", &["-f", "sup"]),
];

/// Runs each of `queries` over each of `files` in `dir`, projected and
/// through `values this`, and returns the differences.
fn check(dir: &Path, files: &[&str], queries: &[String]) -> Vec<String> {
    let mut failures = Vec::new();
    for q in queries {
        for file in files {
            let projected = format!("from {file} | {q}");
            let whole = format!("from {file} | values this | {q}");
            let got = run(dir, &["-dynamic", "-s", "-c", &projected]);
            let want = run(dir, &["-dynamic", "-s", "-c", &whole]);
            if got != want {
                failures.push(format!(
                    "{projected}\n  projected: {got:?}\n  whole:     {want:?}"
                ));
            }
        }
    }
    failures
}

fn names<'a>(files: &[(&'a str, &[&str])]) -> Vec<&'a str> {
    files.iter().map(|(f, _)| *f).collect()
}

#[test]
fn put_and_rename_over_mixed_values() {
    let input = r#"{t:0,q:1}
[{y:"s"}]
{t:5,x:2,a:{x:1,y:2}}
{t:6,a:{x:3}}
7
"str"
{a:[1,2]}
map{"x":1}
null
"#;
    let queries: Vec<String> = [
        // Every record gets the field, not an error (on:null).
        "put x:=1 | values x",
        "put x:=1 | count()",
        "put a.b:=1 | values a.b",
        // The errors wrap the whole value, and count once each.
        "put t:=1 | count() by t | sort this",
        // A type-only projection of a value that isn't a record.
        "put t:=typeof(this) | count() by t | sort this",
        "put t:=typeof(this) | values t",
        // The type of a record a field is put into (Go loses it).
        "put a.z:=t | values typeof(a)",
        "put a.z:=t | values typeof(this)",
        // A field renamed to one that's already there.
        "rename x:=t | values x",
        "rename x:=t | count() by x | sort this",
        // Nested.
        "rename a.y:=a.x | values a.y",
        "rename a.y:=a.x | values typeof(a)",
        // Neither collides.
        "rename z:=t | values z",
        "put z:=t | rename w:=z | values w",
    ]
    .iter()
    .map(|q| q.to_string())
    .collect();
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), input, MIXED);
    let failures = check(tmp.path(), &names(MIXED), &queries);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Runs `queries` over `input` written as `files` and asserts that each
/// gives the same projected and whole.
fn check_input(input: &str, files: &[(&str, &[&str])], queries: &[&str]) {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), input, files);
    let queries: Vec<String> = queries.iter().map(|q| q.to_string()).collect();
    let failures = check(tmp.path(), &names(files), &queries);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Put evaluates every RHS on its input, so a path through one LHS maps
/// to its RHS only, not on through another assignment's, and a later
/// LHS doesn't make an earlier RHS's field unneeded (Go's
/// demandForAssignments deletes it).
#[test]
fn put_assignments_read_the_input() {
    check_input(
        "{y:{a:1,b:5},z:{a:7},w:1}\n{y:1,z:2,t:3}\n",
        MIXED,
        &[
            "put y:=z, x:=y | rename x.b:=x.a | values x",
            "put x:=y, y:=z | values x",
            "put b:=typeof(t), t:=1 | values b",
        ],
    );
}

/// Each rename of several applies to the output of the ones before it,
/// so a field it renames to is checked for where those put it.
#[test]
fn rename_assignments_apply_in_order() {
    check_input(
        "{a:1,t:2}\n{b:3,t:4}\n",
        MIXED,
        &[
            "rename y:=a, y:=b | values y",
            "rename a:=t, a:=w | values a",
            "rename y:=a, z:=y, z:=t | values z",
        ],
    );
}

/// A put of a record expression merges it into the field (Go's runtime
/// does, and its ztests expect it, though put.md reads as a
/// replacement), so the field's old value is needed (Go's demand
/// analysis treats it as replaced).
#[test]
fn put_of_a_record_merges_into_the_field() {
    check_input(
        "{y:{b:1},w:2}\n{y:3}\n{y:map{\"x\":1}}\n",
        MIXED,
        &[
            "put y:={z:1} | values y",
            "put y:={z:1,b:w} | values y",
            "put y:={z:{q:1}} | values y.b",
        ],
    );
}

/// A put into a field of a map changes the map, which must be loaded.
#[test]
fn put_into_a_map() {
    check_input(
        "{y:map{\"x\":2},t:1}\n{y:{q:1},t:2}\n",
        MIXED,
        &["put y.y:=1 | values typeof(y)", "put y.y:=1 | values y"],
    );
}

/// A guard on a named union projects each member for its own type, and
/// the type keeps its name when nothing is projected away.  (Many
/// distinct values, so the vector isn't dictionary-encoded.)
#[test]
fn guard_keeps_a_named_type() {
    let input: String = (0..600)
        .map(|i| format!("\"s{i}\"\n{}\n", i * 7919))
        .collect();
    let files: &[(&str, &[&str])] = &[
        (
            "named.bsup",
            &["-f", "bsup", "-c", "type N1=int64|string values this::N1"],
        ),
        (
            "named_rows.bsup",
            &[
                "-f",
                "bsup",
                "-rows",
                "-c",
                "type N1=int64|string values this::N1",
            ],
        ),
    ];
    check_input(
        &input,
        files,
        &[
            "rename x:=y | values typeof(this) | count() by this",
            "put x:=1 | values typeof(this) | count() by this",
        ],
    );
}

/// Superfused values, of which no value needs all for a rename, are
/// defused for a type-only consumer.
#[test]
fn guard_on_superfused_values() {
    let files: &[(&str, &[&str])] = &[("fused.bsup", &["-f", "bsup", "-c", "superfuse"])];
    check_input(
        "0\n{y:\"s1\"}\n",
        files,
        &[
            "rename x:=y | values typeof(this)",
            "rename z:=y | values typeof(this)",
            "put z:=1 | values typeof(this)",
        ],
    );
}

/// After a join, an error wraps the whole joined record, so a path
/// through one side's alias needs all of the other side too.
#[test]
fn guard_through_a_join() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for (name, sup) in [("l", "{k:1,t:1,x:2,w:9}\n"), ("r", "{k:1,t:5,x:6,v:0}\n")] {
        fs::write(dir.join(format!("{name}.sup")), sup).unwrap();
        let (ok, out) = run(
            dir,
            &[
                "-f",
                "bsup",
                "-o",
                &format!("{name}.bsup"),
                &format!("{name}.sup"),
            ],
        );
        assert!(ok, "{out}");
    }
    for q in [
        "rename right.x:=right.t | values right.x",
        "rename left.x:=left.t | values left.x",
        "put left.z:=1 | values left.z",
    ] {
        let projected = format!("from l.bsup | join (from r.bsup) on left.k=right.k | {q}");
        let whole = format!(
            "from l.bsup | values this | join (from r.bsup | values this) on left.k=right.k | {q}"
        );
        let got = run(dir, &["-dynamic", "-s", "-c", &projected]);
        let want = run(dir, &["-dynamic", "-s", "-c", &whole]);
        assert_eq!(got, want, "{projected}");
    }
}

/// JSON keys spelled with escapes are the names they spell, so the
/// reader's search for a name falls back to parsing such a value.
#[test]
fn json_keys_with_escapes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let input = concat!(
        r#"{"\u0078":1,"t":2}"#,
        "\n",
        r#"{"a\/b":1,"t":3}"#,
        "\n",
        r#"{"t":4,"s":"\u00e9"}"#,
        "\n",
        r#"{"x\u0000":5,"t":6}"#,
        "\n",
    );
    fs::write(dir.join("esc.json"), input).unwrap();
    let queries: Vec<String> = [
        "rename x:=t | values x",
        "rename x:=t | count() by x | sort this",
        r#"rename this["a/b"]:=t | values this["a/b"]"#,
        "put y:=1 | values y",
    ]
    .iter()
    .map(|q| q.to_string())
    .collect();
    let failures = check(dir, &["esc.json"], &queries);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// When nothing reads the output of a put or rename (e.g., `count()`),
/// it needs no guard: the scan loads no more than for the fields its
/// RHSs read.
#[test]
fn no_guard_when_nothing_is_read() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let input: String = (0..200)
        .map(|i| format!("{{a:\"{}{i}\",t:{i}}}\n", "v".repeat(50)))
        .collect();
    write(dir, &input, &[("big.bsup", &["-f", "bsup"])]);
    let loaded = |q: &str| {
        let (ok, out) = run(
            dir,
            &[
                "-dynamic",
                "-s",
                "-stats",
                "-c",
                &format!("from big.bsup | {q}"),
            ],
        );
        assert!(ok, "{out}");
        let i = out.find("data_bytes_loaded:").expect("stats") + "data_bytes_loaded:".len();
        out[i..].split(',').next().unwrap().to_string()
    };
    let want = loaded("values t | count()");
    // Distinct strings, so a whole value isn't cheap to load.
    let whole: u64 = loaded("rename a:=t | values a").parse().unwrap();
    assert!(
        whole > 2 * want.parse::<u64>().unwrap(),
        "{whole} vs {want}"
    );
    assert_eq!(loaded("rename a:=t | count()"), want);
    // A value of a path isn't read either, only counted.
    assert_eq!(loaded("rename a:=t | values a | count()"), want);
    assert_eq!(
        loaded("put t:=1 | values a, t | count()"),
        loaded("values a | count()")
    );
    assert_eq!(loaded("put a:=t | count()"), want);
}

/// A put into a field of a union's member can give a Dynamic for the
/// member, which the put's own Dynamic flattens (sort panicked on the
/// nested Dynamic: "can't call Type() on a vector.Dynamic").
#[test]
fn put_into_a_union_member_flattens() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let files: &[(&str, &[&str])] = &[("fused.bsup", &["-f", "bsup", "-c", "fuse"])];
    write(
        dir,
        "{t:error(\"e\")}\nmap{\"x\":0}\n{t:{b:\"s1\"},y:1}\n",
        files,
    );
    for pre in ["", "values this | "] {
        let q = format!("from fused.bsup | {pre}put t.a:=1 | sort y | count()");
        let (ok, out) = run(dir, &["-dynamic", "-s", "-c", &q]);
        assert!(ok, "{q}: {out}");
        assert_eq!(out, "3\n", "{q}");
    }
}

/// A field a rename renames from that isn't there isn't loaded (as a
/// made-up missing field, which a later rename to the same field would
/// collide with), under a put's guard into the record too, and in each
/// member of a union.
#[test]
fn absent_fields_are_not_made_up() {
    check_input(
        "{x:{}}\n{x:{a:1}}\n",
        MIXED,
        &[
            "rename x.b:=x.t, x.b:=x.a | put x.c:=1 | values y",
            "rename x.b:=x.t, x.b:=x.a | put x.c:=1 | values x",
        ],
    );
    check_input(
        "{t:{a:1}::(missing|{a:int64})}\n{t:{q:1}::(missing|{a:int64}|{q:int64})}\n",
        MIXED,
        &[
            "rename t.y:=t.b, t.y:=t.a | values x",
            "rename t.y:=t.b, t.y:=t.a | values t",
        ],
    );
    // A field a rename renames from (`x.b`) that a member of a fused
    // union (a named record beside an ip) doesn't have.
    let fused: &[(&str, &[&str])] = &[("fused.bsup", &["-f", "bsup", "-c", "fuse"])];
    check_input(
        "type N4={x:{y:int64}}\n{x:{x:{y:6}}::N4,a:1}\n{x:10.0.0.2}\n",
        fused,
        &[
            "rename x.k:=x.y, x.k:=x.b | values a",
            "rename x.k:=x.y, x.k:=x.b | count() by a | sort this",
        ],
    );
    // A member that isn't a record under a name, an option or a union
    // has no fields, so it doesn't keep the record member's absent ones.
    for input in [
        "type N=int64\n{t:{b:1}}\n{t:5::N}\n",
        "{t:{b:1}}\n{t:5::option(int64)}\n",
        "type U1=int64|string\n{t:{b:1}}\n{t:\"u\"::U1}\n",
    ] {
        check_input(
            input,
            fused,
            &[
                "rename t.y:=t.z, t.y:=t.t | values x",
                "rename t.y:=t.z, t.y:=t.t | values t",
            ],
        );
    }
}

/// A put of a record into a map field puts its fields as keys, so the
/// map's data is needed even when only its type is read.
#[test]
fn put_of_a_record_into_a_map_needs_its_keys() {
    check_input(
        "{a:map{\"x\":1}}\n{a:{x:1}}\n",
        MIXED,
        &[
            "put a:={k:1} | values typeof(a)",
            "put a:={k:1} | count() by typeof(this) | sort this",
        ],
    );
}

/// A projection of a named union's member makes it a union (its name
/// doesn't apply to the projection), which the union of a fused field
/// flattens (Go fails: "union member is a union").
#[test]
fn projected_named_union_member() {
    let files: &[(&str, &[&str])] = &[("fused.bsup", &["-f", "bsup", "-c", "fuse"])];
    check_input(
        "type N2=int64|string\n{a:8::N2,t:1}\n{x:1}\n",
        files,
        &["cut a.t", "where a.t==1 | count()", "sort a.t | values x"],
    );
}

/// A list column is under wrapper groups (`y.list.element`), so a path
/// through it matches no leaf: all of its field is read.
#[test]
fn parquet_path_through_a_list() {
    let files: &[(&str, &[&str])] = &[("in.parquet", &["-f", "parquet"])];
    check_input(
        "{x:1,y:[1,2]}\n",
        files,
        &["put k:=x | values y.t", "values {t:y.t, x}"],
    );
}

/// Parquet holds records of one type, so the guard for values that aren't
/// records needs no data, and a rename collision is in every row.
#[test]
fn put_and_rename_over_parquet() {
    let input = "{t:1,x:2,a:{x:1,y:2}}\n{t:3,x:4,a:{x:3,y:5}}\n";
    let queries: Vec<String> = [
        "put z:=1 | values z",
        "put z:=1 | count()",
        "put z:=typeof(this) | values z",
        "rename x:=t | values x",
        "rename a.y:=a.x | values a.y",
        "rename z:=t | values z",
        // A scalar column on a path with another column (Go doesn't read
        // the column, so its field is missing).
        "values {x:x.y, t}",
        "put a.t:=1 | values x.y",
        "values {w:a.x.q, t}",
    ]
    .iter()
    .map(|q| q.to_string())
    .collect();
    let files: &[(&str, &[&str])] = &[("in.parquet", &["-f", "parquet"])];
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), input, files);
    let failures = check(tmp.path(), &names(files), &queries);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A filter pushed into the scan skips frames by their zone maps (a file
/// of several concatenated BSUP files has several super frames), and the
/// frames it keeps still load all of a guarded value.  `-stats` shows
/// that frames were skipped.
#[test]
fn put_and_rename_with_pruning() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let parts = [
        "{t:1,q:1}\n[{y:\"a\"}]\n{t:2,x:5,a:{x:1,y:2}}\n",
        "{t:100,q:2}\n[{y:\"b\"}]\n{t:101,x:6,a:{x:3,y:4}}\n7\n",
        "{t:200,a:{x:5}}\nmap{\"x\":1}\n{t:201,q:3}\n",
    ];
    let mut whole = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        let (sup, bsup) = (format!("p{i}.sup"), format!("p{i}.bsup"));
        fs::write(dir.join(&sup), part).unwrap();
        let (ok, out) = run(dir, &["-f", "bsup", "-o", &bsup, &sup]);
        assert!(ok, "writing {bsup}: {out}");
        whole.extend(fs::read(dir.join(&bsup)).unwrap());
    }
    fs::write(dir.join("parts.bsup"), whole).unwrap();
    let queries: Vec<String> = [
        "where t>=100 | put z:=1 | values z",
        "where t>=100 or is(this,<[{y:string}]>) | put z:=1 | values z",
        "where t>=100 | put z:=typeof(this) | values z",
        "where t>=100 | rename x:=t | values x",
        "where a.x>=3 | rename a.y:=a.x | values a.y",
        "where t>=200 | put a.b:=1 | values typeof(a)",
    ]
    .iter()
    .map(|q| q.to_string())
    .collect();
    let failures = check(dir, &["parts.bsup"], &queries);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let (ok, stats) = run(
        dir,
        &[
            "-dynamic",
            "-s",
            "-stats",
            "-c",
            "from parts.bsup | where t>=200 | put z:=1 | values z",
        ],
    );
    assert!(ok, "{stats}");
    assert!(
        !stats.contains("frames_skipped_meta_filter:0,"),
        "no frame skipped: {stats}"
    );
}

/// A small, seeded xorshift generator, so a failure can be reproduced
/// from the seed printed.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
        xs[self.below(xs.len())]
    }
}

const FIELDS: &[&str] = &["a", "t", "x", "y"];

fn random_value(r: &mut Rng, depth: usize) -> String {
    let n = if depth > 1 { 4 } else { 8 };
    match r.below(n) {
        0 => format!("{}", r.below(5)),
        1 => format!("\"s{}\"", r.below(3)),
        2 => "null".to_string(),
        3 => format!("[{}]", random_value(r, depth + 1)),
        4 => format!("map{{\"{}\":{}}}", r.pick(FIELDS), r.below(3)),
        _ => {
            let mut fields = Vec::new();
            for f in FIELDS {
                if r.below(2) == 0 {
                    fields.push(format!("{f}:{}", random_value(r, depth + 1)));
                }
            }
            format!("{{{}}}", fields.join(","))
        }
    }
}

fn random_path(r: &mut Rng) -> String {
    if r.below(4) == 0 {
        format!("{}.{}", r.pick(FIELDS), r.pick(FIELDS))
    } else {
        r.pick(FIELDS).to_string()
    }
}

fn random_query(r: &mut Rng) -> String {
    let mut ops = Vec::new();
    for _ in 0..1 + r.below(2) {
        let lhs = random_path(r);
        ops.push(if r.below(2) == 0 {
            let rhs = match r.below(4) {
                0 => "1".to_string(),
                1 => "typeof(this)".to_string(),
                _ => random_path(r),
            };
            format!("put {lhs}:={rhs}")
        } else {
            // Rename's paths have the same parent.
            let (parent, _) = lhs.rsplit_once('.').unwrap_or(("", &lhs));
            let src = r.pick(FIELDS);
            let src = if parent.is_empty() {
                src.to_string()
            } else {
                format!("{parent}.{src}")
            };
            format!("rename {lhs}:={src}")
        });
    }
    let p = random_path(r);
    ops.push(match r.below(5) {
        0 => format!("values {p}"),
        1 => format!("count() by {p} | sort this"),
        2 => "count()".to_string(),
        // A nested path is left out: with typeof(this) upstream, typeof of
        // a key of a map gives an error, in Go too, without put.
        3 => format!("values typeof({})", r.pick(FIELDS)),
        _ => format!("values {{{p}}}"),
    });
    ops.join(" | ")
}

/// Random put and rename queries over random mixed values, projected and
/// whole, over BSUP and the other formats with mixed values.
#[test]
fn put_and_rename_random() {
    let seeds = superdb_testutil::scaled(6, 60);
    let queries_per_seed = superdb_testutil::scaled(25, 60);
    // PUT_DEMAND_SEED reruns a seed a failure printed.
    let (base, seeds) = match std::env::var("PUT_DEMAND_SEED") {
        Ok(s) => (s.parse::<u64>().expect("PUT_DEMAND_SEED"), 1),
        Err(_) => (
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64,
            seeds,
        ),
    };
    let mut failures = Vec::new();
    for i in 0..seeds {
        let seed = if seeds == 1 {
            base
        } else {
            (base ^ (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)) | 1
        };
        let mut r = Rng(seed);
        let input: Vec<String> = (0..2 + r.below(10))
            .map(|_| random_value(&mut r, 0))
            .collect();
        let queries: Vec<String> = (0..queries_per_seed)
            .map(|_| random_query(&mut r))
            .collect();
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), &(input.join("\n") + "\n"), MIXED);
        for f in check(tmp.path(), &names(MIXED), &queries) {
            failures.push(format!("seed {seed}, input:\n{}\n{f}", input.join("\n")));
        }
        if failures.len() > 5 {
            break;
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

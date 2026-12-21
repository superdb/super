//! sort, top and uniq on vectors as they come from BSUP files: dict
//! and const vectors, views (after a filter), fused values, frames of
//! a few values each, sorts spilled to many runs, wide records spilled as
//! rows, and stability across runs.  A BSUP file's results must match
//! those of the same values read from SUP, whose vectors are built
//! afresh, and a stable sort's those of a sort broken by input order.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn run(dir: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_super"))
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .env("TMPDIR", dir)
        .stdin(Stdio::null())
        .output()
        .expect("run super");
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

/// Writes `sup` to `name`.sup and, with `flags`, to `name`.bsup.
fn write(dir: &Path, name: &str, sup: &str, flags: &[&str]) {
    fs::write(dir.join(format!("{name}.sup")), sup).unwrap();
    let out = format!("{name}.bsup");
    let src = format!("{name}.sup");
    let mut args = vec!["-f", "bsup", "-o", &out];
    args.extend(flags);
    args.push(&src);
    let msg = run(dir, &args);
    assert!(msg.is_empty(), "writing {name}.bsup: {msg}");
}

/// A small deterministic random number generator (splitmix64).
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
}

/// A key of a column of BSUP type values is evaluated on its dict
/// (sort used to see "cannot access field" errors, which all compare
/// equal, so it left them unsorted), and field access and `under` on a
/// dict of type values give what they give on the values themselves.
#[test]
fn dict_encoded_type_values() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write(dir, "m", "{k:1}\n<{a:int64}>\n<int64>\n<int64>\n", &[]);
    let want = "{k:1}\n<int64>\n<int64>\n<{a:int64}>\n";
    for mem in ["1GiB", "1B"] {
        assert_eq!(
            run(dir, &["-sortmem", mem, "-s", "-c", "sort k", "m.bsup"]),
            want
        );
    }
    assert_eq!(
        run(dir, &["-s", "-c", "top 3 k", "m.bsup"]),
        "{k:1}\n<int64>\n<int64>\n"
    );
    let types: String = (0..100)
        .map(|i| ["<[string]>\n", "<int64>\n"][i % 2])
        .collect();
    write(dir, "t", &types, &[]);
    for q in [
        "values k",
        "values under(this) | uniq -c",
        "sort this.k | uniq -c",
    ] {
        for f in ["m", "t"] {
            let sup = run(dir, &["-s", "-c", q, &format!("{f}.sup")]);
            assert_eq!(
                run(dir, &["-s", "-c", q, &format!("{f}.bsup")]),
                sup,
                "{q} {f}"
            );
        }
    }
}

const KEYS: &[&str] = &[
    "1",
    "2",
    "-1",
    "\"a\"",
    "\"b\"",
    "\"abcdefghij\"",
    "\"abcdefghik\"",
    "null",
    "<int64>",
    "<string>",
    "10.0.0.1",
    "1.5",
    "true",
    "[1,2]",
    "{x:1}",
    "0x01",
];

/// Records whose columns BSUP encodes as dicts (few distinct values) and
/// constants, with keys of several types and ties, and some without a
/// key.  (A field of values that aren't all records doesn't type check.)
fn mixed(rng: &mut Rng, n: usize) -> String {
    let mut sup = String::new();
    for i in 0..n {
        let k = KEYS[rng.below(4) * rng.below(KEYS.len()) / 3 % KEYS.len()];
        let s = ["\"x\"", "\"y\"", "null"][rng.below(3)];
        if rng.below(20) == 0 {
            sup += &format!("{{s:{s},seq:{i}}}\n");
        } else {
            sup += &format!("{{k:{k},s:{s},c:\"const\",seq:{i}}}\n");
        }
    }
    sup
}

const QUERIES: &[&str] = &[
    "sort k",
    "sort k desc nulls first",
    "sort s, k desc",
    "sort c, seq desc",
    "sort typeof(k), k",
    "sort -r",
    "where seq % 3 != 0 | sort k",
    "where seq % 3 != 0 | sort s nulls first, k",
    "top 7 k",
    "where seq % 2 == 0 | top 7 s, k desc",
    "uniq",
    "uniq -c",
    "values ok(k) | uniq -c",
    "sort k | values ok(k) | uniq -c",
    "where seq % 3 != 0 | values s | uniq -c",
];

/// Sorts, tops and uniqs of BSUP vectors, in memory and spilled to many
/// runs, match those of the same values read from SUP.
#[test]
fn bsup_vectors_match_sup() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut rng = Rng(17);
    let mut failures = Vec::new();
    for (case, flags) in [
        &["-framecap", "7"][..],
        &["-framecap", "500"],
        &["-framecap", "300", "-c", "fuse"],
    ]
    .iter()
    .enumerate()
    {
        let name = format!("v{case}");
        // The values of a file written by fuse are fused.
        let fused = flags.contains(&"fuse");
        write(dir, &name, &mixed(&mut rng, 2000), flags);
        for q in QUERIES {
            let reference = if fused {
                format!("fuse | {q}")
            } else {
                q.to_string()
            };
            let want = run(dir, &["-s", "-c", &reference, &format!("{name}.sup")]);
            assert!(
                !want.contains("rror") && !want.contains(" at line "),
                "{q}: {want:.300}"
            );
            for mem in ["1GiB", "1KiB", "1B"] {
                let got = run(
                    dir,
                    &["-sortmem", mem, "-s", "-c", q, &format!("{name}.bsup")],
                );
                if got != want {
                    failures.push(format!("{name} {flags:?} -sortmem {mem}: {q}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(fs::read_dir(dir).unwrap().count(), 6, "files left behind");
}

/// A sort is stable in memory and across runs: values with equal keys
/// keep their input order, as a sort broken by their order (`seq`) has
/// them, for narrow values (runs of column frames) and wide records of
/// many types (runs of row frames).
#[test]
fn stable_across_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut rng = Rng(29);
    let mut narrow = String::new();
    for seq in 0..5000 {
        let k = ["1", "2", "\"a\"", "null", "2.5"][rng.below(5)];
        narrow += &format!("{{k:{k},seq:{seq}}}\n");
    }
    write(dir, "narrow", &narrow, &[]);
    // Records of 20 types of 200 fields each, so a run has more columns
    // than a frame has values.
    let mut wide = String::new();
    for seq in 0..3000 {
        let t = rng.below(20);
        let fields: Vec<String> = (0..200).map(|f| format!("f{t}_{f}:{f}")).collect();
        let k = rng.below(4);
        wide += &format!("{{k:{k},{},seq:{seq}}}\n", fields.join(","));
    }
    write(dir, "wide", &wide, &[]);
    for name in ["narrow", "wide"] {
        let file = format!("{name}.bsup");
        for (q, by_seq) in [
            ("sort k", "sort k, seq"),
            ("sort k desc", "sort k desc, seq"),
            ("sort k nulls first", "sort k nulls first, seq"),
            ("sort -r k", "sort k desc nulls last, seq"),
        ] {
            let want = run(dir, &["-s", "-c", by_seq, &file]);
            for mem in ["1GiB", "64KiB", "1B"] {
                let got = run(dir, &["-sortmem", mem, "-s", "-c", q, &file]);
                assert!(got == want, "{name} -sortmem {mem}: {q}");
            }
        }
    }
}

/// A sort's spilled runs have no names in the temporary directory, so
/// none are left there however the process ends: killed, or canceled by
/// SIGINT while it spills.
#[test]
fn killed_spill_leaves_no_files() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut rng = Rng(5);
    let mut sup = String::new();
    for i in 0..200_000 {
        sup += &format!("{{k:{},s:\"s{i}\"}}\n", rng.below(1_000_000));
    }
    write(dir, "big", &sup, &[]);
    let spill = dir.join("spill");
    fs::create_dir(&spill).unwrap();
    for signal in ["-INT", "-KILL"] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_super"))
            .args([
                "-sortmem",
                "1B",
                "-f",
                "bsup",
                "-o",
                "/dev/null",
                "-c",
                "sort k",
            ])
            .arg(dir.join("big.bsup"))
            .env("TMPDIR", &spill)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let pid = child.id().to_string();
        Command::new("kill").args([signal, &pid]).status().unwrap();
        let start = Instant::now();
        child.wait().unwrap();
        assert!(start.elapsed() < Duration::from_secs(60));
        let left: Vec<_> = fs::read_dir(&spill).unwrap().collect();
        assert!(left.is_empty(), "{signal}: {left:?}");
    }
}

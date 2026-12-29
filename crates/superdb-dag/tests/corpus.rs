//! Round-trips the DAG of every SPQ query in Go's ztests.
//!
//! For each query, `super compile -dag -f bsup` writes the DAG (plain, then
//! optimized with `-O`, then parallelized with `-P 2`), which is read into
//! the Rust DAG types and marshaled back.  A DAG round-trips if
//!
//! 1. the value marshaled from the Rust DAG equals the value Go wrote,
//!    types included (`superdb::Value` equality, so e.g. `[]::[null]` and
//!    `[]::[{...}]` differ), and
//! 2. the Rust DAG read back from its own BSUP equals itself.
//!
//! Then, as a check that doesn't depend on superdb's reader, `super -s`
//! formats all of Go's DAGs and all of the Rust ones, which must match
//! line for line.
//!
//! A query is compiled as Go's ztest runner does (`ZTest.RunInternal`): an
//! input is read from stdin (`stdio:stdin`) with the test's input flags,
//! and inputs are statically type checked unless the test says
//! `-dynamic`.  Queries that `super compile` rejects are excluded and
//! counted by error.  They must be tests that expect an error or are
//! skipped: any other exclusion fails the test, since it means a query was
//! compiled differently than the ztest runner compiles it.
//!
//! It runs `$SUPER` on the ztests in the workspace's `ztests/`.  Without
//! SUPER it skips, loudly.
//!
//! With SUPER_TEST_SCALE=quick, it checks about a fifth of the queries, at
//! least one from each directory.

mod common;
mod ztest;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use superdb::bsup::Reader;

use common::{count_kinds, round_trip, super_cmd};

const MODES: &[(&str, &[&str])] = &[
    ("plain", &["-dag"]),
    ("-O", &["-O"]),
    ("-P 2", &["-P", "2"]),
];

/// The workspace's ztests.
fn ztests_dir() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../ztests"))
}

/// Returns the input flags of a ztest's `flags` (Go's `inputflags`), which
/// are the ones `super compile` needs.  Output flags (`-f`, `-s`, `-pretty`,
/// ...) would change what `super compile` writes, so they're dropped.
fn input_flags(flags: &str) -> (Vec<String>, bool) {
    const WITH_ARG: &[&str] = &["-i", "-csv.delim", "-json.inputcapbytes", "-inputcap"];
    const BOOL: &[&str] = &["-dynamic", "-static", "-json.maps"];
    const OUT_WITH_ARG: &[&str] = &["-f", "-pretty", "-o", "-split", "-splitsize", "-framecap"];
    let mut out = Vec::new();
    let mut dynamic = false;
    let mut it = flags.split_whitespace();
    while let Some(f) = it.next() {
        let name = f.split('=').next().unwrap();
        let has_value = f.contains('=');
        if WITH_ARG.contains(&name) {
            out.push(f.to_string());
            if !has_value {
                out.extend(it.next().map(String::from));
            }
        } else if BOOL.contains(&name) {
            dynamic |= name == "-dynamic";
            out.push(f.to_string());
        } else if OUT_WITH_ARG.contains(&name) && !has_value {
            it.next();
        }
    }
    (out, dynamic)
}

enum Outcome {
    /// Go's BSUP and the BSUP written from the Rust DAG.
    Ok(Vec<u8>, Vec<u8>),
    Excluded(String),
    Failed(String),
}

fn compile(cmd: &str, t: &ztest::SpqTest, mode: &[&str]) -> Result<Vec<u8>, String> {
    let (mut args, dynamic) = input_flags(&t.flags);
    args.insert(0, "compile".into());
    if !dynamic {
        args.push("-static".into());
    }
    args.extend(mode.iter().map(|s| s.to_string()));
    args.extend(["-f".into(), "bsup".into(), t.spq.clone()]);
    if t.input.is_some() {
        args.push("-".into());
    }
    let mut child = Command::new(cmd)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("can't run {cmd}: {e}"));
    let mut stdin = child.stdin.take().unwrap();
    let input = t.input.clone().unwrap_or_default();
    // Write from a thread so a query that doesn't read its input can't
    // deadlock.
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    if out.status.success() {
        Ok(out.stdout)
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(err.lines().next().unwrap_or("(no message)").to_string())
    }
}

/// Returns the `super -s` text of a file of BSUP values.
fn format_sup(cmd: &str, path: &Path) -> String {
    let out = Command::new(cmd).arg("-s").arg(path).output().unwrap();
    assert!(
        out.status.success(),
        "super -s {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn corpus() {
    let Some(cmd) = super_cmd("the DAG corpus test") else {
        return;
    };
    let root = ztests_dir();
    let files = ztest::files(&root);
    assert!(!files.is_empty(), "no ztests under {}", root.display());
    let mut tests = Vec::new();
    let mut bad_files = Vec::new();
    for f in &files {
        match ztest::spq_tests(&root, f) {
            Ok(ts) => tests.extend(ts),
            Err(e) => bad_files.push(format!("{}: {e}", f.display())),
        }
    }
    superdb_testutil::sample(&mut tests, 5, |t| t.name());

    let jobs: Vec<(usize, usize)> = (0..tests.len())
        .flat_map(|t| (0..MODES.len()).map(move |m| (t, m)))
        .collect();
    let results: Vec<Mutex<Option<Outcome>>> = jobs.iter().map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&(t, m)) = jobs.get(i) else { break };
                    let outcome = match compile(&cmd, &tests[t], MODES[m].1) {
                        Err(e) => Outcome::Excluded(e),
                        Ok(go) => match round_trip(&go) {
                            Ok(rust) => Outcome::Ok(go, rust),
                            Err(e) => Outcome::Failed(e),
                        },
                    };
                    *results[i].lock().unwrap() = Some(outcome);
                }
            });
        }
    });

    // Summarize per mode.
    let tmp = std::env::temp_dir().join(format!("superdb-dag-corpus-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let mut failures = Vec::new();
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    eprintln!(
        "DAG corpus: {} ztest files, {} SPQ queries ({} files unreadable)",
        files.len(),
        tests.len(),
        bad_files.len()
    );
    for f in &bad_files {
        eprintln!("  unreadable: {f}");
    }
    for (m, (mode, _)) in MODES.iter().enumerate() {
        let mut ok = 0;
        // Exclusions of tests that don't expect an error, by reason, with an
        // example.
        let mut excluded: BTreeMap<String, (usize, String)> = BTreeMap::new();
        let mut expected_errors = 0;
        let mut skipped = 0;
        let mut go_all = Vec::new();
        let mut rust_all = Vec::new();
        for (i, &(t, jm)) in jobs.iter().enumerate() {
            if jm != m {
                continue;
            }
            match results[i].lock().unwrap().take().unwrap() {
                Outcome::Ok(go, rust) => {
                    ok += 1;
                    let v = Reader::new(rust.as_slice()).next_value().unwrap().unwrap();
                    count_kinds(&v, &mut kinds);
                    go_all.extend_from_slice(&go);
                    // Concatenated BSUP streams are a BSUP stream.  (One
                    // writer for all the DAGs would be simpler, but superdb's
                    // fuser takes minutes to fuse their types.)
                    rust_all.extend_from_slice(&rust);
                }
                Outcome::Excluded(_) if tests[t].expects_error => expected_errors += 1,
                Outcome::Excluded(_) if tests[t].skipped => skipped += 1,
                Outcome::Excluded(e) => {
                    let n = excluded.entry(reason(&e)).or_insert((0, tests[t].name()));
                    n.0 += 1;
                }
                Outcome::Failed(e) => failures.push(format!("{mode} {}: {e}", tests[t].name())),
            }
        }
        // Compare Go's and Rust's DAGs as super formats them.
        let go_path = tmp.join(format!("go{m}.bsup"));
        let rust_path = tmp.join(format!("rust{m}.bsup"));
        std::fs::write(&go_path, &go_all).unwrap();
        std::fs::write(&rust_path, &rust_all).unwrap();
        let (go_sup, rust_sup) = (format_sup(&cmd, &go_path), format_sup(&cmd, &rust_path));
        let mut sup_diffs = 0;
        if go_sup.lines().count() != ok {
            failures.push(format!(
                "{mode}: super -s wrote {} lines for {ok} DAGs",
                go_sup.lines().count()
            ));
        }
        for (k, (g, r)) in go_sup.lines().zip(rust_sup.lines()).enumerate() {
            if g != r {
                sup_diffs += 1;
                failures.push(format!(
                    "{mode}: DAG {k} formats differently:\n  Go:   {g}\n  Rust: {r}"
                ));
            }
        }
        if go_sup.lines().count() != rust_sup.lines().count() {
            failures.push(format!(
                "{mode}: Go and Rust formatted different numbers of DAGs"
            ));
        }
        let other = excluded.values().map(|n| n.0).sum::<usize>();
        let failed = tests.len() - ok - expected_errors - skipped - other;
        eprintln!(
            "  {mode}: {ok} round-tripped, {} excluded ({expected_errors} expect an error, \
             {skipped} skipped tests, {other} others), {failed} failed; \
             super -s: {sup_diffs} lines differ",
            expected_errors + skipped + other,
        );
        if other > 0 {
            failures.push(format!(
                "{mode}: {other} queries that should compile were excluded"
            ));
        }
        let mut reasons: Vec<_> = excluded.into_iter().collect();
        reasons.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.0.cmp(&b.0)));
        for (r, n) in reasons {
            eprintln!("      excluded {:4}: {r} (e.g., {})", n.0, n.1);
        }
    }
    std::fs::remove_dir_all(&tmp).unwrap();
    eprintln!("  kinds seen ({}):", kinds.len());
    for (k, n) in &kinds {
        eprintln!("      {k:20} {n}");
    }
    assert!(bad_files.is_empty(), "unreadable ztest files");
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// Returns an error message without the parts that vary by query, so
/// exclusions can be counted by kind.
fn reason(e: &str) -> String {
    let e = e.split(" at line ").next().unwrap();
    let mut out = String::new();
    let mut in_quote = false;
    for c in e.chars() {
        if c == '"' {
            in_quote = !in_quote;
            if in_quote {
                out.push_str("\"…");
            } else {
                out.push('"');
            }
        } else if !in_quote {
            out.push(c);
        }
    }
    out
}

//! Round trip of Go's AST for every query in super's test corpus: Go's
//! `super compile -f bsup` writes the AST, the Rust `ast` types read it
//! through serde, and `ast::marshal` must write back the same value.
//!
//! "The same value" means equal `superdb::Value`s, which compare types as
//! well as values (e.g., the element type of an empty array and the union
//! type of an array of mixed types).  The test also counts how many BSUP
//! encodings of the Rust value are byte-for-byte identical to Go's, and for
//! any that aren't, it has `super` format both as SUP and compares the
//! text, so a difference in encoding can't hide a difference in value.
//!
//! It runs `$SUPER` on the queries in the workspace's `ztests/`
//! and `book/`, copied from the super source tree that `$SUPER` was built
//! from: the ztest and book queries, the lines of
//! `compiler/parser/valid.spq`, and the lines of `data/extra.spq`, which
//! produce node kinds the others don't.  A query that `super compile`
//! rejects is excluded only if its source expects it to fail or skips it
//! (see `corpus::Query::may_fail`); any other compile failure fails the
//! test.  Without `SUPER` it reports that it skipped and passes.
//!
//! With SUPER_TEST_SCALE=quick, it checks about a fifth of the ztest
//! queries, at least one from each directory, and all of the others.

mod corpus;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use superdb_compiler::ast;

/// Writes to stderr past the test harness's capture, so it's seen even
/// when the test passes.
macro_rules! report {
    ($($arg:tt)*) => {
        { let _ = writeln!(std::io::stderr(), $($arg)*); }
    };
}

#[test]
fn corpus_round_trip() {
    let Some(sup) = std::env::var_os("SUPER") else {
        report!("SKIPPED ast_corpus::corpus_round_trip: SUPER is not set");
        return;
    };
    let src = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../ztests"));
    assert!(
        src.join("runtime/ztests").is_dir(),
        "{} doesn't hold the ztests",
        src.display()
    );
    let mut ztests = corpus::ztest_queries(&src);
    superdb_testutil::sample(&mut ztests, 5, |q| q.source.clone());
    let book = corpus::book_queries(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")));
    let valid = corpus::line_queries(
        &src.join("compiler/parser/valid.spq"),
        "compiler/parser/valid.spq",
    );
    let extra = corpus::line_queries(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/extra.spq"),
        "superdb-compiler/tests/data/extra.spq",
    );
    let (nztests, nbook, nvalid, nextra) = (ztests.len(), book.len(), valid.len(), extra.len());
    let queries: Vec<corpus::Query> = ztests
        .into_iter()
        .chain(book)
        .chain(valid)
        .chain(extra)
        .collect();

    let results = Mutex::new(vec![None; queries.len()]);
    let next = Mutex::new(0);
    let nthreads = std::thread::available_parallelism().map_or(4, |n| n.get());
    std::thread::scope(|s| {
        for _ in 0..nthreads {
            s.spawn(|| {
                loop {
                    let i = {
                        let mut next = next.lock().unwrap();
                        *next += 1;
                        *next - 1
                    };
                    let Some(q) = queries.get(i) else { break };
                    let r = round_trip(sup.as_ref(), q);
                    results.lock().unwrap()[i] = Some(r);
                }
            });
        }
    });
    let results: Vec<Outcome> = results
        .into_inner()
        .unwrap()
        .into_iter()
        .flatten()
        .collect();

    let count = |pred: &dyn Fn(&Outcome) -> bool| results.iter().filter(|r| pred(r)).count();
    let excluded = count(&|r| matches!(r, Outcome::Excluded(_)));
    let passed = count(&|r| matches!(r, Outcome::Passed { .. }));
    let identical = count(&|r| matches!(r, Outcome::Passed { identical: true }));
    let mut failures = Vec::new();
    report!(
        "ast_corpus: {} queries ({} ztest, {} book, {} valid.spq, {} extra.spq), \
         {} excluded, {} round-tripped ({} with identical BSUP), {} failed",
        queries.len(),
        nztests,
        nbook,
        nvalid,
        nextra,
        excluded,
        passed,
        identical,
        queries.len() - excluded - passed
    );
    for (q, r) in queries.iter().zip(&results) {
        match r {
            Outcome::Excluded(why) => report!("  excluded {}: {why}", q.source),
            Outcome::Failed(why) => {
                failures.push(format!("{}: {why}\n  query: {}", q.source, q.text))
            }
            Outcome::Passed { identical: false } => {
                report!("  equal values but different BSUP bytes {}", q.source)
            }
            Outcome::Passed { identical: true } => {}
        }
    }
    assert!(passed > 0, "no query round-tripped");
    assert!(
        failures.is_empty(),
        "{} of {} queries failed:\n{}",
        failures.len(),
        queries.len(),
        failures.join("\n")
    );
}

#[derive(Clone, Debug)]
enum Outcome {
    /// `super compile` rejected a query whose source expects it to fail.
    Excluded(String),
    Failed(String),
    Passed {
        identical: bool,
    },
}

fn round_trip(sup: &std::ffi::OsStr, q: &corpus::Query) -> Outcome {
    let query = q.text.as_str();
    if query.starts_with('-') {
        return Outcome::Failed("query starts with '-' and would be read as a flag".into());
    }
    let out = Command::new(sup)
        .args(["compile", "-f", "bsup", query])
        .output()
        .expect("running $SUPER");
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = format!("{}: {}", out.status, err.lines().next().unwrap_or(""));
        return match &q.may_fail {
            Some(why) => Outcome::Excluded(format!("{why}; {err}")),
            None => Outcome::Failed(format!("super compile failed: {err}")),
        };
    }
    let go_bsup = out.stdout;
    let mut r = superdb::bsup::Reader::new(&go_bsup[..]);
    let go_val = match r.next_value() {
        Ok(Some(v)) => v,
        Ok(None) => return Outcome::Failed("no value in Go's output".into()),
        Err(e) => return Outcome::Failed(format!("reading Go's BSUP: {e}")),
    };
    if !matches!(r.next_value(), Ok(None)) {
        return Outcome::Failed("more than one value in Go's output".into());
    }
    let seq = match ast::unmarshal(&go_val) {
        Ok(seq) => seq,
        Err(e) => return Outcome::Failed(format!("unmarshal: {e}")),
    };
    let rust_val = ast::marshal(&seq);
    if rust_val != go_val {
        return Outcome::Failed(format!(
            "values differ:\n  go:   {go_val}\n  rust: {rust_val}"
        ));
    }
    // super writes column frames by default.
    let opts = superdb::bsup::WriterOptions {
        column_frames: true,
        ..Default::default()
    };
    let mut w = superdb::bsup::Writer::with_options(Vec::new(), opts);
    if let Err(e) = w.write_value(&rust_val) {
        return Outcome::Failed(format!("writing BSUP: {e}"));
    }
    let rust_bsup = match w.finish() {
        Ok(b) => b,
        Err(e) => return Outcome::Failed(format!("writing BSUP: {e}")),
    };
    if rust_bsup == go_bsup {
        return Outcome::Passed { identical: true };
    }
    // Different bytes: compare the values as super reads them.
    let go_sup = to_sup(sup, &go_bsup);
    let rust_sup = to_sup(sup, &rust_bsup);
    match (go_sup, rust_sup) {
        (Ok(g), Ok(r)) if g == r => Outcome::Passed { identical: false },
        (Ok(g), Ok(r)) => Outcome::Failed(format!(
            "super reads different values:\n  go:   {g}\n  rust: {r}"
        )),
        (Err(e), _) | (_, Err(e)) => Outcome::Failed(e),
    }
}

/// Returns the SUP that `super -s` writes for `bsup`.
fn to_sup(sup: &std::ffi::OsStr, bsup: &[u8]) -> Result<String, String> {
    let mut child = Command::new(sup)
        .args(["-i", "bsup", "-s", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("running $SUPER");
    child.stdin.take().unwrap().write_all(bsup).unwrap();
    let out = child.wait_with_output().unwrap();
    if !out.status.success() {
        return Err(format!(
            "super -s: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8(out.stdout).unwrap())
}

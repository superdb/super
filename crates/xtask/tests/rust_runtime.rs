//! Differential tests of the Rust runtime: queries run with Go `super`
//! and on the Rust runtime (with Go compiling them) must give the same
//! output and error.  They cover what the pass-listed ztests don't reach:
//! `count` (whose ztest is a script test), `head` with a nonzero count,
//! and the done/EOS protocol across operators.  They need $SUPER, the Go
//! binary, and pass without checking anything when it isn't set.

use std::path::PathBuf;
use std::time::Duration;

use xtask::ztest::rust::RustRuntime;
use xtask::ztest::{ExternalSuper, SpqResult, SpqRunner, from_yaml_str};

/// (query, input, flags)
const CASES: &[(&str, Option<&str>, &str)] = &[
    // count
    ("values {x:1},{x:2} | count", None, ""),
    ("values null,null | count {count}", None, ""),
    ("values {x:1},{x:2} | count {...this,row_number}", None, ""),
    (
        "values {x:1,y:1},{x:2,y:2} | count {x,row_number}",
        None,
        "",
    ),
    ("count", Some("1 2 3"), ""),
    ("head 2 | count", Some("1 2 3"), ""),
    ("count | head 1", Some("1 2 3"), ""),
    // head
    ("head 2", Some("1 2 3"), ""),
    ("head 5", Some("1 2 3"), ""),
    ("head 1 | head 1", Some("1 2 3"), ""),
    ("where this > 1 | head 1", Some("1 2 3"), ""),
    ("head 2 | tail 1", Some("1 2 3 4"), ""),
    ("tail 3 | head 2", Some("1 2 3 4"), ""),
    ("head", Some("{a:1} {a:2}"), ""),
    // a batch boundary: SUP is read 100 values at a time
    ("head 150 | count | tail 1", Some(HUNDREDS), ""),
    ("tail 120 | head 1", Some(HUNDREDS), ""),
    ("where this >= 120 | count | tail 1", Some(HUNDREDS), ""),
    // where and logic
    ("where x == 1 or x == 3", Some("{x:1} {x:2} {x:3}"), ""),
    ("where not (x == 1)", Some("{x:1} {x:2} {x:3}"), ""),
    (
        "where x > 1 and y",
        Some("{x:1,y:true} {x:2,y:false} {x:3,y:true}"),
        "",
    ),
    ("where x", Some("{x:1}"), "-dynamic"),
    ("where x == 1", Some("{x:1} {y:2} {x:\"a\"}"), "-dynamic"),
    (
        "where x.y == 1",
        Some("{x:{y:1}} {x:{y:2}} {x:1}"),
        "-dynamic",
    ),
    // values
    ("values x, y", Some("{x:1,y:\"a\"} {x:2,y:\"b\"}"), ""),
    ("values {a:x,b:{c:x}}", Some("{x:1} {x:2}"), ""),
    ("values {...this, z:1}", Some("{x:1} {x:2}"), ""),
    ("values x", Some("{x:1} {y:2}"), "-dynamic"),
    // JSON input, and -i
    ("pass", Some("{\"a\":1}\n{\"a\":[1,\"b\"]}\n"), ""),
    ("values a", Some("{\"a\":1}\n{\"a\":2.5}\n"), "-i json"),
    ("pass", Some("1 2"), "-i sup"),
    // errors
    ("pass", Some("{x:1} {x:"), ""),
    ("pass", Some("{x:1}\n{x:"), "-i sup"),
    ("values y", Some("{x:1}"), "-dynamic"),
    ("values {x:1}.y", None, "-dynamic"),
    ("where 1", None, ""),
];

const HUNDREDS: &str = include_str!("data/hundreds.sup");

fn spq_test(query: &str, input: Option<&str>, flags: &str) -> xtask::ztest::ZTest {
    let mut yaml = format!("spq: {query:?}\nflags: {flags:?}\noutput: \"\"\n");
    if let Some(input) = input {
        yaml.push_str(&format!("input: {input:?}\n"));
    }
    from_yaml_str(&yaml).unwrap().remove(0)
}

#[test]
fn rust_runtime_matches_go() {
    let Some(super_bin) = std::env::var_os("SUPER") else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let super_bin = PathBuf::from(super_bin);
    let go = ExternalSuper {
        super_path: super_bin.clone(),
        env: vec![],
    };
    let rust = RustRuntime {
        go_super: super_bin,
    };
    let timeout = Duration::from_secs(60);
    let mut bad = Vec::new();
    for &(query, input, flags) in CASES {
        let z = spq_test(query, input, flags);
        let want: SpqResult = go.run(&z, timeout).unwrap();
        let got = match rust.run(&z, timeout) {
            Ok(got) => got,
            Err(e) => {
                bad.push(format!("{query:?} {flags}: {e}"));
                continue;
            }
        };
        if got.output != want.output || got.error != want.error {
            bad.push(format!(
                "{query:?} {flags}:\n  go:   {:?} {:?}\n  rust: {:?} {:?}",
                String::from_utf8_lossy(&want.output),
                want.error,
                String::from_utf8_lossy(&got.output),
                got.error
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

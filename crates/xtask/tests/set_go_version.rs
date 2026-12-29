//! `port/set-go-version.sh`, which CI runs before it builds Go's `super`.
#![cfg(unix)]

use std::path::Path;
use std::process::Command;

/// Runs the script on a tree whose Rust source is `rust` and whose Go source
/// is `go`, and returns whether it succeeded and what the Go source is then.
fn run(rust: &str, go: &str) -> (bool, String) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../port/set-go-version.sh");
    let tmp = tempfile::tempdir().unwrap();
    let file = |name: &str, text: &str| {
        let path = tmp.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    };
    let copy = file("port/set.sh", &std::fs::read_to_string(script).unwrap());
    file("crates/superdb/src/bsup/mod.rs", rust);
    let version = file("go/bsup/version.go", go);
    let out = Command::new("sh")
        .arg(copy)
        .arg(tmp.path().join("go"))
        .output()
        .unwrap();
    let go = std::fs::read_to_string(version).unwrap();
    (out.status.success(), go)
}

#[test]
fn set_go_version() {
    let go = "package bsup\n\nvar CurrentVersion = Version{3, 0}\n";
    let major = "pub const VERSION_MAJOR: u8 = 0;\n";
    let minor = "pub const VERSION_MINOR: u16 = 34;\n";
    let want = go.replace("{3, 0}", "{0, 34}");
    assert_eq!(run(&format!("{major}{minor}"), go), (true, want));
    // It changes nothing if it can't find either version, or fails if it
    // can't find where to put it.
    for rust in [
        format!("{major}pub const VERSION_MINOR: u16 = 0_34;\n"),
        minor.to_string(),
        String::new(),
    ] {
        assert_eq!(run(&rust, go), (false, go.to_string()), "{rust}");
    }
    assert!(!run(&format!("{major}{minor}"), "package bsup\n").0);
    let here = include_str!("../../superdb/src/bsup/mod.rs");
    assert!(run(here, go).0);
}

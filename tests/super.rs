//! Tests that SuperDB's super command reads the BSUP that this crate writes
//! as the same values, and that what super writes back reads into the
//! original Rust values.  They run $SUPER, or super on the path, which must
//! read and write the BSUP version that this crate does.  If SUPER isn't set
//! and super can't be run, they pass without checking anything.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde::{Deserialize, Serialize};
use superdb::bsup::{Reader, Writer};
use superdb::Value;

fn super_cmd() -> Option<String> {
    if let Ok(cmd) = std::env::var("SUPER") {
        return Some(cmd);
    }
    match Command::new("super").arg("-version").output() {
        Ok(out) if out.status.success() => Some("super".into()),
        _ => {
            eprintln!("skipping: SUPER isn't set and super can't be run");
            None
        }
    }
}

/// Runs super with `args` on a file holding `bytes` and returns its output.
fn run_super(cmd: &str, args: &[&str], name: &str, bytes: &[u8]) -> Vec<u8> {
    let path = std::env::temp_dir().join(format!("superdb-{}-{name}.bsup", std::process::id()));
    fs::write(&path, bytes).unwrap();
    let out = Command::new(cmd)
        .args(args)
        .arg(&path)
        .output()
        .unwrap_or_else(|e| panic!("can't run {cmd}: {e}"));
    fs::remove_file(&path).unwrap();
    assert!(
        out.status.success(),
        "{cmd} {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn data(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

#[test]
fn values() {
    let Some(cmd) = super_cmd() else { return };
    for stem in ["types", "mixed"] {
        let bytes = fs::read(data(&format!("{stem}.cols.bsup"))).unwrap();
        let vals: Vec<Value> = Reader::new(&bytes[..]).collect::<Result<_, _>>().unwrap();
        let mut w = Writer::new(Vec::new());
        for v in &vals {
            w.write_value(v).unwrap();
        }
        let out = run_super(&cmd, &["-s"], stem, &w.finish().unwrap());
        let expected = fs::read_to_string(data(&format!("{stem}.expected.sup"))).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), expected, "{stem}");
    }
}

// The types and values from the blog post "Algebraic Types, End to End"
// (book/src/blog/end-to-end.md in superdb/super).

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Shape {
    id: i64,
    dimensions: Dimensions,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum Dimensions {
    Rectangle { width: i64, height: i64 },
    Circle { radius: i64 },
    Square { side: i64 },
    Vector(Vec<i64>),
}

#[test]
fn shapes() {
    let Some(cmd) = super_cmd() else { return };
    let shapes = vec![
        Shape {
            id: 1,
            dimensions: Dimensions::Rectangle {
                width: 2,
                height: 1,
            },
        },
        Shape {
            id: 2,
            dimensions: Dimensions::Circle { radius: 3 },
        },
        Shape {
            id: 3,
            dimensions: Dimensions::Square { side: 5 },
        },
        Shape {
            id: 4,
            dimensions: Dimensions::Circle { radius: 7 },
        },
        Shape {
            id: 5,
            dimensions: Dimensions::Vector(vec![1, 2, 3, 2, 1]),
        },
    ];
    let out = run_super(
        &cmd,
        &["-f", "bsup"],
        "shapes",
        &superdb::to_vec(&shapes).unwrap(),
    );
    // super passes on the values and types that the crate wrote...
    let vals: Vec<Value> = Reader::new(&out[..]).collect::<Result<_, _>>().unwrap();
    let want: Vec<Value> = shapes
        .iter()
        .map(|s| superdb::to_value(s).unwrap())
        .collect();
    assert_eq!(vals, want);
    // ...and they read back into the original Rust values.
    assert_eq!(superdb::from_slice::<Shape>(&out).unwrap(), shapes);
}

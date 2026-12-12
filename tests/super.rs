//! Tests that SuperDB's super command reads the BSUP that this crate writes
//! as the same values, and that what super writes back reads into the
//! original Rust values.  They run $SUPER, or super on the path, which must
//! read and write the BSUP version that this crate does.  If SUPER isn't set
//! and super can't be run, they pass without checking anything.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde::{Deserialize, Serialize};
use superdb::bsup::{Reader, Writer, WriterOptions};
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

fn columnar() -> WriterOptions {
    WriterOptions {
        column_frames: true,
        ..WriterOptions::default()
    }
}

/// Has super read `vals` written in column frames and checks that what it
/// writes back has the same values.
fn check_columns(cmd: &str, name: &str, vals: &[Value]) {
    let mut w = Writer::with_options(Vec::new(), columnar());
    for v in vals {
        w.write_value(v).unwrap();
    }
    let out = run_super(cmd, &["-f", "bsup"], name, &w.finish().unwrap());
    let got: Vec<Value> = Reader::new(&out[..]).collect::<Result<_, _>>().unwrap();
    // The values are compared as SUP since some have types that refer to
    // themselves.
    let sup = |vals: &[Value]| {
        let mut f = superdb::sup::Formatter::new();
        vals.iter().map(|v| f.format(v)).collect::<Vec<_>>()
    };
    assert!(
        sup(&got) == sup(vals),
        "{name}: super read different values"
    );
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
        let expected = fs::read_to_string(data(&format!("{stem}.expected.sup"))).unwrap();
        // In row frames and in column frames, in one frame and in several.
        let small = WriterOptions {
            frame_values: 50,
            ..columnar()
        };
        for (kind, opts) in [
            ("rows", WriterOptions::default()),
            ("columns", columnar()),
            ("small-columns", small),
        ] {
            let mut w = Writer::with_options(Vec::new(), opts);
            for v in &vals {
                w.write_value(v).unwrap();
            }
            let name = format!("{stem}-{kind}");
            let out = run_super(&cmd, &["-s"], &name, &w.finish().unwrap());
            assert_eq!(String::from_utf8(out).unwrap(), expected, "{name}");
        }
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

#[derive(Debug, PartialEq, Clone, Serialize, Deserialize)]
struct Tree {
    label: String,
    kids: Vec<Tree>,
    next: Option<Box<Tree>>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Row {
    seq: i64,
    word: String,
    text: String,
    ratio: f64,
    flag: bool,
    maybe: Option<i64>,
    never: Option<String>,
    shape: Dimensions,
    tree: Tree,
}

fn leaf(label: &str) -> Tree {
    Tree {
        label: label.into(),
        kids: vec![],
        next: None,
    }
}

/// Values that exercise what the column frames in tests/data don't: the
/// crate's own LZ4 compression (of strings and floats), a type that refers
/// to itself, options of each mix, and frames of one, two, and more types.
#[test]
fn column_frames() {
    let Some(cmd) = super_cmd() else { return };
    let rows: Vec<Value> = (0..500)
        .map(|i| {
            let row = Row {
                seq: i,
                word: ["alpha", "beta", "gamma"][i as usize % 3].into(),
                text: format!("the quick brown fox jumps over the lazy dog {}", i % 10),
                ratio: (i % 20) as f64 / 4.0,
                flag: i % 3 == 0,
                maybe: (i % 5 != 0).then_some(i * 1000),
                never: None,
                shape: match i % 3 {
                    0 => Dimensions::Circle { radius: i },
                    1 => Dimensions::Square { side: i },
                    _ => Dimensions::Vector(vec![i; (i % 4) as usize]),
                },
                tree: Tree {
                    label: "root".into(),
                    kids: (0..i % 3).map(|_| leaf("kid")).collect(),
                    next: (i % 2 == 0).then(|| Box::new(leaf("next"))),
                },
            };
            superdb::to_value(&row).unwrap()
        })
        .collect();
    check_columns(&cmd, "rows", &rows);
    // A type that refers to itself, with no values of the type inside.
    check_columns(&cmd, "leaf", &[superdb::to_value(&leaf("leaf")).unwrap()]);
    // Frames of two types and of more.
    let mut two = Vec::new();
    let mut many = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        two.push(row.clone());
        many.push(row.clone());
        if i % 3 == 0 {
            two.push(Value::Int64(i as i64));
            many.push(Value::Int64(i as i64));
        }
        if i % 7 == 0 {
            many.push(Value::String(format!("s{i}")));
            many.push(Value::Null);
        }
    }
    check_columns(&cmd, "two-types", &two);
    check_columns(&cmd, "many-types", &many);
    // The Rust values come back too.
    let mut w = Writer::with_options(Vec::new(), columnar());
    for v in &rows {
        w.write_value(v).unwrap();
    }
    let out = run_super(&cmd, &["-f", "bsup"], "rust", &w.finish().unwrap());
    let back = superdb::from_slice::<Row>(&out).unwrap();
    assert_eq!(back.len(), 500);
    assert_eq!(
        back[7].text,
        "the quick brown fox jumps over the lazy dog 7"
    );
    assert_eq!(back[7].maybe, Some(7000));
    assert_eq!(back[10].maybe, None);
}

/// super may skip a column frame whose zone map rules out a query's
/// matches, so queries on a file of many small frames must still find
/// every match.
#[test]
fn zone_maps() {
    let Some(cmd) = super_cmd() else { return };
    let opts = WriterOptions {
        frame_values: 50,
        ..columnar()
    };
    let mut w = Writer::with_options(Vec::new(), opts);
    for i in 0..1000i64 {
        // Fields that are sorted, clustered, and scattered across the
        // frames, one whose bounds are cut short, and one that's absent
        // from some frames (which isn't queried, since a query on a field
        // that some values lack may be an error).
        let mut fields = vec![
            ("seq", Value::Int64(i)),
            ("bucket", Value::String(format!("bucket{:02}", i / 100))),
            ("scattered", Value::Uint32((i * 7919 % 1000) as u32)),
            (
                "long",
                Value::String(format!("{}-{:04}", "x".repeat(40), i)),
            ),
            ("ratio", Value::Float64(i as f64 / 8.0)),
            (
                "addr",
                Value::Ip(format!("10.0.{}.{}", i / 250, i % 250).parse().unwrap()),
            ),
        ];
        if (300..600).contains(&i) {
            fields.push(("sometimes", Value::Int64(-i)));
        }
        w.write_value(&Value::record(fields)).unwrap();
    }
    let bytes = w.finish().unwrap();
    let long = format!("{}-0777", "x".repeat(40));
    let queries = [
        ("seq == 123".to_string(), 1),
        ("seq >= 100 and seq < 175".to_string(), 75),
        ("seq < 0".to_string(), 0),
        ("seq > 998".to_string(), 1),
        ("bucket == \"bucket04\"".to_string(), 100),
        ("bucket > \"bucket08\"".to_string(), 100),
        ("scattered == 17".to_string(), 1),
        ("scattered < 10".to_string(), 10),
        (format!("long == \"{long}\""), 1),
        (format!("long >= \"{long}\""), 223),
        ("ratio >= 100.0".to_string(), 200),
        ("ratio == 0.125".to_string(), 1),
        ("addr == 10.0.2.7".to_string(), 1),
    ];
    for (i, (pred, want)) in queries.iter().enumerate() {
        let query = format!("where {pred}");
        let out = run_super(
            &cmd,
            &["-f", "bsup", "-c", &query],
            &format!("zones{i}"),
            &bytes,
        );
        let got = Reader::new(&out[..]).count();
        assert_eq!(got, *want, "{query}");
    }
}

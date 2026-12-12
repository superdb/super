//! Tests that this crate reads the BSUP that SuperDB writes (in row frames
//! and column frames) and writes BSUP whose values and fused types match
//! SuperDB's.  The files in tests/data were written by SuperDB (see
//! tests/data/README.md).

use std::fs;
use std::path::PathBuf;

use superdb::bsup::{Reader, Writer, WriterOptions};
use superdb::sup::Formatter;
use superdb::Value;

fn data(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

fn read(name: &str) -> (Vec<Value>, Reader<std::io::Cursor<Vec<u8>>>) {
    let mut r = Reader::new(std::io::Cursor::new(fs::read(data(name)).unwrap()));
    let mut vals = Vec::new();
    while let Some(v) = r.next_value().unwrap() {
        vals.push(v);
    }
    (vals, r)
}

fn sup(vals: &[Value]) -> String {
    let mut f = Formatter::new();
    vals.iter().map(|v| f.format(v) + "\n").collect()
}

fn check(stem: &str) {
    let expected = fs::read_to_string(data(&format!("{stem}.expected.sup"))).unwrap();
    let (rows, go_rows) = read(&format!("{stem}.rows.bsup"));
    let (cols, _) = read(&format!("{stem}.cols.bsup"));
    // Both encodings decode to the values SuperDB shows.
    assert_eq!(sup(&rows), expected);
    assert_eq!(sup(&cols), expected);
    // Writing the values reproduces them and SuperDB's fused type.
    let mut w = Writer::new(Vec::new());
    for v in &cols {
        w.write_value(v).unwrap();
    }
    let bytes = w.finish().unwrap();
    let mut r = Reader::new(&bytes[..]);
    let mut again = Vec::new();
    while let Some(v) = r.next_value().unwrap() {
        again.push(v);
    }
    assert_eq!(again, cols);
    assert_eq!(r.fused_types(), go_rows.fused_types());
    // So does writing them in column frames, whatever the size of the
    // frames.
    for frame_values in [1, 7, 100, 20_000] {
        let opts = WriterOptions {
            column_frames: true,
            frame_values,
            ..WriterOptions::default()
        };
        let mut w = Writer::with_options(Vec::new(), opts);
        for v in &cols {
            w.write_value(v).unwrap();
        }
        let bytes = w.finish().unwrap();
        assert_eq!(frame_magics(&bytes), [*b"SUPC"]);
        let mut r = Reader::new(&bytes[..]);
        let mut again = Vec::new();
        while let Some(v) = r.next_value().unwrap() {
            again.push(v);
        }
        assert_eq!(again, cols, "{stem} in column frames of {frame_values}");
        assert_eq!(r.fused_types(), go_rows.fused_types());
    }
}

/// Returns the zone maps of the super frames of a BSUP file as SUP.
fn zone_maps(bytes: &[u8]) -> Vec<Vec<String>> {
    let mut r = Reader::new(bytes);
    while r.next_value().unwrap().is_some() {}
    r.zone_maps()
        .iter()
        .map(|z| {
            Reader::new(&z[..])
                .map(|v| v.unwrap().to_string())
                .collect()
        })
        .collect()
}

/// The zone maps that the writer makes for the values of a file that
/// SuperDB wrote are the ones that SuperDB made.  (zones.cols.bsup, which
/// has records only, so its zone maps have a field for each path, is made
/// by tests/data/gen.sh.)
#[test]
fn same_zone_maps() {
    for stem in ["types", "mixed", "zones"] {
        let name = format!("{stem}.cols.bsup");
        let go = fs::read(data(&name)).unwrap();
        let (vals, _) = read(&name);
        let opts = WriterOptions {
            column_frames: true,
            ..WriterOptions::default()
        };
        let mut w = Writer::with_options(Vec::new(), opts);
        for v in &vals {
            w.write_value(v).unwrap();
        }
        let bytes = w.finish().unwrap();
        let want = zone_maps(&go);
        assert_eq!(want.len(), 1);
        assert!(!want[0].is_empty());
        assert_eq!(zone_maps(&bytes), want, "{stem}");
    }
}

/// Returns the distinct magics of the frames of a BSUP file other than
/// its super footers.
fn frame_magics(bytes: &[u8]) -> Vec<[u8; 4]> {
    let mut magics = Vec::new();
    let mut off = 0;
    while off < bytes.len() {
        let magic: [u8; 4] = bytes[off..off + 4].try_into().unwrap();
        if &magic != b"SUPS" && !magics.contains(&magic) {
            magics.push(magic);
        }
        off += u64::from_le_bytes(bytes[off + 6..off + 14].try_into().unwrap()) as usize;
    }
    magics
}

#[test]
fn types() {
    check("types");
}

#[test]
fn mixed() {
    check("mixed");
}

#[test]
fn recursive() {
    check("rec");
    // The copies of the recursive type that a reader decodes, from one
    // file and from two, are equal.
    let (rows, _) = read("rec.rows.bsup");
    let (cols, _) = read("rec.cols.bsup");
    assert_eq!(rows[0], rows[1]);
    assert_eq!(rows, cols);
    assert_eq!(rows[2].to_string(), "{next:null}::list");
}

/// Writing the values of each file in tests/data, as SuperDB decodes
/// them, reproduces the file byte for byte, in row frames and in column
/// frames.  (Not yet rec.cols.bsup: SuperDB writes a vector of type values
/// as a dictionary or constant when it can, and collects the zone map of a
/// constant one, which the writer doesn't do yet.)
#[test]
fn same_bytes() {
    let mut identical = 0;
    for stem in ["types", "mixed", "zones", "bools", "rec"] {
        for (kind, column_frames) in [("rows", false), ("cols", true)] {
            let name = format!("{stem}.{kind}.bsup");
            if name == "rec.cols.bsup" {
                continue;
            }
            let Ok(go) = fs::read(data(&name)) else {
                continue;
            };
            let (vals, _) = read(&name);
            let opts = WriterOptions {
                column_frames,
                ..WriterOptions::default()
            };
            let mut w = Writer::with_options(Vec::new(), opts);
            for v in &vals {
                w.write_value(v).unwrap();
            }
            let bytes = w.finish().unwrap();
            assert!(
                bytes == go,
                "{name}: {} bytes, SuperDB's {}",
                bytes.len(),
                go.len()
            );
            identical += 1;
        }
    }
    assert_eq!(identical, 7);
}

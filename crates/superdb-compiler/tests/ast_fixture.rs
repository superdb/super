//! Round trip of a checked-in AST written by Go's `super compile -f bsup`
//! (see `data/README.md`), so the AST types are checked without `SUPER`.

use superdb_compiler::ast;

#[test]
fn fixture_round_trip() {
    let go_bsup = include_bytes!("data/ast.bsup");
    let go_val = superdb::bsup::Reader::new(&go_bsup[..])
        .next_value()
        .unwrap()
        .unwrap();
    let seq = ast::unmarshal(&go_val).unwrap();
    let rust_val = ast::marshal(&seq);
    assert_eq!(rust_val.to_string(), go_val.to_string());
    assert_eq!(rust_val, go_val);
    let opts = superdb::bsup::WriterOptions {
        column_frames: true,
        ..Default::default()
    };
    let mut w = superdb::bsup::Writer::with_options(Vec::new(), opts);
    w.write_value(&rust_val).unwrap();
    assert!(w.finish().unwrap() == go_bsup, "BSUP differs from Go's");
}

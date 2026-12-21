//! A timing of the BSUP vector loader against decoding the same column
//! frames as values, not a pass/fail test.  Run it with
//!
//!   cargo test --release -p superdb-vector --test loader_bench -- --ignored --nocapture
//!
//! It reads `$BSUP_BENCH_FILE` if that's set, and otherwise writes a
//! file of 1,000,000 records with the Rust writer.

use std::sync::Arc;
use std::time::{Duration, Instant};

use superdb::Context;
use superdb::bsup::{Frame, FrameIter, ReadAt, Seekable, Writer, WriterOptions};
use superdb_vector::loader::FrameLoader;
use superdb_vector::projection::{Projection, dotted};
use superdb_vector::{Any, DynamicValueBuilder};

fn generate() -> Vec<u8> {
    let sctx = Context::new();
    let mut text = String::new();
    for i in 0..1_000_000u64 {
        text.push_str(&format!(
            "{{id:{i},name:\"user{}\",score:{}.5,tags:[{},{}],ok:{},nested:{{a:{},b:\"x{i}\"}}}}\n",
            i % 1000,
            i,
            i % 7,
            i % 11,
            i % 2 == 0,
            i % 13
        ));
    }
    let mut r = superdb::sup::Reader::new(&sctx, text.as_bytes());
    let mut w = Writer::with_options(
        Vec::new(),
        WriterOptions {
            column_frames: true,
            ..WriterOptions::default()
        },
    );
    while let Some(v) = r.read().expect("parse") {
        w.write_value(&v).expect("write");
    }
    w.finish().expect("finish")
}

/// Runs `f` over every column frame of `b` and returns the best time of a
/// few runs and the number of values.
fn time(
    b: &Arc<Vec<u8>>,
    mut f: impl FnMut(&Context, Arc<superdb::bsup::ColFrame>) -> u64,
) -> (Duration, u64) {
    let mut best = Duration::MAX;
    let mut n = 0;
    for _ in 0..3 {
        let sctx = Context::new();
        let r: Arc<dyn ReadAt> = b.clone();
        let mut s = Seekable::new(r);
        let start = Instant::now();
        n = 0;
        while let Some(frame) = s.next_frame().expect("frame") {
            if let Frame::Column(c) = frame {
                n += f(&sctx, c);
            }
        }
        best = best.min(start.elapsed());
    }
    (best, n)
}

#[test]
#[ignore = "a benchmark; run with --ignored --nocapture"]
fn loader_vs_values() {
    let b = Arc::new(match std::env::var_os("BSUP_BENCH_FILE") {
        Some(p) => std::fs::read(p).expect("read BSUP_BENCH_FILE"),
        None => generate(),
    });
    println!("{} bytes", b.len());
    let (t, n) = time(&b, |sctx, c| c.values(sctx).expect("values").len() as u64);
    println!("decode values:              {t:>10.3?} ({n} values)");
    let (t, n) = time(&b, |sctx, c| {
        let vals = c.values(sctx).expect("values");
        let mut builder = DynamicValueBuilder::new();
        for v in &vals {
            builder.write_value(sctx, v);
        }
        builder.build(sctx).len() as u64
    });
    println!("decode values into vectors: {t:>10.3?} ({n} values)");
    let all = Projection::all();
    let (t, n) = time(&b, |sctx, c| load(sctx, c, &all));
    println!("loader, all fields:         {t:>10.3?} ({n} values)");
    for path in ["id", "name", "nested.b"] {
        let p = Projection::new(&[dotted(path)]);
        let (t, n) = time(&b, |sctx, c| load(sctx, c, &p));
        println!("loader, {path:<19} {t:>10.3?} ({n} values)");
    }
}

fn load(sctx: &Context, c: Arc<superdb::bsup::ColFrame>, p: &Projection) -> u64 {
    let vec: Any = FrameLoader::new(sctx, c)
        .expect("loader")
        .load(p)
        .expect("load");
    vec.len() as u64
}

//! A benchmark of the typed JSON readers against the slow path they
//! replace (the fused reader, defuse and cast), on one thread each.
//!
//! ```text
//! typedjson_bench <mode> <types.sup> <json> [bsup]
//! ```
//!
//! `types.sup` is SUP (with any type declarations it needs) whose type
//! values are the type to read, or the members of its union if there are
//! several, e.g. the sum type of the book's GitHub Archive post:
//!
//! ```text
//! super -s -c "from events.json | fuse(this) by type
//!   | collect_map(map{type:optionize(fuse)}) | sum_type(this)"
//! ```
//!
//! The modes:
//!
//! | Mode       | What it reads |
//! |------------|---------------|
//! | `typed`    | the matcher's reader ([`TypedBuilder`]) |
//! | `fusecast` | the fuse-and-cast reader ([`FuseCastBuilder`]) |
//! | `slow`     | the slow path: the fused reader, defuse and cast |
//! | `fused`    | the fused reader alone (super vectors), the slow path's first step |
//! | `plain`    | the fused reader alone, making plain fused vectors |
//! | `check`    | `fusecast`, `typed` and `slow`, comparing their values |
//!
//! Each prints the time and the values read; run it under `/usr/bin/time`
//! for peak memory.  With `bsup`, each vector read is also written as BSUP
//! (to nowhere), to see what its views and super values cost a writer.

use std::fs::File;
use std::io::{BufReader, Sink, sink};
use std::time::Instant;

use superdb::Value;
use superdb_runtime::Context;
use superdb_runtime::typedjson::{FuseCastBuilder, Reader, TypedBuilder, read_slow};
use superdb_sio::jsonio::{DEFAULT_BYTE_CAP, DEFAULT_INPUT_CAP, Stream, VectorBuilder};
use superdb_vector::bsup::{Writer, WriterOpts, new_writer};
use superdb_vector::scode::Builder;
use superdb_vector::{Any, value_at};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!(
            "usage: typedjson_bench <typed|fusecast|slow|fused|plain|check> <types.sup> <json> [bsup]"
        );
        std::process::exit(2);
    }
    let (mode, types, json) = (&args[1], &args[2], &args[3]);
    let mut out = (args.get(4).map(String::as_str) == Some("bsup")).then(|| {
        new_writer(
            sink(),
            WriterOpts {
                frame_cap: 10_000,
                rows: false,
            },
        )
    });
    let rctx = Context::new(superdb::Context::new());
    let sctx = &rctx.sctx;
    let mut members = Vec::new();
    for v in superdb::sup::Reader::new(sctx, BufReader::new(File::open(types).unwrap())) {
        match &v.unwrap() {
            Value::Type(t) => members.push(t.clone()),
            v => panic!("not a type value: {v:?}"),
        }
    }
    let typ = if members.len() == 1 {
        members.pop().unwrap()
    } else {
        sctx.unique_union(members).unwrap()
    };
    let start = Instant::now();
    let stream = || {
        Stream::new(
            File::open(json).unwrap(),
            DEFAULT_INPUT_CAP,
            DEFAULT_BYTE_CAP,
        )
    };
    let rows = match mode.as_str() {
        "typed" => {
            let mut r = Reader::new(&rctx, File::open(json).unwrap(), &typ).unwrap();
            let mut n = 0;
            while let Some(vec) = r.read().unwrap() {
                n += write(&mut out, &vec);
            }
            eprintln!("{:?}", r.stats());
            n
        }
        "fusecast" => {
            let b = FuseCastBuilder::new(&rctx, &typ).unwrap();
            let mut r = Reader::with_builder(File::open(json).unwrap(), b);
            let mut n = 0;
            while let Some(vec) = r.read().unwrap() {
                n += write(&mut out, &vec);
            }
            eprintln!("{:?}", r.stats());
            n
        }
        "slow" => {
            let mut vb = VectorBuilder::new(sctx);
            let mut n = 0;
            for batch in stream() {
                let (vec, err) = read_slow(&rctx, &mut vb, &batch, &typ);
                assert!(err.is_none(), "{err:?}");
                n += vec.map_or(0, |v| write(&mut out, &v));
            }
            n
        }
        "fused" | "plain" => {
            let mut vb = VectorBuilder::new(sctx);
            vb.set_plain(mode == "plain");
            let mut n = 0;
            for batch in stream() {
                let (vec, err) = vb.build(&batch, None);
                assert!(err.is_none(), "{err:?}");
                n += vec.map_or(0, |v| write(&mut out, &v));
            }
            n
        }
        "check" => {
            let mut vb = VectorBuilder::new(sctx);
            let mut tb = TypedBuilder::new(&rctx, &typ).unwrap();
            let mut fb = FuseCastBuilder::new(&rctx, &typ).unwrap();
            let (mut n, mut vs_typed, mut vs_slow) = (0, 0, 0);
            let mut b = [Builder::new(), Builder::new(), Builder::new()];
            for batch in stream() {
                let (slow, _) = read_slow(&rctx, &mut vb, &batch, &typ);
                let (typed, _) = tb.build(&batch);
                let (fused, _) = fb.build(&batch);
                let (slow, typed, fused) = (slow.unwrap(), typed.unwrap(), fused.unwrap());
                let [b0, b1, b2] = &mut b;
                for i in 0..slow.len() {
                    let f = value_at(b0, &fused, i);
                    if f != value_at(b1, &typed, i) {
                        vs_typed += 1;
                    }
                    if f != value_at(b2, &slow, i) {
                        vs_slow += 1;
                    }
                }
                n += u64::from(slow.len());
            }
            eprintln!("typed: {:?}", tb.stats());
            eprintln!("fusecast: {:?}", fb.stats());
            eprintln!("fusecast values that differ from typed: {vs_typed}, from slow: {vs_slow}");
            assert_eq!(vs_typed, 0, "values that differ");
            n
        }
        _ => panic!("mode {mode}: want typed, fusecast, slow, fused, plain or check"),
    };
    if let Some(w) = out {
        w.close().unwrap();
    }
    let secs = start.elapsed().as_secs_f64();
    println!("{mode}: {rows} values in {secs:.3}s");
}

/// Writes `vec` to `out`, if there's a writer, and returns its length.
fn write(out: &mut Option<Writer<Sink>>, vec: &Any) -> u64 {
    if let Some(w) = out {
        w.push(vec).unwrap();
    }
    u64::from(vec.len())
}

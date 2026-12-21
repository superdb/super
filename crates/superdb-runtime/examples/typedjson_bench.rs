//! A benchmark of the typed JSON reader against the slow path it replaces
//! (the fused reader, defuse and cast), on one thread each.
//!
//! ```text
//! typedjson_bench <typed|slow|fused|check> <types> <json>
//! ```
//!
//! `types` holds type values, one per line in SUP (as `super -s` writes
//! them), e.g. the output of a type subquery:
//!
//! ```text
//! super -s -c "from events.json | values typeof(this) | distinct this"
//! super -s -c "from events.json | aggregate t:=fuse(this) by type | values t"
//! ```
//!
//! The type read is the union of them, with each record field whose type is
//! a union with `missing` (as fuse types a field some values don't have)
//! written as an optional field (`f?:T`), since the typed reader reads
//! algebraic data and rejects `missing|T`.  `typed` and `slow` read `json`
//! as the type and
//! print the time and the values read; run them under `/usr/bin/time -v`
//! for peak memory.  `check` reads with both and compares the values.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

use superdb::sup::parse_value;
use superdb::{Field, Type, Value};
use superdb_runtime::Context;
use superdb_runtime::typedjson::{Reader, TypedBuilder, read_slow};
use superdb_sio::jsonio::{DEFAULT_BYTE_CAP, DEFAULT_INPUT_CAP, Stream, VectorBuilder};
use superdb_vector::scode::Builder;
use superdb_vector::value_at;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!("usage: typedjson_bench <typed|slow|fused|check> <types> <json>");
        std::process::exit(2);
    }
    let (mode, types, json) = (&args[1], &args[2], &args[3]);
    let rctx = Context::new(superdb::Context::new());
    let sctx = &rctx.sctx;
    let mut members = Vec::new();
    for line in BufReader::new(File::open(types).unwrap()).lines() {
        let line = line.unwrap();
        if line.trim().is_empty() {
            continue;
        }
        let Value::Type(t) = &parse_value(sctx, &line).unwrap() else {
            panic!("not a type value: {line}");
        };
        members.push(optional_fields(sctx, t));
    }
    let nmembers = members.len();
    let typ = sctx.unique_union(members).unwrap();
    eprintln!("type: union of {nmembers} types");
    let start = Instant::now();
    let rows = match mode.as_str() {
        "typed" => {
            let mut r = Reader::new(&rctx, File::open(json).unwrap(), &typ).unwrap();
            let mut n = 0;
            while let Some(vec) = r.read().unwrap() {
                n += u64::from(vec.len());
            }
            eprintln!("{:?}", r.stats());
            n
        }
        "slow" => {
            let stream = Stream::new(
                File::open(json).unwrap(),
                DEFAULT_INPUT_CAP,
                DEFAULT_BYTE_CAP,
            );
            let mut vb = VectorBuilder::new(sctx);
            let mut n = 0;
            for batch in stream {
                let (vec, err) = read_slow(&rctx, &mut vb, &batch, &typ);
                assert!(err.is_none(), "{err:?}");
                n += u64::from(vec.map_or(0, |v| v.len()));
            }
            n
        }
        "fused" => {
            // The fused reader alone: the slow path's first step.
            let stream = Stream::new(
                File::open(json).unwrap(),
                DEFAULT_INPUT_CAP,
                DEFAULT_BYTE_CAP,
            );
            let mut vb = VectorBuilder::new(sctx);
            let mut n = 0;
            for batch in stream {
                let (vec, err) = vb.build(&batch, None);
                assert!(err.is_none(), "{err:?}");
                n += u64::from(vec.map_or(0, |v| v.len()));
            }
            n
        }
        "check" => {
            let stream = Stream::new(
                File::open(json).unwrap(),
                DEFAULT_INPUT_CAP,
                DEFAULT_BYTE_CAP,
            );
            let mut vb = VectorBuilder::new(sctx);
            let mut tb = TypedBuilder::new(&rctx, &typ).unwrap();
            let (mut n, mut diffs) = (0, 0);
            let (mut b1, mut b2) = (Builder::new(), Builder::new());
            for batch in stream {
                let (slow, _) = read_slow(&rctx, &mut vb, &batch, &typ);
                let (typed, _) = tb.build(&batch);
                let (slow, typed) = (slow.unwrap(), typed.unwrap());
                for i in 0..slow.len() {
                    let (ts, bs) = value_at(&mut b1, &slow, i);
                    let (tt, bt) = value_at(&mut b2, &typed, i);
                    if ts != tt || bs != bt {
                        diffs += 1;
                    }
                }
                n += u64::from(slow.len());
            }
            eprintln!("{:?}", tb.stats());
            assert_eq!(diffs, 0, "values that differ");
            n
        }
        _ => panic!("mode {mode}: want typed, slow, fused or check"),
    };
    let secs = start.elapsed().as_secs_f64();
    println!("{mode}: {rows} values in {secs:.3}s");
}

/// `typ` with each record field whose type is a union with `missing` as an
/// optional field of the union of the other members.
fn optional_fields(sctx: &superdb::Context, typ: &Type) -> Type {
    match typ {
        Type::Record(fields) => {
            let fields = fields
                .iter()
                .map(|f| {
                    let ty = match &f.ty {
                        Type::Union(ms) if ms.contains(&Type::MISSING) => {
                            let rest: Vec<Type> = ms
                                .iter()
                                .filter(|m| **m != Type::MISSING)
                                .map(|m| optional_fields(sctx, m))
                                .collect();
                            let inner = if rest.len() == 1 {
                                rest[0].clone()
                            } else {
                                sctx.unique_union(rest).unwrap()
                            };
                            sctx.lookup_type_option(&inner)
                        }
                        t => optional_fields(sctx, t),
                    };
                    Field::new(f.name.clone(), ty)
                })
                .collect();
            sctx.must_lookup_type_record(fields)
        }
        Type::Array(t) => sctx.lookup_type_array(&optional_fields(sctx, t)),
        Type::Set(t) => sctx.lookup_type_set(&optional_fields(sctx, t)),
        Type::Union(ms) => {
            let ms: Vec<Type> = ms.iter().map(|m| optional_fields(sctx, m)).collect();
            sctx.unique_union(ms).unwrap()
        }
        t => t.clone(),
    }
}

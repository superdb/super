//! Writers write a vector as they write its values: for every format and
//! every way the runtime may hold values in vectors (one dynamic vector,
//! one vector per type, per value, the BSUP loader's dict, const and
//! union vectors, views of picked slots with repeats, consts, and values
//! of several type contexts in one output), `Writer::push` must
//! write the bytes, or fail with the error, that `write_batch` of the
//! vector's values does.

use std::sync::Arc;

use superdb::bsup::{Frame, FrameIter, ReadAt, Seekable, WriterOptions};
use superdb::{Context, Value};
use superdb_sio::anyio::{self, WriterOpts};
use superdb_vector::loader::FrameLoader;
use superdb_vector::projection::Projection;
use superdb_vector::{Any, Const, from_values, pick, to_values};

const CORPUS: &str = include_str!("../../superdb-sio/tests/data/output_corpus.sup");

fn parse(sctx: &Context, text: &str) -> Vec<Value> {
    let mut r = superdb::sup::Reader::new(sctx, text.as_bytes());
    let mut vals = Vec::new();
    while let Some(v) = r.read().expect("corpus parses") {
        vals.push(v);
    }
    vals
}

/// The vectors of `vals` as the BSUP vector loader gives them, in a
/// context of their own, from a file of column frames of `frame` values.
fn loaded(vals: &[Value], frame: usize) -> Vec<Any> {
    let mut w = superdb::bsup::Writer::with_options(
        Vec::new(),
        WriterOptions {
            column_frames: true,
            frame_values: frame,
            ..WriterOptions::default()
        },
    );
    for v in vals {
        w.write_value(v).unwrap();
    }
    let bytes: Arc<dyn ReadAt> = Arc::new(w.finish().unwrap());
    let sctx = Context::new();
    let mut s = Seekable::new(bytes);
    let mut out = Vec::new();
    while let Some(frame) = s.next_frame().unwrap() {
        if let Frame::Column(c) = frame {
            let vec = FrameLoader::new(&sctx, c)
                .unwrap()
                .load(&Projection::all())
                .unwrap();
            out.push(vec);
        }
    }
    out
}

/// Runs of values of one type.
fn runs(sctx: &Context, vals: &[Value]) -> Vec<Any> {
    let mut out = Vec::new();
    let mut start = 0;
    for k in 1..=vals.len() {
        if k == vals.len() || vals[k].typ(sctx) != vals[start].typ(sctx) {
            out.extend(from_values(sctx, &vals[start..k]));
            start = k;
        }
    }
    out
}

/// Ways of holding `vals` in vectors, each a sequence of batches.
fn shapes(sctx: &Context, vals: &[Value]) -> Vec<(String, Vec<Any>)> {
    let mut shapes = Vec::new();
    let all = from_values(sctx, vals).unwrap();
    shapes.push(("dynamic".into(), vec![all.clone()]));
    shapes.push(("runs".into(), runs(sctx, vals)));
    shapes.push((
        "each".into(),
        vals.iter()
            .map(|v| from_values(sctx, std::slice::from_ref(v)).unwrap())
            .collect(),
    ));
    for frame in [1, 3, 1000] {
        shapes.push((format!("loaded/{frame}"), loaded(vals, frame)));
    }
    // Views: every slot backwards, then every other slot twice.
    let n = all.len();
    let mut index: Vec<u32> = (0..n).rev().collect();
    index.extend((0..n).step_by(2).flat_map(|k| [k, k]));
    shapes.push(("pick/dynamic".into(), vec![pick(&all, &index)]));
    shapes.push((
        "pick/runs".into(),
        runs(sctx, vals)
            .iter()
            .map(|v| {
                let n = v.len();
                let index: Vec<u32> = (0..n).rev().chain(0..n).collect();
                pick(v, &index)
            })
            .collect(),
    ));
    shapes.push((
        "pick/loaded".into(),
        loaded(vals, 1000)
            .iter()
            .map(|v| {
                let index: Vec<u32> = (0..v.len()).rev().step_by(2).collect();
                pick(v, &index)
            })
            .collect(),
    ));
    shapes.push((
        "const".into(),
        vals.iter()
            .map(|v| {
                let one = from_values(sctx, std::slice::from_ref(v)).unwrap();
                Any::from(Const::new(one, 3))
            })
            .collect(),
    ));
    shapes
}

/// The writer options of each format, by name.
fn formats() -> Vec<(&'static str, WriterOpts)> {
    let opts = |format: &str| WriterOpts {
        format: format.into(),
        ..WriterOpts::default()
    };
    let mut out = vec![
        ("bsup", opts("bsup")),
        (
            "bsup/cap1",
            WriterOpts {
                bsup_frame_cap: 1,
                ..opts("bsup")
            },
        ),
        (
            "bsup/rows",
            WriterOpts {
                bsup_rows: true,
                ..opts("bsup")
            },
        ),
        ("sup", opts("sup")),
        ("sup/line", opts("sup")),
        ("sup/superfused", opts("sup")),
        ("json", opts("json")),
        ("json/pretty", opts("json")),
        ("csv", opts("csv")),
        ("tsv", opts("tsv")),
        ("line", opts("line")),
        ("zeek", opts("zeek")),
    ];
    for (name, o) in &mut out {
        match *name {
            "sup/line" => o.sup.pretty = 0,
            "sup/superfused" => o.sup.superfused = true,
            "json/pretty" => o.json.pretty = 4,
            _ => {}
        }
    }
    out
}

/// What a writer wrote, or its first error.
fn write(
    sctx: &Context,
    opts: &WriterOpts,
    batches: &[Any],
    vectors: bool,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let opts = WriterOpts {
        defuse: vectors.then(superdb_runtime::expr::writer_defuse),
        ..opts.clone()
    };
    let mut w = anyio::new_writer(sctx, &mut out, &opts).map_err(|e| e.to_string())?;
    for b in batches {
        let res = if vectors {
            w.push(b)
        } else {
            match to_values(b) {
                Ok(vals) => w.write_batch(&vals),
                Err(e) => Err(e.into()),
            }
        };
        if let Err(e) = res {
            return Err(e.to_string());
        }
    }
    w.close().map_err(|e| e.to_string())?;
    drop(w);
    Ok(out)
}

fn check(sctx: &Context, name: &str, batches: &[Any]) {
    for (format, opts) in formats() {
        let mut want = write(sctx, &opts, batches, false);
        let mut got = write(sctx, &opts, batches, true);
        if format.starts_with("bsup") {
            // The column writer encodes the vectors it's handed, so BSUP
            // is compared by its values (tests/bsup_go.rs checks its
            // bytes against Go's).
            want = want.and_then(|b| read_bsup(&b));
            got = got.and_then(|b| read_bsup(&b));
        }
        assert!(
            got == want,
            "{name} as {format}: vectors wrote\n{}\nvalues wrote\n{}",
            show(&got),
            show(&want)
        );
    }
}

/// The values of BSUP `b` as SUP lines.
fn read_bsup(b: &[u8]) -> Result<Vec<u8>, String> {
    let mut r = superdb::bsup::Reader::new(b);
    let mut out = Vec::new();
    while let Some(v) = r.next_value().map_err(|e| e.to_string())? {
        out.extend_from_slice(format!("{v}\n").as_bytes());
    }
    Ok(out)
}

fn show(r: &Result<Vec<u8>, String>) -> String {
    match r {
        Ok(b) => format!("{} bytes: {}", b.len(), String::from_utf8_lossy(b)),
        Err(e) => format!("error: {e}"),
    }
}

#[test]
fn corpus() {
    let sctx = Context::new();
    let vals = parse(&sctx, CORPUS);
    for (name, batches) in shapes(&sctx, &vals) {
        check(&sctx, &name, &batches);
    }
}

#[test]
fn each_line() {
    // Each value alone, so that the formats that can't write the whole
    // corpus (CSV, Zeek) write each value they can.
    let sctx = Context::new();
    for v in parse(&sctx, CORPUS) {
        for (name, batches) in shapes(&sctx, std::slice::from_ref(&v)) {
            check(&sctx, &format!("{v} {name}"), &batches);
        }
    }
}

#[test]
fn several_contexts() {
    // Batches from two type contexts (and the loader's) in one output, as
    // a query's output has values of its inputs' contexts.
    let a = Context::new();
    let b = Context::new();
    let va = parse(&a, CORPUS);
    let vb = parse(&b, CORPUS);
    let mut batches = runs(&a, &va);
    batches.extend(loaded(&vb, 7));
    batches.extend(runs(&b, &vb));
    batches.push(from_values(&a, &va).unwrap());
    check(&a, "contexts", &batches);
}

#[test]
fn repeated_records() {
    // Enough values of one type that the BSUP writer chooses dict and
    // const vectors, in batches that end frames at various points.
    let sctx = Context::new();
    let mut text = String::new();
    for k in 0..3000 {
        text.push_str(&format!(
            "{{k:{},s:\"key{}\",v:{k},c:\"same\",f:{}.5,o:{},a:[{}]}}\n",
            k % 100,
            k % 7,
            k % 3,
            if k % 5 == 0 {
                "1".to_string()
            } else {
                "null".into()
            },
            k % 4
        ));
    }
    let vals = parse(&sctx, &text);
    let vec = from_values(&sctx, &vals).unwrap();
    let mut batches = Vec::new();
    let mut start = 0;
    for size in [1, 999, 1000, 1, 999] {
        let index: Vec<u32> = (start..start + size).collect();
        batches.push(pick(&vec, &index));
        start += size;
    }
    check(&sctx, "repeated", &batches);
    for (name, batches) in shapes(&sctx, &vals) {
        check(&sctx, &format!("repeated {name}"), &batches);
    }
}

#[test]
fn hand_built() {
    // Vectors the corpus's don't include: float32s that aren't f32s yet
    // (as arithmetic leaves them), unions whose vectors aren't in the
    // order of their types, lists and strings whose offsets don't start
    // at zero, options of somes and nones, and dicts and views over them.
    use superdb::{Field, Type};
    use superdb_vector::{
        Array, BytesTable, Dict, Float, Int, Map, Named, NoneVec, OptionVec, Record, Set,
        StringVec, Union, View,
    };
    let sctx = Context::new();
    let ints = |v: &[i64]| Any::from(Int::new(Type::INT64, v.to_vec()));
    // "xx", "", "yyy" after an offset of 2.
    let strs = || {
        Any::from(StringVec::new(BytesTable::new(
            vec![2, 4, 4, 7],
            b"__xxyyy".to_vec(),
        )))
    };
    let f32s = Any::from(Float::new(Type::FLOAT32, vec![0.1, 1e300, -0.3]));
    let ut = sctx.must_lookup_type_union(&[Type::INT64, Type::STRING]);
    let union = Any::from(Union::new(
        ut,
        vec![1, 0, 1, 0, 0],
        vec![strs(), ints(&[7, 8])],
    ));
    let at = sctx.lookup_type_array(&Type::INT64);
    let array = Any::from(Array::new(at, vec![1, 3, 3, 4], ints(&[0, 1, 2, 3])));
    let st = sctx.lookup_type_set(&Type::STRING);
    let set = Any::from(Set::new(st, vec![1, 2, 2, 3], strs()));
    let mt = sctx.lookup_type_map(&Type::STRING, &Type::INT64);
    let map = Any::from(Map::new(mt, vec![0, 1, 1, 2], strs(), ints(&[5, 6, 7])));
    let ot = sctx.lookup_type_option(&Type::INT64);
    let option = Any::from(OptionVec::new(
        ot,
        vec![1, 0, 1, 0],
        ints(&[3, 4]),
        NoneVec::new(2),
    ));
    let nt = sctx.lookup_type_named("n", &Type::STRING).unwrap();
    let named = Any::from(Named::new(nt, strs()));
    let fields = [
        ("f", &f32s),
        ("u", &union),
        ("a", &array),
        ("s", &set),
        ("m", &map),
        ("n", &named),
    ];
    let rt = sctx
        .lookup_type_record(
            fields
                .iter()
                .map(|(name, v)| Field::new(*name, v.typ()))
                .collect(),
        )
        .unwrap();
    // The record has three values: the union, option and string vectors
    // are viewed down to three.
    let three = |v: &Any| Any::from(View::new(v.clone(), vec![4, 0, 2]));
    let record = Any::from(Record::new(
        rt,
        vec![
            f32s.clone(),
            three(&union),
            array.clone(),
            set.clone(),
            map.clone(),
            named.clone(),
        ],
        3,
    ));
    let batches = [
        f32s.clone(),
        union.clone(),
        array,
        set,
        map,
        option.clone(),
        named,
        record.clone(),
        Any::from(Dict::new(
            union.clone(),
            vec![4, 4, 1, 0],
            vec![1, 1, 0, 0, 2],
        )),
        Any::from(View::new(option, vec![3, 2, 1, 0, 0])),
        Any::from(View::new(record, vec![2, 2, 0])),
        strs(),
    ];
    check(&sctx, "hand built", &batches);
    for b in &batches {
        check(&sctx, "hand built, alone", std::slice::from_ref(b));
    }
}

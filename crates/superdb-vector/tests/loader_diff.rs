//! A differential test of the BSUP vector loader: for random and corpus
//! inputs, in column frames written by Rust and by Go, loading a frame
//! with the loader gives the values the value decoder gives
//! (`ColFrame::values`, as `superdb::bsup::Reader` decodes them), and a
//! projection gives what a projection of those values gives and what Go's
//! loader gives (`super dev vector project`).
//!
//! The comparisons with Go run when `SUPER` names Go's `super` (with a
//! temporary `HOME`), and are skipped quietly otherwise.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use superdb::bsup::{Frame, FrameIter, ReadAt, Seekable, Writer, WriterOptions};
use superdb::{Context, Type, Value};
use superdb_vector::loader::FrameLoader;
use superdb_vector::projection::{Path as FieldPath, Projection, dotted};
use superdb_vector::to_value;

/// A deterministic pseudo-random sequence.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn pick<'a>(&mut self, s: &[&'a str]) -> &'a str {
        s[self.below(s.len() as u64) as usize]
    }
}

/// The type declarations the random values refer to.
const DECLS: &str = "type port=uint16\ntype pair={x:int64,y:string}\n";

/// A random leaf value as SUP text.
fn leaf(r: &mut Rng) -> String {
    match r.below(24) {
        0..=2 => r.below(5).to_string(),
        3 | 4 => format!("\"{}\"", r.pick(&["a", "b", "", "10.0.0.1", "xyz"])),
        5 => format!("{}.5", r.below(3)),
        6 => r.pick(&["true", "false"]).to_string(),
        7 => "null".to_string(),
        8 => format!("{}::port", 80 + r.below(3)),
        9 => format!("{{x:{},y:\"p\"}}::pair", r.below(3)),
        10 => format!("{}::(int64|string)", r.below(3)),
        11 => "\"u\"::(int64|string)".to_string(),
        12 => format!("error(\"e{}\")", r.below(2)),
        13 => format!("10.0.0.{}", r.below(3)),
        14 => format!("10.{}.0.0/16", r.below(3)),
        15 => format!("{}::uint8", r.below(3)),
        16 => r.pick(&["1s", "2m", "-3h"]).to_string(),
        17 => format!("2026-01-0{}T00:00:00Z", 1 + r.below(3)),
        18 => format!("\"e{}\"::enum(e0,e1,e2)", r.below(3)),
        19 => r.pick(&["<int64>", "<string>", "<{a:int64}>"]).to_string(),
        20 => format!("0x0{}", r.below(10)),
        21 => format!("{}::float32", r.below(4)),
        22 => format!("{}::(int64|string|ip)", r.pick(&["1", "\"s\"", "10.0.0.9"])),
        _ => "8f6a5f8b-1d3a-4b7e-9e3b-2a1c5d6e7f80".to_string(),
    }
}

/// A random value as SUP text, nested at most `depth` more levels.
fn value(r: &mut Rng, depth: u32) -> String {
    if depth == 0 || r.below(3) == 0 {
        return leaf(r);
    }
    let d = depth - 1;
    match r.below(12) {
        0..=5 => {
            // A record with a random subset of fields, in one of two
            // orders, sometimes with an optional field.  (Optional fields
            // hold leaves: Go's loader breaks projections into optional
            // records; see `divergent`.)
            let mut names = vec!["a", "b", "c"];
            if r.below(4) == 0 {
                names.reverse();
            }
            let mut fields = Vec::new();
            for name in names {
                match r.below(7) {
                    0 | 1 => continue,
                    2 if r.below(2) == 0 => fields.push(format!("{name}?:{}", r.below(3))),
                    2 => fields.push(format!("{name}?:none::int64")),
                    _ => fields.push(format!("{name}:{}", value(r, d))),
                }
            }
            format!("{{{}}}", fields.join(","))
        }
        6 | 7 => {
            let n = r.below(4);
            let elems: Vec<String> = (0..n).map(|_| value(r, d)).collect();
            format!("[{}]", elems.join(","))
        }
        8 => {
            let n = r.below(3) + 1;
            let elems: Vec<String> = (0..n).map(|_| leaf(r)).collect();
            format!("set[{}]", elems.join(","))
        }
        9 => {
            let n = r.below(3);
            let entries: Vec<String> = (0..n)
                .map(|i| format!("\"k{i}\":{}", value(r, d)))
                .collect();
            format!("map{{{}}}", entries.join(","))
        }
        10 => {
            // A union of a record and a string.
            match r.below(2) {
                0 => format!("{{a:{}}}::({{a:int64}}|string)", r.below(3)),
                _ => "\"s\"::({a:int64}|string)".to_string(),
            }
        }
        _ => format!("super({}::(int64|string),<int64>)", r.below(3)),
    }
}

/// `n` random values, one per line, after [`DECLS`].  With `uniform`, the
/// values are records of the same few shapes, so most frames have one
/// root vector, and otherwise of any shape, so most have a dynamic root.
fn input(seed: u64, n: usize, depth: u32, uniform: bool) -> String {
    let mut r = Rng(seed);
    let mut s = DECLS.to_string();
    for _ in 0..n {
        if uniform {
            let x = value(&mut r, depth);
            s.push_str(&format!("{{a:{},b:{{c:{}}}}}\n", r.below(3), x));
        } else {
            s.push_str(&value(&mut r, depth));
            s.push('\n');
        }
    }
    s
}

/// A random projection of paths of the field names of [`value`].
fn random_paths(r: &mut Rng) -> Vec<String> {
    let n = 1 + r.below(3);
    (0..n)
        .map(|_| {
            let len = 1 + r.below(3);
            (0..len)
                .map(|_| r.pick(&["a", "b", "c", "x", "y"]))
                .collect::<Vec<_>>()
                .join(".")
        })
        .collect()
}

fn parse(sctx: &Context, s: &str) -> Vec<Value> {
    let mut r = superdb::sup::Reader::new(sctx, s.as_bytes());
    let mut out = Vec::new();
    while let Some(v) = r.read().unwrap() {
        out.push(v);
    }
    out
}

fn sups(vals: &[Value]) -> Vec<String> {
    vals.iter().map(superdb::sup::format_value).collect()
}

/// `vals` written to a BSUP file in column frames of at most `cap` values.
fn rust_bsup(vals: &[Value], cap: usize) -> Vec<u8> {
    let mut w = Writer::with_options(
        Vec::new(),
        WriterOptions {
            column_frames: true,
            frame_values: cap,
            ..WriterOptions::default()
        },
    );
    for v in vals {
        w.write_value(v).unwrap();
    }
    w.finish().unwrap()
}

/// The values of each frame of the BSUP file `b` loaded with `projection`
/// (with the loader for column frames and the value decoder for row
/// frames) and, for each column frame, its values from the value decoder.
struct Loaded {
    projected: Vec<Value>,
    decoded: Vec<Value>,
    column_frames: usize,
}

fn load_file(sctx: &Context, b: Vec<u8>, projection: &Projection) -> superdb::Result<Loaded> {
    let r: Arc<dyn ReadAt> = Arc::new(b);
    let mut s = Seekable::new(r);
    let mut out = Loaded {
        projected: Vec::new(),
        decoded: Vec::new(),
        column_frames: 0,
    };
    while let Some(f) = s.next_frame()? {
        match f {
            Frame::Column(f) => {
                out.column_frames += 1;
                let vec = FrameLoader::new(sctx, f.clone())?.load(projection)?;
                for slot in 0..vec.len() {
                    out.projected.push(to_value(&vec, slot)?);
                }
                out.decoded.extend(f.values(sctx)?);
            }
            Frame::Row(f) if f.is_control() => {}
            Frame::Row(f) => {
                let vals = f.values(sctx)?;
                out.projected.extend(vals.iter().cloned());
                out.decoded.extend(vals);
            }
        }
    }
    Ok(out)
}

/// Whether the type `t` has a record or named type, which a projection
/// changes, at any depth.
fn changes(t: &Type) -> bool {
    match t {
        Type::Record(_) | Type::Named(_) => true,
        Type::Primitive(_) | Type::Enum(_) | Type::Decimal(_) => false,
        Type::Array(e) | Type::Set(e) | Type::Error(e) | Type::Option(e) | Type::Super(e) => {
            changes(e)
        }
        Type::Map(kv) => changes(&kv.0) || changes(&kv.1),
        Type::Union(ts) => ts.iter().any(changes),
        Type::Ref(r) => changes(&r.1),
    }
}

/// The projection of `v` as the loader projects a value, or `None` if
/// this oracle doesn't know (a union, option or super value whose type
/// the projection may change).
fn project_value(sctx: &Context, v: &Value, p: &Projection) -> Option<Value> {
    if p.is_all() {
        return Some(v.clone());
    }
    match v {
        Value::Record(fields) => {
            let mut out = Vec::new();
            for n in p.nodes() {
                let fv = match fields.iter().find(|(name, _)| *name == n.name) {
                    Some((_, fv)) => project_value(sctx, fv, &n.proj)?,
                    None => Value::Missing,
                };
                out.push((n.name.clone(), fv));
            }
            Some(Value::Record(out))
        }
        // The name doesn't apply to the projected type.
        Value::Named(_, inner) => project_value(sctx, inner, p),
        // The loader loads all of the values of a container, and a field
        // of an error is the whole error.
        Value::Array(..) | Value::Set(..) | Value::Map(..) | Value::Error(_) => Some(v.clone()),
        Value::Union(..) | Value::Option(..) | Value::Super(..) if changes(&v.typ(sctx)) => None,
        Value::Super(_, inner, _) => Some((**inner).clone()),
        _ => Some(v.clone()),
    }
}

/// Whether Go's loader may get the projection of `vals` wrong where Rust's
/// is right: Go projects into the values of an error, but a field of an
/// error is the whole error (see port/DIVERGENCES.md).  A difference from
/// Go is accepted for these only if Rust's projection matches the oracle.
fn go_error_bug(vals: &[String]) -> bool {
    vals.iter().any(|v| v.contains("error("))
}

fn go_super() -> Option<PathBuf> {
    std::env::var_os("SUPER").map(PathBuf::from)
}

/// Runs Go's `super` with `args` in `dir`, which is also its `HOME`, and
/// returns its standard output.
fn run_go(sup: &Path, dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new(sup)
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .output()
        .expect("running super");
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    Ok(out.stdout)
}

/// The values of the BSUP `b` as the value decoder reads them.
fn decode(sctx: &Context, b: &[u8]) -> Vec<Value> {
    superdb::bsup::Reader::with_context(b, sctx.clone())
        .map(Result::unwrap)
        .collect()
}

/// Checks one input, the SUP text `text`, in every way: written by Rust in
/// frames of `cap` values, and by Go if `go` is set, loaded in full and
/// with `projections`.  Returns the failures.
fn check(
    text: &str,
    cap: usize,
    projections: &[Vec<String>],
    go: Option<(&Path, &Path)>,
) -> Vec<String> {
    let mut failures = Vec::new();
    let sctx = Context::new();
    let vals = parse(&sctx, text);
    let mut files = vec![("rust", rust_bsup(&vals, cap))];
    if let Some((sup, dir)) = go {
        std::fs::write(dir.join("in.sup"), text).unwrap();
        run_go(
            sup,
            dir,
            &["-i", "sup", "-f", "bsup", "-o", "go.bsup", "in.sup"],
        )
        .unwrap();
        files.push(("go", std::fs::read(dir.join("go.bsup")).unwrap()));
    }
    let want = sups(&vals);
    for (who, b) in &files {
        let sctx = Context::new();
        let loaded = load_file(&sctx, b.clone(), &Projection::all()).unwrap();
        assert!(loaded.column_frames > 0, "{who}: no column frames");
        if sups(&loaded.projected) != want {
            failures.push(format!(
                "{who}-written, loaded in full:\n{text}\nwant {want:#?}\ngot {:#?}",
                sups(&loaded.projected)
            ));
        }
        if sups(&loaded.decoded) != want {
            failures.push(format!(
                "{who}-written, decoded: {:#?}",
                sups(&loaded.decoded)
            ));
        }
        for paths in projections {
            let fp: Vec<FieldPath> = paths.iter().map(|p| dotted(p)).collect();
            let projection = Projection::new(&fp);
            let sctx = Context::new();
            let got = match load_file(&sctx, b.clone(), &projection) {
                Ok(l) => sups(&l.projected),
                Err(e) => {
                    failures.push(format!("{who}-written, projection {paths:?}: {e}"));
                    continue;
                }
            };
            // The oracle: the projection of the values the value decoder
            // gives.
            let oracle: Option<Vec<Value>> = decode(&sctx, b)
                .iter()
                .map(|v| project_value(&sctx, v, &projection))
                .collect();
            let oracle = oracle.map(|o| sups(&o));
            if let Some(oracle) = &oracle
                && *oracle != got
            {
                failures.push(format!(
                    "{who}-written, projection {paths:?} of\n{text}\nwant {oracle:#?}\ngot {got:#?}"
                ));
            }
            let go_may_differ = oracle.as_ref() == Some(&got) && go_error_bug(&want);
            // Go's loader.
            if let Some((sup, dir)) = go {
                let path = dir.join("p.bsup");
                std::fs::write(&path, b).unwrap();
                let mut args = vec!["dev", "vector", "project", "-f", "bsup", "p.bsup"];
                args.extend(paths.iter().map(String::as_str));
                match run_go(sup, dir, &args) {
                    Ok(out) => {
                        let gctx = Context::new();
                        let go_vals = sups(&decode(&gctx, &out));
                        if go_vals != got && !go_may_differ {
                            failures.push(format!(
                                "{who}-written, projection {paths:?} vs Go of\n{text}\ngo {go_vals:#?}\nrust {got:#?}"
                            ));
                        }
                    }
                    Err(e) => failures.push(format!("Go's project {paths:?}: {e}")),
                }
            }
        }
    }
    failures
}

fn temp_dir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[test]
fn random_inputs() {
    let sup = go_super();
    let dir = temp_dir();
    let go = sup.as_deref().map(|s| (s, dir.path()));
    let cases: &[(u64, usize, u32, bool, usize)] = superdb_testutil::scaled(
        &[
            (1, 200, 3, false, 64),
            (2, 200, 3, true, 1000),
            (3, 60, 4, false, 7),
            (4, 100, 2, true, 3),
        ],
        &[
            (1, 2000, 3, false, 64),
            (2, 2000, 3, true, 1000),
            (3, 300, 4, false, 7),
            (4, 500, 2, true, 3),
            (5, 1000, 5, false, 500),
            (6, 1000, 5, true, 100),
            (7, 3000, 1, false, 20_000),
            (8, 400, 6, true, 13),
        ],
    );
    let mut failures = Vec::new();
    for &(seed, n, depth, uniform, cap) in cases {
        let text = input(seed, n, depth, uniform);
        let mut r = Rng(seed * 7919);
        let nproj = superdb_testutil::scaled(4, 12);
        let projections: Vec<Vec<String>> = (0..nproj).map(|_| random_paths(&mut r)).collect();
        failures.extend(check(&text, cap, &projections, go));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Hand-written inputs of each encoding and of nulls, with projections
/// onto subsets of fields.
#[test]
fn shapes() {
    let sup = go_super();
    let dir = temp_dir();
    let go = sup.as_deref().map(|s| (s, dir.path()));
    let cases: &[(&str, &[&str])] = &[
        (
            "{a:1,b:{c:\"x\",d:[1,2]},n:null}\n{a:2,b:{c:\"y\",d:[]},n:null}\n",
            &["a", "b.c", "b.d", "n", "b.z"],
        ),
        (
            "{a:{b:{c:{d:1}}}}\n{a:{b:{c:{d:2}}}}\n",
            &["a.b.c.d", "a.b", "a.x.y"],
        ),
        (
            // Dicts and consts.
            "{s:\"x\",k:1}\n{s:\"y\",k:1}\n{s:\"x\",k:1}\n{s:\"x\",k:1}\n{s:\"y\",k:1}\n",
            &["s", "k"],
        ),
        (
            // Unions whose members a projection makes the same type.
            "{u:{a:1,b:2}::({a:int64,b:int64}|{a:int64,c:string})}\n{u:{a:3,c:\"x\"}::({a:int64,b:int64}|{a:int64,c:string})}\n",
            &["u.a", "u.b", "u"],
        ),
        (
            // A union of three members.
            "{u:1::(int64|string|{a:int64})}\n{u:\"s\"::(int64|string|{a:int64})}\n{u:{a:2}::(int64|string|{a:int64})}\n",
            &["u.a", "u"],
        ),
        (
            "{m:map{\"a\":{x:1}},s:set[{x:1},{x:2}]}\n{m:map{},s:set[]}\n",
            &["m.x", "s.x", "m"],
        ),
        (
            "{x?:1,y?:none::string}\n{x?:none::int64,y?:\"a\"}\n",
            &["x", "y", "x.z"],
        ),
        (
            "{e:error({a:1,b:2})}\n{e:error({a:3,b:4})}\n",
            &["e", "e.a"],
        ),
        ("1\n\"a\"\n{a:1}\n[1]\nnull\n{a:2,b:3}\n", &["a", "b"]),
        (
            "{s:super(1::(int64|string),<int64>)}\n{s:super(\"a\"::(int64|string),<string>)}\n",
            &["s"],
        ),
        (
            "{x:1::any,y:2}\n{x:\"a\"::any,y:3}\n{x:{z:1}::any,y:4}\n",
            &["x", "y", "x.z"],
        ),
        (
            "type t={a:int64,b:string}\n{v:{a:1,b:\"x\"}::t}\n{v:{a:2,b:\"y\"}::t}\n",
            &["v.a", "v"],
        ),
        (
            "{t:<int64>,i:10.0.0.1,n:10.0.0.0/8,v6:::1,n6:fe80::/10,d:1s,ts:2026-01-01T00:00:00Z}\n",
            &["t", "i", "n", "v6", "n6", "d", "ts"],
        ),
    ];
    let mut failures = Vec::new();
    for (text, paths) in cases {
        let mut projections: Vec<Vec<String>> = paths.iter().map(|p| vec![p.to_string()]).collect();
        projections.push(paths.iter().map(|p| p.to_string()).collect());
        failures.extend(check(text, 1000, &projections, go));
        failures.extend(check(text, 2, &projections, go));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// The BSUP files Go wrote in superdb's test data, loaded in full and
/// with projections, against the value decoder and Go.
#[test]
fn corpus() {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../superdb/tests/data");
    let sup = go_super();
    let dir = temp_dir();
    let mut failures = Vec::new();
    let mut n = 0;
    for entry in std::fs::read_dir(&data).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if !name.ends_with(".bsup") {
            continue;
        }
        n += 1;
        let b = std::fs::read(&path).unwrap();
        let sctx = Context::new();
        let loaded = match load_file(&sctx, b.clone(), &Projection::all()) {
            Ok(l) => l,
            // This crate has no vectors of ref types.
            Err(e) if name.starts_with("refs.cols") && e.to_string().contains("ref types") => {
                continue;
            }
            Err(e) => {
                failures.push(format!("{name}: {e}"));
                continue;
            }
        };
        let want = sups(&decode(&sctx, &b));
        if sups(&loaded.projected) != want {
            failures.push(format!(
                "{name}: loaded {:#?}\nwant {want:#?}",
                sups(&loaded.projected)
            ));
        }
        if sups(&loaded.decoded) != want {
            failures.push(format!("{name}: frames decoded differ"));
        }
        // Projections onto the fields of the first record, alone and
        // together, against Go.
        let names: Vec<String> = decode(&sctx, &b)
            .iter()
            .find_map(|v| match v {
                Value::Record(fields) => Some(fields.iter().map(|(n, _)| n.clone()).collect()),
                _ => None,
            })
            .unwrap_or_default();
        let (Some(sup), false) = (&sup, names.is_empty()) else {
            continue;
        };
        if loaded.column_frames == 0 {
            continue;
        }
        let mut projections: Vec<Vec<String>> = names.iter().map(|n| vec![n.clone()]).collect();
        projections.push(names.iter().step_by(2).cloned().collect());
        std::fs::write(dir.path().join("p.bsup"), &b).unwrap();
        for paths in projections {
            let fp: Vec<FieldPath> = paths.iter().map(|p| dotted(p)).collect();
            let sctx = Context::new();
            let got = sups(
                &load_file(&sctx, b.clone(), &Projection::new(&fp))
                    .unwrap()
                    .projected,
            );
            let oracle: Option<Vec<Value>> = decode(&sctx, &b)
                .iter()
                .map(|v| project_value(&sctx, v, &Projection::new(&fp)))
                .collect();
            let oracle = oracle.map(|o| sups(&o));
            if let Some(oracle) = &oracle
                && *oracle != got
            {
                failures.push(format!(
                    "{name}: projection {paths:?}: want {oracle:#?}\nrust {got:#?}"
                ));
            }
            let go_may_differ = oracle.as_ref() == Some(&got) && go_error_bug(&want);
            let mut args = vec!["dev", "vector", "project", "-f", "bsup", "p.bsup"];
            args.extend(paths.iter().map(String::as_str));
            match run_go(sup, dir.path(), &args) {
                Ok(out) => {
                    let go_vals = sups(&decode(&Context::new(), &out));
                    if go_vals != got && !go_may_differ {
                        failures.push(format!(
                            "{name}: projection {paths:?}: go {go_vals:#?}\nrust {got:#?}"
                        ));
                    }
                }
                Err(e) => failures.push(format!("{name}: Go's project {paths:?}: {e}")),
            }
        }
    }
    assert!(n > 10, "found {n} corpus files");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Where the loader fixes a Go bug (see port/DIVERGENCES.md): Go keeps the
/// type of an option as written when a projection changes the type of its
/// values, so the vector is malformed and Go panics formatting it.
#[test]
fn divergent() {
    let sctx = Context::new();
    let vals = parse(
        &sctx,
        "{x?:{a:1,b:2}}\n{x?:none::{a:int64,b:int64}}\n{x?:{a:3,b:4}}\n",
    );
    let loaded = load_file(
        &sctx,
        rust_bsup(&vals, 100),
        &Projection::new(&[dotted("x.a")]),
    )
    .unwrap();
    assert_eq!(
        sups(&loaded.projected),
        ["{x?:{a:1}}", "{x?:none::{a:int64}}", "{x?:{a:3}}"]
    );
}

/// Where the loader fixes a Go bug (see port/DIVERGENCES.md): a field of an
/// error is the whole error, so projecting into an error keeps all of its
/// values, as the value decoder and the query over SUP give.  Go projects
/// into the error's values, giving `error({c:1})` and, for a root error,
/// `error({i8:missing})`.
#[test]
fn divergent_error() {
    let sctx = Context::new();
    let cases: &[(&str, &[&str], &[&str])] = &[
        ("{a:error({c:1,d:2})}", &["a.c"], &["{a:error({c:1,d:2})}"]),
        (
            "{a:error({c:1,d:2})}",
            &["a", "a.c"],
            &["{a:error({c:1,d:2})}"],
        ),
        ("error({c:1,d:2})", &["i8"], &["error({c:1,d:2})"]),
        (
            "{a:error({a:[1],b:2})}",
            &["a.a"],
            &["{a:error({a:[1],b:2})}"],
        ),
        (
            "{a:1,e:error({x:\"s\",y:{z:2}})}\n{a:2,e:error({x:\"t\",y:{z:3}})}",
            &["e.y.z"],
            &[
                "{e:error({x:\"s\",y:{z:2}})}",
                "{e:error({x:\"t\",y:{z:3}})}",
            ],
        ),
    ];
    for (text, paths, want) in cases {
        let vals = parse(&sctx, text);
        let fp: Vec<FieldPath> = paths.iter().map(|p| dotted(p)).collect();
        let loaded = load_file(&sctx, rust_bsup(&vals, 100), &Projection::new(&fp)).unwrap();
        assert_eq!(sups(&loaded.projected), *want, "{text} projected {paths:?}");
    }
}

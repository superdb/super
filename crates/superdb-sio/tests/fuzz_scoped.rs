//! Named types in scopes, in random SUP texts: what's read must have the
//! same types and labels after writing SUP, BSUP rows or BSUP columns and
//! reading that back, and mutations of each must read to values or an
//! error, never panic.  FUZZ_CASES sets the number of texts (300, 5,000
//! with SUPER_TEST_SCALE=full); FUZZ_SEED sets the first seed.

use superdb::{Context, Value};
use superdb_sio::anyio::{self, Input, ReaderOpts, WriterOpts};

/// A small deterministic PRNG (xorshift64*), so failures reproduce.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng((seed + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15))
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        ((self.next() >> 32) % n.max(1) as u64) as usize
    }

    fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        &from[self.below(from.len())]
    }
}

/// A type's text, and the text of a value of it.
type Pair = (String, String);

/// A random type, which can refer to the `known` types and to `this`, the
/// type being declared.  The value of an option is `none` or `some(...)`.
fn body(r: &mut Rng, known: &[Pair], this: Option<&str>, depth: usize) -> Pair {
    let n = if depth > 2 { 6 } else { 16 };
    let sub = |r: &mut Rng| body(r, known, this, depth + 1);
    match r.below(n) {
        // At least 5 digits, as `12:16::x.B` in a map starts with an IPv6
        // address.
        0 => ("int64".into(), (10_000 + r.below(100)).to_string()),
        1 => ("string".into(), format!("\"s{}\"", r.below(9))),
        2 | 3 if !known.is_empty() => r.pick(known).clone(),
        2..=4 => ("float64".into(), format!("{}.5", r.below(9))),
        5 => ("decimal(9,2)".into(), format!("{}.25", 10_000 + r.below(9))),
        6 | 13 => {
            let (t, v) = sub(r);
            let v = if r.below(3) == 0 { "" } else { &v };
            (format!("[{t}]"), format!("[{v}]"))
        }
        7 => {
            let (t, v) = sub(r);
            (format!("set[{t}]"), format!("set[{v}]"))
        }
        8 => {
            let ((kt, k), (vt, v)) = (sub(r), sub(r));
            (format!("map{{{kt}:{vt}}}"), format!("map{{{k}:{v}}}"))
        }
        9 => {
            let (t, _) = sub(r);
            ("type".into(), format!("<{t}>"))
        }
        10 if this.is_some() => match r.below(3) {
            0 => (format!("{{n?:{}}}", this.unwrap()), "{}".into()),
            1 => (format!("{{n?:option({})}}", this.unwrap()), "{}".into()),
            _ => (format!("[{}]", this.unwrap()), "[]".into()),
        },
        11 => {
            let (t, v) = sub(r);
            if is_option(&v) {
                (t, v)
            } else {
                (format!("option({t})"), "none".into())
            }
        }
        _ => {
            let (mut types, mut vals) = (Vec::new(), Vec::new());
            for name in &["a", "b", "c"][..r.below(3) + 1] {
                let (t, v) = sub(r);
                let optional = r.below(3) == 0;
                types.push(format!("{name}{}:{t}", if optional { "?" } else { "" }));
                if !optional && !is_option(&v) {
                    vals.push(format!("{name}:{v}"));
                }
            }
            (
                format!("{{{}}}", types.join(",")),
                format!("{{{}}}", vals.join(",")),
            )
        }
    }
}

fn is_option(val: &str) -> bool {
    val == "none"
}

/// A SUP text.  Labels can conflict, so it may have an error.
fn text(r: &mut Rng) -> String {
    let mut out = String::from("scope x=\"acme.com/x\"\nscope y=\"acme.com/y/z\"\n");
    let mut known: Vec<Pair> = Vec::new();
    let mut decls = Vec::new();
    for i in 0..r.below(8) + 2 {
        if r.below(4) < 3 {
            // Mostly labels that no other version has.
            let label = if r.below(6) == 0 {
                r.below(3) + 1
            } else {
                i + 3
            };
            let (mut t, v) = body(r, &known, Some("self"), 0);
            let scope = r.pick(&["x", "y"]);
            let name = match r.below(8) {
                // An option type gets a name that isn't used again, as `none`
                // in a container of another type reads as garbage, and isn't
                // global, as a global type can be an option of an option if
                // it refers to an option type declared after it.
                _ if is_option(&v) => format!("{scope}.O@{}", i + 1),
                0 => format!("g{i}"),
                1 => format!("{scope}.{}", r.pick(&["A", "B"])),
                _ => format!("{scope}.{}@{label}", r.pick(&["A", "B"])),
            };
            if is_option(&v) {
                t = t.replace("option(self)", "self");
            }
            let (t, v) = (t.replace("self", &name), v.replace("self", &name));
            decls.push(format!("type {name}={t}\n"));
            known.push((name, v));
            if r.below(3) == 0 {
                continue;
            }
        }
        shuffle(r, &mut decls);
        out.extend(decls.drain(..));
        for _ in 0..r.below(3) {
            let (t, v) = body(r, &known, None, 0);
            out += &if r.below(3) == 0 {
                format!("<{t}>\n")
            } else {
                format!("{v}::{t}\n")
            };
        }
    }
    out
}

fn shuffle<T>(r: &mut Rng, items: &mut [T]) {
    for i in (1..items.len()).rev() {
        items.swap(i, r.below(i + 1));
    }
}

/// Checks that types declared together, which may all refer to each other,
/// are the same in any order.
fn order(seed: u64) -> bool {
    let mut r = Rng::new(seed);
    let names: Vec<String> = (0..r.below(5) + 2)
        .map(|i| match r.below(4) {
            0 if i > 0 => format!("g{i}"),
            _ => format!("{}.A@{}", r.pick(&["x", "y"]), i + 1),
        })
        .collect();
    let known: Vec<Pair> = names.iter().map(|n| (n.clone(), "1".into())).collect();
    let mut decls: Vec<String> = names
        .iter()
        .map(|n| {
            let t = match r.below(4) {
                0 => format!("option({})", body(&mut r, &known, None, 2).0),
                1 => r.pick(&names).clone(),
                _ => body(&mut r, &known, None, 0).0,
            };
            format!("type {n}={t}\n")
        })
        .collect();
    let mut want: Option<Result<Vec<String>, String>> = None;
    for _ in 0..6 {
        let types: Vec<String> = names.iter().map(|n| format!("<{n}>")).collect();
        let text = format!(
            "scope x=\"acme.com/x\"\nscope y=\"acme.com/y/z\"\n{}[{}]\n",
            decls.concat(),
            types.join(",")
        );
        let sctx = Context::new();
        let got = match read(&sctx, text.as_bytes(), "sup") {
            (vals, None) => {
                round_trips(&sctx, &vals);
                let Value::Array(_, types) = &vals[0] else {
                    panic!("{text}")
                };
                // With identities and without declarations.
                Ok(types.iter().map(superdb::sup::format_value).collect())
            }
            (_, Some(e)) => Err(e),
        };
        let want = want.get_or_insert(got.clone());
        assert_eq!(got.is_ok(), want.is_ok(), "{got:?} {want:?}\n{text}");
        if got.is_ok() {
            assert_eq!(&got, want, "{text}");
        }
        shuffle(&mut r, &mut decls);
    }
    want.is_some_and(|w| w.is_ok())
}

/// The values of `data`, until an error.
fn read(sctx: &Context, data: &[u8], format: &str) -> (Vec<Value>, Option<String>) {
    let opts = ReaderOpts {
        format: format.into(),
        ..ReaderOpts::default()
    };
    let mut r = match anyio::new_reader(sctx, Input::from_bytes(data.to_vec()), &opts) {
        Ok(r) => r,
        Err(e) => return (Vec::new(), Some(e.to_string())),
    };
    let mut vals = Vec::new();
    loop {
        match r.read() {
            Ok(Some(v)) => vals.push(v),
            Ok(None) => return (vals, None),
            Err(e) => return (vals, Some(e.to_string())),
        }
    }
}

fn write(sctx: &Context, vals: &[Value], format: &str, rows: bool) -> Vec<u8> {
    let mut opts = WriterOpts {
        format: format.into(),
        bsup_rows: rows,
        bsup_frame_cap: 3,
        ..WriterOpts::default()
    };
    opts.sup.pretty = 0;
    let mut buf = Vec::new();
    let mut w = anyio::new_writer(sctx, &mut buf, &opts).unwrap();
    for v in vals {
        w.write(v).unwrap();
    }
    w.close().unwrap();
    drop(w);
    buf
}

/// Writes with the `superdb` crate's writer, which clients use.
fn write_client(vals: &[Value], columns: bool) -> Vec<u8> {
    let opts = superdb::bsup::WriterOptions {
        column_frames: columns,
        ..Default::default()
    };
    let mut w = superdb::bsup::Writer::with_options(Vec::new(), opts);
    for (i, v) in vals.iter().enumerate() {
        if i % 3 == 0 {
            w.end_frame().unwrap();
        }
        w.write_value(v).unwrap();
    }
    w.finish().unwrap()
}

fn type_values(sctx: &Context, vals: &[Value]) -> Vec<Vec<u8>> {
    let tv = |v: &Value| sctx.lookup_type_value(&v.typ(sctx)).unwrap();
    vals.iter().map(tv).collect()
}

/// Checks that `vals`, of `sctx`, are the same after each round trip, and
/// returns what was written.
fn round_trips(sctx: &Context, vals: &[Value]) -> Vec<(&'static str, Vec<u8>)> {
    let sup = write(sctx, vals, "sup", false);
    let text = String::from_utf8(sup.clone()).unwrap();
    let written = [
        ("sup", sup),
        ("bsup", write(sctx, vals, "bsup", true)),
        ("bsup", write(sctx, vals, "bsup", false)),
        ("bsup", write_client(vals, false)),
        ("bsup", write_client(vals, true)),
    ];
    for (i, (format, data)) in written.iter().enumerate() {
        let back = Context::new();
        let (got, err) = read(&back, data, format);
        assert_eq!(err, None, "output {i} of:\n{text}");
        let again = String::from_utf8(write(&back, &got, "sup", false)).unwrap();
        assert_eq!(again, text, "output {i}");
        assert!(
            type_values(&back, &got) == type_values(sctx, vals),
            "output {i}: types differ:\n{text}"
        );
    }
    written.into()
}

fn mutate(r: &mut Rng, seed: &[u8]) -> Vec<u8> {
    let mut b = seed.to_vec();
    for _ in 0..r.below(3) + 1 {
        if b.is_empty() {
            break;
        }
        let i = r.below(b.len());
        let n = r.below(12).min(b.len() - i);
        match r.below(6) {
            0 => b[i] ^= 1 << r.below(8),
            1 => b[i] = r.next() as u8,
            2 => b[i] = r.below(70) as u8,
            3 => drop(b.drain(i..i + n)),
            4 => {
                let span = b[i..i + n].to_vec();
                let at = r.below(b.len());
                b.splice(at..at, span);
            }
            _ => b.truncate(i),
        }
    }
    b
}

fn case(seed: u64) -> bool {
    order(seed);
    let mut r = Rng::new(seed);
    let text = text(&mut r);
    let sctx = Context::new();
    let (vals, err) = read(&sctx, text.as_bytes(), "sup");
    if let Some(e) = &err {
        // A label can also mean another version than the value was made for.
        let conflict = [
            "ambiguous",
            "label its versions",
            "is bound to itself",
            "decorator not a",
            "type mismatch",
            "option some type cannot be",
            "cannot apply decorator",
        ];
        assert!(conflict.iter().any(|c| e.contains(c)), "{e}\n{text}");
    }
    let mut written = round_trips(&sctx, &vals);
    written.push(("sup", text.into_bytes()));
    for (format, data) in &written {
        for _ in 0..20 {
            let data = mutate(&mut r, data);
            let sctx = Context::new();
            let (vals, _) = read(&sctx, &data, format);
            // Some corrupt BSUP makes values that can't be written; that's
            // so without scopes too.  So does SUP with none in a container
            // of another type or with none of a type that contains `all`,
            // and a name with a `Z` in a map can be read as part of a time.
            let text = String::from_utf8_lossy(&data);
            let no = ["[none", ",none", ":none", "{none", "Z", "all", "[]"];
            let skip = no.iter().any(|n| text.contains(n));
            if *format == "sup" && !skip {
                round_trips(&sctx, &vals);
            }
        }
    }
    for tv in type_values(&sctx, &vals) {
        for _ in 0..20 {
            let tv = mutate(&mut r, &tv);
            let sctx = Context::new();
            if let Ok(t) = sctx.lookup_by_value(&tv) {
                let again = Context::new();
                let tv = sctx.lookup_type_value(&t).unwrap();
                let t = again.lookup_by_value(&tv).unwrap();
                assert_eq!(again.lookup_type_value(&t).unwrap(), tv);
            }
        }
    }
    err.is_none() && !vals.is_empty()
}

/// A type with no vector encoding inside another version of itself, whose
/// values have none of it.
#[test]
fn versions_without_vectors() {
    for other in ["x.A@1", "y.A", "A"] {
        let text = format!(
            "scope x=\"acme.com/x\"\nscope y=\"acme.com/y\"\n\
             type {other}=[decimal(9,2)]\ntype x.A@2={{x:{other}}}\n1\n{{x:[]}}::x.A@2\n"
        );
        let sctx = Context::new();
        let (vals, err) = read(&sctx, text.as_bytes(), "sup");
        assert_eq!((vals.len(), err), (2, None));
        round_trips(&sctx, &vals);
    }
}

#[test]
fn scoped_types() {
    let var = |name: &str| std::env::var(name).ok().and_then(|n| n.parse().ok());
    let n = var("FUZZ_CASES").unwrap_or(superdb_testutil::scaled(300, 5000) as u64);
    let first = var("FUZZ_SEED").unwrap_or(0);
    let next = std::sync::atomic::AtomicU64::new(0);
    let read = std::sync::atomic::AtomicU64::new(0);
    let failures = std::sync::Mutex::new(Vec::new());
    use std::sync::atomic::Ordering::Relaxed;
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Relaxed);
                    if i >= n {
                        break;
                    }
                    match std::panic::catch_unwind(|| case(first + i)) {
                        Ok(ok) => drop(read.fetch_add(ok as u64, Relaxed)),
                        Err(_) => failures.lock().unwrap().push(first + i),
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    assert!(failures.is_empty(), "seeds failed: {failures:?}");
    let read = read.into_inner();
    assert!(read > n / 3, "only {read} of {n} texts could be read");
}

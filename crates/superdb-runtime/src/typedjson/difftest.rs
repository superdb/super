//! Differential tests of the typed JSON reader: on random and hand-written
//! types and JSON, its values must be the slow path's (the fused reader,
//! defuse and cast to the type), value for value, types and bodies, and so
//! must its errors (see [`super::tests::check_type`]).
//!
//! The random cases are of three kinds:
//!
//! * a random type and values generated to fit it, with mutations (absent,
//!   extra and reordered fields, nulls, numbers out of range, strings that
//!   don't parse, values of the wrong shape, duplicate keys, bad syntax),
//!   in random batch sizes;
//! * a sum type computed from the data, as a type subquery computes the
//!   sum of the types of GitHub's events: events of several kinds whose
//!   payloads vary, read as the union of their types;
//! * very wide records.
//!
//! At the small scale (see `superdb_testutil::scaled`) they run in a few
//! seconds.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use superdb::sup::parse_type;
use superdb_sio::jsonio::value_type;

use superdb::{Field, Fuser, Type};

use super::tests::{batches, check, check_cap, check_type, named, rctx};
use super::{Stats, TypedBuilder};

/// A small xorshift generator, so the cases are reproducible.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn chance(&mut self, pct: usize) -> bool {
        self.below(1000) < pct * 10
    }

    /// True with probability `permille`/1000.
    fn permille(&mut self, permille: usize) -> bool {
        self.below(1000) < permille
    }

    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len())]
    }
}

/// A type as the generator builds it.
#[derive(Clone)]
enum S {
    Prim(&'static str),
    /// Fields: name, type, and whether it's optional.
    Rec(Vec<(String, S, bool)>),
    Arr(Box<S>),
    Set(Box<S>),
    Map(Box<S>),
    /// At least two members, none a union.
    Union(Vec<S>),
    /// `T|null` with `T` not a union.
    Nullable(Box<S>),
    /// A named type defined in the case's context.
    Named(String, Box<S>),
}

const PRIMS: &[&str] = &[
    "int64",
    "int64",
    "string",
    "string",
    "float64",
    "bool",
    "int32",
    "uint8",
    "timestamp",
    "ip",
    "duration",
    "float32",
];

const NAMES: &[&str] = &[
    "a", "b", "c", "id", "type", "name", "x", "y", "url", "x y", "é", "n_1", "payload", "ts",
];

/// A field name in SUP.
fn sup_name(n: &str) -> String {
    let ident = n
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if ident {
        n.to_string()
    } else {
        format!("{n:?}")
    }
}

impl S {
    fn sup(&self) -> String {
        match self {
            S::Prim(p) => p.to_string(),
            S::Rec(fields) => {
                let fs: Vec<String> = fields
                    .iter()
                    .map(|(n, t, opt)| {
                        format!("{}{}:{}", sup_name(n), if *opt { "?" } else { "" }, t.sup())
                    })
                    .collect();
                format!("{{{}}}", fs.join(","))
            }
            S::Arr(t) => format!("[{}]", t.sup()),
            S::Set(t) => format!("set[{}]", t.sup()),
            S::Map(t) => format!("map{{string:{}}}", t.sup()),
            S::Union(ms) => {
                let ms: Vec<String> = ms.iter().map(S::sup).collect();
                format!("({})", ms.join("|"))
            }
            S::Nullable(t) => format!("({}|null)", t.sup()),
            S::Named(n, _) => n.clone(),
        }
    }
}

/// Builds random types and defines their named types.
struct Gen<'a> {
    rng: &'a mut Rng,
    rctx: &'a crate::context::Context,
    nnamed: usize,
}

impl Gen<'_> {
    fn schema(&mut self, depth: usize) -> S {
        let leafy = depth >= 3 || self.rng.chance(35);
        if leafy {
            return S::Prim(self.rng.pick(PRIMS));
        }
        match self.rng.below(100) {
            0..=39 => self.record(depth),
            40..=54 => S::Arr(Box::new(self.schema(depth + 1))),
            55..=57 => S::Set(Box::new(self.schema(depth + 1))),
            58..=62 => S::Map(Box::new(self.schema(depth + 1))),
            63..=79 => self.union(depth),
            80..=94 => S::Nullable(Box::new(self.non_union(depth + 1))),
            _ => {
                let inner = self.schema(depth + 1);
                let name = format!("t{}", self.nnamed);
                self.nnamed += 1;
                named(self.rctx, &name, &inner.sup());
                S::Named(name, Box::new(inner))
            }
        }
    }

    fn non_union(&mut self, depth: usize) -> S {
        loop {
            let s = self.schema(depth);
            if !matches!(s, S::Union(_) | S::Nullable(_)) {
                return s;
            }
        }
    }

    fn record(&mut self, depth: usize) -> S {
        let n = self.rng.below(6);
        let mut names = BTreeSet::new();
        let mut fields = Vec::new();
        for _ in 0..n {
            let name = self.rng.pick(NAMES).to_string();
            if names.insert(name.clone()) {
                let opt = self.rng.chance(25);
                fields.push((name, self.schema(depth + 1), opt));
            }
        }
        S::Rec(fields)
    }

    fn union(&mut self, depth: usize) -> S {
        let n = 2 + self.rng.below(3);
        let mut seen = BTreeSet::new();
        let mut ms = Vec::new();
        for _ in 0..n {
            let m = self.non_union(depth + 1);
            // Members are distinct types, and unions of a null and one
            // other type are left to Nullable.
            if seen.insert(m.sup()) {
                ms.push(m);
            }
        }
        match ms.len() {
            0 => unreachable!(),
            1 => ms.pop().unwrap(),
            _ => S::Union(ms),
        }
    }
}

/// Writes random JSON values that fit types, with mutations.
struct Values<'a> {
    rng: &'a mut Rng,
    /// The chance of a mutation, per thousand values.
    mutate: usize,
}

impl Values<'_> {
    fn value(&mut self, s: &S, out: &mut String, depth: usize) {
        if self.rng.permille(self.mutate) {
            return self.any(out, depth + 1);
        }
        match s {
            S::Prim(p) => self.prim(p, out),
            S::Rec(fields) => {
                let mut order: Vec<usize> = (0..fields.len()).collect();
                if self.rng.chance(30) {
                    for i in (1..order.len()).rev() {
                        order.swap(i, self.rng.below(i + 1));
                    }
                }
                out.push('{');
                let mut first = true;
                let mut sep = |out: &mut String| {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                };
                for i in order {
                    let (name, t, opt) = &fields[i];
                    if (*opt && self.rng.chance(40)) || self.rng.permille(self.mutate / 2) {
                        continue;
                    }
                    sep(out);
                    write!(out, "{name:?}:").unwrap();
                    self.value(t, out, depth + 1);
                    if self.rng.permille(self.mutate / 20) {
                        // A duplicate key.
                        write!(out, ",{name:?}:1").unwrap();
                    }
                }
                if self.rng.permille(self.mutate * 3) {
                    // An extra field.
                    sep(out);
                    out.push_str("\"zz_extra\":");
                    self.any(out, depth + 1);
                }
                out.push('}');
            }
            S::Arr(t) | S::Set(t) => {
                out.push('[');
                for i in 0..self.rng.below(5) {
                    if i > 0 {
                        out.push(',');
                    }
                    self.value(t, out, depth + 1);
                }
                out.push(']');
            }
            S::Map(t) => {
                out.push('{');
                let mut keys = BTreeSet::new();
                for _ in 0..self.rng.below(5) {
                    let k = self.rng.pick(NAMES);
                    if keys.insert(*k) {
                        if keys.len() > 1 {
                            out.push(',');
                        }
                        write!(out, "{k:?}:").unwrap();
                        self.value(t, out, depth + 1);
                    }
                }
                out.push('}');
            }
            S::Union(ms) => {
                let m = self.rng.pick(ms).clone();
                self.value(&m, out, depth);
            }
            S::Nullable(t) => {
                if self.rng.chance(20) {
                    out.push_str("null");
                } else {
                    self.value(t, out, depth);
                }
            }
            S::Named(_, t) => self.value(t, out, depth),
        }
    }

    fn prim(&mut self, p: &str, out: &mut String) {
        let odd = self.rng.permille(self.mutate);
        let v: String = match p {
            "int64" | "int32" | "uint8" => {
                if odd {
                    self.rng
                        .pick(&[
                            "9223372036854775807",
                            "-9223372036854775808",
                            "9223372036854775808",
                            "1.5",
                            "-1",
                            "300",
                            "70000",
                            "4294967296",
                            "\"12\"",
                            "1e3",
                        ])
                        .to_string()
                } else {
                    (self.rng.below(200) as i64 - 20).to_string()
                }
            }
            "float64" | "float32" => {
                if self.rng.chance(30) {
                    self.rng.below(100).to_string()
                } else {
                    format!("{}.{}", self.rng.below(1000), self.rng.below(100))
                }
            }
            "bool" => self.rng.pick(&["true", "false"]).to_string(),
            "string" => self.string(),
            "timestamp" => {
                if odd {
                    self.rng.pick(&["\"x\"", "1700000000", "-1"]).to_string()
                } else {
                    format!(
                        "\"2024-0{}-1{}T0{}:04:05Z\"",
                        1 + self.rng.below(9),
                        self.rng.below(10),
                        self.rng.below(10)
                    )
                }
            }
            "ip" => {
                if odd {
                    "\"not an ip\"".to_string()
                } else {
                    self.rng
                        .pick(&["\"1.2.3.4\"", "\"::1\"", "\"10.0.0.255\""])
                        .to_string()
                }
            }
            "duration" => {
                if odd {
                    self.rng.pick(&["\"bad\"", "5", "1.5"]).to_string()
                } else {
                    self.rng
                        .pick(&["\"1h\"", "\"2m30s\"", "\"1ms\""])
                        .to_string()
                }
            }
            _ => unreachable!("{p}"),
        };
        out.push_str(&v);
    }

    fn string(&mut self) -> String {
        self.rng
            .pick(&[
                "\"\"",
                "\"abc\"",
                "\"é\"",
                "\"e\\u0301\"",
                "\"a\\\"b\\\\c\\n\"",
                "\"日本\"",
                "\"\\ud83d\\ude00\"",
                "\"1.2.3.4\"",
                "\"true\"",
            ])
            .to_string()
    }

    /// Any JSON value.
    fn any(&mut self, out: &mut String, depth: usize) {
        let n = if depth > 3 { 5 } else { 7 };
        match self.rng.below(n) {
            0 => out.push_str("null"),
            1 => out.push_str(self.rng.pick(&["true", "false"])),
            2 => write!(out, "{}", self.rng.below(1000) as i64 - 500).unwrap(),
            3 => write!(out, "{}.5", self.rng.below(100)).unwrap(),
            4 => out.push_str(&self.string()),
            5 => {
                out.push('[');
                for i in 0..self.rng.below(4) {
                    if i > 0 {
                        out.push(',');
                    }
                    self.any(out, depth + 1);
                }
                out.push(']');
            }
            _ => {
                out.push('{');
                let mut keys = BTreeSet::new();
                for _ in 0..self.rng.below(4) {
                    let k = self.rng.pick(NAMES);
                    if keys.insert(*k) {
                        if keys.len() > 1 {
                            out.push(',');
                        }
                        write!(out, "{k:?}:").unwrap();
                        self.any(out, depth + 1);
                    }
                }
                out.push('}');
            }
        }
    }
}

fn add(total: &mut Stats, s: Stats) {
    total.typed += s.typed;
    total.slow += s.slow;
    total.replays += s.replays;
}

/// True if `typ` is rejected.  The example of a value that fits two
/// members of an ambiguous type must fit each of them.
fn rejected(rctx: &std::sync::Arc<crate::context::Context>, typ: &Type) -> bool {
    let Err(r) = super::check_type(rctx, typ) else {
        return false;
    };
    if let Some((a, b, Some(ex))) = r.ambiguous {
        for m in [a, b] {
            // A member that is itself rejected can't read it.
            let Ok(mut tb) = TypedBuilder::new(rctx, &m) else {
                continue;
            };
            for batch in batches(&ex, 10) {
                tb.build(&batch);
            }
            assert_eq!(
                tb.stats().typed,
                1,
                "the example {ex} of {typ} doesn't fit {m}: {}",
                r.msg
            );
        }
    }
    true
}

#[test]
fn random_types() {
    let cases = superdb_testutil::scaled(400, 10_000);
    let mut total = Stats::default();
    let mut nrejected = 0;
    for seed in 0..cases {
        let mut rng = Rng::new(seed);
        let rctx = rctx();
        let s = Gen {
            rng: &mut rng,
            rctx: &rctx,
            nnamed: 0,
        }
        .schema(0);
        let typ = s.sup();
        let mutate = *rng.pick(&[0, 5, 20, 100]);
        let n = 1 + rng.below(60);
        let mut json = String::new();
        let mut v = Values {
            rng: &mut rng,
            mutate,
        };
        for _ in 0..n {
            v.value(&s, &mut json, 0);
            json.push('\n');
        }
        if v.rng.permille(mutate / 2) {
            // Bad syntax at the end.
            json.push_str("{\"a\":");
        }
        let cap = 1 + rng.below(40);
        let t = parse_type(&rctx.sctx, &typ).unwrap_or_else(|e| panic!("{typ}: {e}"));
        if rejected(&rctx, &t) {
            nrejected += 1;
            continue;
        }
        let (_, stats) = check_type(&rctx, &json, &t, cap);
        add(&mut total, stats);
    }
    eprintln!(
        "random types: {nrejected} of {cases} rejected, {total:?}, {} not compared with the \
         matcher, {} rejected by the fuse-and-cast reader only",
        super::tests::SKIPPED.load(std::sync::atomic::Ordering::Relaxed),
        super::tests::FUSED_REJECTED.load(std::sync::atomic::Ordering::Relaxed)
    );
    assert!(nrejected * 2 < cases, "most types are rejected");
    // Most values fit their types, so most are built directly.
    assert!(
        total.typed > 3 * total.slow,
        "the fast path is rarely taken: {total:?}"
    );
}

/// The kinds of events, each with payloads of several shapes.
const KINDS: &[(&str, &[&str])] = &[
    (
        "PushEvent",
        &[
            r#"{"ref":"r","size":%i,"commits":[{"sha":"s","message":"m"}]}"#,
            r#"{"ref":"r","size":%i,"commits":[]}"#,
            r#"{"ref":null,"size":%i,"commits":[{"sha":"s","message":"m","distinct":true}]}"#,
        ],
    ),
    (
        "IssuesEvent",
        &[
            r#"{"action":"opened","issue":{"number":%i,"title":"t","labels":[{"name":"bug"}]}}"#,
            r#"{"action":"closed","issue":{"number":%i,"title":"t","labels":[]}}"#,
        ],
    ),
    ("WatchEvent", &[r#"{"action":"started"}"#]),
    (
        "PullRequestEvent",
        &[
            r#"{"action":"opened","number":%i,"pull_request":{"merged":false,"head":{"ref":"h","sha":"s"},"labels":["a",%i]}}"#,
            r#"{"action":"closed","number":%i,"pull_request":{"merged":true,"merged_at":"2024-01-02T03:04:05Z","head":{"ref":"h","sha":"s"},"labels":[]}}"#,
        ],
    ),
    (
        "CreateEvent",
        &[
            r#"{"ref":"main","ref_type":"branch","description":null}"#,
            r#"{"ref":null,"ref_type":"repository","description":"d"}"#,
        ],
    ),
];

/// An event of a random kind and payload shape.
fn event(rng: &mut Rng, id: usize) -> String {
    let (kind, payloads) = rng.pick(KINDS);
    let payload = rng
        .pick(payloads)
        .replace("%i", &rng.below(1000).to_string());
    let org = if rng.chance(30) {
        r#","org":{"id":1,"login":"o"}"#
    } else {
        ""
    };
    format!(
        r#"{{"id":"{id}","type":"{kind}","actor":{{"id":{},"login":"u"}},"repo":{{"id":{},"name":"r/r"}},"payload":{payload},"public":true,"created_at":"2024-01-02T03:04:05Z"{org}}}"#,
        rng.below(100),
        rng.below(100),
    )
}

/// The sum of the types of the events in `json`, one fused type per kind
/// (as the type subquery `aggregate t:=fuse(this) by type | values t`
/// computes it), with fields some events of a kind don't have as optional
/// fields.
fn sum_type(rctx: &crate::context::Context, json: &str) -> Type {
    let sctx = &rctx.sctx;
    let mut kinds: Vec<(String, Fuser)> = Vec::new();
    for line in json.lines() {
        let kind = line.split("\"type\":\"").nth(1).unwrap();
        let kind = kind[..kind.find('"').unwrap()].to_string();
        let t = value_type(sctx, line.as_bytes()).unwrap();
        let i = match kinds.iter().position(|(k, _)| *k == kind) {
            Some(i) => i,
            None => {
                kinds.push((kind, Fuser::new(sctx)));
                kinds.len() - 1
            }
        };
        kinds[i].1.fuse(&t).unwrap();
    }
    let types = kinds
        .iter_mut()
        .map(|(_, f)| optional_fields(sctx, &f.super_type().unwrap()));
    sctx.unique_union(types).unwrap()
}

/// `typ` with each record field whose type is a union with `missing` (as
/// fuse types a field some values don't have) as an optional field of the
/// union of the other members.
pub(super) fn optional_fields(sctx: &superdb::Context, typ: &Type) -> Type {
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

#[test]
fn sum_types() {
    let cases = superdb_testutil::scaled(20, 200);
    for seed in 0..cases {
        let mut rng = Rng::new(1000 + seed);
        let n = 50 + rng.below(200);
        let json: String = (0..n).map(|i| event(&mut rng, i) + "\n").collect();
        let rctx = rctx();
        let t = sum_type(&rctx, &json);
        let cap = 1 + rng.below(100);
        let (out, stats) = check_type(&rctx, &json, &t, cap);
        // Each event fits its kind's member of the sum.
        assert_eq!(stats.typed as usize, n, "{stats:?}");
        assert_eq!(out.sup.len(), n);
        // Events of another sample fit too, or are read by the slow path.
        let mut rng2 = Rng::new(5000 + seed);
        let other: String = (0..50).map(|i| event(&mut rng2, i) + "\n").collect();
        check_type(&rctx, &other, &t, cap);
    }
}

#[test]
fn wide_records() {
    let mut rng = Rng::new(7);
    let n = 400;
    let mut typ = String::from("{");
    for i in 0..n {
        if i > 0 {
            typ.push(',');
        }
        let t = rng.pick(&["int64", "string", "float64", "bool"]);
        write!(typ, "f{i}{}:{t}", if i % 3 == 0 { "?" } else { "" }).unwrap();
    }
    typ.push('}');
    let rctx = rctx();
    let t = parse_type(&rctx.sctx, &typ).unwrap();
    let superdb::Type::Record(fields) = &t else {
        unreachable!()
    };
    let mut json = String::new();
    for _ in 0..50 {
        let mut idx: Vec<usize> = (0..n).collect();
        for i in (1..n).rev() {
            idx.swap(i, rng.below(i + 1));
        }
        json.push('{');
        let mut first = true;
        for i in idx {
            if i % 3 == 0 && rng.chance(50) {
                continue;
            }
            if !first {
                json.push(',');
            }
            first = false;
            let ty = match &fields[i].ty {
                superdb::Type::Option(inner) => inner,
                t => t,
            };
            let v = match ty.to_string().as_str() {
                "int64" => rng.below(100).to_string(),
                "string" => "\"s\"".to_string(),
                "float64" => "1.5".to_string(),
                _ => "true".to_string(),
            };
            write!(json, "\"f{i}\":{v}").unwrap();
        }
        json.push_str("}\n");
    }
    let (_, stats) = check_type(&rctx, &json, &t, 17);
    assert_eq!(stats.typed, 50);
}

#[test]
fn edge_cases() {
    let cases: &[(&str, &str)] = &[
        // Unions of records with overlapping keys.
        (
            r#"{"a":1,"b":2} {"a":1,"c":2} {"a":1} {"b":1,"a":2} {"a":1,"b":2,"c":3}"#,
            "{a:int64,b:int64}|{a:int64,c:int64}|{a:int64}",
        ),
        (
            r#"{"a":1,"b":"x"} {"a":"x","b":1} {"a":1.5,"b":"x"} {"a":null,"b":null}"#,
            "{a:int64,b:string}|{a:string,b:int64}",
        ),
        (
            r#"{"a":1} {"a":1,"b":2} {"b":2} {}"#,
            "{a:int64,b?:int64}|{b:int64}",
        ),
        // A record and a map in one union.
        (
            r#"{"a":1} {"x":1,"y":2} {"a":"s"}"#,
            "{a:int64}|map{string:int64}",
        ),
        // A record and a string in one union.
        (r#"{"a":1} "s" {"b":1} 1"#, "{a:int64}|string"),
        // Nested unions.
        (
            r#"{"p":{"q":1}} {"p":{"q":"s"}} {"p":[1,"a"]} {"p":null} {"p":[]}"#,
            "{p:{q:int64}|{q:string}|[int64|string]|null}",
        ),
        // Arrays of unions.
        (
            r#"[1,"a",null,{"x":1},[2]] [] [{"x":"s"}]"#,
            "[int64|string|null|{x:int64}|{x:string}|[int64]]",
        ),
        (r#"[[1,"a"],[]] [[null]]"#, "[[int64|string]|[null]]"),
        (r#"[1,2.5] ["a"]"#, "[int64]|[string]"),
        // Maps.
        (
            r#"{"b":{"x":1},"a":{"y":"s"}} {} {"a":{}}"#,
            "map{string:{x:int64}|{y:string}|{}}",
        ),
        (r#"{"a":1,"b":null}"#, "map{string:int64|null}"),
        (r#"{"a":1,"b":null}"#, "map{string:int64}"),
        (r#"{"a":[1],"bb":[]} 1"#, "map{string:[int64]}"),
        // Nulls.
        (
            r#"null {"a":null} {"a":{"b":null}}"#,
            "{a:{b:int64}|null}|null",
        ),
        (r#"null 1"#, "int64"),
        (r#"{"a":null}"#, "{a:option(int64)}"),
        (r#"{"a":null}"#, "{a:option(int64|null)}"),
        (r#"[null,1]"#, "[option(int64)]"),
        // Numbers into narrower types.
        (r#"[1,128,-129,1.5,1e300]"#, "[int8]"),
        (r#"[1,-1,255,256]"#, "[uint8]"),
        (r#"[1,1.5,16777217]"#, "[float32]"),
        // Strings into other types.
        (r#"["1.2.3.4","::1","x"] ["10.0.0.0/8"]"#, "[ip]"),
        (r#"["1h","1.5","x"]"#, "[duration]"),
        (r#"["true","false","x"]"#, "[bool]"),
        (r#"["{a:1}","x"]"#, "[{a:int64}]"),
        (r#"[{"a":1},[1],"x",1,null,true]"#, "[string]"),
        // Error and enum types.
        (r#""x" 1"#, "error(string)"),
        (r#""a" "z""#, "enum(a,b)"),
        // Keys that convert alike, and escapes.
        ("{\"\\u00e9\":1,\"e\\u0301\":2}", "{\"é\":int64}"),
        ("{\"a\":\"\\ud800\"}", "{a:string}"),
        // Empty containers.
        (r#"{} [] {"a":[]} {"a":{}}"#, "{a?:[int64]}|[string]"),
    ];
    // The ambiguous types, which the reader rejects (with a value that
    // fits two members, checked by `rejected`).
    let ambiguous = [
        "{a:int64}|map{string:int64}",
        "[[int64|string]|[null]]",
        "[int64]|[string]",
    ];
    for (json, typ) in cases {
        let rctx = rctx();
        let t = parse_type(&rctx.sctx, typ).unwrap();
        if rejected(&rctx, &t) {
            assert!(ambiguous.contains(typ), "{typ} is rejected");
            continue;
        }
        assert!(!ambiguous.contains(typ), "{typ} is accepted");
        check(json, typ);
        check_cap(&rctx, json, typ, 1);
    }
}

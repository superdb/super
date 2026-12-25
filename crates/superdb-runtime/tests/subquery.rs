//! Correlated subqueries evaluated a vector at a time against the same
//! subqueries evaluated one value at a time: hand-written and random queries
//! on random inputs must give the same values, with the same types and the
//! same digits.  Needs no Go.
//!
//! Each query runs three ways (see [`SubqueryMode`]): with subqueries
//! evaluated a vector at a time, with the same code given one value at a
//! time, and by running the body's operators for each value, as every
//! correlated subquery was evaluated before.  Each input is read both from
//! SUP, whose vectors hold 100 values, and from BSUP, whose vectors hold all
//! of them and have constants and dictionaries.
//!
//! With SUPER_TEST_SCALE=full, many more random queries run.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use superdb_compiler::{compiler, parser};
use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query, SubqueryMode};
use superdb_runtime::vio::Puller;
use superdb_sio::anyio::{WriterOpts, new_writer};
use superdb_vector::{to_values, unlabel};

/// A small, deterministic pseudo-random generator (SplitMix64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.below(of.len())]
    }
}

fn compile(query: &str) -> Result<dag::Main, String> {
    let ast = parser::parse_text(query).map_err(|e| format!("{e:?}"))?;
    let env = compiler::Environment {
        dynamic: true,
        ..Default::default()
    };
    let mut main = compiler::analyze(&ast, &env, false).map_err(|e| format!("{e:?}"))?;
    compiler::optimize(&mut main, &env, 1).map_err(|e| format!("{e:?}"))?;
    Ok(main)
}

/// The output of `main` on `input`, and the number of values that subqueries
/// evaluated with others.
fn run(main: &dag::Main, input: &[u8], mode: SubqueryMode) -> (Result<Vec<String>, String>, usize) {
    let mut env = Environment::new();
    env.add_source("in", input.to_vec());
    env.subquery_mode = mode;
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let mut q = Query::new(&rctx, Arc::new(env), main).expect("building");
    let mut out = Vec::new();
    loop {
        match q.pull(false) {
            Ok(Some(vec)) => {
                if let (Some(vec), _) = unlabel(&vec) {
                    out.extend(to_values(vec).unwrap().iter().map(|v| format!("{v:?}")));
                }
            }
            Ok(None) => return (Ok(out), rctx.batched_subquery_rows()),
            Err(e) => return (Err(e.to_string()), rctx.batched_subquery_rows()),
        }
    }
}

/// `sup` as BSUP, in one vector.
fn to_bsup(sup: &str) -> Vec<u8> {
    let main = compile("from 'in' | collect(this) | unnest this").unwrap();
    let mut env = Environment::new();
    env.add_source("in", sup.as_bytes().to_vec());
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let mut q = Query::new(&rctx, Arc::new(env), &main).unwrap();
    let mut out = Vec::new();
    let opts = WriterOpts {
        format: "bsup".into(),
        ..Default::default()
    };
    let mut w = new_writer(&rctx.sctx, &mut out, &opts).unwrap();
    while let Some(vec) = q.pull(false).unwrap_or_else(|e| panic!("{e}: {sup}")) {
        if let (Some(vec), _) = unlabel(&vec) {
            w.push(vec).unwrap();
        }
    }
    w.close().unwrap();
    drop(w);
    out
}

/// Runs `query` on `inputs` in every mode and returns how many values its
/// subqueries evaluated with others, or an error that says what differs.
fn check(query: &str, inputs: &[Vec<u8>]) -> Result<usize, String> {
    // The declarations, if any, are on the first line.
    let (decls, body) = query.split_once('\n').unwrap_or(("", query));
    let main =
        compile(&format!("{decls} from 'in' | {body}")).map_err(|e| format!("compiling: {e}"))?;
    let mut batched = 0;
    for (i, input) in inputs.iter().enumerate() {
        let (want, n) = run(&main, input, SubqueryMode::Serial);
        assert_eq!(n, 0, "{query}");
        for mode in [SubqueryMode::OneRow, SubqueryMode::Vector] {
            let (got, n) = run(&main, input, mode);
            if mode == SubqueryMode::OneRow {
                assert_eq!(n, 0, "{query}");
            }
            batched += n;
            if got != want {
                let (got, want) = (
                    got.unwrap_or_else(|e| vec![e]),
                    want.unwrap_or_else(|e| vec![e]),
                );
                let k = (0..got.len().max(want.len()))
                    .find(|&k| got.get(k) != want.get(k))
                    .unwrap();
                return Err(format!(
                    "{mode:?} differs on input {i}: {query}\n  value {k} of {} and {}\n  got  {:?}\n  want {:?}",
                    got.len(),
                    want.len(),
                    got.get(k),
                    want.get(k)
                ));
            }
        }
    }
    Ok(batched)
}

/// A random value of a type that `kind` names.
fn value(rng: &mut Rng, kind: &str) -> String {
    let ints = ["0", "1", "2", "3", "-7", "100", "9007199254740993"];
    let floats = [
        "0.1", "0.2", "0.3", "1e16", "-1e16", "3.3", "-0.", "NaN", "0.7", "1.5",
    ];
    let zeros = ["0.", "-0.", "1.", "-1."];
    let strings = ["\"a\"", "\"b\"", "\"\"", "\"foo bar\"", "\"1\""];
    match kind {
        "int" => rng.pick(&ints).to_string(),
        "float" => rng.pick(&floats).to_string(),
        "zero" => rng.pick(&zeros).to_string(),
        "map" => {
            let keys = ["x", "id", "k"];
            let n = rng.below(4);
            let entries: Vec<String> = (keys.iter().take(n))
                .map(|k| {
                    let kind = rng.pick(&["int", "string"]);
                    format!("\"{k}\":{}", value(rng, kind))
                })
                .collect();
            let typ = rng.pick(&["int64|string", "int64|string", "bool|int64|string"]);
            format!("map{{{}}}::map{{string:{typ}}}", entries.join(","))
        }
        "map record" => format!("{{x:{},y:{}}}", value(rng, "map"), value(rng, "int")),
        "record map" => match rng.below(3) {
            0 => format!("map{{\"k\":{}}}", value(rng, "varied record")),
            1 => format!("map{{\"k\":{},\"x\":1}}", value(rng, "record")),
            _ => format!("map{{\"x\":{}}}", value(rng, "record")),
        },
        "string" => rng.pick(&strings).to_string(),
        "nullable" => match rng.below(3) {
            0 => "null".into(),
            _ => value(rng, "float"),
        },
        "number" => {
            let kind = rng.pick(&["int", "float"]);
            value(rng, kind)
        }
        "record" => format!("{{x:{},y:{}}}", value(rng, "int"), value(rng, "string")),
        "varied record" => match rng.below(3) {
            0 => format!("{{x:{}}}", value(rng, "number")),
            1 => format!("{{y:{},x:{}}}", value(rng, "int"), value(rng, "any")),
            _ => value(rng, "record"),
        },
        "union" => {
            let kind = rng.pick(&["int", "string"]);
            format!("{}::(int64|string)", value(rng, kind))
        }
        "named" => match rng.below(2) {
            0 => format!("{}::myint", value(rng, "int")),
            _ => format!("{}::mystr", value(rng, "string")),
        },
        "option" => rng.pick(&["some(1)", "some(2)", "none::int64"]).to_string(),
        "super" => rng
            .pick(&[
                "super(1::(int64|string),<int64>)",
                "super(\"s\"::(int64|string),<string>)",
                "super(2::(int64|string),<int64>)",
            ])
            .to_string(),
        "ints" => array(rng, "int"),
        "floats" => array(rng, "float"),
        _ => {
            let kind = rng.pick(&[
                "int",
                "float",
                "string",
                "nullable",
                "record",
                "varied record",
                "union",
                "named",
                "option",
                "super",
                "ints",
                "zero",
                "map",
                "map record",
                "record map",
            ]);
            match rng.below(12) {
                0 => "error(\"bad\")".into(),
                1 => "error({m:\"x\",on:1})".into(),
                2 => "map{\"k\":1}".into(),
                3 => "2024-01-02T03:04:05Z".into(),
                4 => "3s".into(),
                5 => "7::uint8".into(),
                6 => "true".into(),
                7 => "set[1,2]".into(),
                _ => value(rng, kind),
            }
        }
    }
}

fn array(rng: &mut Rng, kind: &str) -> String {
    let n = match rng.below(4) {
        0 => 0,
        1 => 1,
        2 => rng.below(4),
        _ => rng.below(12),
    };
    let vals: Vec<String> = (0..n).map(|_| value(rng, kind)).collect();
    format!("[{}]", vals.join(","))
}

/// `n` records.  Their fields `a`, `b` and `c` hold arrays, `m` arrays of
/// arrays and `n` and `s` other values.  If `varied`, a field's type varies
/// and some values aren't what the name says.
fn records(rng: &mut Rng, n: usize, varied: bool) -> String {
    const KINDS: &[&str] = &[
        "int",
        "float",
        "string",
        "nullable",
        "number",
        "record",
        "varied record",
        "union",
        "named",
        "option",
        "super",
        "any",
        "zero",
        "map",
        "map record",
        "record map",
    ];
    let mut out = "type myint=int64\ntype mystr=string\n".to_string();
    let kinds = if varied { KINDS } else { &KINDS[..5] };
    let (a, b) = (rng.pick(kinds), rng.pick(KINDS));
    let c = rng.pick(&["float", "float", "zero"]);
    for id in 0..n {
        let (a, b) = if varied && rng.below(3) == 0 {
            (rng.pick(KINDS), rng.pick(KINDS))
        } else {
            (a, b)
        };
        let mut fields = vec![format!("id:{id}")];
        fields.push(match rng.below(if varied { 12 } else { 1000 }) {
            0 => "a:null".into(),
            1 => format!("a:{}", value(rng, "any")),
            2 => String::new(),
            3 => format!("a:set{}", array(rng, a)),
            _ => format!("a:{}", array(rng, a)),
        });
        fields.push(format!("b:{}", array(rng, b)));
        fields.push(format!("c:{}", array(rng, c)));
        fields.push(format!(
            "m:{}",
            array(rng, if varied { "ints" } else { "floats" })
        ));
        let kind = if varied { "any" } else { "number" };
        fields.push(format!("n:{}", value(rng, kind)));
        fields.push(format!("s:{}", value(rng, "string")));
        fields.retain(|f| !f.is_empty());
        out += &format!("{{{}}}\n", fields.join(","));
    }
    out
}

/// Both encodings of an input.
fn inputs(sup: &str) -> Vec<Vec<u8>> {
    vec![sup.as_bytes().to_vec(), to_bsup(sup)]
}

/// The fixed queries that some input must evaluate a vector at a time.
const BATCHED: &[&str] = &[
    "values (unnest a)",
    "values (unnest c | where this > 1)",
    "values {id,r:(unnest c | where this > 100)}",
    "values [unnest a]",
    "values [unnest c | where this > 0.2 | values this*0.1]",
    "values (unnest a | count())",
    "values (unnest c | sum(this))",
    "values (unnest c | avg(this)) | sum(this)",
    "values (unnest c | s:=sum(this),n:=count(),m:=max(this),lo:=min(this),l:=collect(this))",
    "values (unnest c | x.a:=sum(this),x.b:=count(),y:=any(this))",
    "values (unnest a | collect(distinct this))",
    "values (unnest a | count(distinct this))",
    "values (unnest c | sum(distinct this))",
    "values (unnest a | count(this) filter (id > 3))",
    "values (unnest x:=a with id:=id | count() filter (id > 3))",
    "values [unnest x:=a with id:=id | where id % 2 == 0]",
    "values [unnest x:=a with id:=id,all:=this | values {id,x}, all.b, 0.1]",
    "values [unnest m | values [unnest this | values this+1]]",
    "values [unnest m | unnest this]",
    "values [unnest m | values (unnest this | sum(this))]",
    "values [unnest m | values (unnest this | sort this | head 1)]",
    "values [unnest a | values {x:this} | put y:=x | rename z:=x | drop y]",
    "values [where id == 3 | unnest c | values this]",
    "values (where id == 3 | unnest c | s:=sum(this),n:=count())",
    "values [unnest m | where len(this) == 5 | unnest this]",
    "values [unnest a | values {x:this} | put x:=1 | where x == 1]",
    "unnest a into (count())",
    "unnest c into (sum(this))",
    "unnest c into (where this > 1 | values this*2)",
    "unnest x:=a with id:=id into (count(), i:=max(id))",
    "values [values this, id, 0.5 | where this != 3]",
    "values (values c | unnest this | array_agg(this))",
    "values (unnest a | fuse(this))",
    "values (unnest a | union(this))",
    "values (unnest a | dcount(this))",
    "values (unnest c | quantile(this, 0.3))",
    "values (unnest c | median(this))",
    "values (unnest c | and(this > 0), o:=or(this > 0))",
    "values (unnest c | sum(0.1))",
    "values (unnest c | values 0.1 | avg(this))",
    "values (unnest c | count() | values count + 1)",
    "values (unnest c | count() | where count > 2)",
    "values (unnest c | count() | sum(count))",
    "values (values 0.1) | sum(this)",
    "values (values 0.1), n | sum(this)",
    "values {x:(values {y:0.1}).y} | sum(x)",
    "values {x:(unnest c | values {y:0.1} | any(this)).y} | sum(x)",
    "values (unnest c | values {y:0.1} | any(this)) | sum(y)",
    "values (where id % 2 == 0 | values id) | any(this)",
    "values id > 3 and (unnest c | count()) > 2 or (unnest c | sum(this)) < 1",
    "values case when id % 2 == 0 then (unnest c | sum(this)) else (unnest a | count()) end",
    "values id % 3 == 0 ? (unnest a | collect(this)) : (unnest c | max(this))",
    "fn f(x): (unnest x | where this > 0.1 | sum(this))\nvalues f(c)",
    "fn f(x): (unnest x | values this*2 | collect(this))\nvalues f(f(c))",
    "values map(m, lambda x: (unnest x | sum(this)))",
    "values (unnest c | where this in [0.1, 1.5] | count())",
    "values [unnest a | values f'{this}']",
    "values (unnest a | where typeof(this) == <int64> | collect(this))",
    "fn t(x): (kind(x) == 'array' ? (unnest x | values t(this) | collect(this)) : x)\nvalues t(m)",
    "fn d(k): (values k <= 0 ? 0 : 1 + d(k-1))\nvalues d(id % 7)",
];

/// Queries that may or may not be.
const OTHERS: &[&str] = &[
    "values [unnest a | sort this]",
    "values [unnest a | head 2]",
    "values (unnest a | count() by typeof(this) | sort this | collect(this))",
    "values [unnest a | fork (where this > 1) (pass) | sort this]",
    "values [unnest a | values map([this], lambda x:x)]",
    "values (unnest n)",
    "values [unnest s]",
    "values (unnest a | where false)",
    "values (unnest a | any(this))",
    "values (unnest a | sum(this))",
    "values (unnest a | avg(this), c:=sum(this))",
    "values (unnest a | sum(this)) | sum(this)",
    "values (unnest a | min(this), m:=max(this))",
    "values (unnest a | collect_map(map{this:1}))",
    "values (unnest a | sum(this) filter (this > 1), a:=any(this) filter (this != 1))",
    "values [unnest a | values {...this, z:1}]",
    "values [unnest b | values this ?? 1]",
    "values [unnest b | values this?.x]",
    "values [unnest a | values coalesce(this, 1), upper(this)]",
    "values [unnest a | values cast(this, <string>)]",
    "values (unnest a | superfuse(this))",
    "fuse | values [unnest a]",
    "fuse | values (unnest a | count(), collect(this))",
    "fuse | values [unnest x:=a with id:=id]",
    "fuse | values [unnest b | values {x:this}]",
    "values (unnest a | values this, 0.1 | sum(this))",
    "values (unnest c | values this > 1 ? 0.1 : this | sum(this))",
    "values (unnest c | values this > 1 ? 0.1 : 0.7 | sum(this))",
    "values (unnest m | values (unnest this | count() | values count*0.1) | sum(this))",
    "values (unnest m | values (values 0.1) | sum(this))",
    "values (unnest [0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1] | sum(this))",
    "values (unnest c | values [0.1,this] | unnest this | sum(this))",
];

fn check_all(queries: &[&str], inputs: &[Vec<u8>], batched: &[AtomicUsize]) -> Vec<String> {
    let next = AtomicUsize::new(0);
    let failures = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                loop {
                    let k = next.fetch_add(1, Ordering::Relaxed);
                    let Some(q) = queries.get(k) else { return };
                    match check(q, inputs) {
                        Ok(n) => {
                            batched[k].fetch_add(n, Ordering::Relaxed);
                        }
                        Err(e) => failures.lock().unwrap().push(e),
                    }
                }
            });
        }
    });
    failures.into_inner().unwrap()
}

#[test]
fn fixed_queries() {
    let queries: Vec<&str> = BATCHED.iter().chain(OTHERS).copied().collect();
    let batched: Vec<AtomicUsize> = queries.iter().map(|_| AtomicUsize::new(0)).collect();
    let mut failures = Vec::new();
    for seed in 0..superdb_testutil::scaled(8, 60) {
        let mut rng = Rng(seed);
        let n = [150, 1, 9, 5][seed as usize % 4];
        let sup = records(&mut rng, n, seed % 2 == 1);
        failures.extend(check_all(&queries, &inputs(&sup), &batched));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let never: Vec<&str> = (BATCHED.iter().zip(&batched))
        .filter(|(_, n)| n.load(Ordering::Relaxed) == 0)
        .map(|(q, _)| *q)
        .collect();
    assert!(never.is_empty(), "never batched:\n{}", never.join("\n"));
}

/// A random expression of `this`, which may be anything.
fn expr(rng: &mut Rng, depth: usize) -> String {
    let e = |rng: &mut Rng| {
        if depth == 0 {
            rng.pick(&[
                "this", "x", "this", "1", "0.1", "id", "n", "\"a\"", "null", "a", "c",
            ])
            .to_string()
        } else {
            expr(rng, depth - 1)
        }
    };
    const UNARY: &[&str] = &[
        "abs",
        "ceil",
        "floor",
        "round",
        "sqrt",
        "len",
        "typeof",
        "kind",
        "upper",
        "lower",
        "is_error",
        "has_error",
        "typename",
        "nameof",
        "under",
        "flatten",
        "unflatten",
        "keys",
        "values",
        "paths",
        "hash",
        "ok",
        "some",
        "unwrap",
        "optionize",
        "defuse",
        "superdefuse",
        "error",
        "json_stringify",
        "trim",
        "coalesce",
        "concat",
        "greatest",
        "least",
        "hex",
        "base64",
        "supertypeof",
        "nest_dotted",
        "parse_sup",
        "log",
    ];
    match rng.below(20) {
        0..=3 => e(rng),
        4 | 5 => format!(
            "({} {} {})",
            e(rng),
            rng.pick(&["+", "-", "*", "/", "%"]),
            e(rng)
        ),
        6 => format!(
            "({} {} {})",
            e(rng),
            rng.pick(&["<", "==", ">=", "!=", "in"]),
            e(rng)
        ),
        7 => format!("({} {} {})", e(rng), rng.pick(&["and", "or"]), e(rng)),
        8 => format!("[{}]", e(rng)),
        9 => format!("[{},{}]", e(rng), e(rng)),
        10 => format!("{{x:{}}}", e(rng)),
        11 => format!("{{x:{},y:{}}}", e(rng), e(rng)),
        12 => format!("({} > 1 ? {} : {})", e(rng), e(rng), e(rng)),
        13 => format!("({} ?? {})", e(rng), e(rng)),
        14 => format!(
            "cast({}, {})",
            e(rng),
            rng.pick(&[
                "<string>",
                "<float64>",
                "<int64>",
                "<int64|string>",
                "<any>",
                "<[int64]>"
            ])
        ),
        15 if depth > 0 => format!("({})", body(rng, depth - 1)),
        16 if depth > 0 => format!("[{}]", body(rng, depth - 1)),
        17 => rng
            .pick(&[
                "set[this]",
                "map{this:1}",
                "[...this]",
                "{...this}",
                "f'{this}'",
                "this[1]",
                "this[0:1]",
                "this?.x",
                "this.x",
            ])
            .to_string(),
        _ => format!("{}({})", rng.pick(UNARY), e(rng)),
    }
}

/// A random body of a subquery.
fn body(rng: &mut Rng, depth: usize) -> String {
    let agg = |rng: &mut Rng| {
        let name = rng.pick(&[
            "sum",
            "avg",
            "min",
            "max",
            "count",
            "collect",
            "any",
            "union",
            "dcount",
            "array_agg",
            "fuse",
            "median",
            "and",
            "or",
        ]);
        let distinct = if rng.below(5) == 0 { "distinct " } else { "" };
        let arg = if rng.below(3) == 0 {
            expr(rng, 1)
        } else {
            "this".into()
        };
        let filter = if rng.below(5) == 0 {
            format!(" filter ({} > 1)", rng.pick(&["this", "x", "id"]))
        } else {
            String::new()
        };
        format!("{name}({distinct}{arg}){filter}")
    };
    let mut ops = Vec::new();
    if rng.below(8) > 0 {
        ops.push(
            rng.pick(&[
                "unnest a",
                "unnest b",
                "unnest c",
                "unnest m",
                "unnest this",
                "unnest {id,a}",
                "unnest {n,c}",
            ])
            .to_string(),
        );
    }
    for _ in 0..rng.below(4) {
        ops.push(match rng.below(12) {
            0..=3 => format!("values {}", expr(rng, depth)),
            4 => format!("values {}, {}", expr(rng, depth), expr(rng, depth)),
            5 | 6 => format!(
                "where {} {} {}",
                expr(rng, depth.min(1)),
                rng.pick(&["<", "==", ">=", "!="]),
                expr(rng, 0)
            ),
            7 => format!(
                "put {}:={}",
                rng.pick(&["x", "x", "q", "k.x"]),
                expr(rng, depth)
            ),
            8 => rng
                .pick(&[
                    "drop x",
                    "rename z:=x",
                    "drop id",
                    "drop k.x",
                    "rename k.z:=k.x",
                    "drop x.k",
                    "rename x.z:=x.k",
                ])
                .to_string(),
            9 => "unnest this".into(),
            10 => rng
                .pick(&["head 1", "sort this", "tail 2", "uniq", "pass"])
                .to_string(),
            _ => agg(rng),
        });
    }
    match rng.below(4) {
        0 => ops.push(agg(rng)),
        1 => ops.push(format!("p:={},q:={}", agg(rng), agg(rng))),
        _ => {}
    }
    if ops.is_empty() {
        ops.push("values this".into());
    }
    ops.join(" | ")
}

#[test]
fn random_queries() {
    let seeds = superdb_testutil::scaled(300, 5000);
    let first: u64 = std::env::var("SUBQUERY_SEED").map_or(1000, |s| s.parse().unwrap());
    let next = AtomicUsize::new(0);
    let (compiled, batched) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let failures = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                loop {
                    let k = next.fetch_add(1, Ordering::Relaxed);
                    if k >= seeds {
                        return;
                    }
                    let mut rng = Rng(first + k as u64);
                    let n = [40, 1, 130, 12, 5, 2][rng.below(6)];
                    let varied = rng.below(2) == 0;
                    let inputs = inputs(&records(&mut rng, n, varied));
                    for _ in 0..12 {
                        let body = body(&mut rng, 2);
                        let q = match rng.below(8) {
                            0 => format!("unnest a into ({body})"),
                            1 => format!("values [{body}]"),
                            2 => format!("fuse | values ({body})"),
                            3 => format!(
                                "values ({body}) | s:=sum(this),a:=any(this),c:=collect(this)"
                            ),
                            4 => {
                                format!("values {{r:({body}).x,q:({body})}} | s:=sum(r),t:=sum(q)")
                            }
                            5 => format!("fuse | values {{id,r:({body})}}"),
                            6 => format!("fn f(a,c,id): ({body})\nvalues f(a,c,id)"),
                            _ => format!("values ({body})"),
                        };
                        match check(&q, &inputs) {
                            Ok(n) => {
                                compiled.fetch_add(1, Ordering::Relaxed);
                                batched.fetch_add(usize::from(n > 0), Ordering::Relaxed);
                            }
                            Err(e) if e.starts_with("compiling") => {}
                            Err(e) => failures
                                .lock()
                                .unwrap()
                                .push(format!("seed {}: {e}", first + k as u64)),
                        }
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    let (compiled, batched) = (compiled.into_inner(), batched.into_inner());
    println!(
        "{compiled} queries, {batched} batched, {} failed",
        failures.len()
    );
    assert!(
        failures.is_empty(),
        "{}",
        failures[..failures.len().min(30)].join("\n")
    );
    assert!(batched > compiled / 4, "{batched} of {compiled} batched");
}

/// Every built-in function gives the same values in the body of a subquery,
/// except those whose calls can't be moved.
#[test]
fn functions() {
    const UNARY: &[&str] = &[
        "abs",
        "acos",
        "asin",
        "atan",
        "base64",
        "ceil",
        "coalesce",
        "concat",
        "cos",
        "defuse",
        "error",
        "exp",
        "flatten",
        "floor",
        "greatest",
        "grok",
        "has",
        "has_error",
        "hash",
        "hex",
        "is_error",
        "join",
        "json_stringify",
        "keys",
        "kind",
        "least",
        "len",
        "length",
        "log",
        "lower",
        "missing",
        "nameof",
        "nest_dotted",
        "network_of",
        "ok",
        "optionize",
        "parse_sup",
        "parse_uri",
        "paths",
        "round",
        "sin",
        "some",
        "sqrt",
        "strftime",
        "superdefuse",
        "supertypeof",
        "tan",
        "trim",
        "typename",
        "typeof",
        "under",
        "unflatten",
        "unwrap",
        "upper",
        "values",
        "array_type",
        "set_type",
        "union_type",
        "option_type",
        "super_type",
        "error_type",
    ];
    const CALLS: &[&str] = &[
        "atan2(this, 2)",
        "bucket(this, 2)",
        "cast(this, <string>)",
        "cast(this, 'float64')",
        "cidr_match(10.0.0.0/8, this)",
        "coalesce(this, id)",
        "compare(this, 1)",
        "compare(1, this)",
        "concat(this, 'a')",
        "date_part('year', this)",
        "downcast(this, <int64>)",
        "error({m:this})",
        "greatest(this, 1)",
        "grep('a', this)",
        "is(this, <int64>)",
        "join(['a','b'], this)",
        "join(this, ',')",
        "least(this, 'a')",
        "levenshtein(this, 'foo')",
        "nullif(this, 1)",
        "pi()",
        "position('o', this)",
        "pow(this, 2)",
        "pow(2, this)",
        "regexp('(a|f)', this)",
        "regexp_replace(this, 'o', 'x')",
        "replace(this, 'o', 'x')",
        "round(this, 1)",
        "split(this, ' ')",
        "strftime('%Y', this)",
        "upcast(this, <int64|string>)",
        "map_type(typeof(this), <int64>)",
    ];
    let mut queries = Vec::new();
    for call in UNARY
        .iter()
        .map(|f| format!("{f}(this)"))
        .chain(CALLS.iter().map(|c| c.to_string()))
    {
        queries.push(format!("values [unnest a | values {call}]"));
        queries.push(format!(
            "values (unnest c | values {call} | collect(this), n:=count())"
        ));
        queries.push(format!(
            "values (values {call}) | any(this), c:=collect(this)"
        ));
    }
    let queries: Vec<&str> = (queries.iter().map(|q| &q[..]))
        .filter(|q| compile(&format!("from 'in' | {q}")).is_ok())
        .collect();
    assert!(queries.len() > 200, "{} compile", queries.len());
    let batched: Vec<AtomicUsize> = queries.iter().map(|_| AtomicUsize::new(0)).collect();
    let mut failures = Vec::new();
    for seed in 0..superdb_testutil::scaled(6, 60) {
        let sup = records(&mut Rng(seed), 30, seed % 2 == 1);
        failures.extend(check_all(&queries, &inputs(&sup), &batched));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let batched = batched
        .iter()
        .filter(|n| n.load(Ordering::Relaxed) > 0)
        .count();
    assert!(
        batched > queries.len() / 2,
        "{batched} of {} batched",
        queries.len()
    );
}

/// A body that calls a volatile function, itself or through another function
/// or subquery, is evaluated one value at a time, as is one whose operators
/// keep state.
#[test]
fn never_batched() {
    let input = b"{a:[1,2]} {a:[3]} {a:[]}";
    for q in [
        "values len([unnest a | values uuid()])",
        "values [unnest a | values named_type(f't{id}', typeof(this))]",
        "values [unnest a | values cast(this, 't')]",
        "values [unnest a | values parse_sup('type t=int64 1::t')]",
        "values len([unnest a | values [values uuid()]])",
        "values len([unnest a | where now() > 2024-01-01T00:00:00Z])",
        "values len([unnest a | values {x:this} | put y:=uuid()])",
        "fn f(x): (g(x)) fn g(x): ({x,u:uuid()})\nvalues len([unnest a | values f(this)])",
        "fn a(x): (b(x)) fn b(x): (c(x)) fn c(x): (d(x)) fn d(x): (e(x)) fn e(x): (g(x)) fn g(x): ({x,u:uuid()})\nvalues len([unnest a | values a(this)])",
        "values [unnest a | sort this]",
        "values [unnest a | head 1]",
        "values (unnest a | count() by this | collect(this))",
    ] {
        assert_eq!(check(q, &[input.to_vec()]), Ok(0), "{q}");
    }
}

/// Runs `query` on `input` a vector at a time.
fn run_sup(query: &str, input: &str) -> (Vec<String>, usize) {
    let (out, rctx) = run_bytes(query, input.as_bytes());
    (out, rctx.batched_subquery_rows())
}

/// The output of `query` on `input` and the context it ran in.
fn run_bytes(query: &str, input: &[u8]) -> (Vec<String>, Arc<superdb_runtime::Context>) {
    let (decls, body) = query.split_once('\n').unwrap_or(("", query));
    let main = compile(&format!("{decls} from 'in' | {body}")).unwrap();
    let mut env = Environment::new();
    env.add_source("in", input.to_vec());
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let mut q = Query::new(&rctx, Arc::new(env), &main).unwrap();
    let mut f = superdb::sup::Formatter::new();
    let mut out = Vec::new();
    while let Some(vec) = q.pull(false).unwrap() {
        if let (Some(vec), _) = unlabel(&vec) {
            out.extend(to_values(vec).unwrap().iter().map(|v| f.format(v)));
        }
    }
    (out, rctx)
}

/// A recursion through subqueries ends for each value alone: when its
/// condition says so, when no values are left, or at the limit on depth,
/// whatever the other values do.
#[test]
fn recursion() {
    let (end, overflow) = ("\"end\"", "error(\"stack overflow in function \\\"d\\\"\")");
    let (got, _) = run_sup(
        "fn d(k): (values k <= 0 ? 'end' : d(k-1))\nvalues d(this)",
        "3 0 9999 12000 5",
    );
    assert_eq!(got, [end, end, end, overflow, end]);

    // The filter outputs nothing for a last call.
    let (got, _) = run_sup(
        "fn w(k): (where k > 0 | values {k,r:w(k-1)})\nvalues w(this)",
        "2 0 1",
    );
    assert_eq!(got, ["{k:2,r:{k:1}}", "{k:1}"]);

    // A tree's leaves have no children to unnest.
    let tree = "{n:1,c:[{n:2,c:[]},{n:3,c:[{n:4,c:[]}]}]}";
    let (got, batched) = run_sup(
        "fn leaves(x): (len(x.c) == 0 ? 1 : (unnest x.c | values leaves(this) | sum(this)))\nvalues leaves(this)",
        &format!("{tree} {{n:9,c:[]}} {tree} {tree} {tree}"),
    );
    assert_eq!(got, ["2", "1", "2", "2", "2"]);
    assert!(batched > 0);
}

/// Values that unnest to more than a run may hold are split between input
/// values, wherever in the body the unnest is.
#[test]
fn large_unnests() {
    let array = |n: usize| {
        let vals: Vec<String> = (0..n).map(|k| format!("{}", k % 7)).collect();
        format!("[{}]", vals.join(","))
    };
    let mut sup = String::new();
    for (id, n) in [3, 40_000, 40_000, 0, 5, 70_000, 1, 30_000, 30_000, 2]
        .iter()
        .enumerate()
    {
        sup += &format!(
            "{{id:{id},a:{},m:[{}]}}\n",
            array(*n),
            vec![array(n / 100); 3].join(",")
        );
    }
    for q in [
        "values (unnest a | count())",
        "values (unnest a | sum(this))",
        "values {id,r:(unnest a | where this == 6 | s:=sum(this),n:=count())}",
        "values len([unnest a | where this > 2])",
        "values [unnest m | values (unnest this | sum(this))]",
        "values (unnest m | unnest this | n:=count(),s:=sum(this))",
        "values (unnest m | where len(this) > 300 | unnest this | n:=count(),s:=sum(this))",
        "values (unnest x:=a with id:=id | where id > 1 | s:=sum(id),t:=sum(x))",
        "values (unnest a | where this > 100)",
        "values (unnest a)",
    ] {
        let batched = check(q, &inputs(&sup));
        assert!(batched.as_ref().is_ok_and(|&n| n > 0), "{q}: {batched:?}");
    }
}

/// The values that a step gets for several input values at once are few
/// enough to hold, whatever came before them and however much larger than the
/// input a step makes them.  A step's own output may be a few times larger.
#[test]
fn bounded_runs() {
    const LIMIT: usize = 1 << 18;
    let strings: String = (0..9000)
        .map(|k| {
            format!(
                "{{w:\"{}\"}}\n",
                "y".repeat(if k < 6000 { 1 } else { 1000 })
            )
        })
        .collect();
    // Records of about the same size, the later ones with more elements.
    let records: String = (0..400)
        .map(|id| {
            let (n, pad) = if id < 200 { (1, 940) } else { (60, 0) };
            let vals = vec!["{x:1}"; n].join(",");
            format!("{{id:{id},a:[{vals}],s:\"{}\"}}\n", "y".repeat(pad))
        })
        .collect();
    let numbers: String = (0..3000)
        .map(|id| format!("{{id:{id},a:[{}1]}}\n", "1,".repeat(id % 400)))
        .collect();
    let eight = "f'{w}{w}{w}{w}{w}{w}{w}{w}'";
    let many = format!("[{}]", ["this"; 64].join(","));
    for (query, input, most) in [
        // The size of the values jumps after thousands of small ones.
        (
            format!("values (values {eight} | values len(this))"),
            &strings,
            LIMIT,
        ),
        (format!("values (values {eight})"), &strings, 2 * LIMIT),
        (
            format!("values (values {eight} | values {{w:this}} | values {eight})"),
            &strings,
            2 * LIMIT,
        ),
        // Each element gets a copy of its array.
        (
            "values (unnest x:=a with all:=this | collect(this) | values len(this))".to_string(),
            &records,
            LIMIT,
        ),
        (
            "values (unnest x:=a with all:=this | values {all} | count())".to_string(),
            &records,
            LIMIT,
        ),
        // Each element grows.
        (
            format!("values (unnest a | values {many} | where len(this) > 0 | count())"),
            &numbers,
            LIMIT,
        ),
    ] {
        let input = to_bsup(input);
        let (_, rctx) = run_bytes(&query, &input);
        let bytes = rctx.batched_subquery_bytes();
        assert!(bytes <= most, "{query}: {bytes} bytes");
        assert!(bytes > LIMIT / 100, "{query}: {bytes} bytes");
        let batched = check(&query, &[input]);
        assert!(
            batched.as_ref().is_ok_and(|&n| n > 0),
            "{query}: {batched:?}"
        );
    }
}

/// In SQL, a subquery without a result is null, not none.
#[test]
fn sql_empty() {
    let input = b"{a:[[1]]} {a:[]} {a:[[2]]} {a:[]} {a:[]}";
    let main = compile("SELECT (unnest a) AS r FROM 'in'").unwrap();
    let (want, _) = run(&main, input, SubqueryMode::Serial);
    let nulls = want.as_ref().unwrap().iter().filter(|v| v.contains("Null"));
    assert_eq!(nulls.count(), 3, "{want:?}");
    let (got, batched) = run(&main, input, SubqueryMode::Vector);
    assert_eq!(got, want);
    assert!(batched > 0);
}

/// Values that would give other results if evaluated together, each on input
/// made for it.
#[test]
fn values_apart() {
    let tens = |v: &str| [v; 10].join(",");
    for (query, input) in [
        // A union leaves empty vectors, whose place decides what any picks.
        (
            "values (unnest a) | n:=count(this),a:=any(this)",
            "{a:[\"b\"::(int64|string)]} {a:[1::(int64|string)]}".to_string(),
        ),
        // The sum of a constant multiplies.
        (
            "values (unnest a | values this > 1 ? 0.1 : 0.7 | sum(this))",
            format!("{{a:[{}]}} {{a:[{}]}}", tens("2"), tens("0")),
        ),
        // Values of several expressions are added an expression at a time.
        (
            "values (unnest a | values this, this*3 | sum(distinct this))",
            "{a:[1e16,1.,-1e16,3.3]} {a:[0.1,1e16,0.7,-1e16]}".to_string(),
        ),
        (
            "values (unnest a | values this, this*3 | sum(this), avg(this))",
            "{a:[1e16,1.,-1e16,3.3]} {a:[0.1,1e16,0.7,-1e16]}".to_string(),
        ),
        // Numbers of different types are added a type at a time.
        (
            "values (unnest a | sum(this))",
            "{a:[1,0.1,2,1e16,0.7]} {a:[0.1,1,1e16,2]}".to_string(),
        ),
        // A filter leaves nones, a type of their own, which puts the values
        // of the other aggregation in the order of the types too.
        (
            "values (unnest a | n:=count(this) filter (this > 1),s:=sum(this))",
            "{a:[1e16,0.7,3.3,3.3,0.7,1.5,1e16,0.3,0.2,0.1,1.5]} {a:[0.1,3.3,0.3]}".to_string(),
        ),
        // The type of map's arrays depends on all the elements.
        (
            "values (unnest a | c:=collect(this) | values map(c, lambda x: x > 1 ? x : \"a\"))",
            "{a:[2,3]} {a:[1,2]} {a:[0]}".to_string(),
        ),
        // Put, drop and rename give a map the type of the values in it.
        (
            "values (unnest a | put q:=true)",
            "{a:[map{\"k\":1}::M]} {a:[map{\"k\":\"s\"}::M]} {a:[map{\"k\":2}::M]}"
                .replace('M', "map{string:int64|string}"),
        ),
        (
            "values (unnest a | drop d)",
            "{a:[map{\"k\":1,\"d\":\"s\"}]} {a:[map{\"k\":\"s\",\"d\":1}]} {a:[map{\"k\":1,\"d\":\"s\"}]}"
                .to_string(),
        ),
        // The first map has no key to drop, so it keeps its type.
        (
            "values (unnest a | drop d)",
            "{a:[map{\"k\":1,\"j\":\"s\"}::M]} {a:[map{\"k\":1,\"j\":\"s\"}::M]} {a:[map{\"k\":\"s\",\"j\":1,\"d\":2}::M]}"
                .replace('M', "map{string:bool|int64|string}"),
        ),
        // An empty map keeps its type.
        (
            "values (unnest a | put k:=(where false))",
            "{a:[map{\"k\":1}::M]} {a:[map{\"k\":1}::M]} {a:[map{\"k\":2,\"j\":1}::M]} {a:[map{\"k\":3}::M]}"
                .replace('M', "map{string:int64|string}"),
        ),
        (
            "values (unnest a | drop d)",
            "{a:[map{\"d\":1}::M]} {a:[map{\"d\":1}::M]} {a:[map{\"d\":1,\"k\":1}::M]}"
                .replace('M', "map{string:int64|string}"),
        ),
        (
            "values (unnest a | rename k.y:=k.x)",
            "{a:[map{\"k\":{x:1}}]} {a:[map{\"k\":{x:\"s\"}}]} {a:[map{\"k\":{x:2}}]}".to_string(),
        ),
        (
            "values (unnest a | put m.q:=true)",
            "{a:[{m:map{\"k\":1}::M}]} {a:[{m:map{\"k\":\"s\"}::M}]} {a:[{m:map{\"k\":2}::M}]}"
                .replace('M', "map{string:int64|string}"),
        ),
        // Of 0. and -0., min and max give the first, in the order of a
        // dictionary if they're in one.
        (
            "values (unnest c | min(this), max(this), n:=min(distinct this))",
            "{c:[-0.,1.]} {c:[1.,0.,-0.]} {c:[1.,0.,-0.]} {c:[0.,-1.,-0.]}".to_string(),
        ),
        (
            "values (unnest c | values this > -5 ? this : 3.3 | min(this))",
            "{c:[-7.,-0.,1e16,1.]} {c:[0.1,0.,-0.,-7.,-7.]} {c:[-0.,0.,0.1]} {c:[-7.,1e16,0.1,0.1,-0.]}"
                .to_string(),
        ),
        (
            "values (unnest c | values floor(this) | min(this))",
            "{c:[0.1,-7.,0.1,-7.],m:[0.]} {c:[-7.,0.1,-1e16],m:[1.]} {c:[3.3,-0.,0.,0.1],m:[1.]} {c:[1.,0.,-0.],m:[2.]} {c:[-0.,1.],m:[1.]}"
                .to_string(),
        ),
        // Filtered down to one array in a run of several values.
        (
            "values [unnest a | where len(this) > 1 | unnest this]",
            "{a:[[1]]} {a:[[2],[3,4,5]]} {a:[[6]]}".to_string(),
        ),
    ] {
        if let Err(e) = check(query, &inputs(&input)) {
            panic!("{e}");
        }
    }
}

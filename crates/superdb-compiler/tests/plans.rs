//! The plans of the queries in `data/`, against the saved ones in
//! `data/plans/`, as `super compile -C` prints them.
//!
//! A change to the compiler that changes a plan fails here and shows the
//! plan before and after.  If the new plan is right, save it and commit
//! the difference:
//!
//!   PLANS_UPDATE=1 cargo test -p superdb-compiler --test plans

use std::path::{Path, PathBuf};
use std::sync::Arc;

use superdb::Type;
use superdb_compiler::compiler::{self, Catalog, CatalogRef, Environment, TableInfo};
use superdb_compiler::optimizer::sortkey::SortKey;
use superdb_compiler::{describe, parser, sfmt};
use superdb_dag::{Uuid, Which};

/// The optimized plans, and the parallelized ones that differ from them.
#[test]
fn plans() {
    let env = Environment {
        dynamic: true,
        ..Default::default()
    };
    check("dag_edges", &queries("dag_edges.spq"), |q| plan(q, &env));
}

/// Those of queries on a database, and what `-describe` reports for them.
#[test]
fn db_plans() {
    let env = Environment {
        db: Some(CatalogRef(Arc::new(Tables))),
        ..Default::default()
    };
    check("db", &queries("db.spq"), |q| {
        let plan = plan(q, &env);
        match describe(q, &env) {
            Err(e) if e == plan => plan,
            Ok(d) | Err(d) => format!("{plan}\n-- describe\n{d}"),
        }
    });
}

/// Queries as the parser reads them, or its errors.
#[test]
fn parses() {
    let mut all = Vec::new();
    for file in [
        "parser_edges.spq",
        "extra.spq",
        "../../../../ztests/compiler/parser/valid.spq",
        "../../../../ztests/compiler/parser/invalid.spq",
    ] {
        all.extend(queries(file));
    }
    check("parser", &all, |q| match parser::parse_text(q) {
        Ok(ast) => sfmt::ast(ast.parsed()),
        Err(e) => e.to_string(),
    });
}

/// The lines of a file in `data/` that aren't empty or comments.
fn queries(file: &str) -> Vec<String> {
    let path = data().join(file);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    text.lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect()
}

fn data() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data")
}

/// The optimized plan of `query` and, if it differs, the plan parallelized
/// over 2 paths, or its error.
fn plan(query: &str, env: &Environment) -> String {
    let compile = |parallel| -> Result<String, String> {
        let ast = parser::parse_text(query).map_err(|e| e.to_string())?;
        let mut main = compiler::analyze(&ast, env, false).map_err(|e| e.to_string())?;
        compiler::optimize(&mut main, env, parallel)?;
        Ok(sfmt::dag(&main))
    };
    let optimized = compile(0).unwrap_or_else(|e| e);
    let parallelized = compile(2).unwrap_or_else(|e| e);
    if parallelized == optimized {
        optimized
    } else {
        format!("{optimized}\n-- parallelized\n{parallelized}")
    }
}

/// What `super db compile -describe` reports for `query`, or its error.
fn describe(query: &str, env: &Environment) -> Result<String, String> {
    let ast = parser::parse_text(query).map_err(|e| e.to_string())?;
    let info = describe::analyze(&ast, env)?;
    let val = superdb::marshal::marshal(&superdb::Context::new(), &info);
    Ok(superdb::sup::format_value(&val.map_err(|e| e.to_string())?))
}

/// Compares what `f` gives for each query with `data/plans/{name}.txt`, or
/// rewrites the file if `PLANS_UPDATE` is set.
fn check(name: &str, queries: &[String], f: impl Fn(&str) -> String) {
    let path = data().join(format!("plans/{name}.txt"));
    let got: Vec<String> = queries
        .iter()
        .map(|q| format!("## {q}\n{}\n", f(q).trim_end_matches('\n')))
        // Git takes a file with a NUL for binary and shows no difference.
        .map(|p| p.replace('\0', "\\0"))
        .collect();
    if std::env::var_os("PLANS_UPDATE").is_some() {
        std::fs::write(&path, got.join("\n")).unwrap();
        return;
    }
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let want = split(&text);
    let got_text = got.join("\n");
    let got = split(&got_text);
    let titles = |plans: &[&str]| -> Vec<String> {
        let title = |p: &&str| p.lines().next().unwrap_or("").to_string();
        plans.iter().map(title).collect()
    };
    let update = "PLANS_UPDATE=1 cargo test -p superdb-compiler --test plans";
    assert!(
        titles(&want) == titles(&got),
        "{} doesn't have the same queries as the test; save them with\n  {update}",
        path.display()
    );
    let changed: Vec<String> = want
        .iter()
        .zip(&got)
        .filter(|(w, g)| w != g)
        .map(|(w, g)| {
            let (title, w) = w.split_once('\n').unwrap_or((w, ""));
            let (_, g) = g.split_once('\n').unwrap_or((g, ""));
            format!("{title}\n<<< saved\n{w}>>> now\n{g}")
        })
        .collect();
    const SHOW: usize = 20;
    assert!(
        changed.is_empty(),
        "{} of {} plans in {} changed (first {SHOW}):\n\n{}\nIf they're right, save them with\n  {update}",
        changed.len(),
        want.len(),
        path.display(),
        changed[..changed.len().min(SHOW)].join("\n")
    );
}

/// The plans in a file of them, each with its query.
fn split(text: &str) -> Vec<&str> {
    let mut plans = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("\n## ") {
        plans.push(&rest[..i]);
        rest = &rest[i + 1..];
    }
    plans.push(rest);
    plans
}

/// The database of `data/db.spq`: these tables, each with a branch `main`
/// at [`COMMIT`], and `asc` with a branch `dev` at [`DEV`], where its
/// values have the type [`DEV_TYPE`].
struct Tables;

struct Table {
    name: &'static str,
    sort_keys: &'static [(&'static str, Which)],
    /// The type of its values, if it has any.
    typ: &'static str,
}

/// Out of name order, to check that the plan of a glob has them in order.
const TABLES: &[Table] = &[
    Table {
        name: "logs2",
        sort_keys: &[("id", Which::Asc)],
        typ: "{id:int64,msg:string,n:int64}",
    },
    Table {
        name: "logs1",
        sort_keys: &[("id", Which::Asc)],
        typ: "{id:int64,msg:string}",
    },
    Table {
        name: "asc",
        sort_keys: &[("ts", Which::Asc)],
        typ: "{ts:int64,x:super(int64|string)}",
    },
    Table {
        name: "desc",
        sort_keys: &[("ts", Which::Desc)],
        typ: "{ts:int64,s:string}",
    },
    Table {
        name: "multi",
        sort_keys: &[("host", Which::Asc), ("ts", Which::Asc)],
        typ: "{host:string,ts:int64}",
    },
    Table {
        name: "empty",
        sort_keys: &[],
        typ: "",
    },
];

const COMMIT: Uuid = Uuid([0x10; 16]);
const DEV: Uuid = Uuid([0x20; 16]);
const DEV_TYPE: &str = "{ts:int64,x:super(int64|string|missing),y:super(float64|missing)}";

/// The ID of the `i`th of [`TABLES`].
fn table_id(i: usize) -> Uuid {
    Uuid([i as u8 + 1; 16])
}

impl Catalog for Tables {
    fn table_id(&self, name: &str) -> Result<Uuid, String> {
        let i = TABLES.iter().position(|t| t.name == name);
        i.map(table_id).ok_or(format!("{name}: table not found"))
    }
    fn table(&self, id: Uuid) -> Result<TableInfo, String> {
        let i = (0..TABLES.len()).find(|&i| table_id(i) == id);
        let table = &TABLES[i.ok_or(format!("{id}: table not found"))?];
        let key = |&(k, which): &(&str, Which)| SortKey::new(which, vec![k.to_string()]);
        Ok(TableInfo {
            id,
            name: table.name.to_string(),
            sort_keys: table.sort_keys.iter().map(key).collect(),
        })
    }
    fn commit_object(&self, table: Uuid, branch: &str) -> Result<Uuid, String> {
        match branch {
            "main" => Ok(COMMIT),
            "dev" if table == Tables.table_id("asc")? => Ok(DEV),
            _ => Err(format!("{branch:?}: branch not found")),
        }
    }
    fn table_type(
        &self,
        sctx: &superdb::Context,
        table: Uuid,
        commit: Uuid,
    ) -> Result<Option<Type>, String> {
        let i = (0..TABLES.len()).find(|&i| table_id(i) == table);
        let typ = match i {
            Some(_) if commit == DEV => DEV_TYPE,
            Some(i) => TABLES[i].typ,
            None => "",
        };
        if typ.is_empty() {
            return Ok(None);
        }
        let typ = superdb::sup::parse_type(sctx, typ).map_err(|e| e.to_string())?;
        Ok(Some(typ))
    }
    fn list_tables(&self) -> Result<Vec<String>, String> {
        Ok(TABLES.iter().map(|t| t.name.to_string()).collect())
    }
}

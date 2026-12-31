//! Which references to a file ask the file typer for the type that SQL
//! needs, and how often.

use std::cell::RefCell;
use std::rc::Rc;

use superdb::{Context, Field, Type};
use superdb_compiler::compiler::{self, FileTyper, FileTyperRef};
use superdb_compiler::filetype::{Budget, FileType, Untyped};
use superdb_compiler::parser;

/// Records the path and `sql` of each call.
#[derive(Default)]
struct Typer(RefCell<Vec<(String, bool)>>);

impl FileTyper for Typer {
    fn file_type(
        &self,
        sctx: &Context,
        path: &str,
        _format: &str,
        _delim: &str,
        sql: Option<&mut Budget>,
    ) -> Result<FileType, String> {
        let sql = sql.is_some();
        self.0.borrow_mut().push((path.into(), sql));
        if !sql {
            return Ok(FileType::Unknown(Untyped::Pipe { sql: true }));
        }
        let fields = vec![Field::new("a", Type::INT64), Field::new("b", Type::INT64)];
        Ok(FileType::Known(sctx.lookup_type_record(fields).unwrap()))
    }
}

/// Compiles `query` with `args` as file arguments and returns the typer's
/// calls.
fn calls(query: &str, args: &[&str]) -> Vec<(String, bool)> {
    let mut ast = parser::parse_text(query).unwrap();
    if !args.is_empty() {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        ast.prepend_file_scan(&args);
    }
    let typer = Rc::new(Typer::default());
    let env = compiler::Environment {
        file_typer: Some(FileTyperRef(typer.clone())),
        ..Default::default()
    };
    compiler::analyze(&ast, &env, false).unwrap_or_else(|e| panic!("{query}: {e}"));
    typer.0.take()
}

#[test]
fn sql_types_each_file_once() {
    let x = ("x.json".to_string(), true);
    let y = ("y.json".to_string(), true);
    for (query, want) in [
        ("SELECT * FROM x.json", vec![x.clone()]),
        (
            "SELECT l.a FROM x.json l JOIN x.json r ON l.a=r.b",
            vec![x.clone()],
        ),
        (
            "SELECT * FROM x.json UNION ALL SELECT * FROM x.json",
            vec![x.clone()],
        ),
        (
            "WITH t AS (SELECT * FROM x.json) SELECT a FROM t WHERE a IN (SELECT b FROM x.json)",
            vec![x.clone()],
        ),
        ("SELECT x.a FROM x.json, y.json", vec![x, y]),
    ] {
        assert_eq!(calls(query, &[]), want, "{query}");
    }
}

/// A glob asks for the type that SQL needs of each file it matches once,
/// however often it's in the query.
#[test]
fn globs() {
    let dir = std::env::temp_dir().join(format!("globtypes{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["x1.json", "x2.json", "y1.json"] {
        std::fs::write(dir.join(name), "").unwrap();
    }
    // The pattern's separators are slashes on Windows, too.
    let dir_name = dir.to_str().unwrap().replace('\\', "/");
    let path = |name: &str| format!("{dir_name}/{name}");
    let (x, y) = (path("x*.json"), path("y*.json"));
    let xs = [path("x1.json"), path("x2.json")];
    for (query, sql, want) in [
        (format!("SELECT * FROM {x}"), true, xs.to_vec()),
        (
            format!("SELECT l.a FROM {x} l JOIN {x} r ON l.a=r.b"),
            true,
            xs.to_vec(),
        ),
        (format!("SELECT y1.a FROM {y}"), true, vec![path("y1.json")]),
        (format!("from {x}"), false, xs.to_vec()),
    ] {
        let want: Vec<_> = want.into_iter().map(|p| (p, sql)).collect();
        assert_eq!(calls(&query, &[]), want, "{query}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn pipes_dont_ask_for_sql_types() {
    for (query, args) in [
        ("from x.json", vec![]),
        ("from x.json | SELECT nope", vec![]),
        ("SELECT nope FROM (from x.json)", vec![]),
        ("from x.json | join (from y.json) on left.a=right.a", vec![]),
        ("nope==1", vec!["x.json"]),
        ("SELECT nope", vec!["x.json", "y.json"]),
        ("SELECT nope FROM f'x.json'", vec![]),
    ] {
        let calls = calls(query, &args);
        assert!(!calls.is_empty(), "{query}");
        assert!(calls.iter().all(|(_, sql)| !sql), "{query}: {calls:?}");
    }
}

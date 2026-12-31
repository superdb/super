//! Which references to a file ask the file typer for the type that SQL
//! needs, and how often.

use std::cell::RefCell;
use std::rc::Rc;

use superdb::{Context, Field, Type};
use superdb_compiler::compiler::{self, FileTyper, FileTyperRef};
use superdb_compiler::filetype::{FileType, Untyped};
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
        sql: bool,
    ) -> Result<FileType, String> {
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

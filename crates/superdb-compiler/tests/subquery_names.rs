//! The names of columns derived from subqueries, which Rust writes on one
//! line where Go writes them on several (port/DIVERGENCES.md, "column names
//! derived from subqueries are on one line").

use std::sync::mpsc;
use std::time::Duration;

use superdb::Value;
use superdb_compiler::{compiler, parser};

/// Compiles `query` on a thread with a 2 MB stack and returns the strings
/// in its DAG.
fn dag_strings(query: String) -> Vec<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let ast = parser::parse_text(&query).unwrap();
            let env = compiler::Environment {
                dynamic: true,
                ..Default::default()
            };
            let main =
                compiler::analyze(&ast, &env, false).unwrap_or_else(|e| panic!("{query}: {e}"));
            let mut strings = Vec::new();
            collect(&main.to_value().unwrap(), &mut strings);
            tx.send(strings).unwrap();
        })
        .unwrap();
    rx.recv_timeout(Duration::from_secs(300))
        .expect("compiling failed or took too long")
}

/// Collects the strings in `v`, without recursion: a deep DAG's value is
/// too deep for a small stack.
fn collect(v: &Value, out: &mut Vec<String>) {
    let mut stack = vec![v];
    while let Some(v) = stack.pop() {
        match v {
            Value::String(s) => out.push(s.clone()),
            Value::Record(fields) => stack.extend(fields.iter().map(|(_, x)| x)),
            Value::Array(_, xs) => stack.extend(xs),
            Value::Union(_, x) => stack.push(x),
            _ => {}
        }
    }
}

fn assert_name(query: &str, name: &str) {
    let strings = dag_strings(query.to_string());
    assert!(
        strings.iter().any(|s| s == name),
        "{query}: no column named {name:?}"
    );
    if let Some(s) = strings.iter().find(|s| s.contains('\n')) {
        panic!("{query}: a name on several lines: {s:?}");
    }
}

#[test]
fn subquery_shapes() {
    for (query, name) in [
        ("select (select 1)", "(select 1)"),
        ("select [values 1]", "[values 1]"),
        ("select exists (select 1)", "exists (select 1)"),
        ("select 1 in (select 1)", "1 in (select 1)"),
        ("values {(values 1 | put x:=1)}", "(values 1 | put x:=1)"),
        (
            "values {(values 1 | fork (pass) (pass) | sort this | head 1)}",
            "(values 1 | fork (pass) (pass) | sort this | head 1)",
        ),
    ] {
        assert_name(query, name);
    }
}

#[test]
fn multi_line_sql_subquery() {
    assert_name(
        "select (
           select t.a, count(*) as c
           from (values {a:1}) as t
           join (values {a:1}) as u on t.a=u.a
           where t.a>0
           group by t.a
           having count(*)>0
           order by t.a
           limit 1
         )",
        "(select t.a, count() as c from (values {a:1}) as t inner join (values {a:1}) as u on t.a=u.a where t.a>0 group by t.a having count()>0 order by t.a limit 1)",
    );
}

#[test]
fn deep_subquery() {
    let n = 1000;
    let name = format!("{}1{}", "(select ".repeat(n), ")".repeat(n));
    assert_name(&format!("select {name}"), &name);
}

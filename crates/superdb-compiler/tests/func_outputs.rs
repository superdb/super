//! Output operators in the subqueries of function bodies keep their
//! names.  (The semantic pass marks each output operator's name while it
//! builds the DAG and unmarks them at the end; it once missed function
//! bodies, so `output main` in one sent its values to a label no one
//! reads.)

use superdb_compiler::{compiler, parser};
use superdb_dag as dag;

fn output_names(e: &dag::Expr, out: &mut Vec<String>) {
    if let dag::Expr::CondExpr(c) = e {
        for e in [&c.cond, &c.then, &c.r#else].into_iter().flatten() {
            output_names(e, out);
        }
    }
    if let dag::Expr::SubqueryExpr(s) = e {
        seq_output_names(&s.body, out);
    }
}

fn seq_output_names(seq: &dag::Seq, out: &mut Vec<String>) {
    for op in seq {
        match op {
            dag::Op::OutputOp(o) => out.push(o.name.clone()),
            dag::Op::ForkOp(f) => f.paths.iter().for_each(|p| seq_output_names(p, out)),
            _ => {}
        }
    }
}

#[test]
fn output_in_function_body() {
    let query =
        "fn f(n): ( n<=0 ? 0 : (fork (values n | output main) (values f(n-1))) ) values f(3)";
    let ast = parser::parse_text(query).unwrap();
    let env = compiler::Environment::default();
    let main = compiler::analyze(&ast, &env, false).unwrap();
    let mut names = Vec::new();
    for f in &main.funcs {
        output_names(f.expr.as_ref().unwrap(), &mut names);
    }
    assert_eq!(names, ["main"]);
}

//! A user-defined function whose body calls a volatile built-in (uuid,
//! now, put, ...), directly or through another function, is volatile too:
//! the optimizer neither repeats its calls by merging values operators or
//! lifting filters, nor drops a call whose value isn't needed.  Go treats
//! every user-defined function as not volatile (port/DIVERGENCES.md,
//! "optimizer: volatile calls in a user-defined function are dropped or
//! repeated").

use std::path::Path;
use std::process::{Command, Stdio};

fn run(dir: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_super"))
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env_remove("SUPER_DB")
        .stdin(Stdio::null())
        .output()
        .expect("run super");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "super {args:?}: {stderr}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn query(q: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    run(dir.path(), &["-s", "-c", q])
}

/// Merging the values operators would call uuid once for a and once for b.
#[test]
fn a_udf_calling_uuid_has_one_value() {
    let q = "fn f(): uuid() values 1,2 | values {u:f()} | values {a:u,b:u} | values a==b";
    assert_eq!(query(q), "true\ntrue\n");
    // Through another function, and through recursion.
    let q = "fn g(): uuid() fn f(): g() values 1 | values {u:f()} | values {a:u,b:u} | values a==b";
    assert_eq!(query(q), "true\n");
    let q = "fn f(n): n==0 ? uuid() : f(n-1) values 1 | values {u:f(2)} | values {a:u,b:u} | values a==b";
    assert_eq!(query(q), "true\n");
}

/// Lifting the filter past the values operator would call now twice.
#[test]
fn a_udf_calling_now_keeps_its_filter_after_the_call() {
    let q = "fn f(): now() values 1,2 | values {u:f()} | where u==u | count()";
    assert_eq!(query(q), "2\n");
}

/// Removing the unneeded field would skip the put.
#[test]
fn a_udf_calling_put_puts_though_its_value_is_unused() {
    let dir = tempfile::tempdir().unwrap();
    let lake = dir.path().join("lake");
    let lake = lake.to_str().unwrap();
    run(dir.path(), &["db", "init", "-q", lake]);
    run(dir.path(), &["db", "attach", "-q", lake]);
    run(
        dir.path(),
        &["db", "create", "-q", "-orderby", "id", "users"],
    );
    let q =
        r#"fn p(x): put(users, x) values {id:20,name:"z"} | values {r:p(this), k:1} | values k"#;
    assert_eq!(run(dir.path(), &["db", "-s", "-c", q]), "1\n");
    let count = run(
        dir.path(),
        &["db", "-s", "-c", "from users | where id==20 | count()"],
    );
    assert_eq!(count, "1\n");
}

//! Slices of fused lists whose super type fuses the list with other
//! values, as the JSON reader and `superfuse` do (`super(string|super([...]))`).
//! A slice takes the types of the elements it holds (`[none]` if it's
//! empty), as in Go, not the fused element type.  The expected outputs
//! are Go's.

use std::io::Write;
use std::process::{Command, Stdio};

const QUERY: &str = "values {s:x[1:],e:x[0:0],t:typeof(x[1:]),te:typeof(x[0:0]),l:typeof(x[-1:])}";

const ARRAYS: &str = "\
{s:[\"a\",true],e:[],t:<[bool|string]>,te:<[none]>,l:<[bool]>}
{s:\"\",e:\"\",t:<string>,te:<string>,l:<string>}
{s:[],e:[],t:<[none]>,te:<[none]>,l:<[int64]>}
";

const SETS: &str = "\
{s:set[true,\"a\"],e:set[],t:<set[bool|string]>,te:<set[none]>,l:<set[string]>}
{s:\"\",e:\"\",t:<string>,te:<string>,l:<string>}
{s:set[],e:set[],t:<set[none]>,te:<set[none]>,l:<set[int64]>}
";

/// Runs `super` with `args` on `input` and returns its standard output.
fn run(args: &[&str], input: &[u8]) -> Vec<u8> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_super"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run super");
    let mut stdin = child.stdin.take().expect("stdin");
    let input = input.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let out = child.wait_with_output().expect("wait for super");
    writer.join().expect("stdin writer").expect("write stdin");
    assert!(
        out.status.success(),
        "super {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn query(input: &[u8]) -> String {
    String::from_utf8(run(&["-s", "-c", QUERY, "-"], input)).expect("UTF-8")
}

#[test]
fn json_list_fused_with_string() {
    let json = b"{\"x\":[1,\"a\",true]}\n{\"x\":\"s\"}\n{\"x\":[2]}\n";
    assert_eq!(query(json), ARRAYS);
    let json = b"{\"x\":[1,\"a\"]}\n{\"x\":\"s\"}\n";
    assert_eq!(
        String::from_utf8(run(&["-s", "-c", "values x[1:], typeof(x[1:])", "-"], json)).unwrap(),
        "[\"a\"]\n<[string]>\n\"\"\n<string>\n"
    );
}

#[test]
fn superfused_lists() {
    for (sup, want) in [
        ("{x:[1,\"a\",true]}\n{x:\"s\"}\n{x:[2]}\n", ARRAYS),
        ("{x:set[1,\"a\",true]}\n{x:\"s\"}\n{x:set[2]}\n", SETS),
    ] {
        let q = format!("superfuse | {QUERY}");
        let got = String::from_utf8(run(&["-s", "-c", &q, "-"], sup.as_bytes())).unwrap();
        assert_eq!(got, want, "superfuse of {sup}");
        // The same through superfused BSUP.
        let bsup = run(&["-f", "bsup", "-c", "superfuse", "-"], sup.as_bytes());
        assert_eq!(query(&bsup), want, "BSUP of {sup}");
    }
}

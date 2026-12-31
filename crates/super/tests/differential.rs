//! The Rust `super` command against Go's on a corpus of command lines.
//!
//! Each case runs both binaries with the same arguments and standard
//! input, each in its own copy of a directory of input files, and
//! compares their standard output, standard error, exit status, and any
//! files the case names as outputs.  The cases cover input and output
//! formats, flag combinations, flag and usage errors, standard input
//! versus files, several inputs, and `-c` versus `-I`.
//!
//! The Go binary is `$SUPER`.  Without `SUPER` the test reports that it
//! skipped and passes.  `DIFF_FILTER`, if set, keeps only the cases of
//! `super_matches_go` whose name contains it.
//!
//! Queries here use only what the Rust runtime supports: a case that
//! fails because the runtime lacks an operator or function belongs in
//! the ztests, not here.  Queries that fork (fork, switch, multiple
//! outputs) are left out because of the known hang in Go's and Rust's
//! done handling through routers.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Case {
    name: &'static str,
    args: &'static [&'static str],
    /// Standard input, or `None` for an empty one.
    stdin: Option<&'static str>,
    /// Files the command writes, compared after it exits.
    outputs: &'static [&'static str],
    /// Why the outputs differ, for a difference port/DIVERGENCES.md
    /// lists.  The case passes if they differ only in standard output.
    expected_stdout_diff: Option<&'static str>,
    /// Standard output is Go's without its " unordered"s, which it must
    /// have: Rust keeps the scans in order (see [`UNORDERED`]).
    rust_drops_unordered: bool,
    /// Lines of standard output that only Rust's has, for a difference
    /// port/DIVERGENCES.md lists.
    rust_adds: &'static str,
    /// Standard output is BSUP, compared as the values it holds (decoded
    /// by Go's `super -s`) rather than byte for byte (see "BSUP of
    /// constant vectors" in port/DIVERGENCES.md).
    bsup_stdout: bool,
    /// Standard error differs from Go's, and Rust's must contain this:
    /// "not yet supported" for what the port doesn't support yet (HTTP
    /// storage), or an error port/DIVERGENCES.md lists.
    rust_stderr: Option<&'static str>,
}

/// The DIVERGENCES.md section of the scans Rust reads in order and Go
/// doesn't.
const UNORDERED: &str = "optimizer: an unordered scan changes the results of head, tail, uniq, distinct and sort (Go bug, fixed in Rust)";

/// The DIVERGENCES.md section of the file scans Go parallelizes and Rust
/// doesn't.
const ORDERED_SCAN: &str =
    "optimizer: a parallel file scan loses the order of its values (Go bug, fixed in Rust)";

/// The commands that only Rust has (see "Packages and imports (new in Rust)" in
/// port/DIVERGENCES.md), as help lists them.
const PACKAGE_COMMANDS: &str = "    get - install a SuperSQL package
    pkg - manage installed SuperSQL packages
";

const fn case(name: &'static str, args: &'static [&'static str]) -> Case {
    Case {
        name,
        args,
        stdin: None,
        outputs: &[],
        expected_stdout_diff: None,
        rust_drops_unordered: false,
        rust_adds: "",
        bsup_stdout: false,
        rust_stderr: None,
    }
}

const fn stdin(name: &'static str, args: &'static [&'static str], input: &'static str) -> Case {
    Case {
        stdin: Some(input),
        ..case(name, args)
    }
}

const fn writes(
    name: &'static str,
    args: &'static [&'static str],
    outputs: &'static [&'static str],
) -> Case {
    Case {
        outputs,
        ..case(name, args)
    }
}

/// A case that uses remote storage, which Rust says it doesn't support.
const fn unsupported(name: &'static str, args: &'static [&'static str]) -> Case {
    stderr_differs(name, args, "not yet supported")
}

/// A case whose standard error differs from Go's: Rust's must contain
/// `rust`.
const fn root_help(name: &'static str, args: &'static [&'static str]) -> Case {
    Case {
        rust_adds: PACKAGE_COMMANDS,
        ..case(name, args)
    }
}

const fn stderr_differs(
    name: &'static str,
    args: &'static [&'static str],
    rust: &'static str,
) -> Case {
    Case {
        rust_stderr: Some(rust),
        ..case(name, args)
    }
}

/// Rust's error for an S3 URI with no bucket.
const NO_BUCKET: &str = "missing bucket name";

/// The input files every case can read, by name.
const FILES: &[(&str, &str)] = &[
    (
        "a.sup",
        "{a:1,s:\"one\"}\n{a:2,s:\"two\"}\n{a:3,s:\"three\"}\n",
    ),
    ("b.sup", "{b:\"x\"}\n{b:\"y\"}\n"),
    ("mixed.sup", "1\n\"foo\"\n{x:1}\n[1,2]\nnull\n"),
    ("c.json", "{\"a\":1,\"b\":[1,2]}\n{\"a\":2,\"b\":null}\n"),
    ("d.csv", "a,b\n1,foo\n2,bar\n"),
    ("e.tsv", "a\tb\n1\tfoo\n2\tbar\n"),
    ("f.jsonl", "{\"x\":1}\n{\"x\":2}\n"),
    ("g.txt", "hello\nworld\n"),
    ("bad.sup", "{a:1}\n{a:\n"),
    ("q.spq", "where a >= 2\n"),
    ("q2.spq", "| sort -r a\n"),
    ("empty.sup", ""),
];

const CASES: &[Case] = &[
    // Help, usage, and version.
    root_help("help", &["-h"]),
    root_help("help-long", &["-help"]),
    root_help("no-args", &[]),
    root_help("hidden-help", &["-hidden", "-h"]),
    case("compile-help", &["compile", "-h"]),
    case("dev", &["dev"]),
    case("dev-help", &["dev", "-h"]),
    case("dev-bad", &["dev", "foo"]),
    case("dev-vector", &["dev", "vector"]),
    case("dev-vector-copy-help", &["dev", "vector", "copy", "-h"]),
    case("dev-vector-copy-args", &["dev", "vector", "copy"]),
    case(
        "dev-vector-project-args",
        &["dev", "vector", "project", "x"],
    ),
    case("help-subcommand", &["help"]),
    case("help-compile", &["help", "compile"]),
    // Flag errors.
    case("undefined-flag", &["-x"]),
    case("undefined-flag-dashdash", &["--nosuch"]),
    case("flag-needs-arg", &["-f"]),
    case("bad-format", &["-f", "nosuch", "-c", "values 1"]),
    case("bad-pretty", &["-pretty", "z"]),
    case("bad-bool", &["-s=maybe"]),
    case("bad-sortmem", &["-sortmem", "0", "-c", "values 1"]),
    case("bad-aggmem", &["-aggmem", "0", "-c", "values 1"]),
    case("bad-aggmem-units", &["-aggmem", "1XB", "-c", "values 1"]),
    case("bad-csv-delim", &["-csv.delim", "ab", "-c", "values 1"]),
    case("j-and-s", &["-j", "-s", "-c", "values 1"]),
    case("J-and-S", &["-J", "-S", "-c", "values 1"]),
    case("static-dynamic", &["-static", "-dynamic", "-c", "values 1"]),
    case("bad-input-format", &["-i", "nosuch", "a.sup"]),
    case("C-without-query", &["-C", "a.sup"]),
    case(
        "subcommand-after-flags",
        &["-s", "-c", "values 1", "compile"],
    ),
    case("bad-flag-syntax", &["---x"]),
    // Queries and output formats.
    Case {
        bsup_stdout: true,
        ..case("values-bsup-default", &["-c", "values 1,{a:2}"])
    },
    case("values-s", &["-s", "-c", "values 1,\"a\",{x:[1,2]}"]),
    case("values-S", &["-S", "-c", "values {x:{y:1}}"]),
    case("values-j", &["-j", "-c", "values {x:1,y:\"a\"}"]),
    case("values-J", &["-J", "-c", "values {x:1,y:[1,2]}"]),
    case("values-f-sup", &["-f", "sup", "-c", "values 1"]),
    case("values-f-json", &["-f", "json", "-c", "values {a:1}"]),
    case("values-f-jsup", &["-f", "jsup", "-c", "values {a:1}"]),
    case("values-f-csv", &["-f", "csv", "-c", "values {a:1,b:\"x\"}"]),
    case("values-f-tsv", &["-f", "tsv", "-c", "values {a:1,b:\"x\"}"]),
    case("values-f-text", &["-f", "text", "-c", "values \"hi\", 1"]),
    case(
        "values-f-table",
        &["-f", "table", "-c", "values {a:1,b:\"x\"}"],
    ),
    case("values-f-line", &["-f", "line", "-c", "values \"a\", 1"]),
    case(
        "values-f-zeek",
        &["-f", "zeek", "-c", "values {a:1,b:\"x\"}"],
    ),
    case(
        "values-pretty-0",
        &["-s", "-pretty", "0", "-c", "values {a:{b:1}}"],
    ),
    case(
        "values-pretty-2",
        &["-s", "-pretty", "2", "-c", "values {a:{b:1}}"],
    ),
    case(
        "values-noheader",
        &["-f", "csv", "-noheader", "-c", "values {a:1}"],
    ),
    case(
        "values-color-false",
        &["-j", "-color=false", "-c", "values {a:1}"],
    ),
    // Inputs.
    case("file-sup", &["-s", "a.sup"]),
    case("file-two", &["-s", "a.sup", "b.sup"]),
    case("file-json", &["-s", "c.json"]),
    case("file-csv", &["-s", "d.csv"]),
    case("file-tsv", &["-s", "e.tsv"]),
    case("file-jsonl", &["-s", "f.jsonl"]),
    case("file-mixed", &["-s", "mixed.sup"]),
    case("file-empty", &["-s", "empty.sup"]),
    case("file-i-line", &["-s", "-i", "line", "g.txt"]),
    case(
        "file-i-csv-delim",
        &["-s", "-i", "csv", "-csv.delim", "\t", "e.tsv"],
    ),
    case("file-query", &["-s", "-c", "where a >= 2", "a.sup"]),
    case("file-query-sort", &["-s", "-c", "sort -r a", "a.sup"]),
    case("file-query-head", &["-s", "-c", "head 1", "a.sup", "b.sup"]),
    case("file-query-count", &["-s", "-c", "count()", "a.sup"]),
    case(
        "file-query-from",
        &["-s", "-c", "from a.sup | where a == 1"],
    ),
    case("file-missing", &["-s", "nosuch.sup"]),
    case("file-missing-from", &["-s", "-c", "from nosuch.sup"]),
    case(
        "file-missing-e-false",
        &["-s", "-e=false", "nosuch.sup", "a.sup"],
    ),
    case("file-bad", &["-s", "bad.sup"]),
    case("file-dir", &["-s", "."]),
    case("file-uri", &["-s", "file:a.sup"]),
    case("file-dash-empty-stdin", &["-s", "-"]),
    case("file-dynamic", &["-s", "-dynamic", "a.sup", "b.sup"]),
    case("file-static", &["-s", "-static", "a.sup", "b.sup"]),
    // Query files.
    case("I-file", &["-s", "-I", "q.spq", "a.sup"]),
    case("I-twice", &["-s", "-I", "q.spq", "-I", "q2.spq", "a.sup"]),
    case(
        "I-and-c",
        &["-s", "-I", "q.spq", "-c", "| sort -r a", "a.sup"],
    ),
    case("I-missing", &["-s", "-I", "nosuch.spq", "a.sup"]),
    case("parse-error", &["-s", "-c", "where (", "a.sup"]),
    case("semantic-error", &["-s", "-c", "from nosuch_table"]),
    case("query-as-arg-ambiguous", &["-s", "values 1"]),
    // Standard input.
    stdin("stdin-sup", &["-s", "-"], "{a:1}\n{a:2}\n"),
    stdin("stdin-json", &["-s", "-"], "{\"a\":1}\n"),
    stdin("stdin-csv", &["-s", "-i", "csv", "-"], "a,b\n1,2\n"),
    stdin("stdin-and-file", &["-s", "a.sup", "-"], "{z:1}\n"),
    stdin(
        "stdin-query",
        &["-s", "-c", "where a==2", "-"],
        "{a:1}\n{a:2}\n",
    ),
    stdin("stdin-bad", &["-s", "-"], "{a:\n"),
    stdin(
        "stdin-undetectable",
        &["-s", "-"],
        "\x01\x02\x03 this is not data\n",
    ),
    // -C.
    case(
        "C-query",
        &["-C", "-c", "from a.sup | where a > 1 | sort a"],
    ),
    case("compile-C", &["compile", "-C", "where a > 1 | sort a"]),
    case(
        "compile-C-dag",
        &["compile", "-C", "-dag", "where a > 1 | sort a"],
    ),
    case(
        "compile-C-dag-files",
        &["compile", "-C", "-dag", "pass", "a.sup", "b.sup"],
    ),
    // A sort keeps its scan ordered, so ties keep their order: Go's scan
    // is unordered.
    Case {
        rust_drops_unordered: true,
        ..case(
            "compile-C-O",
            &["compile", "-C", "-O", "from a.sup | where a > 1 | sort a"],
        )
    },
    Case {
        expected_stdout_diff: Some(ORDERED_SCAN),
        ..case(
            "compile-C-P",
            &["compile", "-C", "-P", "2", "from a.sup | sort a"],
        )
    },
    case(
        "compile-C-O-unordered",
        &["compile", "-C", "-O", "from a.sup | where a > 1 | count()"],
    ),
    case(
        "compile-C-P-unordered",
        &["compile", "-C", "-P", "2", "from a.sup | count()"],
    ),
    case("compile-ast-sup", &["compile", "-s", "values 1"]),
    case("compile-dag-sup", &["compile", "-dag", "-s", "values 1"]),
    case("compile-no-query", &["compile"]),
    case("compile-parse-error", &["compile", "where ("]),
    // Output files.
    writes("o-file", &["-s", "-o", "out.sup", "a.sup"], &["out.sup"]),
    writes(
        "o-dir",
        &["-s", "-o", "sub/dir/out.sup", "a.sup"],
        &["sub/dir/out.sup"],
    ),
    writes("o-ext-json", &["-o", "out.json", "a.sup"], &["out.json"]),
    writes("o-ext-jsonl", &["-o", "out.jsonl", "a.sup"], &["out.jsonl"]),
    writes("o-ext-csv", &["-o", "out.csv", "a.sup"], &["out.csv"]),
    writes(
        "split",
        &["-s", "-split", "out", "a.sup", "b.sup", "mixed.sup"],
        &[
            "out/0.sup",
            "out/1.sup",
            "out/2.sup",
            "out/3.sup",
            "out/4.sup",
            "out/5.sup",
            "out/6.sup",
        ],
    ),
    writes(
        "split-o",
        &["-s", "-split", "out", "-o", "p", "a.sup", "b.sup"],
        &["out/p-0.sup", "out/p-1.sup"],
    ),
    writes(
        "splitsize",
        &["-s", "-split", "out", "-splitsize", "1B", "a.sup"],
        &["out/0.sup", "out/1.sup", "out/2.sup", "out/3.sup"],
    ),
    case(
        "splitsize-without-split",
        &["-s", "-splitsize", "1B", "a.sup"],
    ),
    case("o-dash", &["-s", "-o", "-", "a.sup"]),
    case("framecap-0", &["-framecap", "0", "many.sup"]),
    case("framecap-1", &["-framecap", "1", "many.sup"]),
    case("framecap-150", &["-framecap", "150", "many.sup"]),
    case("framecap-default", &["many.sup"]),
    case("framecap-rows-0", &["-rows", "-framecap", "0", "many.sup"]),
    case("framecap-rows-1", &["-rows", "-framecap", "1", "many.sup"]),
    case(
        "framecap-rows-150",
        &["-rows", "-framecap", "150", "many.sup"],
    ),
    case(
        "framecap-rows-mixed-0",
        &["-rows", "-framecap", "0", "many.sup", "mixed.sup", "a.sup"],
    ),
    writes(
        "split-framecap",
        &["-split", "out", "-framecap", "100", "many.sup", "mixed.sup"],
        &["out/0.bsup", "out/1.bsup", "out/2.bsup"],
    ),
    // Go's int64 codec, also in zone maps.
    case("ints-step-100", &["step100.sup"]),
    case("ints-step-128-sorted", &["-c", "sort x", "step128.sup"]),
    // Unsorted, the groups have negative deltas, so no trailing zeros.
    case("ints-negative-deltas", &["-framecap", "100", "step128.sup"]),
    case("zone-maps-540-frames", &["-framecap", "100", "records.sup"]),
    case("o-existing-dir", &["-s", "-o", ".", "a.sup"]),
    case("o-under-file", &["-s", "-o", "a.sup/x", "b.sup"]),
    case("split-onto-file", &["-s", "-split", "a.sup", "b.sup"]),
    case("file-under-file", &["-s", "a.sup/x"]),
    case("from-under-file", &["-s", "-c", "from a.sup/x"]),
    // Go treats a path as a URI only for a known, lowercase scheme.  An
    // S3 URI with no bucket fails in Go with the SDK's error (no region
    // configured, or the empty bucket name), and in Rust with "missing
    // bucket name" ("storage: the S3 engine" in port/DIVERGENCES.md).
    stderr_differs("o-s3-rooted", &["-s", "-o", "s3:/b/o", "a.sup"], NO_BUCKET),
    stderr_differs("o-s3-opaque", &["-s", "-o", "s3:b", "a.sup"], NO_BUCKET),
    unsupported("o-http-opaque", &["-s", "-o", "http:x", "a.sup"]),
    stderr_differs("split-s3", &["-s", "-split", "s3:/b/d", "a.sup"], NO_BUCKET),
    stderr_differs("in-s3-rooted", &["-s", "s3:/b/x"], NO_BUCKET),
    case("in-http-opaque", &["-s", "http:x"]),
    case(
        "o-stdio-stderr-opaque",
        &["-s", "-o", "stdio:stderr", "a.sup"],
    ),
    case("o-stdio-foo", &["-s", "-o", "stdio:foo", "a.sup"]),
    case("o-stdio-stderr", &["-s", "-o", "stdio:/stderr", "a.sup"]),
    case("o-stdio-stdout", &["-s", "-o", "stdio:///stdout", "a.sup"]),
    case("split-stdio", &["-s", "-split", "stdio:x", "a.sup"]),
    case("o-file-relative", &["-s", "-o", "file:rel.sup", "a.sup"]),
    case("split-file-relative", &["-s", "-split", "file:sp", "a.sup"]),
    case("in-file-relative", &["-s", "file:a.sup"]),
    case("in-file-uncleaned", &["-s", "file:///nosuch/../a.sup"]),
    case("in-stdio-foo", &["-s", "stdio:foo"]),
    case("in-uppercase-s3", &["-s", "S3://b/x"]),
    case("in-uppercase-https", &["-s", "HTTPS://h/x"]),
    case("o-uppercase-s3", &["-s", "-o", "S3://b/x.sup", "a.sup"]),
    // Go opens a bare path by its absolute path, cleaned lexically, so
    // "x/.." is gone even when x doesn't exist or is a symbolic link
    // (lnk is sub/real, and sub/a.sup differs from a.sup).
    case("in-cleaned-nosuch", &["-s", "nosuch/../a.sup"]),
    case("in-cleaned-link", &["-s", "lnk/../a.sup"]),
    case(
        "from-cleaned-nosuch",
        &["-s", "-c", "from 'nosuch/../a.sup'"],
    ),
    case("from-cleaned-link", &["-s", "-c", "from 'lnk/../a.sup'"]),
    case(
        "o-cleaned-nosuch",
        &["-s", "-o", "nosuch/../o1.sup", "a.sup"],
    ),
    case("o-cleaned-link", &["-s", "-o", "lnk/../o2.sup", "a.sup"]),
    case(
        "split-cleaned-link",
        &["-s", "-split", "lnk/../sp", "a.sup"],
    ),
    // "-" is standard input only as an input; elsewhere it's ./-.
    case("split-dash", &["-s", "-split", "-", "-c", "values 1"]),
    case(
        "split-dash-prefix",
        &["-s", "-split", "-", "-o", "pre", "-c", "values 1"],
    ),
    case(
        "splitsize-dash",
        &["-s", "-split", "-", "-splitsize", "1B", "-c", "values 1,2"],
    ),
    case("in-empty", &["-s", ""]),
    case("from-empty", &["-s", "-c", "from ''"]),
    // url.Parse's errors, and paths Go's open refuses.
    case("in-bad-escape", &["-s", "file:/x%zz"]),
    case("from-bad-escape", &["-s", "-c", "from 'file:/x%zz'"]),
    case("o-bad-escape", &["-s", "-o", "file:/x%zz", "a.sup"]),
    case("split-bad-escape", &["-s", "-split", "file:/x%z", "a.sup"]),
    case("o-nul", &["-s", "-o", "file:/tmp/x%00.sup", "a.sup"]),
    case("in-stdio-host", &["-s", "stdio://h/stdin"]),
    // Standard input by other names is read with format detection.
    stdin("in-file-dev-stdin", &["-s", "file:/dev/stdin"], "{b:1}\n"),
    stdin("in-file-dev-fd-0", &["-s", "file:///dev/fd/0"], "{b:1}\n"),
    stdin(
        "in-dev-stdin-uncleaned",
        &["-s", "/dev/../dev/stdin"],
        "{b:1}\n",
    ),
    stdin(
        "from-file-dev-stdin",
        &["-s", "-c", "from 'file:/dev/stdin'"],
        "{b:1}\n",
    ),
    // debug writes to standard error with a plain SUP writer, which
    // doesn't defuse, and debugs nothing on a done pull.
    case("debug-super", &["-s", "-c", "values 1::any | debug this"]),
    case(
        "debug-head-0",
        &["-s", "-c", "values 1 | debug {d:this} | head 0"],
    ),
    case(
        "debug-fork-head-0",
        &[
            "-s",
            "-c",
            "values 1 | debug {d:this} | fork (head 0) (head 0)",
        ],
    ),
    // Go reads -I files by the path as given.
    case("I-nosuch-parent", &["-s", "-I", "nosuch/../q.spq"]),
    case("I-link-parent", &["-s", "-I", "lnk/../q.spq"]),
    Case {
        expected_stdout_diff: Some("each build's own version"),
        ..case("version", &["-version"])
    },
];

/// Queries to run as the ztest runner does, as (query, standard input,
/// flags).
const QUERIES: &[(&str, Option<&str>, &str)] = &[
    // count
    ("values {x:1},{x:2} | count", None, ""),
    ("values null,null | count {count}", None, ""),
    ("values {x:1},{x:2} | count {...this,row_number}", None, ""),
    (
        "values {x:1,y:1},{x:2,y:2} | count {x,row_number}",
        None,
        "",
    ),
    ("count", Some("1 2 3"), ""),
    ("head 2 | count", Some("1 2 3"), ""),
    ("count | head 1", Some("1 2 3"), ""),
    // head
    ("head 2", Some("1 2 3"), ""),
    ("head 5", Some("1 2 3"), ""),
    ("head 1 | head 1", Some("1 2 3"), ""),
    ("where this > 1 | head 1", Some("1 2 3"), ""),
    ("head 2 | tail 1", Some("1 2 3 4"), ""),
    ("tail 3 | head 2", Some("1 2 3 4"), ""),
    ("head", Some("{a:1} {a:2}"), ""),
    // a batch boundary: SUP is read 100 values at a time
    ("head 150 | count | tail 1", Some(HUNDREDS), ""),
    ("tail 120 | head 1", Some(HUNDREDS), ""),
    ("where this >= 120 | count | tail 1", Some(HUNDREDS), ""),
    // where and logic
    ("where x == 1 or x == 3", Some("{x:1} {x:2} {x:3}"), ""),
    ("where not (x == 1)", Some("{x:1} {x:2} {x:3}"), ""),
    (
        "where x > 1 and y",
        Some("{x:1,y:true} {x:2,y:false} {x:3,y:true}"),
        "",
    ),
    ("where x", Some("{x:1}"), "-dynamic"),
    ("where x == 1", Some("{x:1} {y:2} {x:\"a\"}"), "-dynamic"),
    (
        "where x.y == 1",
        Some("{x:{y:1}} {x:{y:2}} {x:1}"),
        "-dynamic",
    ),
    // values
    ("values x, y", Some("{x:1,y:\"a\"} {x:2,y:\"b\"}"), ""),
    ("values {a:x,b:{c:x}}", Some("{x:1} {x:2}"), ""),
    ("values {...this, z:1}", Some("{x:1} {x:2}"), ""),
    ("values x", Some("{x:1} {y:2}"), "-dynamic"),
    // JSON input, and -i
    ("pass", Some("{\"a\":1}\n{\"a\":[1,\"b\"]}\n"), ""),
    ("values a", Some("{\"a\":1}\n{\"a\":2.5}\n"), "-i json"),
    ("pass", Some("1 2"), "-i sup"),
    // errors
    ("pass", Some("{x:1} {x:"), ""),
    ("pass", Some("{x:1}\n{x:"), "-i sup"),
    ("values y", Some("{x:1}"), "-dynamic"),
    ("values {x:1}.y", None, "-dynamic"),
    ("where 1", None, ""),
];

const HUNDREDS: &str = include_str!("data/hundreds.sup");

#[test]
fn queries_match_go() {
    let Ok(go) = std::env::var("SUPER") else {
        eprintln!("SUPER not set: skipping the differential test");
        return;
    };
    let rust = PathBuf::from(env!("CARGO_BIN_EXE_super"));
    let mut failures = Vec::new();
    for &(query, stdin, flags) in QUERIES {
        let mut args = vec!["-f=sup", "-pretty=0"];
        if flags != "-dynamic" {
            args.push("-static");
        }
        args.extend(flags.split_whitespace());
        args.extend(["-c", query]);
        if stdin.is_some() {
            args.push("-");
        }
        let g = run(Path::new(&go), &args, stdin, &[]);
        let r = run(&rust, &args, stdin, &[]);
        if (&g.stdout, &g.stderr, g.status) != (&r.stdout, &r.stderr, r.status) {
            failures.push(format!(
                "{args:?}:\n  go:   {:?} {:?} {:?}\n  rust: {:?} {:?} {:?}",
                g.stdout, g.stderr, g.status, r.stdout, r.stderr, r.status
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn super_matches_go() {
    let Ok(go) = std::env::var("SUPER") else {
        eprintln!("SUPER not set: skipping the differential test");
        return;
    };
    let rust = PathBuf::from(env!("CARGO_BIN_EXE_super"));
    let filter = std::env::var("DIFF_FILTER").unwrap_or_default();
    let mut failures = Vec::new();
    let mut ran = 0;
    for c in CASES.iter().filter(|c| c.name.contains(&filter)) {
        ran += 1;
        let mut g = run(Path::new(&go), c.args, c.stdin, c.outputs);
        let mut r = run(&rust, c.args, c.stdin, c.outputs);
        if c.bsup_stdout {
            g.stdout = decode_bsup(Path::new(&go), &g.stdout_bytes);
            r.stdout = decode_bsup(Path::new(&go), &r.stdout_bytes);
        }
        let mut diffs = Vec::new();
        if !c.rust_adds.is_empty() {
            if !r.stdout.contains(c.rust_adds) {
                diffs.push(format!("stdout: rust doesn't have {:?}", c.rust_adds));
            }
            r.stdout_bytes = r.stdout.replacen(c.rust_adds, "", 1).into_bytes();
        }
        let stdout_differs = if c.bsup_stdout {
            g.stdout != r.stdout
        } else {
            g.stdout_bytes != r.stdout_bytes
        };
        if c.rust_drops_unordered {
            if !g.stdout.contains(" unordered") || g.stdout.replace(" unordered", "") != r.stdout {
                diffs.push(format!(
                    "stdout ({UNORDERED}): rust's must be go's without its \" unordered\"s:\n  go:   {:?}\n  rust: {:?}",
                    g.stdout, r.stdout
                ));
            }
        } else if stdout_differs && c.expected_stdout_diff.is_none() {
            diffs.push(format!(
                "stdout:\n  go:   {:?}\n  rust: {:?}",
                g.stdout, r.stdout
            ));
        }
        if let Some(want) = c.rust_stderr {
            if !r.stderr.contains(want) {
                diffs.push(format!("stderr: rust doesn't say {want:?}: {:?}", r.stderr));
            }
        } else if g.stderr != r.stderr {
            diffs.push(format!(
                "stderr:\n  go:   {:?}\n  rust: {:?}",
                g.stderr, r.stderr
            ));
        }
        if g.status != r.status {
            diffs.push(format!(
                "exit status: go {:?}, rust {:?}",
                g.status, r.status
            ));
        }
        if g.files != r.files {
            diffs.push(format!(
                "output files:\n  go:   {:?}\n  rust: {:?}",
                show_files(&g.files),
                show_files(&r.files)
            ));
        }
        if g.tree != r.tree {
            diffs.push(format!(
                "files after:\n  go:   {:?}\n  rust: {:?}",
                g.tree, r.tree
            ));
        }
        if !diffs.is_empty() {
            failures.push(format!("{} {:?}\n{}", c.name, c.args, diffs.join("\n")));
        }
    }
    assert!(ran > 0, "no case matches DIFF_FILTER={filter:?}");
    assert!(
        failures.is_empty(),
        "{} of {ran} cases differ from Go:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

struct Outcome {
    stdout: String,
    stdout_bytes: Vec<u8>,
    stderr: String,
    status: Option<i32>,
    /// The case's output files, `None` for one that doesn't exist.
    files: Vec<(&'static str, Option<Vec<u8>>)>,
    /// Every path in the directory after the command ran.
    tree: Vec<String>,
}

/// Runs `bin` with `args` and `stdin` in a fresh copy of the input files.
fn run(
    bin: &Path,
    args: &[&str],
    stdin: Option<&str>,
    outputs: &'static [&'static str],
) -> Outcome {
    let dir = tempfile::tempdir().expect("temp dir");
    for (name, data) in FILES {
        fs::write(dir.path().join(name), data).expect("write input file");
    }
    // Enough values for several frames, read in several batches.
    let many: String = (1..=25_050).map(|i| format!("{{a:{i}}}\n")).collect();
    fs::write(dir.path().join("many.sup"), many).expect("write input file");
    // Integers whose deltas share trailing zero bits, which Go's int64
    // codec stores once per group.
    let step100: String = (0..300)
        .map(|i| format!("{{x:{}}}\n", 2 + 100 * i))
        .collect();
    fs::write(dir.path().join("step100.sup"), step100).expect("write input file");
    let step128: String = (0..1000u64)
        .map(|i| format!("{{x:{}}}\n", ((i * 7919 % 1000) * 128) << (i % 3)))
        .collect();
    fs::write(dir.path().join("step128.sup"), step128).expect("write input file");
    // About 540 frames of zone maps.
    let records: String = (1..=54_000)
        .map(|i| format!("{{a:{i},s:\"s{i}\"}}\n"))
        .collect();
    fs::write(dir.path().join("records.sup"), records).expect("write input file");
    // lnk/.. is sub, where the kernel resolves it, not ".".
    fs::create_dir_all(dir.path().join("sub/real")).expect("make sub/real");
    fs::write(dir.path().join("sub/a.sup"), "{sub:1}\n").expect("write sub/a.sup");
    fs::write(dir.path().join("sub/q.spq"), "values 'sub'").expect("write sub/q.spq");
    // (Windows allows symlinks only with Developer Mode or as
    // administrator, so the cases with lnk differ there.)
    #[cfg(unix)]
    std::os::unix::fs::symlink("sub/real", dir.path().join("lnk")).expect("make lnk");
    let mut child = Command::new(bin)
        .args(args)
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("run {}: {e}", bin.display()));
    let mut input = child.stdin.take().expect("stdin");
    let data = stdin.unwrap_or("").to_string();
    // Write standard input on its own thread so a command that doesn't
    // read it (or reads it after writing a lot) can't deadlock the test.
    let writer = std::thread::spawn(move || {
        let _ = input.write_all(data.as_bytes());
    });
    let out = child.wait_with_output().expect("wait");
    let _ = writer.join();
    let files = outputs
        .iter()
        .map(|f| (*f, fs::read(dir.path().join(f)).ok()))
        .collect();
    // Error messages hold absolute paths, which differ by directory.
    let canon = dir.path().canonicalize().expect("canonical temp dir");
    let norm = |b: &[u8]| {
        String::from_utf8_lossy(b)
            .replace(&canon.display().to_string(), "$DIR")
            .replace(&dir.path().display().to_string(), "$DIR")
    };
    Outcome {
        stdout: norm(&out.stdout),
        stdout_bytes: out.stdout.clone(),
        stderr: norm(&out.stderr),
        status: out.status.code(),
        files,
        tree: tree(dir.path()),
    }
}

/// The paths under `dir`, relative to it and sorted, with a slash after
/// each directory (symbolic links aren't followed).
fn tree(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for e in fs::read_dir(dir).expect("read dir") {
            let path = e.expect("dir entry").path();
            let rel = path
                .strip_prefix(root)
                .expect("under root")
                .display()
                .to_string();
            if fs::symlink_metadata(&path).expect("stat").is_dir() {
                out.push(format!("{rel}/"));
                walk(root, &path, out);
            } else {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// The values in the BSUP `bsup`, as Go's `super -s` writes them.
fn decode_bsup(go: &Path, bsup: &[u8]) -> String {
    let mut child = Command::new(go)
        .args(["-s", "-i", "bsup", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run Go super");
    let mut input = child.stdin.take().expect("stdin");
    let data = bsup.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = input.write_all(&data);
    });
    let out = child.wait_with_output().expect("wait");
    let _ = writer.join();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Output files for a failure message.
fn show_files(files: &[(&'static str, Option<Vec<u8>>)]) -> Vec<(&'static str, Option<String>)> {
    files
        .iter()
        .map(|(f, b)| {
            (
                *f,
                b.as_ref().map(|b| String::from_utf8_lossy(b).into_owned()),
            )
        })
        .collect()
}

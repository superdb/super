//! The I/O of the script ztests (those that run `super` from a shell
//! script) under `sio/`, `bsup/ztests`, `sup/ztests` and `cmd/super`,
//! against Go, for the day there is a Rust `super` command.
//!
//! Each script is simulated a line at a time.  A line is a pipeline of
//! `super`, `cat` and `echo` commands, optionally negated with `!`, with
//! `< file`, `> file` and `2>&1` redirections.  A `super` command whose
//! flags are all I/O flags (`-i`, `-f`, `-s`, `-S`, `-j`, `-J`, `-pretty`,
//! `-csv.delim`, `-json.*`, ...; see xtask's `ztest::flags`) and whose
//! arguments are files or `-` reads and writes with superdb-sio's anyio
//! here and is run by the Go `super` on the same files and standard
//! input; the two must give the same output and error.
//!
//! The simulation also predicts the script tests that pass once there is
//! a Rust `super` built on these readers and writers: a test is
//! predicted to pass if every line of its script is simulated and the
//! Rust simulation gives the test's expected outputs.  (The Go
//! simulation must give them too, or the simulator is wrong for that
//! test.)  A line the simulator can't run (a query with `-c`, a flag
//! like `-o`, a shell loop) stops the simulation of its script, which is
//! then reported as needing more than the I/O library.
//!
//! It runs `$SUPER` on the workspace's `ztests/`, as
//! `formats.rs` does, and is skipped without `SUPER`.  Run with
//! `--nocapture` to see the prediction for each test.

// xtask (the ztest reader) is Unix-only; see Cargo.toml.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use superdb::{Context, Value};
use superdb_sio::anyio::{self, Input};
use xtask::ztest::{Expected, Style, ZTest, flags};

macro_rules! report {
    ($($arg:tt)*) => {
        { let _ = writeln!(std::io::stderr(), $($arg)*); }
    };
}

/// The directories of the script tests (as xtask's filter
/// `sio/ sup/ztests cmd/super` selects them).
fn in_scope(rel: &str) -> bool {
    rel.contains("sio/") || rel.contains("sup/ztests") || rel.contains("cmd/super")
}

/// How many `super` commands were compared with Go.
static COMPARED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The files a script sees, by name.
type Files = BTreeMap<String, Vec<u8>>;

/// What a command or line wrote, and whether it succeeded.
#[derive(Clone, Default, Debug, PartialEq)]
struct Out {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    ok: bool,
}

impl Out {
    fn failed(msg: &str) -> Out {
        Out {
            stdout: Vec::new(),
            stderr: format!("{msg}\n").into_bytes(),
            ok: false,
        }
    }
}

/// One command of a pipeline.
#[derive(Debug, Clone)]
enum Stage {
    Super(Vec<String>),
    Cat(Vec<String>),
    Echo(Vec<String>),
    /// `gzip -c file`.
    Gzip(String),
}

/// A script line: a pipeline with its redirections.
#[derive(Debug, Clone)]
struct Line {
    negate: bool,
    stages: Vec<Stage>,
    stdin_from: Option<String>,
    stdout_to: Option<String>,
    stderr_to_stdout: bool,
}

/// Splits a script into lines, joining lines that end in a backslash and
/// dropping blank lines and comments.
fn script_lines(script: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for l in script.lines() {
        if let Some(l) = l.strip_suffix('\\') {
            cur.push_str(l);
            cur.push(' ');
            continue;
        }
        cur.push_str(l);
        let t = cur.trim();
        if !t.is_empty() && !t.starts_with('#') {
            out.push(t.to_string());
        }
        cur.clear();
    }
    out
}

/// Expands `for NAME in WORDS; do` ... `done` loops (one level, over
/// literal words) by substituting each word for `$NAME` in the body.
/// Other lines pass through.
fn expand_loops(lines: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = lines.into_iter();
    while let Some(l) = it.next() {
        let header = l
            .strip_prefix("for ")
            .and_then(|r| r.strip_suffix("; do"))
            .and_then(|r| r.split_once(" in "));
        let Some((name, words)) = header else {
            out.push(l);
            continue;
        };
        let mut body = Vec::new();
        for b in it.by_ref() {
            if b == "done" {
                break;
            }
            body.push(b);
        }
        if words.contains(['$', '`', '(']) {
            // Not literal words: leave the loop for tokenize to reject.
            out.push(l);
            continue;
        }
        for w in words.split_whitespace() {
            for b in &body {
                out.push(
                    b.replace(&format!("${{{name}}}"), w)
                        .replace(&format!("${name}"), w),
                );
            }
        }
    }
    out
}

#[derive(Debug, PartialEq)]
enum Token {
    Word(String),
    Pipe,
    Lt,
    Gt,
    ErrToOut,
}

/// Splits a line into words and operators as a shell would, for the
/// subset the simulator runs.  An error names what it can't run.
fn tokenize(line: &str) -> Result<Vec<Token>, String> {
    let mut toks = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                let w = word.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => w.push(c),
                        None => return Err("unterminated quote".into()),
                    }
                }
            }
            '"' => {
                let w = word.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\' | '$' | '`')) => w.push(c),
                            Some(c) => {
                                w.push('\\');
                                w.push(c);
                            }
                            None => return Err("unterminated quote".into()),
                        },
                        Some('$' | '`') => return Err("shell expansion".into()),
                        Some(c) => w.push(c),
                        None => return Err("unterminated quote".into()),
                    }
                }
            }
            '\\' => match chars.next() {
                Some(c) => word.get_or_insert_with(String::new).push(c),
                None => return Err("trailing backslash".into()),
            },
            ' ' | '\t' => {
                if let Some(w) = word.take() {
                    toks.push(Token::Word(w));
                }
            }
            '|' | '<' | '>' => {
                if word.as_deref() == Some("2") && c == '>' && chars.peek() == Some(&'&') {
                    chars.next();
                    if chars.next() != Some('1') {
                        return Err("redirection".into());
                    }
                    word = None;
                    toks.push(Token::ErrToOut);
                    continue;
                }
                if let Some(w) = word.take() {
                    toks.push(Token::Word(w));
                }
                if chars.peek() == Some(&c) {
                    return Err(format!("operator {c}{c}"));
                }
                toks.push(match c {
                    '|' => Token::Pipe,
                    '<' => Token::Lt,
                    _ => Token::Gt,
                });
            }
            ';' | '&' | '(' | ')' | '$' | '`' => {
                return Err(format!("shell construct {c:?}"));
            }
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    if let Some(w) = word {
        toks.push(Token::Word(w));
    }
    Ok(toks)
}

fn parse_line(line: &str) -> Result<Line, String> {
    let mut toks = tokenize(line)?.into_iter().peekable();
    let mut l = Line {
        negate: false,
        stages: Vec::new(),
        stdin_from: None,
        stdout_to: None,
        stderr_to_stdout: false,
    };
    if toks.peek() == Some(&Token::Word("!".into())) {
        toks.next();
        l.negate = true;
    }
    let mut words: Vec<String> = Vec::new();
    let finish = |words: &mut Vec<String>, l: &mut Line| -> Result<(), String> {
        let Some((cmd, args)) = words.split_first() else {
            return Err("empty command".into());
        };
        let args = args.to_vec();
        l.stages.push(match cmd.as_str() {
            "super" => Stage::Super(args),
            "cat" => Stage::Cat(args),
            "echo" => Stage::Echo(args),
            "gzip" if args.len() == 2 && args[0] == "-c" => Stage::Gzip(args[1].clone()),
            cmd => return Err(format!("command {cmd}")),
        });
        words.clear();
        Ok(())
    };
    while let Some(t) = toks.next() {
        match t {
            Token::Word(w) => words.push(w),
            Token::Pipe => finish(&mut words, &mut l)?,
            Token::Lt | Token::Gt => {
                let Some(Token::Word(f)) = toks.next() else {
                    return Err("redirection without a file".into());
                };
                if t == Token::Lt {
                    l.stdin_from = Some(f);
                } else {
                    l.stdout_to = Some(f);
                }
            }
            Token::ErrToOut => l.stderr_to_stdout = true,
        }
    }
    finish(&mut words, &mut l)?;
    if matches!(l.stages[0], Stage::Super(_)) && l.stages[0].words().iter().any(|w| w == "for") {
        return Err("shell loop".into());
    }
    Ok(l)
}

impl Stage {
    fn words(&self) -> &[String] {
        match self {
            Stage::Super(w) | Stage::Cat(w) | Stage::Echo(w) => w,
            Stage::Gzip(f) => std::slice::from_ref(f),
        }
    }
}

/// Whether a flag error means the command needs more than the I/O
/// library (a query, or a flag the port doesn't support yet).
fn needs_more(err: &str) -> bool {
    err.starts_with("flag provided but not defined") || err.starts_with("not yet supported")
}

/// The `super` flags that take a query, need the runtime, or write
/// files; the simulator doesn't run a command with one.
const QUERY_FLAGS: &[&str] = &[
    "c",
    "I",
    "C",
    "e",
    "sortmem",
    "version",
    "h",
    "help",
    "o",
    "split",
    "splitsize",
];

/// Why a `super` command can't be simulated, if it can't.
fn super_unsupported(args: &[String]) -> Option<String> {
    for a in args {
        let name = a.trim_start_matches('-');
        let name = name.split('=').next().unwrap();
        if a.starts_with('-') && QUERY_FLAGS.contains(&name) {
            return Some(format!("super -{name}"));
        }
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match flags::parse_args(&args) {
        Err(e) if needs_more(&e) => Some(e),
        Ok((_, files)) if files.is_empty() => Some("super without inputs".into()),
        Ok((_, files)) if matches!(files[0], "compile" | "db" | "dev") => {
            Some(format!("super {}", files[0]))
        }
        Ok((_, files)) => files
            .iter()
            .find(|f| f.starts_with("/dev/") || f.contains("://"))
            .map(|f| format!("input {f}")),
        Err(_) => None,
    }
}

/// Runs `super args` as Go's command would with no query, reading and
/// writing with superdb-sio.
fn rust_super(args: &[String], stdin: &[u8], files: &Files) -> Out {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (f, paths) = match flags::parse_args(&args) {
        Ok(x) => x,
        Err(e) => return Out::failed(&e),
    };
    let sctx = Context::new();
    let mut vals = Vec::new();
    let mut stdin_used = false;
    for path in paths {
        let (name, bytes) = if path == "-" {
            // Standard input is read once.
            let b = if stdin_used {
                Vec::new()
            } else {
                stdin.to_vec()
            };
            stdin_used = true;
            ("stdio:stdin", b)
        } else {
            match files.get(path) {
                Some(b) => (path, b.clone()),
                None => return Out::failed(&format!("{path}: file does not exist")),
            }
        };
        let mut opts = f.reader.clone();
        if opts.format.is_empty() {
            // A file whose extension names no format has none, and the
            // reader fails with "file format required" (`super -s
            // x.zeek`).
            opts.format = anyio::read_format_from_path(name).into();
        }
        let read = || -> Result<Vec<Value>, superdb_sio::Error> {
            // Go reads standard input as a stream and a file as seekable.
            let input = if name == "stdio:stdin" {
                Input::from_reader(std::io::Cursor::new(bytes))
            } else {
                Input::from_bytes(bytes)
            };
            let input = anyio::gunzip(input)?;
            let mut r = anyio::new_reader(&sctx, input, &opts)?;
            let mut vals = Vec::new();
            while let Some(v) = r.read()? {
                vals.push(v);
            }
            Ok(vals)
        };
        match read() {
            Ok(v) => vals.extend(v),
            // Go stops the query, and outputs nothing, on an input's error.
            Err(e) => return Out::failed(&format!("{name}: {e}")),
        }
    }
    let mut out = Out {
        ok: true,
        ..Out::default()
    };
    let mut w = match anyio::new_writer(&sctx, &mut out.stdout, &f.writer) {
        Ok(w) => w,
        Err(e) => return Out::failed(&e.to_string()),
    };
    let mut err = None;
    // Go's runtime drops a top-level none.
    for v in vals.iter().filter(|v| !is_none(v)) {
        if let Err(e) = w.write(v) {
            err = Some(e.to_string());
            break;
        }
    }
    if let Err(e) = w.close() {
        err.get_or_insert(e.to_string());
    }
    drop(w);
    if let Some(e) = err {
        out.stderr = format!("{e}\n").into_bytes();
        out.ok = false;
    }
    out
}

/// Whether `v` is a none, possibly in a union.
fn is_none(v: &Value) -> bool {
    match v {
        Value::None => true,
        Value::Union(_, v) => is_none(v),
        _ => false,
    }
}

/// Runs Go's `super args` in `dir` holding `files`.
fn go_super(sup: &Path, dir: &Path, args: &[String], stdin: &[u8], files: &Files) -> Out {
    for (name, b) in files {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b).unwrap();
    }
    let mut child = Command::new(sup)
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("running $SUPER");
    let mut w = child.stdin.take().unwrap();
    let input = stdin.to_vec();
    let feeder = std::thread::spawn(move || {
        let _ = w.write_all(&input);
    });
    let out = child.wait_with_output().unwrap();
    feeder.join().unwrap();
    Out {
        stdout: out.stdout,
        stderr: out.stderr,
        ok: out.status.success(),
    }
}

/// Whether two `super` outputs are the same: byte for byte, or as values
/// for BSUP (whose frames may differ).
fn same_output(go: &Out, rust: &Out, args: &[String]) -> bool {
    if go.ok != rust.ok || go.stderr != rust.stderr {
        return false;
    }
    if go.stdout == rust.stdout {
        return true;
    }
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let bsup = flags::parse_args(&a).is_ok_and(|(f, _)| f.writer.format == "bsup");
    bsup && decode_bsup(&go.stdout).is_ok_and(|g| decode_bsup(&rust.stdout) == Ok(g))
}

fn decode_bsup(b: &[u8]) -> Result<Vec<String>, String> {
    let sctx = Context::new();
    let mut r = superdb::bsup::Reader::with_context(b, sctx.clone());
    let mut vals = Vec::new();
    while let Some(v) = r.next_value().map_err(|e| e.to_string())? {
        vals.push(format!("{v:?}"));
    }
    Ok(vals)
}

/// The state of one simulation (Go's or Rust's) of a script.
#[derive(Default)]
struct Sim {
    files: Files,
    stdin: Vec<u8>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    /// Set when a line failed without `!`, which ends the script.
    failed: bool,
}

impl Sim {
    /// Runs a non-`super` stage.
    fn run_shell_stage(&mut self, stage: &Stage, stdin: Option<Vec<u8>>) -> Out {
        let mut out = Out {
            ok: true,
            ..Out::default()
        };
        match stage {
            Stage::Echo(words) => out.stdout = format!("{}\n", words.join(" ")).into_bytes(),
            Stage::Cat(names) if names.is_empty() => out.stdout = self.take_stdin(stdin),
            Stage::Cat(names) => {
                for n in names {
                    match self.files.get(n) {
                        Some(b) => out.stdout.extend(b),
                        None => {
                            out.stderr = format!("cat: {n}: No such file or directory\n").into();
                            out.ok = false;
                        }
                    }
                }
            }
            Stage::Gzip(name) => match self.files.get(name) {
                Some(b) => {
                    let mut e = flate2::write::GzEncoder::new(Vec::new(), Default::default());
                    e.write_all(b).unwrap();
                    out.stdout = e.finish().unwrap();
                }
                None => {
                    out.stderr = format!("gzip: {name}: No such file or directory\n").into();
                    out.ok = false;
                }
            },
            Stage::Super(_) => unreachable!(),
        }
        out
    }

    /// A stage's standard input: the pipe's, or else the script's (which
    /// only the first reader gets).
    fn take_stdin(&mut self, pipe: Option<Vec<u8>>) -> Vec<u8> {
        pipe.unwrap_or_else(|| std::mem::take(&mut self.stdin))
    }

    /// Ends a line: its output goes to a file or the script's output.
    fn finish_line(&mut self, line: &Line, mut stdout: Vec<u8>, stderr: Vec<u8>, ok: bool) {
        let mut stderr = stderr;
        if line.stderr_to_stdout {
            stdout.extend(std::mem::take(&mut stderr));
        }
        match &line.stdout_to {
            Some(f) => {
                self.files.insert(f.clone(), stdout);
            }
            None => self.stdout.extend(stdout),
        }
        self.stderr.extend(stderr);
        if !ok && !line.negate {
            self.failed = true;
        }
    }

    /// Whether the script's outputs are what the test expects.
    fn matches(&self, z: &ZTest, dir: &Path) -> Result<(), String> {
        if self.failed {
            return Err(format!(
                "script failed: {}",
                String::from_utf8_lossy(&self.stderr)
            ));
        }
        for f in z.outputs.iter().flatten() {
            let actual = match f.name.as_str() {
                "stdout" => &self.stdout,
                "stderr" => &self.stderr,
                name => match self.files.get(name) {
                    Some(b) => b,
                    None => return Err(format!("{name}: not written")),
                },
            };
            match f.load(dir)? {
                Expected::Data(want) if &want == actual => {}
                Expected::Re(re) if re.is_match(&String::from_utf8_lossy(actual)) => {}
                _ => {
                    return Err(format!(
                        "{}: got {:?}",
                        f.name,
                        String::from_utf8_lossy(actual)
                    ));
                }
            }
        }
        Ok(())
    }
}

/// The result of simulating one script test.
enum Verdict {
    /// Every line ran and Rust gives the expected outputs.
    Pass,
    /// Every line ran, Go gives the expected outputs, and Rust doesn't.
    Fail(String),
    /// The simulator stopped at a line it can't run.
    NeedsMore(String),
    /// Every line ran but Go's simulation doesn't give the expected
    /// outputs, so the simulator is wrong for this test.
    BadSim(String),
}

/// A `super` stage where Go and Rust differ.
struct Mismatch {
    test: String,
    args: Vec<String>,
    go: Out,
    rust: Out,
}

/// Simulates `z`'s script with Go and with Rust, comparing each `super`
/// command's output.
fn simulate(sup: &Path, id: &str, z: &ZTest, dir: &Path) -> (Verdict, Vec<Mismatch>) {
    let mut go = Sim::default();
    for f in z.inputs.iter().flatten() {
        let Ok(Expected::Data(b)) = f.load(dir) else {
            return (Verdict::NeedsMore(format!("input {}", f.name)), Vec::new());
        };
        if f.name == "stdin" {
            go.stdin = b;
        } else {
            go.files.insert(f.name.clone(), b);
        }
    }
    let mut rust = Sim {
        files: go.files.clone(),
        stdin: go.stdin.clone(),
        ..Sim::default()
    };
    let tmp = tempfile::tempdir().unwrap();
    let mut mismatches = Vec::new();
    // The first line the simulator skipped.  It goes on with the lines
    // after it, so their I/O is still compared with Go.
    let mut skipped: Option<String> = None;
    for text in expand_loops(script_lines(&z.script)) {
        if go.failed {
            break;
        }
        let line = parse_line(&text).and_then(|line| {
            match line.stages.iter().find_map(|s| match s {
                Stage::Super(args) => super_unsupported(args),
                _ => None,
            }) {
                Some(why) => Err(why),
                None => Ok(line),
            }
        });
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                skipped.get_or_insert(format!("{e}: {text}"));
                continue;
            }
        };
        for (sim, is_go) in [(&mut go, true), (&mut rust, false)] {
            let mut pipe: Option<Vec<u8>> = match &line.stdin_from {
                Some(f) => Some(sim.files.get(f).cloned().unwrap_or_default()),
                None => None,
            };
            let (mut stderr, mut ok) = (Vec::new(), true);
            for stage in &line.stages {
                let out = match stage {
                    Stage::Super(args) => {
                        let reads_stdin = args.iter().any(|a| a == "-");
                        let stdin = if reads_stdin || pipe.is_some() {
                            sim.take_stdin(pipe.take())
                        } else {
                            Vec::new()
                        };
                        if is_go {
                            go_super(sup, tmp.path(), args, &stdin, &sim.files)
                        } else {
                            let r = rust_super(args, &stdin, &sim.files);
                            // Compare with Go's run of the same command on
                            // the same input.
                            let g = go_super(sup, tmp.path(), args, &stdin, &sim.files);
                            COMPARED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if !same_output(&g, &r, args) {
                                mismatches.push(Mismatch {
                                    test: id.to_string(),
                                    args: args.clone(),
                                    go: g,
                                    rust: r.clone(),
                                });
                            }
                            r
                        }
                    }
                    s => sim.run_shell_stage(s, pipe.take()),
                };
                stderr.extend(out.stderr);
                ok &= out.ok;
                pipe = Some(out.stdout);
            }
            sim.finish_line(&line, pipe.unwrap_or_default(), stderr, ok);
        }
    }
    if let Some(why) = skipped {
        return (Verdict::NeedsMore(why), mismatches);
    }
    let verdict = match (go.matches(z, dir), rust.matches(z, dir)) {
        (Err(e), _) => Verdict::BadSim(e),
        (Ok(()), Ok(())) => Verdict::Pass,
        (Ok(()), Err(e)) => Verdict::Fail(e),
    };
    (verdict, mismatches)
}

/// Whether a mismatch is a known divergence (port/DIVERGENCES.md).
fn known(m: &Mismatch) -> Option<&'static str> {
    let goerr = String::from_utf8_lossy(&m.go.stderr);
    if goerr.contains("panic:") {
        return Some("Go panics");
    }
    let rusterr = String::from_utf8_lossy(&m.rust.stderr);
    if goerr.contains("syntax error at \"scope\"")
        || rusterr.contains("declare a scope")
        || rusterr.contains("no such scope prefix")
    {
        return Some("Named types in scopes (new in Rust)");
    }
    if goerr.contains("type &{") {
        return Some("Go's zeek type error shows a Go struct");
    }
    let arg_after = |flag: &str| {
        m.args
            .iter()
            .position(|a| a == flag)
            .and_then(|i| m.args.get(i + 1))
            .map(String::as_str)
    };
    if matches!(arg_after("-f"), Some("arrows" | "parquet")) && m.go.stderr == m.rust.stderr {
        return Some("Arrow IPC and Parquet bytes differ from arrow-go's");
    }
    let mask = |b: &[u8]| -> String {
        String::from_utf8_lossy(b)
            .lines()
            .map(|l| match l.find("milliseconds: ") {
                Some(i) => &l[..i],
                None => l,
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    if arg_after("-i") == Some("arrows") && mask(&m.go.stdout) == mask(&m.rust.stdout) {
        return Some("Go writes day-time interval milliseconds as varints");
    }
    None
}

#[test]
fn script_io_matches_go() {
    let Some(sup) = std::env::var_os("SUPER").map(PathBuf::from) else {
        report!("SKIPPED scripts::script_io_matches_go: SUPER is not set");
        return;
    };
    let src = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../ztests"));
    let mut verdicts: BTreeMap<String, Verdict> = BTreeMap::new();
    let mut mismatches = Vec::new();
    for rel in xtask::runner::find_ztest_files(&src).unwrap() {
        if !in_scope(&rel) {
            continue;
        }
        let path = src.join(&rel);
        let Ok(tests) = xtask::ztest::from_yaml_file(&path) else {
            continue;
        };
        let several = tests.len() > 1;
        for (i, z) in tests.iter().enumerate() {
            if z.style() != Style::Script || !z.skip.is_empty() || !z.tag.is_empty() {
                continue;
            }
            let id = if several {
                format!("{rel}/{}", i + 1)
            } else {
                rel.clone()
            };
            let (v, m) = simulate(&sup, &id, z, path.parent().unwrap());
            verdicts.insert(id, v);
            mismatches.extend(m);
        }
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for (id, v) in &verdicts {
        let (kind, why) = match v {
            Verdict::Pass => ("predicted to pass", ""),
            Verdict::Fail(why) => ("predicted to fail", why.as_str()),
            Verdict::NeedsMore(why) => ("needs more than the I/O library", why.as_str()),
            Verdict::BadSim(why) => ("not simulated faithfully", why.as_str()),
        };
        *counts.entry(kind).or_default() += 1;
        println!("{kind}: {id} {why}");
    }
    report!(
        "scripts::script_io_matches_go: {} super commands compared with Go; tests: {counts:?}",
        COMPARED.load(std::sync::atomic::Ordering::Relaxed)
    );
    let mut unexplained = 0;
    for m in &mismatches {
        if let Some(k) = known(m) {
            report!("  known divergence in {}: {k}", m.test);
            continue;
        }
        unexplained += 1;
        let show = |o: &Out| {
            format!(
                "ok={} stdout={:?} stderr={:?}",
                o.ok,
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            )
        };
        report!(
            "MISMATCH {}: super {}\ngo: {}\nrust: {}",
            m.test,
            m.args.join(" "),
            show(&m.go),
            show(&m.rust)
        );
    }
    assert_eq!(
        unexplained, 0,
        "script_io_matches_go: unexplained mismatches"
    );
    // A test predicted to fail is a Rust bug unless the mismatches above
    // explain it.
    let failing: Vec<&String> = verdicts
        .iter()
        .filter(|(id, v)| {
            matches!(v, Verdict::Fail(_)) && !mismatches.iter().any(|m| &m.test == *id)
        })
        .map(|(id, _)| id)
        .collect();
    assert!(failing.is_empty(), "predicted to fail: {failing:?}");
}

#[test]
fn parses_lines() {
    let l = parse_line("! cat a.sup | super -s -i sup - 2>&1 > out").unwrap();
    assert!(l.negate);
    assert_eq!(l.stages.len(), 2);
    assert!(l.stderr_to_stdout);
    assert_eq!(l.stdout_to.as_deref(), Some("out"));
    let l = parse_line(r#"super -s -c "values 'a'" < in.sup"#).unwrap();
    assert_eq!(l.stages[0].words(), ["-s", "-c", "values 'a'"]);
    assert_eq!(l.stdin_from.as_deref(), Some("in.sup"));
    assert!(parse_line("for f in a b; do").is_err());
    assert_eq!(
        expand_loops(vec![
            "for f in a b; do".into(),
            "super -s $f".into(),
            "done".into(),
            "echo x".into()
        ]),
        ["super -s a", "super -s b", "echo x"]
    );
    assert!(parse_line("super -o $f -").is_err());
    assert!(parse_line("gzip a > b").is_err());
}

/// A file whose extension names no format isn't detected: Go's `super
/// -s x.zeek` fails.
#[test]
fn file_format_required() {
    let mut files = Files::new();
    files.insert("x.zeek".into(), b"{a:1}\n".to_vec());
    files.insert("x.sup".into(), b"{a:1}\n".to_vec());
    let run = |path: &str| rust_super(&["-s".into(), path.into()], b"", &files);
    let out = run("x.zeek");
    assert!(!out.ok);
    assert_eq!(out.stderr, b"x.zeek: file format required\n");
    assert_eq!(run("x.sup").stdout, b"{a:1}\n");
}

//! `cargo test`, with the test programs run side by side rather than one
//! after another:
//!
//!     cargo run -p testrun -- [--jobs N] [--list] [CARGO ARGS] [-- TEST ARGS]
//!
//! CARGO ARGS choose the tests as they do for `cargo test` (--workspace, -p,
//! --test, --features) and TEST ARGS go to each program (--skip, a filter).
//! Every program runs even if one fails, a program's output is printed only
//! if it fails, and doc tests run last.  --list prints the tests' names
//! instead of running them.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Programs that start first, the longest first, so that a long one doesn't
/// start last and hold up the end of the run.
const FIRST: &[&str] = &[
    "super::db_cross",
    "superdb-compiler::optimizer_limits",
    "superdb-runtime::join",
];

/// Programs that run one at a time after the rest, because other programs'
/// load can fail them, and why.
const ALONE: &[(&str, &str)] = &[
    (
        "superdb-db::go_write",
        "Go's super gives up on a journal after losing 10 races for it",
    ),
    (
        "superdb-client::go_service",
        "Go's service can send events out of order on a loaded machine",
    ),
    (
        "superdb-runtime::udf",
        "it takes gigabytes, and keeps every CPU busy itself",
    ),
];

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("testrun: {e}");
            ExitCode::from(2)
        }
    }
}

struct Args {
    jobs: Option<usize>,
    list: bool,
    cargo: Vec<String>,
    test: Vec<String>,
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut args = args;
    let (mut jobs, mut list, mut cargo) = (None, false, Vec::new());
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" => break,
            "--list" => list = true,
            "--jobs" => {
                let n = args.next().ok_or("--jobs needs a number")?;
                let n = n.parse().ok().filter(|&n| n > 0);
                jobs = Some(n.ok_or("--jobs needs a number")?);
            }
            _ => cargo.push(arg),
        }
    }
    Ok(Args {
        jobs,
        list,
        cargo,
        test: args.collect(),
    })
}

struct Program {
    /// `<package>::<target>`, with a suffix for a package's binaries, whose
    /// names can be its library's.
    name: String,
    exe: PathBuf,
    /// The package's directory, where `cargo test` runs its tests.
    dir: PathBuf,
}

struct Outcome {
    name: String,
    passed: bool,
    time: Duration,
    output: String,
    counts: Counts,
}

#[derive(Default, Clone, Copy, PartialEq, Debug)]
struct Counts {
    passed: usize,
    failed: usize,
    ignored: usize,
    filtered: usize,
}

fn cargo() -> Command {
    Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

fn run() -> Result<bool, String> {
    let args = parse_args(std::env::args().skip(1))?;
    let programs = build(&args.cargo)?;
    if args.list {
        return list(&programs, &args);
    }
    let cpus = std::thread::available_parallelism().map_or(4, |n| n.get());
    let jobs = args
        .jobs
        .unwrap_or(cpus.div_ceil(2))
        .min(programs.len())
        .max(1);
    // A program runs its own tests in parallel, by default one per CPU.
    let threads = (2 * cpus / jobs).max(2);
    let go = std::env::var_os("SUPER").is_some_and(|s| !s.is_empty());
    let no_go = "SUPER isn't set, so the comparisons with Go's super are SKIPPED: \
                 their tests pass without checking anything";
    if !go {
        println!("testrun: {no_go}");
    }
    println!(
        "testrun: {} test programs, {jobs} at a time, {threads} threads each",
        programs.len()
    );
    let start = Instant::now();
    let (alone, mut together): (Vec<_>, Vec<_>) = programs
        .iter()
        .partition(|p| ALONE.iter().any(|(name, _)| *name == p.name));
    together.sort_by_key(|p| {
        FIRST
            .iter()
            .position(|f| *f == p.name)
            .unwrap_or(FIRST.len())
    });
    let mut outcomes = run_programs(&together, jobs, threads, &args.test);
    outcomes.extend(run_programs(&alone, 1, cpus, &args.test));
    let docs = doc_tests(&args)?;
    let failed: Vec<&Outcome> = outcomes.iter().filter(|o| !o.passed).collect();
    let mut total = Counts::default();
    for o in &outcomes {
        total.passed += o.counts.passed;
        total.failed += o.counts.failed;
        total.ignored += o.counts.ignored;
        total.filtered += o.counts.filtered;
    }
    println!(
        "\ntestrun: {} passed, {} failed, {} ignored, {} filtered out in {:.0}s; \
         {} of {} programs failed; doc tests {}",
        total.passed,
        total.failed,
        total.ignored,
        total.filtered,
        start.elapsed().as_secs_f64(),
        failed.len(),
        outcomes.len(),
        if docs { "passed" } else { "FAILED" },
    );
    if !go {
        println!("testrun: {no_go}");
    }
    for o in &failed {
        println!("FAILED {}", o.name);
        for test in failed_tests(&o.output) {
            println!("    {test}");
        }
    }
    Ok(failed.is_empty() && docs)
}

/// Builds the test programs that `cargo test ARGS` would run.
fn build(args: &[String]) -> Result<Vec<Program>, String> {
    let mut child = cargo()
        .args([
            "test",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ])
        .args(args)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("running cargo: {e}"))?;
    let mut messages = String::new();
    child
        .stdout
        .take()
        .expect("a pipe")
        .read_to_string(&mut messages)
        .map_err(|e| format!("reading cargo's messages: {e}"))?;
    let status = child.wait().map_err(|e| format!("running cargo: {e}"))?;
    if !status.success() {
        return Err("the tests don't build".into());
    }
    let programs = programs(&messages)?;
    if programs.is_empty() {
        return Err("no test programs match".into());
    }
    Ok(programs)
}

/// The test programs in `cargo test --no-run`'s JSON messages.
fn programs(messages: &str) -> Result<Vec<Program>, String> {
    let mut programs = Vec::new();
    for line in messages.lines().filter(|l| l.starts_with('{')) {
        let m: serde_json::Value =
            serde_json::from_str(line).map_err(|e| format!("cargo's messages: {e}"))?;
        let (Some(exe), Some(true)) = (m["executable"].as_str(), m["profile"]["test"].as_bool())
        else {
            continue;
        };
        let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
        let mut dir = PathBuf::from(text(&m["manifest_path"]));
        dir.pop();
        let package = dir.file_name().unwrap_or_default().to_string_lossy();
        let bin = match m["target"]["kind"][0].as_str() {
            Some("bin") => " (bin)",
            _ => "",
        };
        programs.push(Program {
            name: format!("{package}::{}{bin}", text(&m["target"]["name"])),
            exe: exe.into(),
            dir,
        });
    }
    Ok(programs)
}

/// Runs `programs`, `jobs` at a time, printing a line as each ends, and its
/// output if it failed.
fn run_programs(
    programs: &[&Program],
    jobs: usize,
    threads: usize,
    args: &[String],
) -> Vec<Outcome> {
    let queue = Mutex::new(programs.iter());
    let outcomes = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..jobs {
            s.spawn(|| {
                loop {
                    let Some(p) = queue.lock().unwrap().next() else {
                        return;
                    };
                    let o = run_program(p, threads, args);
                    let mut outcomes = outcomes.lock().unwrap();
                    print_outcome(&o);
                    outcomes.push(o);
                }
            });
        }
    });
    outcomes.into_inner().unwrap()
}

fn run_program(p: &Program, threads: usize, args: &[String]) -> Outcome {
    let start = Instant::now();
    let result = Command::new(&p.exe)
        .args(args)
        .current_dir(&p.dir)
        .env("CARGO_MANIFEST_DIR", &p.dir)
        .env("RUST_TEST_THREADS", threads.to_string())
        .stdin(Stdio::null())
        .output();
    let (passed, output) = match result {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            if !out.status.success() {
                text.push_str(&format!("\n{} ended with {}\n", p.name, out.status));
            }
            (out.status.success(), text)
        }
        Err(e) => (false, format!("running {}: {e}\n", p.exe.display())),
    };
    Outcome {
        name: p.name.clone(),
        passed,
        time: start.elapsed(),
        counts: counts(&output),
        output,
    }
}

fn print_outcome(o: &Outcome) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(
        out,
        "{} {:6.1}s {} ({} tests)",
        if o.passed { "ok    " } else { "FAILED" },
        o.time.as_secs_f64(),
        o.name,
        o.counts.passed + o.counts.failed,
    );
    if !o.passed {
        let _ = writeln!(out, "{}", o.output);
    }
    let _ = out.flush();
}

/// The counts in a test program's `test result:` line.
fn counts(output: &str) -> Counts {
    let Some(line) = output.lines().rfind(|l| l.starts_with("test result: ")) else {
        return Counts::default();
    };
    let count = |what: &str| {
        line.split([';', '.'])
            .find_map(|part| part.trim().strip_suffix(what)?.trim().parse().ok())
            .unwrap_or(0)
    };
    Counts {
        passed: count(" passed"),
        failed: count(" failed"),
        ignored: count(" ignored"),
        filtered: count(" filtered out"),
    }
}

/// The names of the failed tests in a test program's output.
fn failed_tests(output: &str) -> Vec<&str> {
    output
        .lines()
        .filter_map(|l| l.strip_prefix("test ")?.strip_suffix(" ... FAILED"))
        .collect()
}

/// Runs the doc tests that `cargo test` would, which rustdoc builds and runs
/// itself.
fn doc_tests(args: &Args) -> Result<bool, String> {
    // `cargo test --test x` runs no doc tests, and --doc doesn't go with it.
    let chosen = [
        "--test",
        "--tests",
        "--lib",
        "--bin",
        "--bins",
        "--all-targets",
    ];
    if args
        .cargo
        .iter()
        .any(|a| chosen.contains(&a.split('=').next().unwrap_or_default()))
    {
        return Ok(true);
    }
    let out = cargo()
        .args(["test", "--doc", "--no-fail-fast"])
        .args(&args.cargo)
        .arg("--")
        .args(&args.test)
        .output()
        .map_err(|e| format!("running cargo: {e}"))?;
    if !out.status.success() {
        println!("FAILED doc tests");
        println!("{}", String::from_utf8_lossy(&out.stdout));
        println!("{}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(out.status.success())
}

fn list(programs: &[Program], args: &Args) -> Result<bool, String> {
    let mut names = Vec::new();
    for p in programs {
        let out = Command::new(&p.exe)
            .args(["--list", "--format", "terse"])
            .args(&args.test)
            .current_dir(&p.dir)
            .output()
            .map_err(|e| format!("running {}: {e}", p.exe.display()))?;
        if !out.status.success() {
            return Err(format!("{} --list ended with {}", p.name, out.status));
        }
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some(test) = line.strip_suffix(": test") {
                names.push(format!("{} {test}", p.name));
            }
        }
    }
    names.sort();
    for name in names {
        println!("{name}");
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_split_between_cargo_and_the_tests() {
        let args = ["--jobs", "3", "--workspace", "--", "--skip", "x", "--list"];
        let a = parse_args(args.iter().map(|s| s.to_string())).unwrap();
        assert_eq!(a.jobs, Some(3));
        assert!(!a.list);
        assert_eq!(a.cargo, ["--workspace"]);
        assert_eq!(a.test, ["--skip", "x", "--list"]);
        assert!(parse_args(["--jobs", "0"].iter().map(|s| s.to_string())).is_err());
    }

    #[test]
    fn counts_and_failures_come_from_the_output() {
        let output = "test a::b ... ok\ntest a::c ... FAILED\n\n\
            test result: FAILED. 11 passed; 2 failed; 3 ignored; 0 measured; 4 filtered out; finished in 0.02s\n";
        let want = Counts {
            passed: 11,
            failed: 2,
            ignored: 3,
            filtered: 4,
        };
        assert_eq!(counts(output), want);
        assert_eq!(failed_tests(output), ["a::c"]);
        assert_eq!(counts("killed"), Counts::default());
    }
}

//! `cargo test`, with the test programs run side by side rather than one
//! after another:
//!
//!     cargo run -p testrun -- [CARGO ARGS] [-- TEST ARGS]
//!
//! CARGO ARGS choose the tests as they do for `cargo test` (--workspace, -p,
//! --test, --features) and TEST ARGS go to each program (--skip, a filter).
//! Every program runs even if one fails, a program's output is printed only
//! if it fails, and doc tests run last.  A program that runs longer than
//! [`LIMIT`] is killed and fails.

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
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

/// The longest that a program may run: over twice what the slowest takes at
/// full scale, and short enough that the CI jobs' timeout-minutes, which
/// would lose its output, don't come first.
const LIMIT: Duration = Duration::from_secs(30 * 60);

/// How often to name the programs that are still running.
const TICK: Duration = Duration::from_secs(60);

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

#[derive(Debug)]
struct Args {
    cargo: Vec<String>,
    test: Vec<String>,
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let cargo: Vec<String> = args.by_ref().take_while(|a| a != "--").collect();
    // cargo's options with a value that can be the next argument.
    const VALUED: &[&str] = &[
        "-p",
        "--package",
        "--exclude",
        "--test",
        "--bin",
        "--example",
        "--bench",
        "-F",
        "--features",
        "--profile",
        "--target",
        "--target-dir",
        "--manifest-path",
        "-j",
        "--jobs",
        "--color",
        "--config",
        "-Z",
    ];
    let mut value = false;
    for arg in &cargo {
        if !value && !arg.starts_with('-') {
            return Err(format!(
                "a filter goes after --, as in `-- {arg}` (cargo would ignore it here)"
            ));
        }
        value = !value && VALUED.contains(&arg.as_str());
    }
    Ok(Args {
        cargo,
        test: args.collect(),
    })
}

/// Whether to compare with Go's super, which `SUPER` names.
fn go_super(path: Option<OsString>) -> Result<bool, String> {
    match path.filter(|p| !p.is_empty()) {
        None => Ok(false),
        Some(p) if Path::new(&p).is_file() => Ok(true),
        Some(p) => Err(format!("SUPER={} isn't a file", p.display())),
    }
}

struct Program {
    /// `<package>::<target>`, with a suffix for a package's binaries, whose
    /// names can be its library's.
    name: String,
    exe: PathBuf,
    /// The package's directory, where `cargo test` runs its tests.
    dir: PathBuf,
    args: Vec<String>,
    /// Whether these are a library's own tests, so its package can have doc
    /// tests.
    lib: bool,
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
    let go = go_super(std::env::var_os("SUPER"))?;
    let programs = build(&args)?;
    let unknown = unknown_names(&programs, &args.cargo);
    if !unknown.is_empty() {
        return Err(format!(
            "FIRST or ALONE names programs that don't exist: {}",
            unknown.join(", ")
        ));
    }
    let cpus = std::thread::available_parallelism().map_or(4, |n| n.get());
    let jobs = cpus.div_ceil(2).min(programs.len());
    // A program runs its own tests in parallel, by default one per CPU.
    let threads = (2 * cpus / jobs).max(2);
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
    let run = |programs: &[&Program], jobs, threads| {
        run_programs(programs, jobs, threads, LIMIT, TICK, &|line| {
            println!("{line}")
        })
    };
    let mut outcomes = run(&together, jobs, threads);
    outcomes.extend(run(&alone, 1, cpus));
    let docs = doc_tests(&args, &programs).map(|p| run(&[&p], 1, cpus).remove(0).passed);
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
        match docs {
            Some(true) => "passed",
            Some(false) => "FAILED",
            None => "not chosen",
        },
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
    if docs == Some(false) {
        println!("FAILED doc tests");
    }
    Ok(failed.is_empty() && docs != Some(false))
}

/// The names in [`FIRST`] and [`ALONE`] that match none of `programs`, if
/// `cargo`, the arguments that chose them, chose every program of the
/// workspace but those of excluded packages.
fn unknown_names(programs: &[Program], cargo: &[String]) -> Vec<&'static str> {
    if !cargo.iter().any(|a| a == "--workspace" || a == "--all") || chooses_targets(cargo) {
        return Vec::new();
    }
    let excluded = |package: &str| {
        cargo
            .windows(2)
            .any(|w| w[0] == "--exclude" && w[1] == package)
            || cargo
                .iter()
                .any(|a| a.strip_prefix("--exclude=") == Some(package))
    };
    FIRST
        .iter()
        .chain(ALONE.iter().map(|(name, _)| name))
        .copied()
        .filter(|name| {
            let package = name.split("::").next().unwrap_or_default();
            !excluded(package) && !programs.iter().any(|p| p.name == *name)
        })
        .collect()
}

/// Builds the test programs that `cargo test ARGS` would run.
fn build(args: &Args) -> Result<Vec<Program>, String> {
    let mut child = cargo()
        .args([
            "test",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ])
        .args(&args.cargo)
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
    let programs = programs(&messages, &args.test)?;
    if programs.is_empty() {
        return Err("no test programs match".into());
    }
    Ok(programs)
}

/// The test programs in `cargo test --no-run`'s JSON messages.
fn programs(messages: &str, args: &[String]) -> Result<Vec<Program>, String> {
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
        let kind = m["target"]["kind"][0].as_str().unwrap_or_default();
        let bin = if kind == "bin" { " (bin)" } else { "" };
        programs.push(Program {
            name: format!("{package}::{}{bin}", text(&m["target"]["name"])),
            exe: exe.into(),
            dir,
            args: args.to_vec(),
            lib: !["bin", "test", "bench", "example"].contains(&kind),
        });
    }
    Ok(programs)
}

/// Runs `programs`, `jobs` at a time, printing a line as each ends, and its
/// output if it failed.  Every `tick`, `log` gets the names of those running.
fn run_programs(
    programs: &[&Program],
    jobs: usize,
    threads: usize,
    limit: Duration,
    tick: Duration,
    log: &(dyn Fn(&str) + Sync),
) -> Vec<Outcome> {
    let queue = Mutex::new(programs.iter());
    let outcomes = Mutex::new(Vec::new());
    let running = Mutex::new(Vec::<(&str, Instant)>::new());
    // Each worker holds a sender, so the channel closes when all are done.
    let (working, done) = mpsc::channel::<()>();
    std::thread::scope(|s| {
        for _ in 0..jobs {
            let working = working.clone();
            let (queue, outcomes, running) = (&queue, &outcomes, &running);
            s.spawn(move || {
                let _working = working;
                loop {
                    let Some(p) = queue.lock().unwrap().next() else {
                        return;
                    };
                    running.lock().unwrap().push((&p.name, Instant::now()));
                    let o = run_program(p, threads, limit);
                    running.lock().unwrap().retain(|(name, _)| *name != p.name);
                    let mut outcomes = outcomes.lock().unwrap();
                    print_outcome(&o);
                    outcomes.push(o);
                }
            });
        }
        drop(working);
        while done.recv_timeout(tick) == Err(RecvTimeoutError::Timeout) {
            let names: Vec<String> = running
                .lock()
                .unwrap()
                .iter()
                .map(|(name, start)| format!("{name} ({:.0}s)", start.elapsed().as_secs_f64()))
                .collect();
            log(&format!("still running: {}", names.join(", ")));
        }
    });
    outcomes.into_inner().unwrap()
}

fn run_program(p: &Program, threads: usize, limit: Duration) -> Outcome {
    let start = Instant::now();
    let mut command = Command::new(&p.exe);
    command
        .args(&p.args)
        .current_dir(&p.dir)
        .env("CARGO_MANIFEST_DIR", &p.dir)
        .env("RUST_TEST_THREADS", threads.to_string());
    let (passed, output) = match run_command(command, limit) {
        Ok((status, mut text)) => {
            let passed = status.is_some_and(|s| s.success());
            match status {
                None => text.push_str(&format!(
                    "\n{} was killed: it ran longer than {} seconds\n",
                    p.name,
                    limit.as_secs()
                )),
                Some(s) if !passed => text.push_str(&format!("\n{} ended with {s}\n", p.name)),
                Some(_) => {}
            }
            (passed, text)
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

/// Runs `command` and returns how it ended, or None if it was killed for
/// running longer than `limit`, and its output.
fn run_command(
    mut command: Command,
    limit: Duration,
) -> std::io::Result<(Option<ExitStatus>, String)> {
    // The output goes to a file, since a pipe would stay open until every
    // process that the program left behind ends.
    let (mut file, path) = temp_file()?;
    let start = Instant::now();
    let child = command
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file.try_clone()?)
        .spawn();
    // The command has handles of the file too.
    drop(command);
    let status = child.and_then(|mut child| {
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(Some(status));
            }
            if start.elapsed() > limit {
                kill_tree(&mut child)?;
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let mut output = Vec::new();
    let read = file.rewind().and_then(|()| file.read_to_end(&mut output));
    drop(file);
    let _ = std::fs::remove_file(path);
    read?;
    Ok((status?, String::from_utf8_lossy(&output).into_owned()))
}

/// A new file for a program's output.  Writes go at its end, wherever it's
/// being read.
fn temp_file() -> std::io::Result<(File, PathBuf)> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("testrun-{}-{n}", std::process::id()));
    let file = File::options()
        .read(true)
        .append(true)
        .create_new(true)
        .open(&path)?;
    Ok((file, path))
}

/// Kills `child` and the processes it started, and theirs.  It finds them by
/// their parents, since some start process groups of their own.
#[cfg(unix)]
fn kill_tree(child: &mut Child) -> std::io::Result<ExitStatus> {
    let ps = Command::new("ps")
        .args(["-A", "-o", "pid=", "-o", "ppid="])
        .output()?;
    let parents: Vec<(u32, u32)> = String::from_utf8_lossy(&ps.stdout)
        .lines()
        .filter_map(|l| {
            let mut fields = l.split_whitespace().map(str::parse);
            Some((fields.next()?.ok()?, fields.next()?.ok()?))
        })
        .collect();
    let mut tree = vec![child.id()];
    let mut i = 0;
    while i < tree.len() {
        let parent = tree[i];
        tree.extend(parents.iter().filter(|p| p.1 == parent).map(|p| p.0));
        i += 1;
    }
    child.kill()?;
    if tree.len() > 1 {
        // It fails if one has ended, and kills the rest.
        Command::new("kill")
            .arg("-KILL")
            .args(tree[1..].iter().map(u32::to_string))
            .stderr(Stdio::null())
            .status()?;
    }
    child.wait()
}

#[cfg(windows)]
fn kill_tree(child: &mut Child) -> std::io::Result<ExitStatus> {
    Command::new("taskkill")
        .args(["/T", "/F", "/PID", &child.id().to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    child.kill()?;
    child.wait()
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

/// The doc tests that `cargo test` would run, which rustdoc builds and runs
/// itself.
fn doc_tests(args: &Args, programs: &[Program]) -> Option<Program> {
    // --doc is an error if no package has a library.
    if chooses_targets(&args.cargo) || !programs.iter().any(|p| p.lib) {
        return None;
    }
    let mut command: Vec<String> = ["test", "--doc", "--no-fail-fast"]
        .map(String::from)
        .to_vec();
    command.extend(args.cargo.iter().cloned());
    command.push("--".into());
    command.extend(args.test.iter().cloned());
    Some(Program {
        name: "doc tests".into(),
        exe: std::env::var_os("CARGO").map_or("cargo".into(), PathBuf::from),
        dir: std::env::current_dir().unwrap_or_else(|_| ".".into()),
        args: command,
        lib: false,
    })
}

/// Whether cargo's arguments choose some of the packages' targets, in which
/// case `cargo test` runs no doc tests.
fn chooses_targets(cargo: &[String]) -> bool {
    const OPTIONS: &[&str] = &[
        "--test",
        "--tests",
        "--lib",
        "--bin",
        "--bins",
        "--example",
        "--examples",
        "--bench",
        "--benches",
        "--all-targets",
    ];
    cargo
        .iter()
        .any(|a| OPTIONS.contains(&a.split('=').next().unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn args_split_between_cargo_and_the_tests() {
        let parse = |args: &[&str]| parse_args(strings(args).into_iter());
        let a = parse(&["--workspace", "--exclude", "x", "--", "--skip", "y", "--"]).unwrap();
        assert_eq!(a.cargo, ["--workspace", "--exclude", "x"]);
        assert_eq!(a.test, ["--skip", "y", "--"]);
        for args in [&["-p", "x", "filter"][..], &["filter"], &["-p=x", "filter"]] {
            let e = parse(args).unwrap_err();
            assert!(e.contains("`-- filter`"), "{args:?}: {e}");
        }
    }

    #[test]
    fn a_missing_super_is_an_error() {
        assert_eq!(go_super(None), Ok(false));
        assert_eq!(go_super(Some("".into())), Ok(false));
        assert_eq!(
            go_super(std::env::current_exe().ok().map(Into::into)),
            Ok(true)
        );
        assert!(go_super(Some("/no/such/super".into())).is_err());
    }

    /// cargo's message for a test program.
    fn message(package: &str, kind: &str, target: &str) -> String {
        format!(
            r#"{{"executable":"/x","manifest_path":"/{package}/Cargo.toml","profile":{{"test":true}},"target":{{"kind":["{kind}"],"name":"{target}"}}}}
"#
        )
    }

    #[test]
    fn doc_tests_need_a_library() {
        let docs = |messages: &str, cargo: &[&str]| {
            let args = Args {
                cargo: strings(cargo),
                test: vec![],
            };
            doc_tests(&args, &programs(messages, &[]).unwrap()).is_some()
        };
        let bin = message("a", "bin", "a") + &message("a", "test", "t");
        assert!(!docs(&bin, &["-p", "a"]));
        let lib = bin + &message("b", "lib", "b");
        assert!(docs(&lib, &["-p", "a", "-p", "b"]));
        assert!(!docs(&lib, &["-p", "b", "--test", "t"]));
    }

    #[test]
    fn listed_programs_must_exist() {
        let names: Vec<&str> = FIRST
            .iter()
            .copied()
            .chain(ALONE.iter().map(|a| a.0))
            .collect();
        let messages: String = names[1..]
            .iter()
            .map(|n| n.split_once("::").unwrap())
            .map(|(package, target)| message(package, "test", target))
            .collect();
        let programs = programs(&messages, &[]).unwrap();
        let unknown = |cargo: &[&str]| unknown_names(&programs, &strings(cargo));
        assert_eq!(unknown(&["--workspace"]), [names[0]]);
        let package = names[0].split("::").next().unwrap();
        assert!(unknown(&["--workspace", "--exclude", package]).is_empty());
        assert!(unknown(&["-p", "x"]).is_empty());
        assert!(unknown(&["--workspace", "--test", "x"]).is_empty());
    }

    /// This test program, running only the named ignored test.
    fn helper(name: &str) -> Program {
        Program {
            name: name.into(),
            exe: std::env::current_exe().unwrap(),
            dir: std::env::temp_dir(),
            args: strings(&["--ignored", "--exact", "--nocapture", name]),
            lib: false,
        }
    }

    fn spawn(name: &str) -> Child {
        let p = helper(name);
        Command::new(p.exe).args(p.args).spawn().unwrap()
    }

    #[test]
    #[ignore = "run by a_hung_program_is_named_and_killed"]
    #[allow(clippy::zombie_processes)]
    fn hangs() {
        let child = spawn("tests::ticks");
        println!("child {}", child.id());
        std::thread::sleep(Duration::from_secs(60));
    }

    #[test]
    #[ignore = "run by hangs"]
    fn ticks() {
        let path = std::env::temp_dir().join(format!("testrun-ticks-{}", std::process::id()));
        for n in 0..600 {
            std::fs::write(&path, n.to_string()).unwrap();
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn a_hung_program_is_named_and_killed() {
        let log = Mutex::new(Vec::new());
        let start = Instant::now();
        let outcomes = run_programs(
            &[&helper("tests::hangs")],
            1,
            1,
            Duration::from_secs(3),
            Duration::from_secs(1),
            &|line| log.lock().unwrap().push(line.to_string()),
        );
        assert!(start.elapsed() < Duration::from_secs(30));
        let log = log.into_inner().unwrap();
        assert!(log.len() >= 2 && log[0].contains("tests::hangs"), "{log:?}");
        let o = &outcomes[0];
        assert!(!o.passed);
        assert!(o.output.contains("tests::hangs was killed"), "{}", o.output);
        let child = o.output.lines().find_map(|l| l.split_once("child "));
        let child = child.expect("the output before it was killed").1;
        let ticks = std::env::temp_dir().join(format!("testrun-ticks-{child}"));
        let before = std::fs::read(&ticks).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(std::fs::read(&ticks).unwrap(), before, "its child runs on");
        std::fs::remove_file(ticks).unwrap();
    }

    #[test]
    #[ignore = "run by a_program_that_leaves_a_process_ends"]
    #[allow(clippy::zombie_processes)]
    fn leaves_a_process() {
        spawn("tests::lingers");
    }

    #[test]
    #[ignore = "run by leaves_a_process"]
    fn lingers() {
        std::thread::sleep(Duration::from_secs(20));
    }

    #[test]
    fn a_program_that_leaves_a_process_ends() {
        let o = run_program(&helper("tests::leaves_a_process"), 1, LIMIT);
        assert!(o.passed, "{}", o.output);
        assert!(o.time < Duration::from_secs(10), "{:?}", o.time);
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

//! The `cargo xtask` command line.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::runner::{self, Case, Config, Outcome};
use crate::ztest::rust::RustRuntime;
use crate::ztest::{ExternalSuper, SpqRunner};

#[derive(Parser)]
#[command(name = "cargo xtask", about = "Developer tasks for the super port")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the ztests (in ztests/, or a super tree) on the Rust runtime or a super
    /// binary.
    Ztest(ZtestArgs),
    /// Measure time and memory of super binaries (and Go's) on a fixed
    /// set of workloads.  See port/notes/memory.md.
    Bench(crate::bench::BenchArgs),
    /// Refresh ztests/ and book/ from a Go super tree, and report the
    /// files added, removed and changed.
    ImportTests(crate::import::ImportArgs),
    /// Start the rustfs at RUSTFS with DIR for its data, leave it running,
    /// and print shell commands that export the `AWS_*` variables for it
    /// and set `RUSTFS_PID`.  For the S3 ztests' `s3.sh` (see src/s3.rs).
    #[command(hide = true)]
    RustfsServer { rustfs: PathBuf, dir: PathBuf },
}

#[derive(Args)]
struct ZtestArgs {
    /// Run only tests whose id contains FILTER, or matches it as a glob
    /// if it has * or ?.  Ids are paths relative to the tree (ztests/),
    /// plus /N (the test's 1-based index) in files with several tests.
    filters: Vec<String>,
    /// The tree whose ztests to run: the root of a Go super tree, or a
    /// copy like this repository's ztests/, which mirrors Go's paths.
    /// [default: the ztests/ directory of this repository]
    #[arg(long, visible_alias = "super-src", value_name = "DIR")]
    tree: Option<PathBuf>,
    /// The Go super binary: it compiles queries for the Rust runtime, and
    /// with --runtime go it runs them.  Script tests run with its directory,
    /// as given (symlinks not resolved), first on PATH, so that directory
    /// must hold it as `super`.  [default: $SUPER]
    #[arg(long = "super", value_name = "PATH")]
    super_bin: Option<PathBuf>,
    /// What runs the tests.  `rust`: SPQ tests run in process on the
    /// Rust runtime, with Go `super compile` (the --super binary)
    /// compiling each query to a DAG, and script tests run with the Rust
    /// `super` command (see --rust-super) first on PATH.  `go`: the
    /// --super binary runs both.
    #[arg(long, value_enum, default_value_t = Runtime::Rust)]
    runtime: Runtime,
    /// The Rust `super` binary for script tests with --runtime rust.
    /// Its directory goes first on the scripts' PATH, so it must be named
    /// `super`.  [default: build it with `cargo build -p super` and use
    /// target/debug/super]
    #[arg(long, value_name = "PATH")]
    rust_super: Option<PathBuf>,
    /// More directories for script tests' PATH, after the super binary's
    /// (e.g. one holding rustfs), separated by ':'.
    #[arg(long, value_name = "DIRS")]
    path: Option<String>,
    /// Number of tests to run in parallel.  [default: number of CPUs]
    #[arg(short, long)]
    jobs: Option<usize>,
    /// Per-test timeout in seconds.
    #[arg(long, default_value_t = 60)]
    timeout: u64,
    /// Exit nonzero only if a pass-listed test fails, is skipped by its
    /// own skip or tag field, has changed since it was listed, or (with
    /// no filters) no longer exists.  Without --check, --update or
    /// --report, any failing test makes the exit nonzero.
    #[arg(long)]
    check: bool,
    /// Add tests that pass to the pass list, and refresh the hashes of
    /// listed tests that changed and pass.  Exits zero even if tests
    /// fail (unless --check fails).
    #[arg(long)]
    update: bool,
    /// Print pass counts by ztests directory.  Exits zero even if tests
    /// fail (unless --check fails).
    #[arg(long)]
    report: bool,
    /// List the selected test ids without running them.
    #[arg(long)]
    list: bool,
    /// Run SPQ tests with SUPER_FUSEINPUT=1, as Go's TestSPQ/fuseinput
    /// does.
    #[arg(long)]
    fuse_input: bool,
    /// Don't print failure details, only failing ids.
    #[arg(short, long)]
    quiet: bool,
    /// The pass list.  [default: port/ztests.pass]
    #[arg(long, value_name = "FILE")]
    pass_list: Option<PathBuf>,
    /// The skip list.  [default: port/ztests.skip]
    #[arg(long, value_name = "FILE")]
    skip_list: Option<PathBuf>,
    /// The file holding the pinned super commit, which a --tree is
    /// checked against.  [default: port/SUPER_PIN]
    #[arg(long, value_name = "FILE")]
    pin: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Runtime {
    /// The Rust runtime, on DAGs compiled by Go.
    Rust,
    /// The --super binary.
    Go,
}

pub fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Err(e) = crate::cleanup::install_handler() {
        eprintln!("xtask: can't install signal handler: {e}");
        return ExitCode::from(2);
    }
    let res = match cli.cmd {
        Cmd::Ztest(args) => ztest(args),
        Cmd::Bench(args) => crate::bench::bench(args).map(|()| ExitCode::SUCCESS),
        Cmd::ImportTests(args) => crate::import::import_tests(args).map(|()| ExitCode::SUCCESS),
        Cmd::RustfsServer { rustfs, dir } => {
            crate::s3::rustfs_server(&rustfs, &dir).map(|()| ExitCode::SUCCESS)
        }
    };
    // If a signal interrupted the run, the tests it killed failed, and
    // this thread may get here before the handler's thread exits.  Exit
    // as the handler would, not with the run's status.
    if let Some(sig) = crate::cleanup::interrupted() {
        std::process::exit(crate::cleanup::exit_status(sig));
    }
    match res {
        Ok(code) => code,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::from(2)
        }
    }
}

/// The workspace's `port` directory.
fn port_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../port")
}

/// The workspace's copy of Go's ztests and their data (see
/// `cargo xtask import-tests`).
pub fn ztests_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ztests")
}

fn ztest(args: ZtestArgs) -> Result<ExitCode, String> {
    let root = match args.tree.clone() {
        Some(p) => {
            // A Go tree should be at the commit the pass list was made
            // with.  (The in-repo copy is, by import-tests.)
            let pin_path = args
                .pin
                .clone()
                .unwrap_or_else(|| port_dir().join("SUPER_PIN"));
            check_pin(&p, &pin_path);
            p
        }
        None => ztests_dir(),
    };
    if !root.is_dir() {
        return Err(format!("ztest tree {} is not a directory", root.display()));
    }

    let cases = runner::load(&root).map_err(|e| format!("{}: {}", root.display(), e))?;
    let selected: Vec<&Case> = cases
        .iter()
        .filter(|c| {
            args.filters.is_empty()
                || args
                    .filters
                    .iter()
                    .any(|f| runner::matches_filter(f, &c.id))
        })
        .collect();
    if args.list {
        for c in &selected {
            println!("{}", c.id);
        }
        return Ok(ExitCode::SUCCESS);
    }

    let pass_path = args
        .pass_list
        .clone()
        .unwrap_or_else(|| port_dir().join("ztests.pass"));
    let skip_path = args
        .skip_list
        .clone()
        .unwrap_or_else(|| port_dir().join("ztests.skip"));
    let pass = runner::PassList::read(&pass_path)?;
    let skip = runner::read_skip_list(&skip_path)?;
    if let Some(id) = pass.ids().find(|id| skip.contains_key(*id)) {
        return Err(format!("{id} is on both the pass and skip lists"));
    }
    let all_ids: BTreeSet<&str> = cases.iter().map(|c| c.id.as_str()).collect();
    for id in skip.keys().filter(|id| !all_ids.contains(id.as_str())) {
        eprintln!(
            "warning: skip list entry {id} is not a test in {}",
            root.display()
        );
    }
    if args.update && args.fuse_input {
        return Err("--update can't be used with --fuse-input".into());
    }

    let super_bin = match args
        .super_bin
        .clone()
        .or_else(|| std::env::var_os("SUPER").map(Into::into))
    {
        Some(p) => p,
        None => return Err("no super binary: use --super or set SUPER".into()),
    };
    let super_bin = script_super(&super_bin)?;
    // Script tests find `super` on PATH: Go's, or with --runtime rust,
    // the Rust one.
    let script_super_bin = match args.runtime {
        Runtime::Go => super_bin.clone(),
        Runtime::Rust => match &args.rust_super {
            Some(p) => script_super(p)?,
            None => script_super(&build_rust_super()?)?,
        },
    };
    let mut script_path = script_super_bin
        .parent()
        .expect("binary has a parent")
        .display()
        .to_string();
    if let Some(p) = &args.path {
        script_path.push(':');
        script_path.push_str(p);
    }
    let spq: Box<dyn SpqRunner> = match args.runtime {
        Runtime::Go => Box::new(ExternalSuper {
            super_path: super_bin,
            env: if args.fuse_input {
                vec![("SUPER_FUSEINPUT".into(), "1".into())]
            } else {
                vec![]
            },
        }),
        Runtime::Rust => {
            if args.fuse_input {
                return Err("--fuse-input needs --runtime go".into());
            }
            Box::new(RustRuntime {
                go_super: super_bin,
            })
        }
    };
    // Go's S3 tests start rustfs themselves (testdata/s3.sh); they need it
    // and a few stand-ins on PATH.
    let s3_tools = match superdb_testutil::rustfs::find() {
        Some(rustfs) => Some(crate::s3::Tools::new(&rustfs)?),
        None => None,
    };
    let cfg = Config {
        spq: spq.as_ref(),
        no_scripts: None,
        s3: s3_tools.as_ref(),
        script_path,
        jobs: args
            .jobs
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get())),
        timeout: Duration::from_secs(args.timeout),
        ztest_tag: std::env::var("ZTEST_TAG").unwrap_or_default(),
    };

    let start = Instant::now();
    let total = selected.len();
    let done = std::sync::atomic::AtomicUsize::new(0);
    let progress = |_: &Case, _: &Outcome| {
        let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if n.is_multiple_of(100) || n == total {
            eprint!("\r{n}/{total} ");
            let _ = std::io::stderr().flush();
        }
    };
    let outcomes = runner::run_all(&selected, &skip, &cfg, &progress);
    eprintln!();
    let elapsed = start.elapsed();

    let (mut passed, mut failed, mut skipped, mut listed) = (0, 0, 0, 0);
    let mut unavailable: BTreeSet<&str> = BTreeSet::new();
    let mut unavailable_count = 0;
    for (case, outcome) in selected.iter().zip(&outcomes) {
        match outcome {
            Outcome::Pass => passed += 1,
            Outcome::Skip(_) => skipped += 1,
            Outcome::SkipListed(_) => listed += 1,
            Outcome::Unavailable(why) => {
                unavailable_count += 1;
                unavailable.insert(why);
            }
            Outcome::Fail(msg) => {
                failed += 1;
                // With --check, details matter only for pass-listed tests.
                let show = !args.quiet && (!args.check || pass.contains(&case.id));
                if show {
                    println!("--- FAIL: {}\n{}\n", case.id, msg.trim_end());
                } else if !args.check {
                    println!("--- FAIL: {}", case.id);
                }
            }
        }
    }

    if args.report {
        println!("{:<40} {:>9}", "directory", "passed");
        for (group, (p, t)) in runner::report(&selected, &outcomes) {
            println!("{:<40} {:>9}", group, format!("{p}/{t}"));
        }
    }
    println!(
        "{passed} passed, {failed} failed, {skipped} skipped by the test, \
         {listed} skipped by the skip list, of {total} tests in {:.1}s",
        elapsed.as_secs_f64()
    );
    if unavailable_count > 0 {
        let why: Vec<&str> = unavailable.into_iter().collect();
        println!("{unavailable_count} tests not run: {}", why.join("; "));
    }

    let mut code = if failed > 0 && !args.check && !args.update && !args.report {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    };

    if args.check {
        let mut bad = Vec::new();
        let (mut checked, mut not_run) = (0, 0);
        for (case, outcome) in selected.iter().zip(&outcomes) {
            let Some(listed_hash) = pass.hash(&case.id) else {
                continue;
            };
            let mut why = Vec::new();
            match outcome {
                Outcome::Pass => checked += 1,
                // A test that needs a tool this machine lacks (rustfs)
                // isn't a failure, but it didn't pass either.
                Outcome::Unavailable(_) => not_run += 1,
                Outcome::Fail(_) => why.push("failed".to_string()),
                Outcome::Skip(reason) => why.push(format!(
                    "skipped by the test ({reason}), so it no longer runs"
                )),
                Outcome::SkipListed(_) => unreachable!("not on both lists"),
            }
            if runner::test_hash(case).as_deref() != Some(listed_hash) {
                why.push(
                    "changed since it was pass-listed: re-verify it, then run --update".to_string(),
                );
            }
            if !why.is_empty() {
                bad.push(format!("{}: {}", case.id, why.join("; ")));
            }
        }
        if args.filters.is_empty() {
            for id in pass.ids().filter(|id| !all_ids.contains(id)) {
                bad.push(format!("{id}: not a test in the tree"));
            }
        }
        if bad.is_empty() && not_run == 0 {
            println!("check: all {checked} pass-listed tests passed");
        } else if bad.is_empty() {
            println!("check: {checked} pass-listed tests passed; {not_run} not run (see above)");
        } else {
            println!("check: {} pass-listed tests are not passing:", bad.len());
            for b in &bad {
                println!("  {b}");
            }
            code = ExitCode::FAILURE;
        }
    }

    if args.update {
        let mut new_pass = pass.clone();
        let (mut added, mut refreshed) = (Vec::new(), Vec::new());
        for (case, outcome) in selected.iter().zip(&outcomes) {
            if *outcome != Outcome::Pass {
                continue;
            }
            let hash = runner::test_hash(case).expect("a passing test loaded");
            match new_pass.set(&case.id, &hash) {
                runner::SetResult::Added => added.push(case.id.as_str()),
                runner::SetResult::Refreshed => refreshed.push(case.id.as_str()),
                runner::SetResult::Unchanged => {}
            }
        }
        if added.is_empty() && refreshed.is_empty() {
            println!("update: no new passing tests");
        } else {
            new_pass
                .write(&pass_path)
                .map_err(|e| format!("{}: {}", pass_path.display(), e))?;
            println!(
                "update: added {} tests to {}",
                added.len(),
                pass_path.display()
            );
            for id in added {
                println!("  {id}");
            }
            if !refreshed.is_empty() {
                println!(
                    "update: refreshed the hashes of {} changed tests",
                    refreshed.len()
                );
                for id in refreshed {
                    println!("  {id}");
                }
            }
        }
    }
    Ok(code)
}

/// Builds the Rust `super` command with cargo (the dev profile, as
/// `cargo xtask` itself is built) and returns its path.  It builds
/// `gentoken` and `mockzui` too, which the service's tests run from the
/// same directory (Go's dist).
fn build_rust_super() -> Result<PathBuf, String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = std::process::Command::new(cargo)
        .args(["build", "--quiet", "--package", "super"])
        .args(["--bin", "super", "--bin", "gentoken", "--bin", "mockzui"])
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .status()
        .map_err(|e| format!("can't run cargo to build the Rust super: {e}"))?;
    if !status.success() {
        return Err("building the Rust super failed".into());
    }
    let target = match std::env::var_os("CARGO_TARGET_DIR") {
        Some(d) => PathBuf::from(d),
        None => Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"),
    };
    let bin = target.join("debug/super");
    std::path::absolute(&bin).map_err(|e| format!("{}: {}", bin.display(), e))
}

/// The super binary for script tests to find on PATH: `path` made
/// absolute but with symlinks unresolved, since scripts look up `super`
/// in its directory.  That directory must hold it as `super`: if `path`
/// has another name, `<dir>/super` must be the same file.
fn script_super(path: &Path) -> Result<PathBuf, String> {
    let abs = std::path::absolute(path).map_err(|e| format!("{}: {}", path.display(), e))?;
    let real = abs
        .canonicalize()
        .map_err(|e| format!("{}: {}", path.display(), e))?;
    let dir = abs.parent().ok_or("super binary has no directory")?;
    let sibling = dir.join("super");
    if sibling.canonicalize().ok().as_ref() != Some(&real) {
        return Err(format!(
            "script tests run `super` from {}, which doesn't hold {} as `super`",
            dir.display(),
            path.display()
        ));
    }
    Ok(abs)
}

/// Warns if the super tree isn't at the pinned commit.
fn check_pin(root: &Path, pin_path: &Path) {
    let pin = match std::fs::read_to_string(pin_path) {
        Ok(s) => s.trim().to_string(),
        Err(e) => {
            eprintln!("warning: {}: {}", pin_path.display(), e);
            return;
        }
    };
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    // rev-parse in a subdirectory names the enclosing repo's commit.
    let top =
        git(&["rev-parse", "--show-toplevel"]).and_then(|t| Path::new(&t).canonicalize().ok());
    if top.is_none() || top != root.canonicalize().ok() {
        eprintln!(
            "warning: {} is not the top level of a git repository, so it can't be checked against the pin {}",
            root.display(),
            pin
        );
        return;
    }
    match git(&["rev-parse", "HEAD"]) {
        Some(head) => {
            if head != pin {
                eprintln!(
                    "warning: {} is at {}, not the pinned commit {}",
                    root.display(),
                    head,
                    pin
                );
            }
        }
        None => eprintln!(
            "warning: can't get the commit of {} to check it against the pin {}",
            root.display(),
            pin
        ),
    }
}

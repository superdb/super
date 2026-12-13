//! Running SPQ-style tests on the Rust runtime, with Go compiling each
//! query to a DAG (PORT.md, "Runner").

use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::{Puller, Pusher, copy};
use superdb_vector::Any;

use super::{SpqResult, SpqRunner, ZTest, is_dynamic, shell};

/// Runs SPQ-style tests in process on the Rust runtime.  Go compiles the
/// query, as
///
/// ```text
/// super compile -dag -O -P 1 [-static] [-i <format>] -f bsup <spq> [stdio:stdin]
/// ```
///
/// which reproduces the compilation in Go's `runInternal`: static type
/// checking unless the flags include `-dynamic`, and, when the test has
/// input, a file scan of "stdio:stdin" put in front of the query (here
/// by the positional input argument, with standard input holding the
/// input, which a static compile reads to find its type).  The DAG is
/// optimized as Go's in-process run optimizes it, except with
/// parallelism 1 rather than `GOMAXPROCS`, so a test's DAG doesn't
/// depend on the machine.  The Rust runtime then runs the DAG with the
/// input as "stdio:stdin" and writes its output as SUP (`-f=sup
/// -pretty=0`).
///
/// A compile error is the query's error.  The only flags taken are
/// `-dynamic` and `-i`; any other flag fails the test as unsupported.
/// A panic in the runtime fails the test.
pub struct RustRuntime {
    /// The Go `super` binary that compiles queries.
    pub go_super: PathBuf,
}

impl RustRuntime {
    /// The arguments of `super compile` for `z`, or the error for a flag
    /// not supported yet.
    fn compile_args(z: &ZTest) -> Result<Vec<String>, String> {
        let flags: Vec<&str> = z.flags.split_whitespace().collect();
        let mut args: Vec<String> = ["compile", "-dag", "-O", "-P", "1", "-f", "bsup"]
            .map(String::from)
            .into();
        if !is_dynamic(&flags) {
            args.push("-static".into());
        }
        let mut it = flags.iter();
        while let Some(&f) = it.next() {
            let name = f.trim_start_matches('-');
            match name.split_once('=') {
                _ if name == "dynamic" => {}
                Some(("dynamic", _)) => {}
                None if name == "i" => {
                    let Some(&format) = it.next() else {
                        return Err(format!("flag needs an argument: {f}"));
                    };
                    args.extend(["-i".into(), format.into()]);
                }
                Some(("i", format)) => args.extend(["-i".into(), format.into()]),
                _ => {
                    return Err(format!("not yet supported by the Rust runtime: flag {f}"));
                }
            }
        }
        args.push(z.spq.clone());
        if z.input.is_some() {
            args.push("stdio:stdin".into());
        }
        Ok(args)
    }

    /// Compiles `z`'s query with Go.  Returns the DAG as BSUP, or the
    /// query's error in `Err(Ok(..))`, or a failure to run the test in
    /// `Err(Err(..))`.
    fn compile(
        &self,
        z: &ZTest,
        args: Vec<String>,
        dir: &std::path::Path,
        timeout: Duration,
    ) -> Result<Vec<u8>, Result<String, String>> {
        let stdin = match &z.input {
            Some(input) => {
                let path = dir.join(".ztest-stdin");
                fs::write(&path, input).map_err(|e| Err(e.to_string()))?;
                Some(shell::Stdin::File(
                    fs::File::open(&path).map_err(|e| Err(e.to_string()))?,
                ))
            }
            None => None,
        };
        let mut cmd = std::process::Command::new(&self.go_super);
        cmd.args(args).current_dir(dir);
        let out = shell::run_command(cmd, stdin, timeout).map_err(Err)?;
        if out.timed_out {
            return Err(Err(format!("super compile timed out after {timeout:?}")));
        }
        if out.error.is_some() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(Ok(stderr.strip_suffix('\n').unwrap_or(&stderr).to_string()));
        }
        Ok(out.stdout)
    }
}

impl SpqRunner for RustRuntime {
    fn run(&self, z: &ZTest, timeout: Duration) -> Result<SpqResult, String> {
        let args = match Self::compile_args(z) {
            Ok(args) => args,
            Err(e) => {
                return Ok(SpqResult {
                    output: Vec::new(),
                    error: Some(e),
                });
            }
        };
        let dir = crate::cleanup::TempDir::new("ztest-rust").map_err(|e| e.to_string())?;
        let dag = match self.compile(z, args, dir.path(), timeout) {
            Ok(dag) => dag,
            Err(Ok(msg)) => {
                return Ok(SpqResult {
                    output: Vec::new(),
                    error: Some(msg),
                });
            }
            Err(Err(e)) => return Err(e),
        };
        let mut env = Environment::new();
        if let Some(input) = &z.input {
            env.add_source("stdio:stdin", input.clone());
        }
        let rctx = superdb_runtime::Context::new(superdb::Context::new());
        let (tx, rx) = crossbeam_channel::bounded(1);
        let thread_rctx = rctx.clone();
        // superdb-dag reads, builds and drops a DAG recursively without
        // growing the stack, so a deeply nested query (the parser allows
        // 10,000 levels) needs a large one.  Remove this when superdb-dag
        // grows its stack as the parser does.
        let handle = std::thread::Builder::new()
            .name("ztest-rust".into())
            .stack_size(DAG_STACK_SIZE)
            .spawn(move || {
                let res = catch_unwind(AssertUnwindSafe(|| {
                    match superdb_dag::Main::from_bsup(&dag) {
                        Ok(main) => run_query(&thread_rctx, Arc::new(env), &main),
                        Err(e) => (
                            Vec::new(),
                            Some(format!("reading the DAG from super compile: {e}")),
                        ),
                    }
                }));
                let _ = tx.send(res);
            })
            .map_err(|e| e.to_string())?;
        let res = match rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(_) => {
                rctx.cancel();
                return Err(format!("query timed out after {timeout:?}"));
            }
        };
        let _ = handle.join();
        match res {
            Ok((output, error)) => Ok(SpqResult { output, error }),
            Err(panic) => {
                let msg = panic
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "unknown panic".into());
                Err(format!("the Rust runtime panicked: {msg}"))
            }
        }
    }
}

/// The stack of the thread that reads and runs a DAG (address space, not
/// memory, until it's used).
const DAG_STACK_SIZE: usize = 512 << 20;

/// Runs `main` and returns its output as SUP and its error, if any, as
/// Go's `runInternal` does.
fn run_query(
    rctx: &Arc<superdb_runtime::Context>,
    env: Arc<Environment>,
    main: &superdb_dag::Main,
) -> (Vec<u8>, Option<String>) {
    let mut w = SupWriter::default();
    let err = match Query::new(rctx, env, main) {
        Err(e) => Some(e),
        Ok(mut q) => {
            let err = copy(&mut w, &mut q).err();
            // Go's deferred q.Pull(true).
            let _ = q.pull(true);
            err
        }
    };
    (w.out, err.map(|e| e.to_string()))
}

/// Writes values as SUP, one per line (Go's `supio.Writer` with
/// `-pretty=0`).
#[derive(Default)]
struct SupWriter {
    f: superdb::sup::Formatter,
    out: Vec<u8>,
}

impl Pusher for SupWriter {
    fn push(&mut self, vec: &Any) -> superdb_runtime::Result<()> {
        let vals = superdb_vector::to_values(vec)
            .map_err(|e| superdb_runtime::Error::new(e.to_string()))?;
        for v in vals {
            self.out.extend_from_slice(self.f.format(&v).as_bytes());
            self.out.push(b'\n');
        }
        Ok(())
    }
}

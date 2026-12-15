//! Running SPQ-style tests on the Rust runtime, with Go compiling each
//! query to a DAG (PORT.md, "Runner").

use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use superdb_runtime::exec::{Environment, Query, sio_error};
use superdb_runtime::vio::{Puller, Pusher, copy};
use superdb_sio::Writer;
use superdb_sio::anyio::{self, WriterOpts};
use superdb_vector::Any;

use super::flags::{self, Flags};
use super::{SpqResult, SpqRunner, ZTest, shell};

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
/// input as "stdio:stdin" and writes its output with superdb-sio's
/// anyio writer, by default as SUP (`-f=sup -pretty=0`).
///
/// A compile error is the query's error.  The test's flags are parsed
/// as Go's `runInternal` parses them (see [`super::flags`]), except that
/// `-splitsize` fails the test as unsupported.  A panic in the runtime
/// fails the test.
pub struct RustRuntime {
    /// The Go `super` binary that compiles queries.
    pub go_super: PathBuf,
}

impl RustRuntime {
    /// The arguments of `super compile` for `z` given its parsed flags.
    fn compile_args(z: &ZTest, flags: &Flags) -> Vec<String> {
        let mut args: Vec<String> = ["compile", "-dag", "-O", "-P", "1", "-f", "bsup"]
            .map(String::from)
            .into();
        if !flags.dynamic {
            args.push("-static".into());
        }
        args.extend(flags.compile.iter().cloned());
        args.push(z.spq.clone());
        if z.input.is_some() {
            args.push("stdio:stdin".into());
        }
        args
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
        let words: Vec<&str> = z.flags.split_whitespace().collect();
        let flags = match flags::parse(&words) {
            Ok(flags) => flags,
            Err(e) => {
                return Ok(SpqResult {
                    output: Vec::new(),
                    error: Some(e),
                });
            }
        };
        let args = Self::compile_args(z, &flags);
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
        env.reader_opts = flags.reader.clone();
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
                        Ok(main) => run_query(&thread_rctx, Arc::new(env), &main, &flags.writer),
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

/// Runs `main` and returns its output, written as `opts` say, and its
/// error, if any, as Go's `runInternal` does.
fn run_query(
    rctx: &Arc<superdb_runtime::Context>,
    env: Arc<Environment>,
    main: &superdb_dag::Main,
    opts: &WriterOpts,
) -> (Vec<u8>, Option<String>) {
    let mut out = Vec::new();
    let writer = match anyio::new_writer(&rctx.sctx, &mut out, opts) {
        Ok(w) => w,
        Err(e) => return (Vec::new(), Some(sio_error(e).to_string())),
    };
    let mut w = ValueWriter { writer };
    let mut err = match Query::new(rctx, env, main) {
        Err(e) => Some(e),
        Ok(mut q) => {
            let err = copy(&mut w, &mut q).err();
            // Go's deferred q.Pull(true).
            let _ = q.pull(true);
            err
        }
    };
    if let Err(e) = w.writer.close() {
        err.get_or_insert(sio_error(e));
    }
    drop(w);
    (out, err.map(|e| e.to_string()))
}

/// Writes the values of the vectors pushed to it with a writer of
/// `superdb_sio` (as Go's writers do with `sbuf.WriteVec`).
struct ValueWriter<'w> {
    writer: anyio::BoxWriter<'w>,
}

impl Pusher for ValueWriter<'_> {
    fn push(&mut self, vec: &Any) -> superdb_runtime::Result<()> {
        let vals = superdb_vector::to_values(vec)
            .map_err(|e| superdb_runtime::Error::new(e.to_string()))?;
        for v in vals {
            self.writer.write(&v).map_err(sio_error)?;
        }
        Ok(())
    }
}

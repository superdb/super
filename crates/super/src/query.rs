//! Compiling and running a query: the Rust compiler feeding the Rust
//! runtime (Go's `runtime.CompileQuery`, `compiler.CompileWithAST` and
//! `vio.CopyMux`).

use std::rc::Rc;
use std::sync::Arc;

use superdb_compiler::compiler as comp;
use superdb_compiler::parser::AST;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_sio::anyio::{self, ReaderOpts};
use superdb_vector::{Any, unlabel};

use crate::emitter::Output;
use crate::typer::{Sources, Typer};

/// How to read a query's inputs (the parts of Go's `exec.Environment`
/// that `super` sets).
#[derive(Clone, Debug, Default)]
pub struct Inputs {
    pub reader_opts: ReaderOpts,
    pub dynamic: bool,
    pub static_: bool,
    /// Report a file that can't be opened and go on (`-e=false`).
    pub ignore_open_errors: bool,
}

impl Inputs {
    /// The sources of a query read with these options.
    pub fn sources(&self) -> Arc<Sources> {
        Sources::new(self.reader_opts.clone(), self.static_)
    }

    /// The compiler's view of the environment, typing inputs from
    /// `sources`.
    pub fn compiler_env(&self, sources: &Arc<Sources>) -> comp::Environment {
        comp::Environment {
            db: None,
            file_typer: Some(comp::FileTyperRef(Rc::new(Typer(sources.clone())))),
            default_format: String::new(),
            dynamic: self.dynamic,
            fuse_input: std::env::var_os("SUPER_FUSEINPUT").is_some_and(|v| !v.is_empty()),
            reader_format: self.reader_opts.format.clone(),
            static_: self.static_,
            runtime: Some(comp::RuntimeEnvRef(Arc::new(self.runtime_env(sources)))),
        }
    }

    /// The runtime's environment for a query reading `sources`.
    pub fn runtime_env(&self, sources: &Sources) -> Environment {
        let mut env = Environment::new();
        // Inputs that typing reads into memory, now or later as the query
        // compiles, are read from memory.
        env.buffers = Some(sources.buffers());
        env.reader_opts = self.reader_opts.clone();
        env.ignore_open_errors = self.ignore_open_errors;
        env.stream_stdin = true;
        env.remote = Some(superdb_db::storage::EngineInputs::remote());
        env
    }
}

/// The parallelism the optimizer is given: the number of physical cores,
/// as for the BSUP reader's threads, where Go uses `GOMAXPROCS`
/// (port/DIVERGENCES.md).
fn parallelism() -> usize {
    superdb_sio::anyio::default_concurrent_readers()
}

/// Compiles `ast` with the Rust compiler (Go's `Analyze` and
/// `Optimize`).
pub fn compile(
    ast: &AST,
    inputs: &Inputs,
    sources: &Arc<Sources>,
) -> Result<superdb_dag::Main, String> {
    let env = inputs.compiler_env(sources);
    let mut main = comp::analyze(ast, &env, false).map_err(|e| e.to_string())?;
    comp::optimize(&mut main, &env, parallelism())?;
    Ok(main)
}

/// Runs `main`, writing its "main" output to `out` and its "debug"
/// output to standard error as SUP.  Output to other labels is dropped,
/// as Go's `CopyMux` drops it.  Closes `out` and returns the first error.
pub fn run(
    main: &superdb_dag::Main,
    inputs: &Inputs,
    sources: &Sources,
    out: &mut dyn Output,
    stats: bool,
) -> Result<(), String> {
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    crate::signals::watch(&rctx);
    let env = inputs.runtime_env(sources);
    let mut progress = None;
    let mut err = match Query::new(&rctx, Arc::new(env), main) {
        Err(e) => Some(e.to_string()),
        Ok(mut q) => {
            let res = copy_mux(&mut q, out);
            progress = Some(q.progress());
            if crate::signals::signaled() {
                // A signal canceled the query.  Stopping it would wait for
                // its threads, one of which may be blocked reading an
                // input (e.g., a terminal), so leave them: super exits
                // once it reports the error, as Go's does without waiting
                // for its goroutines.
                std::mem::forget(q);
            } else {
                // Go's deferred query.Pull(true).
                let _ = q.pull(true);
            }
            res.err()
        }
    };
    if let Err(e) = out.close()
        && err.is_none()
    {
        err = Some(e);
    }
    // Go prints the stats after closing the output, whether or not the
    // query failed.
    if let (true, Some(p)) = (stats, progress) {
        crate::cli::queryflags::print_stats(&p);
    }
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Runs the script of multiple statements of `ast` (Go's `exec.Script`,
/// which `runtime.CompileQuery` makes for a script), writing its "main"
/// output, each statement's values and status record, to `out`, as
/// [`run`] does.  Its queries read inputs as `inputs` says, with no
/// database attached.
pub fn run_script(
    ast: &AST,
    inputs: &Inputs,
    out: &mut dyn Output,
    stats: bool,
) -> Result<(), String> {
    use superdb_db::compiler::Query as _;
    use superdb_db::exec::{Engine, Environment, QueryCompiler, Script};
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    crate::signals::watch(&rctx);
    let mut env = Environment::new(Engine::Local, None);
    env.dynamic = inputs.dynamic;
    env.ignore_open_errors = inputs.ignore_open_errors;
    env.reader_opts = inputs.reader_opts.clone();
    env.static_ = inputs.static_;
    env.stream_stdin = true;
    // The statements share the script's sources, as Go's do, so an input
    // that typing read into memory for one is read from memory by all.
    let sources = inputs.sources();
    env.buffers = Some(sources.buffers());
    env.file_typer = Some(Arc::new(move || {
        comp::FileTyperRef(Rc::new(Typer(sources.clone())))
    }));
    let mut q = Script::new(&rctx, QueryCompiler::new(env), ast);
    let mut err = copy_mux(&mut q, out).err();
    if crate::signals::signaled() {
        // As in run: a statement's thread may be blocked reading an input.
        std::mem::forget(q);
        if let Err(e) = out.close()
            && err.is_none()
        {
            err = Some(e);
        }
        return err.map_or(Ok(()), Err);
    }
    // Go's deferred query.Pull(true).
    let _ = q.pull(true);
    if let Err(e) = out.close()
        && err.is_none()
    {
        err = Some(e);
    }
    if stats {
        crate::cli::queryflags::print_stats(&q.progress());
    }
    err.map_or(Ok(()), Err)
}

/// Go's `vio.CopyMux` with outputs "main" (to `out`) and "debug" (to
/// standard error).
fn copy_mux(q: &mut dyn Puller, out: &mut dyn Output) -> Result<(), String> {
    let mut debug: Option<anyio::BoxWriter<'static>> = None;
    let res = loop {
        let vec = match q.pull(false) {
            Ok(Some(v)) => v,
            Ok(None) => break Ok(()),
            Err(e) => break Err(e.to_string()),
        };
        if matches!(vec, Any::Control(_)) {
            continue;
        }
        let (vec, label) = unlabel(&vec);
        let Some(vec) = vec else {
            continue;
        };
        match label {
            "main" => out.push(vec)?,
            "debug" => {
                // Go writes debug values with a plain supio writer, which
                // doesn't defuse them as the main output's writer does.
                // (Rust's SUP formatter defuses unless it's superfused.)
                let w = debug.get_or_insert_with(|| {
                    Box::new(superdb_sio::supio::Writer::new(
                        std::io::stderr(),
                        superdb_sio::supio::WriterOpts {
                            pretty: 0,
                            superfused: true,
                            color: false,
                        },
                    ))
                });
                w.push(vec).map_err(|e| e.to_string())?;
            }
            _ => {}
        }
    };
    if let Some(mut w) = debug {
        let _ = w.close();
    }
    res
}

//! `super db` (Go's `cmd/super/db`): queries and commands on a database,
//! a lake on local storage or a service reached over HTTP.
//!
//! `super db -c query` runs a query on the attached database, and each
//! subcommand (in [`cmds`], [`load`], [`manage`] and [`compile`]) is a
//! port of Go's package of the same name under `cmd/super/db`.  The
//! database is opened as a [`Database`]: `superdb_db::api::Local` for a
//! lake, `superdb_client::Connection` for a service, so each command runs
//! the same code against both, as Go's do.
//!
//! Every call into the database takes a runtime context that SIGINT and
//! SIGTERM cancel (see [`new_context`]).  A write canceled this way
//! publishes nothing: its commit is the last thing it writes, so it
//! either lands whole or not at all.

mod cmds;
mod compile;
pub mod flags;
mod load;
mod logger;
mod manage;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use superdb_db::database::{Database, Progress, QueryResults};
use superdb_runtime::context::Context;
use superdb_vector::{Any, unlabel};

use crate::charm::{Command, CommandRef, Error, Spec};
use crate::cli::{outputflags, queryflags, runtimeflags};
use crate::emitter::Output;
use crate::goflag::FlagSet;
use crate::root::Root;
use flags::DbFlags;

/// The spec of `super db` and its subcommands.
pub fn spec() -> Spec {
    let mut s = Spec::new("db", Db::construct);
    s.usage = "db <sub-command> [options] [arguments...]";
    s.short = "run database commands";
    s.long = "\nSee https://superdb.org/command/db.html\n";
    s.internal_leaf = true;
    // Go adds each subcommand in its package's init, so the order is that
    // of the imports in cmd/super/main.go (alphabetical).
    s.children = vec![
        cmds::attach_spec(),
        cmds::branch_spec(),
        cmds::compact_spec(),
        compile::spec(),
        cmds::create_spec(),
        cmds::delete_spec(),
        cmds::detach_spec(),
        cmds::drop_spec(),
        cmds::init_spec(),
        load::spec(),
        cmds::log_spec(),
        cmds::ls_spec(),
        manage::spec(),
        cmds::mcp_spec(),
        cmds::merge_spec(),
        cmds::rename_spec(),
        cmds::revert_spec(),
        cmds::use_spec(),
        cmds::vacate_spec(),
        cmds::vacuum_spec(),
        // Go registers serve from its own package (service), after the
        // db subcommands, so it lists last.
        crate::dbserve::spec(),
    ];
    s
}

/// `super db` (Go's `db.Command`).  Subcommands reach its flags through
/// [`Db::of`].
pub struct Db {
    root: CommandRef,
    pub flags: DbFlags,
    output: RefCell<outputflags::Flags>,
    query: RefCell<queryflags::Flags>,
    runtime: RefCell<runtimeflags::Flags>,
}

impl Db {
    fn construct(parent: Option<&CommandRef>, fs: &mut FlagSet) -> Result<CommandRef, Error> {
        let mut flags = DbFlags::default();
        flags.set_flags(fs);
        Ok(Rc::new(Db {
            root: parent.expect("db has a parent").clone(),
            flags,
            output: RefCell::default(),
            query: RefCell::default(),
            runtime: RefCell::default(),
        }))
    }

    /// The `super db` command of a subcommand's parent.
    pub fn of(cmd: &CommandRef) -> &Db {
        cmd.as_any()
            .downcast_ref::<Db>()
            .expect("parent is the db command")
    }

    /// Go's `root.Command.Init`: handles `-version`, runs the `init`s of
    /// the command's other flags and installs the signal handlers.
    pub fn init(&self, inits: &[&dyn Fn() -> Result<(), String>]) -> Result<(), String> {
        Root::of(&self.root).cli.init(inits)
    }
}

impl Command for Db {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn set_leaf_flags(&self, fs: &mut FlagSet) {
        let mut output = self.output.borrow_mut();
        *output.format.borrow_mut() = "bsup".into();
        output.set_flags(fs);
        self.query.borrow_mut().set_flags(fs);
        self.runtime.borrow_mut().set_flags(fs);
    }

    /// Go's `db.Command.Run`: runs the query of `-c` and `-I`.
    fn run(&self, args: &[String]) -> Result<(), Error> {
        let (output, query, runtime) = (
            self.output.borrow(),
            self.query.borrow(),
            self.runtime.borrow(),
        );
        self.init(&[&|| output.init(), &|| runtime.init()])?;
        let inputs = query.text.inputs();
        if args.is_empty() && inputs.is_empty() {
            return Err(Error::NeedHelp);
        }
        // A single argument "-" means the strings of the args constant are
        // the lines of standard input.
        let mut const_args = None;
        if args.len() == 1 && args[0] == "-" {
            const_args = Some(crate::root::read_args(std::io::stdin())?);
        } else if !args.is_empty() {
            return Err("super db command takes no arguments except - for args from stdin".into());
        }
        let db = self.flags.open()?;
        let ctx = new_context();
        let mut w = output.open(&ctx.sctx)?;
        let q = match db.query_with_args(&ctx, &inputs, const_args.as_deref()) {
            Ok(q) => q,
            Err(e) => {
                let _ = w.close();
                return Err(e.to_string().into());
            }
        };
        let (res, progress) = copy_query(q, w.as_mut(), true);
        let mut res = res;
        if let Err(e) = w.close()
            && res.is_ok()
        {
            res = Err(e);
        }
        res?;
        if query.stats.get() {
            print_stats(&progress);
        }
        Ok(())
    }
}

/// A runtime context for one database call, which SIGINT and SIGTERM
/// cancel (Go's command context from `cli.Init`).
pub fn new_context() -> Arc<Context> {
    let ctx = Context::new(superdb::Context::new());
    crate::signals::watch(&ctx);
    ctx
}

/// Go's `vio.CopyMux` (with `debug`) or `vio.Copy` of a query's results
/// to `out`, then the deferred `Pull(true)` and `Close`.  Returns the
/// error and the query's progress.
pub fn copy_query(
    mut q: Box<dyn QueryResults>,
    out: &mut dyn Output,
    debug: bool,
) -> (Result<(), String>, Progress) {
    let mut debug_w: Option<superdb_sio::anyio::BoxWriter<'static>> = None;
    let res = (|| loop {
        let vec = match q.pull(false) {
            Ok(Some(v)) => v,
            Ok(None) => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        if matches!(vec, Any::Control(_)) {
            continue;
        }
        let (vec, label) = unlabel(&vec);
        let Some(vec) = vec else {
            continue;
        };
        let vals = superdb_vector::to_values(vec).map_err(|e| e.to_string())?;
        match label {
            // vio.Copy (debug false) writes every vector to out.
            "main" | "" => out.write_batch(&vals)?,
            _ if !debug => out.write_batch(&vals)?,
            "debug" => {
                // Go writes debug values with a plain supio writer.
                let w = debug_w.get_or_insert_with(|| {
                    Box::new(superdb_sio::supio::Writer::new(
                        std::io::stderr(),
                        superdb_sio::supio::WriterOpts {
                            pretty: 0,
                            superfused: true,
                        },
                    ))
                });
                for v in &vals {
                    w.write(v).map_err(|e| e.to_string())?;
                }
            }
            _ => {}
        }
    })();
    if let Some(mut w) = debug_w {
        let _ = w.close();
    }
    let progress = q.progress();
    if !crate::signals::signaled() {
        let _ = q.pull(true);
        let _ = q.close();
    } else {
        // As in query.rs: a signal ends super without waiting for the
        // query's threads.
        std::mem::forget(q);
    }
    (res, progress)
}

/// Go's `queryflags.PrintStats`.
fn print_stats(p: &Progress) {
    let fields = [
        ("bytes_scanned", p.bytes_scanned),
        ("values_scanned", p.values_scanned),
        ("frames_scanned", p.frames_scanned),
        (
            "frames_skipped_search_filter",
            p.frames_skipped_search_filter,
        ),
        ("frames_skipped_meta_filter", p.frames_skipped_meta_filter),
        ("frames_skipped_data_filter", p.frames_skipped_data_filter),
        ("values_skipped_data_filter", p.values_skipped_data_filter),
        ("meta_bytes_loaded", p.meta_bytes_loaded),
        ("data_bytes_loaded", p.data_bytes_loaded),
        ("type_bytes_loaded", p.type_bytes_loaded),
    ];
    let body: Vec<String> = fields.iter().map(|(k, v)| format!("{k}:{v}")).collect();
    eprintln!("{{{}}}", body.join(","));
}

/// Runs `query` (one plain query) on `db` and writes its values with the
/// output flags (the shared body of Go's `ls`, `log` and `branch`).
pub fn query_to_output(
    db: &dyn Database,
    output: &outputflags::Flags,
    query: &str,
) -> Result<(), Error> {
    let ctx = new_context();
    let mut w = output.open(&ctx.sctx)?;
    let q = match db.query(&ctx, &superdb_compiler::srcfiles::plain(query)) {
        Ok(q) => q,
        Err(e) => {
            let _ = w.close();
            return Err(e.to_string().into());
        }
    };
    let (mut res, _) = copy_query(q, w.as_mut(), false);
    if let Err(e) = w.close()
        && res.is_ok()
    {
        res = Err(e);
    }
    res.map_err(Error::from)
}

/// Prints `s` and a newline to standard output unless `quiet`.
pub fn say(quiet: bool, s: impl AsRef<str>) {
    if !quiet {
        println!("{}", s.as_ref());
    }
}

/// Go's `plural.Slice(s, "s")`.
pub fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// Go's `fmt.Scanln(&input)` for one word: the word on the next line of
/// standard input, or Go's error.
pub fn scanln() -> Result<String, String> {
    use std::io::Read;
    // Read a byte at a time, as Go's Scanln does, so nothing after the
    // line is consumed.
    let mut line = Vec::new();
    let mut stdin = std::io::stdin().lock();
    let mut b = [0u8; 1];
    let mut eof = false;
    loop {
        match stdin.read(&mut b) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(_) if b[0] == b'\n' => break,
            Ok(_) => line.push(b[0]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    let text = String::from_utf8_lossy(&line);
    let text = text.trim_end_matches('\r');
    let mut words = text.split([' ', '\t']).filter(|w| !w.is_empty());
    match (words.next(), words.next()) {
        (None, _) if eof => Err("EOF".into()),
        (None, _) => Err("unexpected newline".into()),
        (Some(_), Some(_)) => Err("expected newline".into()),
        (Some(w), None) => Ok(w.to_string()),
    }
}

/// Go's confirmation prompt: prints `prompt` and accepts "y" or "yes".
pub fn confirm(prompt: &str) -> Result<(), String> {
    println!("{prompt}");
    let input = scanln()?.to_lowercase();
    if input == "y" || input == "yes" {
        return Ok(());
    }
    Err("operation canceled".into())
}

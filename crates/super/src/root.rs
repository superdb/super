//! The `super` command itself (Go's `cmd/super/root`): run a query over
//! files or standard input.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use superdb_compiler::parser;

use crate::charm::{self, Command, CommandRef, Error, Spec};
use crate::cli::{self, inputflags, outputflags, queryflags, runtimeflags};
use crate::goflag::FlagSet;
use crate::query::{self, Inputs};

pub fn spec() -> Spec {
    let mut s = Spec::new("super", Root::construct);
    s.usage = "super [options] <command> | super [ options ] [ -c query ] [ file ... ]";
    s.short = "process data with SuperSQL queries";
    s.hidden_flags = "cpuprofile,memprofile,trace";
    s.long = "\nSee https://superdb.org/command/super.html\n";
    s.internal_leaf = true;
    s.children = vec![
        crate::compile::spec(),
        crate::db::spec(),
        crate::dev::spec(),
        crate::packages::get_spec(),
        crate::packages::pkg_spec(),
    ];
    s
}

/// The root command (Go's `root.Command`).  Its children reach its
/// common flags through [`Root::cli`].
#[derive(Default)]
pub struct Root {
    pub cli: cli::Flags,
    canon: RefCell<Rc<Cell<bool>>>,
    stop_err: RefCell<Rc<Cell<bool>>>,
    input: RefCell<inputflags::Flags>,
    output: RefCell<outputflags::Flags>,
    query: RefCell<queryflags::Flags>,
    runtime: RefCell<runtimeflags::Flags>,
}

impl Root {
    fn construct(_parent: Option<&CommandRef>, fs: &mut FlagSet) -> Result<CommandRef, Error> {
        let mut c = Root::default();
        c.cli.set_flags(fs);
        Ok(Rc::new(c))
    }

    pub fn of(cmd: &CommandRef) -> &Root {
        cmd.as_any()
            .downcast_ref::<Root>()
            .expect("parent is the root command")
    }
}

impl Command for Root {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn set_leaf_flags(&self, fs: &mut FlagSet) {
        self.output.borrow_mut().set_flags(fs);
        self.input.borrow_mut().set_flags(fs);
        self.query.borrow_mut().set_flags(fs);
        self.runtime.borrow_mut().set_flags(fs);
        *self.canon.borrow_mut() =
            fs.bool_var("C", false, "display parsed AST in a textual format");
        *self.stop_err.borrow_mut() = fs.bool_var("e", true, "stop upon input errors");
    }

    fn run(&self, args: &[String]) -> Result<(), Error> {
        let query = self.query.borrow();
        let inputs = query.text.inputs();
        if self.canon.borrow().get() && inputs.is_empty() {
            return Err("query text must be specified (-c or -I) when using -C".into());
        }
        let (input, output, runtime) = (
            self.input.borrow(),
            self.output.borrow(),
            self.runtime.borrow(),
        );
        self.cli
            .init(&[&|| input.init(), &|| output.init(), &|| runtime.init()])?;
        if args.is_empty() && inputs.is_empty() {
            return Err(Error::NeedHelp);
        }
        let mut ast = parser::parse_files(&inputs).map_err(|e| e.to_string())?;
        if self.canon.borrow().get() {
            crate::terminal::print_text(&superdb_compiler::sfmt::ast(ast.parsed()));
            return Ok(());
        }
        superdb_packages::link(&mut ast).map_err(|e| e.to_string())?;
        let (paths, const_args) = split_args(args)?;
        if !paths.is_empty() {
            if ast.script().is_some() {
                return Err(
                    "file arguments cannot be used with a script of multiple statements".into(),
                );
            }
            ast.prepend_file_scan(&paths);
        }
        if let Some(a) = &const_args {
            ast.bind_args(a);
        }
        let qin = Inputs {
            reader_opts: input.reader_opts(),
            dynamic: input.dynamic.get(),
            static_: input.static_.get(),
            ignore_open_errors: !self.stop_err.borrow().get(),
        };
        if ast.script().is_some() {
            let sctx = superdb::Context::new();
            let mut out = output.open(&sctx)?;
            query::run_script(&ast, &qin, out.as_mut(), query.stats.get())?;
            return Ok(());
        }
        let sources = qin.sources();
        let main = query::compile(&ast, &qin, &sources)?;
        let sctx = superdb::Context::new();
        let mut out = output.open(&sctx)?;
        query::run(&main, &qin, &sources, out.as_mut(), query.stats.get())?;
        Ok(())
    }
}

/// Go's `splitArgs`: the input paths, and the strings of the `args`
/// constant, which follow "--" (`None` without "--").  If the only
/// argument after "--" is "-", the strings are the lines of standard
/// input, which then can't also be an input.
fn split_args(args: &[String]) -> Result<(Vec<String>, Option<Vec<String>>), String> {
    let Some(k) = args.iter().position(|a| a == "--") else {
        return Ok((args.to_vec(), None));
    };
    let (paths, rest) = (args[..k].to_vec(), args[k + 1..].to_vec());
    if !rest.iter().any(|a| a == "-") {
        return Ok((paths, Some(rest)));
    }
    if rest.len() != 1 {
        return Err("args from stdin (- after --) cannot be used with other args".into());
    }
    if paths.iter().any(|p| p == "-" || p == "stdio:stdin") {
        return Err("stdin cannot be both an input and the source of args (- after --)".into());
    }
    Ok((paths, Some(read_args(std::io::stdin())?)))
}

/// Go's `queryflags.ReadArgs`: the lines of `r`, as the line format reads
/// them (after a byte-order mark, if any).
pub fn read_args(r: impl std::io::Read + Send + 'static) -> Result<Vec<String>, String> {
    let sctx = superdb::Context::new();
    let input = superdb_sio::anyio::Input::from_reader(r);
    let opts = superdb_sio::anyio::ReaderOpts {
        format: "line".into(),
        ..Default::default()
    };
    let mut reader = superdb_sio::anyio::new_reader(&sctx, input, &opts)
        .map_err(|e| superdb_runtime::exec::sio_error(e).to_string())?;
    let mut args = Vec::new();
    loop {
        match reader.read() {
            Ok(Some(v)) => match &v {
                superdb::Value::String(s) => args.push(s.clone()),
                v => args.push(superdb::sup::format_value(v)),
            },
            Ok(None) => return Ok(args),
            Err(e) => return Err(superdb_runtime::exec::sio_error(e).to_string()),
        }
    }
}

/// Go's `charm.NoRun` for commands with only children.
pub fn no_run(args: &[String]) -> Result<(), Error> {
    charm::no_run(args)
}

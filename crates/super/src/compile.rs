//! `super compile` (Go's `cmd/super/compile`): show a query's AST or DAG.

use std::cell::Cell;
use std::rc::Rc;

use superdb::Value;
use superdb_compiler::ast::Marshal;
use superdb_compiler::compiler as comp;
use superdb_compiler::parser;
use superdb_compiler::srcfiles::Input;

use crate::charm::{Command, CommandRef, Error, Spec};
use crate::cli::{inputflags, outputflags, queryflags};
use crate::goflag::FlagSet;
use crate::query::Inputs;
use crate::root::Root;

/// Go's `compile.HiddenFlags`.
pub const HIDDEN_FLAGS: &str = "inputcap,framecap,noheader,rows,split,splitsize,unbuffered";

pub fn spec() -> Spec {
    let mut s = Spec::new("compile", Compile::construct);
    s.usage = "compile [ options ] query [file ...]";
    s.short = "compile a SuperSQL query for inspection and debugging";
    s.long = "\nSee https://superdb.org/command/compile.html\n";
    s.hidden_flags = HIDDEN_FLAGS;
    s
}

struct Compile {
    parent: CommandRef,
    shared: Shared,
}

impl Compile {
    fn construct(parent: Option<&CommandRef>, fs: &mut FlagSet) -> Result<CommandRef, Error> {
        let mut shared = Shared::default();
        shared.set_flags(fs);
        Ok(Rc::new(Compile {
            parent: parent.expect("compile has a parent").clone(),
            shared,
        }))
    }
}

impl Command for Compile {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn run(&self, args: &[String]) -> Result<(), Error> {
        let output = &self.shared.output;
        Root::of(&self.parent).cli.init(&[&|| output.init()])?;
        self.shared.run(args, None, false)
    }
}

/// The flags and logic of `super compile` (Go's `compile.Shared`).
#[derive(Default)]
pub struct Shared {
    pub output: outputflags::Flags,
    input: inputflags::Flags,
    query: queryflags::QueryTextFlags,
    dag: Rc<Cell<bool>>,
    optimize: Rc<Cell<bool>>,
    parallel: Rc<Cell<i64>>,
    as_query: Rc<Cell<bool>>,
}

impl Shared {
    /// Defines the flags (Go's `SetFlags`).
    pub fn set_flags(&mut self, fs: &mut FlagSet) {
        self.output.set_flags(fs);
        self.input.set_flags(fs);
        self.query.set_flags(fs);
        self.dag = fs.bool_var("dag", false, "display output as DAG (implied by -O or -P)");
        self.optimize = fs.bool_var("O", false, "display optimized DAG");
        self.parallel = fs.int_var("P", 0, "display parallelized DAG");
        self.as_query = fs.bool_var("C", false, "display DAG or AST as query text");
    }

    /// Go's `Shared.Run`.  `super db compile` passes the attached lake,
    /// `db`, a function that opens it (Go's `OpenDirect`), and
    /// `describe`.
    pub fn run(
        &self,
        args: &[String],
        db: Option<&dyn Fn() -> Result<superdb_db::Root, String>>,
        describe: bool,
    ) -> Result<(), Error> {
        let mut inputs = self.query.inputs();
        if inputs.is_empty() && args.is_empty() {
            return Err("no query specified".into());
        }
        let mut files = Vec::new();
        if let Some((first, rest)) = args.split_first() {
            inputs.push(Input::Plain {
                name: String::new(),
                text: first.clone(),
            });
            files = rest.to_vec();
        }
        let root = match db {
            Some(open) => Some(std::sync::Arc::new(open()?)),
            None => None,
        };
        let mut ast = parser::parse_files(&inputs).map_err(|e| e.to_string())?;
        let parallel = self.parallel.get();
        let optimize = self.optimize.get() || parallel > 0;
        let dag = self.dag.get() || optimize || describe;
        if !dag {
            if self.as_query.get() {
                crate::terminal::print_text(&superdb_compiler::sfmt::ast(ast.parsed()));
                return Ok(());
            }
            return self.write_value(ast.parsed().marshal());
        }
        superdb_packages::link(&mut ast).map_err(|e| e.to_string())?;
        if !files.is_empty() {
            ast.prepend_file_scan(&files);
        }
        let qin = Inputs {
            reader_opts: self.input.reader_opts(),
            dynamic: self.input.dynamic.get(),
            static_: self.input.static_.get(),
            ignore_open_errors: false,
        };
        let sources = qin.sources();
        let mut env = qin.compiler_env(&sources);
        if let Some(root) = root {
            // Go's environment here reads local files with the database
            // attached, and a type query may read either at compile time.
            let mut denv = superdb_db::exec::Environment::new(
                superdb_db::exec::Engine::Local,
                Some(root.clone()),
            );
            denv.reader_opts = qin.reader_opts.clone();
            denv.stream_stdin = true;
            denv.buffers = Some(sources.buffers());
            env.runtime = Some(comp::RuntimeEnvRef(std::sync::Arc::new(denv.runtime_env())));
            env.db = Some(comp::CatalogRef(root as std::sync::Arc<dyn comp::Catalog>));
        }
        let mut main = comp::analyze(&ast, &env, false).map_err(|e| e.to_string())?;
        if describe {
            let info = superdb_compiler::describe::analyze_dag(&main, &env)?;
            let val = superdb::marshal::marshal(&superdb::Context::new(), &info)
                .map_err(|e| e.to_string())?;
            return self.write_value(val);
        }
        if optimize {
            comp::optimize(&mut main, &env, parallel.max(0) as usize)?;
        }
        if self.as_query.get() {
            crate::terminal::print_text(&superdb_compiler::sfmt::dag(&main));
            return Ok(());
        }
        let val = main.to_value().map_err(|e| e.to_string())?;
        self.write_value(val)
    }

    /// Go's `writeValue`: writes one value with the output flags.
    fn write_value(&self, val: Value) -> Result<(), Error> {
        let sctx = superdb::Context::new();
        let mut out = self.output.open(&sctx)?;
        let res = out.write(&val);
        let close = out.close();
        res?;
        close?;
        Ok(())
    }
}

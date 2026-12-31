//! `super get` and `super pkg`, which manage installed SuperSQL packages.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use superdb_compiler::ast::ImportDecl;
use superdb_compiler::compiler as comp;
use superdb_compiler::parser::{self, Package};
use superdb_packages::{
    Cache, Constraint, GetOptions, Installer, Resolver, is_local_source, parse_spec, valid_name,
};

use crate::charm::{Command, CommandRef, Error, Spec};
use crate::goflag::FlagSet;
use crate::query::Inputs;
use crate::root::{Root, no_run};

pub fn get_spec() -> Spec {
    let mut s = Spec::new("get", Get::construct);
    s.usage = "get [ -u ] [ -link ] [ -as name ] source | get -u name[@version]";
    s.short = "install a SuperSQL package";
    s.long = "
The get command installs the package at source in the package cache in
$SUPER_HOME/packages (default ~/.super/packages).  The source may be a local
directory (a path beginning with /, ./, ../, or ~), a GitHub repository
(github.com/owner/repo[/subdir][@ref]), or a GitHub Gist
(gist.github.com/[user/]id[@revision]).  With -u and a package name instead of
a source, get reinstalls the package from the source it was installed from.

See https://superdb.org/command/get.html
";
    s
}

struct Get {
    parent: CommandRef,
    update: Rc<Cell<bool>>,
    link: Rc<Cell<bool>>,
    install_as: Rc<RefCell<String>>,
    quiet: Rc<Cell<bool>>,
}

impl Get {
    fn construct(parent: Option<&CommandRef>, fs: &mut FlagSet) -> Result<CommandRef, Error> {
        Ok(Rc::new(Get {
            parent: parent.expect("get has a parent").clone(),
            update: fs.bool_var(
                "u",
                false,
                "replace an installed version or reinstall a package by name",
            ),
            link: fs.bool_var(
                "link",
                false,
                "install a local package in place instead of copying it",
            ),
            install_as: fs.string_var(
                "as",
                "",
                "install under `name` instead of the name in the package's manifest",
            ),
            quiet: fs.bool_var("q", false, "quiet mode"),
        }))
    }
}

impl Command for Get {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn run(&self, args: &[String]) -> Result<(), Error> {
        Root::of(&self.parent).cli.init(&[])?;
        let [arg] = args else {
            return Err("get requires one argument: a package source".into());
        };
        let ctx = crate::db::new_context();
        let cache = Cache::open()?;
        let mut inst = Installer::new(cache.clone());
        inst.check = Some(Box::new(move |pkg| check(&cache, pkg)));
        let opts = GetOptions {
            update: self.update.get(),
            link: self.link.get(),
            install_as: self.install_as.borrow().clone(),
        };
        let e = if is_spec(arg) {
            if !opts.update {
                return Err(format!(
                    "{} is not a package source (a local path must begin with /, ./, ../, or ~, and -u reinstalls an installed package)",
                    superdb_sio::go_quote(arg.as_bytes())
                )
                .into());
            }
            if opts.link || !opts.install_as.is_empty() {
                return Err("-link and -as cannot be used to reinstall a package by name".into());
            }
            inst.update(&ctx, arg)?
        } else {
            inst.get(&ctx, arg, &opts)?
        };
        if !self.quiet.get() {
            if e.linked {
                println!("{e} linked to {}", e.path);
            } else {
                println!("{e} installed from {}", e.source);
            }
        }
        Ok(())
    }
}

/// Reports whether `arg` references an installed package (e.g., geo or geo@1)
/// rather than a source.
fn is_spec(arg: &str) -> bool {
    let name = arg.split('@').next().unwrap_or_default();
    !is_local_source(arg) && valid_name(name)
}

/// Compiles `pkg`, a package to be installed in `cache`, by compiling a query
/// that imports it.  The packages that it imports must be installed in
/// `cache`.
fn check(cache: &Cache, pkg: &Package) -> Result<(), String> {
    let mut ast =
        parser::parse_text(&format!("import {}\nvalues 1", pkg.name)).map_err(|e| e.to_string())?;
    let r = CheckResolver {
        pkg,
        installed: Resolver::new(Some(cache.clone())),
    };
    parser::link(&mut ast, &r).map_err(|e| e.to_string())?;
    let qin = Inputs::default();
    let env = qin.compiler_env(&qin.sources());
    comp::analyze(&ast, &env, false).map_err(|e| e.to_string())?;
    Ok(())
}

/// Resolves the package being checked and otherwise resolves installed
/// packages.
struct CheckResolver<'a> {
    pkg: &'a Package,
    installed: Resolver,
}

impl parser::Resolver for CheckResolver<'_> {
    fn resolve(&self, name: &str, constraints: &[String]) -> Result<Package, String> {
        if name == self.pkg.name {
            return Ok(self.pkg.clone());
        }
        self.installed.resolve(name, constraints)
    }

    fn resolve_path(&self, imp: &ImportDecl, dir: &str) -> Result<Package, String> {
        self.installed.resolve_path(imp, dir)
    }
}

pub fn pkg_spec() -> Spec {
    let mut s = Spec::new("pkg", Pkg::construct);
    s.usage = "pkg <sub-command> [options] [arguments...]";
    s.short = "manage installed SuperSQL packages";
    s.long = "\nSee https://superdb.org/command/pkg.html\n";
    let mut list = Spec::new("list", List::construct);
    list.usage = "list [name[@version]]";
    list.short = "list installed packages";
    list.long = "
The list command lists the installed versions of packages, optionally only
those matching name or name@version (e.g., geo@1).

See https://superdb.org/command/pkg.html#super-pkg-list
";
    let mut rm = Spec::new("rm", Rm::construct);
    rm.usage = "rm [ -q ] name[@version] ...";
    rm.short = "remove installed packages";
    rm.long = "
The rm command removes the installed versions of each package that match name
or name@version (e.g., geo for all versions, geo@1 for all 1.x.x versions, or
geo@1.2.3 for one).  The directory of a linked package isn't removed.

See https://superdb.org/command/pkg.html#super-pkg-rm
";
    s.children = vec![list, rm];
    s
}

struct Pkg {
    parent: CommandRef,
}

impl Pkg {
    fn construct(parent: Option<&CommandRef>, _fs: &mut FlagSet) -> Result<CommandRef, Error> {
        Ok(Rc::new(Pkg {
            parent: parent.expect("pkg has a parent").clone(),
        }))
    }

    fn root_of(cmd: &CommandRef) -> &Root {
        let pkg = cmd.as_any().downcast_ref::<Pkg>().expect("parent is pkg");
        Root::of(&pkg.parent)
    }
}

impl Command for Pkg {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn run(&self, args: &[String]) -> Result<(), Error> {
        no_run(args)
    }
}

struct List {
    parent: CommandRef,
}

impl List {
    fn construct(parent: Option<&CommandRef>, _fs: &mut FlagSet) -> Result<CommandRef, Error> {
        Ok(Rc::new(List {
            parent: parent.expect("list has a parent").clone(),
        }))
    }
}

impl Command for List {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn run(&self, args: &[String]) -> Result<(), Error> {
        Pkg::root_of(&self.parent).cli.init(&[])?;
        let spec: Option<(String, Constraint)> = match args {
            [] => None,
            [arg] => Some(parse_spec(arg)?),
            _ => return Err("too many arguments".into()),
        };
        let ix = Cache::open()?.load_index()?;
        let entries = match &spec {
            Some((name, c)) => ix.select(name, c),
            None => ix.entries().to_vec(),
        };
        // Names and versions are ASCII.
        let name_width = entries.iter().map(|e| e.name.len()).max().unwrap_or(0);
        let version_width = entries.iter().map(|e| e.version.len()).max().unwrap_or(0);
        for e in &entries {
            let note = if e.linked {
                " (linked)".to_string()
            } else if !e.sha.is_empty() {
                format!(" ({:.12})", e.sha)
            } else {
                String::new()
            };
            println!(
                "{:name_width$}  {:version_width$}  {}{note}",
                e.name, e.version, e.source
            );
        }
        Ok(())
    }
}

struct Rm {
    parent: CommandRef,
    quiet: Rc<Cell<bool>>,
}

impl Rm {
    fn construct(parent: Option<&CommandRef>, fs: &mut FlagSet) -> Result<CommandRef, Error> {
        Ok(Rc::new(Rm {
            parent: parent.expect("rm has a parent").clone(),
            quiet: fs.bool_var("q", false, "quiet mode"),
        }))
    }
}

impl Command for Rm {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn run(&self, args: &[String]) -> Result<(), Error> {
        Pkg::root_of(&self.parent).cli.init(&[])?;
        if args.is_empty() {
            return Err("rm requires at least one package name".into());
        }
        let ctx = crate::db::new_context();
        let inst = Installer::new(Cache::open()?);
        for arg in args {
            for e in inst.remove(&ctx, arg)? {
                if !self.quiet.get() {
                    println!("{e} removed");
                }
            }
        }
        Ok(())
    }
}

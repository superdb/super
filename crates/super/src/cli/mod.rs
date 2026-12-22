//! Flags shared by `super`'s commands (Go's `cli` and its subpackages).

pub mod auto;
pub mod inputflags;
pub mod outputflags;
pub mod queryflags;
pub mod runtimeflags;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::goflag::FlagSet;

/// The version `super -version` prints: the `git describe` of the
/// source, or `SUPER_VERSION` if set at build time (see build.rs), as
/// Go's Makefile stamps `cli.version`.
pub fn version() -> &'static str {
    env!("SUPER_BUILD_VERSION")
}

/// The flags every command has (Go's `cli.Flags`).  The profiling flags
/// are hidden and accepted but do nothing yet (port/DIVERGENCES.md).
#[derive(Default)]
pub struct Flags {
    show_version: Rc<Cell<bool>>,
    cpuprofile: Rc<RefCell<String>>,
    memprofile: Rc<RefCell<String>>,
    trace: Rc<RefCell<String>>,
}

impl Flags {
    /// Defines the flags (Go's `SetFlags`).
    pub fn set_flags(&mut self, fs: &mut FlagSet) {
        self.show_version = fs.bool_var("version", false, "print version and exit");
        self.cpuprofile = fs.string_var("cpuprofile", "", "write cpu profile to given file name");
        self.memprofile =
            fs.string_var("memprofile", "", "write memory profile to given file name");
        self.trace = fs.string_var("trace", "", "write trace to given file name");
    }

    /// Handles `-version` (printing the version and exiting) and returns
    /// the first error of `inits`, which are the `Init` methods of the
    /// command's other flags (Go's `Init`).
    pub fn init(&self, inits: &[&dyn Fn() -> Result<(), String>]) -> Result<(), String> {
        if self.show_version.get() {
            println!("Version: {}", version());
            std::process::exit(0);
        }
        let mut err = Ok(());
        for init in inits {
            let r = init();
            if err.is_ok() {
                err = r;
            }
        }
        if err.is_ok() {
            crate::signals::install();
        }
        err
    }
}

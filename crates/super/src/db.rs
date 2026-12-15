//! `super db` (Go's `cmd/super/db`), which is P4 in the port: a stub
//! that says it isn't supported yet.

use std::rc::Rc;

use crate::charm::{Command, CommandRef, Error, Spec};
use crate::goflag::FlagSet;

/// The spec of `super db`.
pub fn spec() -> Spec {
    let mut s = Spec::new("db", Db::construct);
    s.usage = "db <sub-command> [options] [arguments...]";
    s.short = "run database commands";
    s.long = "\nSee https://superdb.org/command/db.html\n";
    s
}

struct Db;

impl Db {
    fn construct(_parent: Option<&CommandRef>, _fs: &mut FlagSet) -> Result<CommandRef, Error> {
        Ok(Rc::new(Db))
    }
}

impl Command for Db {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    /// Every `super db` command line without flags ends here.  (A flag
    /// fails to parse first, since the stub defines none.)
    fn run(&self, _args: &[String]) -> Result<(), Error> {
        Err(crate::unsupported("super db").into())
    }
}

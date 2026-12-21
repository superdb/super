//! `super db compile` (Go's `cmd/super/db/compile`): `super compile` with
//! the attached lake, so `from` names its tables.

use std::rc::Rc;

use crate::charm::{Command, CommandRef, Error, Spec};
use crate::compile::Shared;
use crate::goflag::FlagSet;

use super::Db;

pub fn spec() -> Spec {
    let mut s = Spec::new("compile", DbCompile::construct);
    s.usage = "compile [ options ] spq|sql";
    s.short = "compile a database query for inspection and debugging";
    s.long = "
The \"super db compile\" command is just like the \"super compile\" command except 
it compiles the query for a database instead of a local file system.
The primary difference here is that \"from\" operators on a database work with data
stored in the database whereas \"from\" operators on file system work with local files.
In both cases, \"from\" can also retrieve data from HTTP APIs via URL.

See the \"super compile\" command help for further information.
";
    s.hidden_flags = crate::compile::HIDDEN_FLAGS;
    s
}

struct DbCompile {
    parent: CommandRef,
    shared: Shared,
    describe: Rc<std::cell::Cell<bool>>,
}

impl DbCompile {
    fn construct(parent: Option<&CommandRef>, fs: &mut FlagSet) -> Result<CommandRef, Error> {
        let mut shared = Shared::default();
        shared.set_flags(fs);
        let describe = fs.bool_var(
            "describe",
            false,
            "emit describe endpoint results for this query",
        );
        Ok(Rc::new(DbCompile {
            parent: parent.expect("compile has a parent").clone(),
            shared,
            describe,
        }))
    }
}

impl Command for DbCompile {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn run(&self, args: &[String]) -> Result<(), Error> {
        if args.len() > 1 {
            return Err("too many arguments".into());
        }
        let db = Db::of(&self.parent);
        let output = &self.shared.output;
        db.init(&[&|| output.init()])?;
        let open = || db.flags.open_direct();
        self.shared.run(args, Some(&open), self.describe.get())
    }
}

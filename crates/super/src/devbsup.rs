//! `super dev bsup` (Go's `cmd/super/dev/bsup`): dump a BSUP file's
//! metadata.  Not ported yet: the stub has Go's flags and help.

use std::rc::Rc;

use crate::charm::{Command, CommandRef, Error, Spec};
use crate::cli::outputflags;
use crate::dev::Dev;
use crate::goflag::FlagSet;

/// The spec of `super dev bsup`.
pub fn spec() -> Spec {
    let mut s = Spec::new("bsup", Bsup::construct);
    s.usage = "bsup uri";
    s.short = "dump BSUP metadata";
    s.long = "\nbsup decodes an input uri and emits the metadata sections in the format desired.";
    s
}

struct Bsup {
    parent: CommandRef,
    output: outputflags::Flags,
}

impl Bsup {
    fn construct(parent: Option<&CommandRef>, fs: &mut FlagSet) -> Result<CommandRef, Error> {
        let mut output = outputflags::Flags::default();
        output.set_flags(fs);
        fs.bool_var("headers", true, "emit file's headers");
        fs.bool_var(
            "locators",
            false,
            "emit a record for each vector in a column frame's locators section",
        );
        fs.bool_var(
            "locatorbytes",
            false,
            "dump the raw bytes of column frame locators sections to stdout",
        );
        fs.bool_var(
            "vectortypedefs",
            false,
            "emit column frame vector typedefs tables",
        );
        fs.bool_var("typedefs", false, "emit file's typedefs table");
        fs.bool_var("fused", false, "emit the fused types");
        fs.bool_var("zonemaps", false, "emit the zone maps in each super footer");
        fs.int_var("limit", 0, "cap number of values output");
        fs.int_var("framelimit", 0, "cap number of frames output");
        Ok(Rc::new(Bsup {
            parent: parent.expect("bsup has a parent").clone(),
            output,
        }))
    }
}

impl Command for Bsup {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn run(&self, _args: &[String]) -> Result<(), Error> {
        let output = &self.output;
        Dev::root_of(&self.parent).cli.init(&[&|| output.init()])?;
        Err(crate::unsupported("super dev bsup").into())
    }
}

//! `super dev` (Go's `cmd/super/dev`): development tools.

use std::rc::Rc;

use crate::charm::{Command, CommandRef, Error, Spec};
use crate::cli::outputflags;
use crate::goflag::FlagSet;
use crate::root::{Root, no_run};

/// The spec of `super dev` and its tools.
pub fn spec() -> Spec {
    let mut s = Spec::new("dev", Dev::construct);
    s.usage = "dev sub-command [arguments...]";
    s.short = "run specified development tool";
    s.long = "\ndev runs a development tool identified by the arguments. With no arguments it\nprints the list of known dev tools.";
    s.children = vec![crate::devbsup::spec(), vector_spec()];
    s
}

/// `super dev`, which only has children.
pub struct Dev {
    pub parent: CommandRef,
}

impl Dev {
    fn construct(parent: Option<&CommandRef>, _fs: &mut FlagSet) -> Result<CommandRef, Error> {
        Ok(Rc::new(Dev {
            parent: parent.expect("dev has a parent").clone(),
        }))
    }

    /// The root command above a `dev` command.
    pub fn root_of(cmd: &CommandRef) -> &Root {
        let dev = cmd.as_any().downcast_ref::<Dev>().expect("parent is dev");
        Root::of(&dev.parent)
    }
}

impl Command for Dev {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn run(&self, args: &[String]) -> Result<(), Error> {
        no_run(args)
    }
}

fn vector_spec() -> Spec {
    let mut s = Spec::new("vector", Vector::construct);
    s.usage = "vector sub-command [arguments...]";
    s.short = "run specified BSUP vector test";
    s.long = "\nvector runs various tests of the vector cache and runtime as specified by its sub-command.";
    let mut copy = Spec::new("copy", VectorTool::new_copy);
    copy.usage = "copy [flags] path";
    copy.short = "read a BSUP file and copy to the output through the vector cache";
    copy.long = "\nThe copy command reads BSUP vectors from\na BSUP storage objects (local files or s3 objects) and outputs\nthe reconstructed BSUP row data by exercising the vector cache.\n\nThis command is most useful for testing the BSUP vector cache.\n";
    let mut project = Spec::new("project", VectorTool::new_project);
    project.usage = "project [flags] path [field ...]";
    project.short = "read a BSUP file and run a projection as a test";
    project.long = "\nThe project command reads BSUP vectors from\nBSUP storage objects (local files or s3 objects) and outputs\nthe reconstructed BSUP row data as a projection of zero or more fields.\nIf no fields are specified, all the data is projected.\n\nThis command is most useful for testing the BSUP vector cache.\n";
    s.children = vec![copy, project];
    s
}

/// `super dev vector`, which only has children.
struct Vector {
    parent: CommandRef,
}

impl Vector {
    fn construct(parent: Option<&CommandRef>, _fs: &mut FlagSet) -> Result<CommandRef, Error> {
        Ok(Rc::new(Vector {
            parent: parent.expect("vector has a parent").clone(),
        }))
    }
}

impl Command for Vector {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn run(&self, args: &[String]) -> Result<(), Error> {
        no_run(args)
    }
}

/// `super dev vector copy` and `project`, which exercise Go's vector
/// cache.  The Rust port has no vector cache yet.
struct VectorTool {
    parent: CommandRef,
    name: &'static str,
    output: outputflags::Flags,
}

impl VectorTool {
    fn make(
        name: &'static str,
        parent: Option<&CommandRef>,
        fs: &mut FlagSet,
    ) -> Result<CommandRef, Error> {
        let mut output = outputflags::Flags::default();
        output.set_flags(fs);
        Ok(Rc::new(VectorTool {
            parent: parent.expect("tool has a parent").clone(),
            name,
            output,
        }))
    }
    fn new_copy(parent: Option<&CommandRef>, fs: &mut FlagSet) -> Result<CommandRef, Error> {
        VectorTool::make("copy", parent, fs)
    }
    fn new_project(parent: Option<&CommandRef>, fs: &mut FlagSet) -> Result<CommandRef, Error> {
        VectorTool::make("project", parent, fs)
    }
}

impl Command for VectorTool {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn run(&self, args: &[String]) -> Result<(), Error> {
        let vector = self
            .parent
            .as_any()
            .downcast_ref::<Vector>()
            .expect("parent is vector");
        let output = &self.output;
        Dev::root_of(&vector.parent)
            .cli
            .init(&[&|| output.init()])?;
        if self.name == "copy" && args.len() != 1 {
            return Err("must be run with a single path argument".into());
        }
        if self.name == "project" && args.len() < 2 {
            return Err(
                "must be run with a single path argument followed by one or more fields".into(),
            );
        }
        Err(crate::unsupported(&format!("super dev vector {}", self.name)).into())
    }
}

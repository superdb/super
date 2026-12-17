//! `super dev` (Go's `cmd/super/dev`): development tools.

use std::rc::Rc;
use std::sync::Arc;

use superdb::bsup::{Frame, FrameIter, ReadAt, Seekable};
use superdb_runtime::vio::Puller;
use superdb_vector::loader::FrameLoader;
use superdb_vector::{projection, vcache};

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

/// `super dev vector copy` and `project`, which read a BSUP file of
/// column frames through the frame loaders (`copy`) and the vector cache
/// (`project`).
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
        let path = std::path::Path::new(&args[0]);
        let open = || -> superdb::Result<Arc<dyn ReadAt>> {
            let f = std::fs::File::open(path)
                .map_err(|e| superdb::Error::Message(crate::goerr::file_error("open", path, &e)))?;
            Ok(Arc::new(f))
        };
        let (sctx, vecs) = if self.name == "copy" {
            copy_vectors(open().map_err(err)?)?
        } else {
            let paths: Vec<_> = args[1..].iter().map(|p| projection::dotted(p)).collect();
            let proj = projection::Projection::new(&paths);
            let object = vcache::Cache::new().fetch(&(), open).map_err(err)?;
            let vecs = object
                .loaders()
                .iter()
                .map(|l| l.load(&proj))
                .collect::<superdb::Result<Vec<_>>>()
                .map_err(err)?;
            (object.sctx().clone(), vecs)
        };
        let mut out = output.open(&sctx)?;
        let res = vecs.iter().try_for_each(|vec| {
            let vals = superdb_vector::to_values(vec).map_err(|e| e.to_string())?;
            out.write_batch(&vals)
        });
        let close = out.close();
        res?;
        close?;
        Ok(())
    }
}

fn err(e: superdb::Error) -> Error {
    e.to_string().into()
}

/// The vectors of `copy`: the values of each column frame of the file
/// `r`, loaded whole (Go's `runtime.NewProjection` with no paths).  Go
/// copies only the first frame (port/DIVERGENCES.md).
fn copy_vectors(r: Arc<dyn ReadAt>) -> Result<(superdb::Context, Vec<superdb_vector::Any>), Error> {
    let not_column = || Error::from("input not in BSUP column form");
    let sctx = superdb::Context::new();
    let mut frames = Seekable::new(r);
    let mut vecs = Vec::new();
    loop {
        let frame = frames.next_frame().map_err(err)?;
        let frame = match frame {
            Some(Frame::Column(f)) => f,
            None if !vecs.is_empty() => return Ok((sctx, vecs)),
            _ => return Err(not_column()),
        };
        let loader = FrameLoader::new(&sctx, frame).map_err(err)?;
        let mut puller = superdb_runtime::projection::Projection::new(loader, &[]);
        while let Some(vec) = puller.pull(false).map_err(|e| e.to_string())? {
            vecs.push(vec);
        }
    }
}

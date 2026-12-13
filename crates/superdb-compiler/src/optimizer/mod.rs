//! The optimizer.
//!
//! Go: `compiler/optimizer`.  Not ported yet: optimizing is a no-op.

use superdb_dag as dag;

use crate::compiler::Environment;

pub struct Optimizer<'a> {
    #[allow(dead_code)]
    env: &'a Environment,
}

impl<'a> Optimizer<'a> {
    pub fn new(env: &'a Environment) -> Optimizer<'a> {
        Optimizer { env }
    }

    pub fn optimize(&mut self, _main: &mut dag::Main) -> Result<(), String> {
        Ok(())
    }
}

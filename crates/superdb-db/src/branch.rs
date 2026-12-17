//! A branch of a table (Go's `db.Branch` in `db/branch.go`).
//!
//! This is the read side: a branch's config and its table.  The write
//! path (load, delete, delete-where, merge, revert and the commit loop)
//! comes with P4-3b as methods on [`Branch`].

use superdb_dag::Uuid;

use crate::branches;
use crate::table::Table;

/// A branch opened on its table (Go's `Branch`).
#[derive(Clone)]
pub struct Branch {
    /// The branch's config as of when it was opened.
    pub config: branches::Config,
    table: Table,
}

impl Branch {
    /// Go's `OpenBranch`.
    pub fn open(config: branches::Config, table: Table) -> Branch {
        Branch { config, table }
    }

    /// The branch's table.
    pub fn table(&self) -> &Table {
        &self.table
    }

    /// The branch's name.
    pub fn name(&self) -> &str {
        &self.config.name
    }

    /// The branch's commit when it was opened: the nil UUID for a new
    /// table's main branch until something is committed to it.
    pub fn commit(&self) -> Uuid {
        self.config.commit
    }
}

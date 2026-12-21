//! The meta scanners (Go's `runtime/op/metascanner.go`): `from :tables`,
//! `from :branches`, `from <table>:branches`, and, at a commit,
//! `from <table>:objects`, `:partitions`, `:log` and `:rawlog`.

use std::sync::Arc;

use superdb::Value;
use superdb_dag::Uuid;
use superdb_runtime::context::Context;
use superdb_runtime::error::{Error as RtError, Result as RtResult};
use superdb_runtime::vio::{BoxPuller, Puller, VecPuller};
use superdb_vector::{Any, DynamicValueBuilder};

use crate::error::{Error, Result};
use crate::root::Root;
use crate::table::package_marshaler;

use super::lister::{Lister, Pruner, Slicer};

/// The most values in a vector of a meta scan that streams (`:rawlog`).
const BATCH_VALUES: usize = 100;

/// A puller of `vals` (Go's `vio.NewPuller(sbuf.Dematerialize(...))`).
fn values_puller(sctx: &superdb::Context, vals: &[Value]) -> BoxPuller {
    let vecs = superdb_vector::from_values(sctx, vals)
        .into_iter()
        .collect();
    Box::new(VecPuller::new(vecs))
}

/// Go's `NewDBMetaScanner`.
pub(crate) fn db_meta_scanner(rctx: &Arc<Context>, root: &Root, meta: &str) -> Result<BoxPuller> {
    let sctx = &rctx.sctx;
    let vals = match meta {
        "tables" => root.batchify_tables(sctx)?,
        "branches" => root.batchify_branches(sctx)?,
        _ => {
            return Err(Error::other(format!(
                "unknown database metadata type: {}",
                go_quote(meta)
            )));
        }
    };
    Ok(values_puller(sctx, &vals))
}

/// Go's `NewTableMetaScanner`.
pub(crate) fn table_meta_scanner(
    rctx: &Arc<Context>,
    root: &Root,
    table: Uuid,
    meta: &str,
) -> Result<BoxPuller> {
    let t = root.open_table(table)?;
    let sctx = &rctx.sctx;
    match meta {
        "branches" => {
            let mut vals = Vec::new();
            t.batchify_branches(&package_marshaler(sctx), &mut vals)?;
            Ok(values_puller(sctx, &vals))
        }
        _ => Err(Error::other(format!(
            "unknown table metadata type: {}",
            go_quote(meta)
        ))),
    }
}

/// Go's `NewCommitMetaScanner`.
pub(crate) fn commit_meta_scanner(
    rctx: &Arc<Context>,
    root: &Root,
    table: Uuid,
    commit: Uuid,
    meta: &str,
    pruner: Option<Pruner>,
) -> Result<BoxPuller> {
    let t = root.open_table(table)?;
    let sctx = &rctx.sctx;
    match meta {
        "objects" => Ok(Box::new(Lister::new(rctx, &t, commit, pruner)?)),
        "partitions" => {
            let lister = Lister::new(rctx, &t, commit, pruner)?;
            Ok(Box::new(Slicer::new(rctx, Box::new(lister))))
        }
        "log" => {
            let mut vals = t.batchify_branch_tips(sctx)?;
            let mut log = t.open_commit_log(sctx, commit);
            while let Some(v) = log.read()? {
                vals.push(v);
            }
            Ok(values_puller(sctx, &vals))
        }
        "rawlog" => {
            let reader = t.open_commit_log_as_bsup(sctx.clone(), commit)?;
            Ok(Box::new(RawLog {
                sctx: sctx.clone(),
                reader: Some(reader),
            }))
        }
        _ => Err(Error::other(format!(
            "unknown commit metadata type: {}",
            go_quote(meta)
        ))),
    }
}

/// The values of a table's commit log as its BSUP holds them.
struct RawLog {
    sctx: superdb::Context,
    reader: Option<superdb::bsup::Reader<std::io::Cursor<Vec<u8>>>>,
}

impl Puller for RawLog {
    fn pull(&mut self, done: bool) -> RtResult<Option<Any>> {
        if done {
            self.reader = None;
        }
        let Some(reader) = &mut self.reader else {
            return Ok(None);
        };
        let mut b = DynamicValueBuilder::new();
        let mut n = 0;
        while n < BATCH_VALUES {
            match reader.next_value() {
                Ok(Some(v)) => {
                    b.write_value(&self.sctx, &v);
                    n += 1;
                }
                Ok(None) => {
                    self.reader = None;
                    break;
                }
                Err(e) => {
                    self.reader = None;
                    return Err(RtError::new(e.to_string()));
                }
            }
        }
        Ok((n > 0).then(|| b.build(&self.sctx)))
    }
}

/// Go's `%q` of a string.
fn go_quote(s: &str) -> String {
    superdb_sio::go_quote(s.as_bytes())
}

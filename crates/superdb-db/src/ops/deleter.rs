//! The deleter of a delete-where (Go's `runtime/op/deleter.go`) and the
//! load operator (Go's `runtime/op/load.go`).

use std::sync::Arc;

use superdb::Value;
use superdb::progress::Meter;
use superdb_dag::Uuid;
use superdb_runtime::bsupio::Pushdown;
use superdb_runtime::context::Context;
use superdb_runtime::error::Result as RtResult;
use superdb_runtime::exec::Deletes;
use superdb_runtime::vio::{BoxPuller, Puller};
use superdb_vector::{Any, from_values};

use crate::error::Error;
use crate::root::Root;
use crate::table::Table;

use super::lister::one_value;
use super::scanner::{Filter, new_scanner};

/// Go's `Deleter`: for each data object its parent (a lister) lists, it
/// scans the object for the values that the delete's filter doesn't
/// match (`keep`, the filter inverted), and if some values do match, it
/// returns the values to keep and adds the object to the query's
/// deletions, so the delete replaces the object with one of the kept
/// values.
pub(crate) struct Deleter {
    rctx: Arc<Context>,
    parent: Option<BoxPuller>,
    table: Table,
    keep: Option<Filter>,
    deletes: Arc<Deletes>,
    /// The query's meter, which the scans of the values kept count in.
    progress: Arc<Meter>,
    scanner: Option<BoxPuller>,
    done: bool,
    err: Option<superdb_runtime::Error>,
}

impl Deleter {
    /// Go's `NewDeleter`.
    pub(crate) fn new(
        rctx: &Arc<Context>,
        parent: Option<BoxPuller>,
        table: Table,
        keep: Option<Filter>,
        progress: Arc<Meter>,
        deletes: Arc<Deletes>,
    ) -> Deleter {
        Deleter {
            rctx: rctx.clone(),
            parent,
            table,
            keep,
            deletes,
            progress,
            scanner: None,
            done: false,
            err: None,
        }
    }

    /// Go's `nextDeletion`: a scanner of the values to keep of the next
    /// object with values to delete, if any.
    fn next_deletion(&mut self) -> RtResult<Option<BoxPuller>> {
        loop {
            let Some(parent) = &mut self.parent else {
                return Ok(None);
            };
            let Some(vec) = parent.pull(false)? else {
                return Ok(None);
            };
            let val = one_value(&vec, "Deleter")?;
            if !self.has_deletes(&val)? {
                continue;
            }
            let (scanner, object) = self.scanner(&val, &self.progress)?;
            self.deletes.add(object.id);
            return Ok(Some(scanner));
        }
    }

    /// Go's `newScanner` of `val` that counts in `progress`.
    fn scanner(
        &self,
        val: &Value,
        progress: &Arc<Meter>,
    ) -> RtResult<(BoxPuller, crate::data::Object)> {
        new_scanner(
            &self.rctx,
            &self.table,
            &Pushdown {
                progress: progress.clone(),
                ..Pushdown::default()
            },
            self.keep.as_ref(),
            val,
        )
    }

    /// Go's `hasDeletes`: whether the filter matches any value of the
    /// object `val`, i.e., fewer values are kept than it has.
    fn has_deletes(&self, val: &Value) -> RtResult<bool> {
        // A meter of its own, so the query's stats aren't inflated.
        let (mut scanner, object) = self.scanner(val, &Arc::default())?;
        let mut count = 0u64;
        while let Some(vec) = scanner.pull(false)? {
            count += u64::from(vec.len());
        }
        Ok(count != object.count)
    }

    fn next(&mut self) -> RtResult<Option<Any>> {
        loop {
            if self.scanner.is_none() {
                match self.next_deletion()? {
                    Some(s) => self.scanner = Some(s),
                    None => return Ok(None),
                }
            }
            match self.scanner.as_mut().expect("a scanner").pull(false)? {
                Some(vec) => return Ok(Some(vec)),
                None => self.scanner = None,
            }
        }
    }
}

impl Puller for Deleter {
    fn pull(&mut self, done: bool) -> RtResult<Option<Any>> {
        if self.done {
            return match &self.err {
                Some(e) => Err(e.clone()),
                None => Ok(None),
            };
        }
        if done {
            if let Some(mut s) = self.scanner.take() {
                self.err = s.pull(true).err();
            }
            self.done = true;
            return match &self.err {
                Some(e) => Err(e.clone()),
                None => Ok(None),
            };
        }
        let r = self.next();
        match &r {
            Ok(Some(_)) => {}
            Ok(None) => self.done = true,
            Err(e) => {
                self.done = true;
                self.err = Some(e.clone());
            }
        }
        r
    }
}

/// Go's `Load`: it loads the values its parent pulls into a branch of a
/// table and returns the new commit's ID as bytes.
pub(crate) struct Load {
    rctx: Arc<Context>,
    root: Arc<Root>,
    parent: BoxPuller,
    table: Uuid,
    branch: String,
    author: String,
    message: String,
    meta: String,
    done: bool,
}

impl Load {
    /// Go's `NewLoad`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        rctx: &Arc<Context>,
        root: Arc<Root>,
        parent: BoxPuller,
        table: Uuid,
        branch: &str,
        author: &str,
        message: &str,
        meta: &str,
    ) -> Load {
        Load {
            rctx: rctx.clone(),
            root,
            parent,
            table,
            branch: branch.to_string(),
            author: author.to_string(),
            message: message.to_string(),
            meta: meta.to_string(),
            done: false,
        }
    }

    fn load(&mut self) -> crate::error::Result<Uuid> {
        if self.branch.is_empty() {
            self.branch = "main".into();
        }
        let table = self.root.open_table(self.table)?;
        let branch = table.open_branch_by_name(&self.branch)?;
        // Changes the query made to other tables (e.g., with put) are
        // committed first so the loaded data never refers to them before
        // they're committed.
        let rctx = self.rctx.clone();
        let mut flush = || rctx.flush().map_err(Error::from);
        branch.load_with_pre_commit(
            &self.rctx,
            &mut self.parent,
            &self.author,
            &self.message,
            &self.meta,
            Some(&mut flush),
        )
    }
}

impl Puller for Load {
    fn pull(&mut self, done: bool) -> RtResult<Option<Any>> {
        if self.done {
            self.done = false;
            return Ok(None);
        }
        if done {
            self.parent.pull(true)?;
            return Ok(None);
        }
        self.done = true;
        let commit = self.load()?;
        let val = Value::Bytes(commit.0.to_vec());
        Ok(from_values(&self.rctx.sctx, &[val]))
    }
}

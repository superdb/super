//! The file scan (Go's `runtime/op/filescan.go`).
//!
//! Go's scan can hand out several concurrent pullers that share the
//! files being read; this one has a single puller, which is what Go's
//! `Pull` uses.  Concurrent pullers come with the parallel scans.

use std::sync::Arc;

use superdb_vector::Any;

use crate::bsupio::Pushdown;
use crate::context::Context;
use crate::error::Result;
use crate::exec::Environment;
use crate::vio::{BoxPuller, Puller};

/// Reads `paths` once for each value its parent returns (Go's
/// `FileScan`).  With no parent in the DAG, rungen gives it a parent of
/// one null value, so it reads the files once.
pub struct FileScan {
    rctx: Arc<Context>,
    env: Arc<Environment>,
    parent: BoxPuller,
    paths: Vec<String>,
    formats: Vec<String>,
    /// The CSV delimiter, if not empty.
    delim: String,
    /// What the query needs of the files (Go's pushdown).
    pushdown: Pushdown,

    current: Option<BoxPuller>,
    eos: bool,
    input_values_remaining: usize,
    next_path: usize,
}

impl FileScan {
    /// Go's `NewFileScan`.
    pub fn new(
        rctx: &Arc<Context>,
        env: Arc<Environment>,
        parent: BoxPuller,
        paths: Vec<String>,
        formats: Vec<String>,
        delim: String,
        pushdown: Pushdown,
    ) -> FileScan {
        FileScan {
            rctx: rctx.clone(),
            env,
            parent,
            paths,
            formats,
            delim,
            pushdown,
            current: None,
            eos: false,
            input_values_remaining: 0,
            next_path: 0,
        }
    }

    /// Go's `FileScan.done`, for a single puller: resets the scan, telling
    /// the parent to stop if it hasn't ended.
    fn done(&mut self) -> Result<()> {
        self.current = None;
        let res = if !self.eos {
            self.parent.pull(true).map(|_| ())
        } else {
            Ok(())
        };
        self.eos = false;
        self.input_values_remaining = 0;
        // Go's done doesn't reset nextPath, so after a stop partway
        // through the paths, its next stream starts at the path where the
        // last one stopped.  Starting over is what a new stream needs.
        // (Unreachable in P1: only a subquery reuses a scan.)
        self.next_path = 0;
        res
    }

    /// Go's `nextFile`: opens the next path, pulling the parent for the
    /// next value when the paths run out.  Returns false at the end of the
    /// parent.
    fn next_file(&mut self) -> Result<bool> {
        if self.eos {
            return Ok(false);
        }
        loop {
            while self.input_values_remaining == 0 {
                match self.parent.pull(false) {
                    Ok(Some(vec)) => self.input_values_remaining = vec.len() as usize,
                    Ok(None) => {
                        self.eos = true;
                        return Ok(false);
                    }
                    Err(err) => {
                        self.eos = true;
                        return Err(err);
                    }
                }
            }
            if self.open_next_path()? {
                return Ok(true);
            }
            self.input_values_remaining -= 1;
            self.next_path = 0;
        }
    }

    /// Go's `openNextPath`.  With the environment's
    /// `ignore_open_errors` (`super -e=false`), a path that can't be
    /// opened is reported on standard error and skipped.
    fn open_next_path(&mut self) -> Result<bool> {
        while self.next_path < self.paths.len() {
            let path = &self.paths[self.next_path];
            let format = self
                .formats
                .get(self.next_path)
                .map(String::as_str)
                .unwrap_or("auto");
            self.next_path += 1;
            match self
                .env
                .open_pushdown(&self.rctx, path, format, &self.delim, &self.pushdown)
            {
                Ok(p) => {
                    self.current = Some(p);
                    return Ok(true);
                }
                Err(err) if self.env.ignore_open_errors => eprintln!("{err}"),
                Err(err) => return Err(err),
            }
        }
        Ok(false)
    }
}

impl Puller for FileScan {
    /// Go's `concurrentPuller.Pull`.
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.done()?;
            return Ok(None);
        }
        loop {
            self.rctx.err()?;
            if let Some(current) = &mut self.current
                && let Some(vec) = current.pull(false)?
            {
                return Ok(Some(vec));
            }
            self.current = None;
            if !self.next_file()? {
                self.done()?;
                return Ok(None);
            }
        }
    }
}

//! Running a query (Go's `runtime/exec`): the environment a query reads
//! its inputs from, and [`Query`], which builds a compiled DAG and pulls
//! its outputs.
//!
//! Go's environment opens inputs through `anyio`, which detects the
//! format of an input when it isn't given.  This one reads SUP and JSON,
//! detecting them as Go does, and reports any other format as
//! unsupported.  It reads an input whole when it opens it, where Go
//! streams it.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use superdb::Value;
use superdb_dag::Main;
use superdb_sio::jsonio;
use superdb_vector::{Any, DynamicValueBuilder};

use crate::context::{Context, unsupported_error};
use crate::error::{Error, Result};
use crate::op::{Mux, Outputs};
use crate::rungen::Builder;
use crate::vio::{BoxPuller, Puller};

/// The number of values in a batch read from SUP (Go's
/// `sbuf.PullerBatchValues`).
const BATCH_VALUES: usize = 100;

const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";

/// Where a query's inputs come from (Go's `exec.Environment`).  An input
/// is either a source added with [`Environment::add_source`] (e.g.,
/// "stdio:stdin") or a local file.
#[derive(Default)]
pub struct Environment {
    sources: HashMap<String, Arc<Vec<u8>>>,
}

impl Environment {
    /// Returns an environment with no sources but local files.
    pub fn new() -> Environment {
        Environment::default()
    }

    /// Makes `path` read `bytes` (as Go's in-memory `storage` sources do
    /// for "stdio:stdin" in the ztests).
    pub fn add_source(&mut self, path: &str, bytes: Vec<u8>) {
        self.sources.insert(path.to_string(), Arc::new(bytes));
    }

    /// Opens `path` as a reader of `format` (Go's `Environment.Open`).
    /// Errors, whether from opening or later from reading, are prefixed
    /// with the path.
    pub fn open(&self, rctx: &Arc<Context>, path: &str, format: &str) -> Result<BoxPuller> {
        let path = if path == "-" { "stdio:stdin" } else { path };
        self.open_reader(rctx, path, format)
            .map(|r| Box::new(ErrorPrefix::new(r, path)) as BoxPuller)
            .map_err(|e| e.prefixed(path))
    }

    fn open_reader(&self, rctx: &Arc<Context>, path: &str, format: &str) -> Result<BoxPuller> {
        let bytes = match self.sources.get(path) {
            Some(b) => b.clone(),
            None => Arc::new(std::fs::read(path)?),
        };
        new_reader(rctx, &bytes, format)
    }
}

/// Go's `anyio.NewReader`, for SUP and JSON.
fn new_reader(rctx: &Arc<Context>, bytes: &[u8], format: &str) -> Result<BoxPuller> {
    if format.is_empty() {
        return Err(Error::new("file format required"));
    }
    if bytes.starts_with(&[0x1f, 0x8b]) {
        return Err(unsupported_error("gzip input"));
    }
    let skip_bom = |b: &[u8]| -> usize {
        if b.starts_with(UTF8_BOM) {
            UTF8_BOM.len()
        } else {
            0
        }
    };
    match format {
        "sup" => Ok(read_sup(rctx, &bytes[skip_bom(bytes)..])),
        "json" => Ok(read_json(rctx, &bytes[skip_bom(bytes)..])),
        "auto" => detect(rctx, bytes),
        "arrows" | "bsup" | "csv" | "line" | "parquet" | "tsv" | "zeek" => {
            Err(unsupported_error(&format!("{format} input")))
        }
        _ => Err(Error::new(format!("no such format: \"{format}\""))),
    }
}

/// Go's format detection, which tries bsup, parquet, arrows, zeek, JSON,
/// SUP, CSV and TSV in that order.  Inputs that could be any format other
/// than JSON or SUP are reported as unsupported: binary inputs (the
/// binary formats come first in Go's order), inputs starting with "#"
/// (which might be zeek), and inputs that are neither JSON nor SUP (which
/// might be CSV or TSV, or else get Go's "format detection error").  An
/// empty input matches zeek in Go and reads as no values.
fn detect(rctx: &Arc<Context>, bytes: &[u8]) -> Result<BoxPuller> {
    if bytes.is_empty() {
        return Ok(Box::new(ValuesReader::new(rctx, Vec::new(), None)));
    }
    if std::str::from_utf8(bytes).is_err() {
        return Err(unsupported_error("input format detection of binary input"));
    }
    let bytes = &bytes[if bytes.starts_with(UTF8_BOM) {
        UTF8_BOM.len()
    } else {
        0
    }..];
    if bytes.first() == Some(&b'#') {
        return Err(unsupported_error("input format detection (zeek)"));
    }
    if is_json_stream(bytes, 10) {
        return Ok(read_json(rctx, bytes));
    }
    // Go's match(supio.NewReader(...), "sup", 1).
    let sctx = superdb::Context::new();
    if superdb::sup::Reader::new(&sctx, bytes).read().is_ok() {
        return Ok(read_sup(rctx, bytes));
    }
    Err(unsupported_error(
        "input format detection (not JSON or SUP)",
    ))
}

/// Go's `isJSONStream`: whether the first `want` values of `bytes` (or
/// all of them, if fewer) are JSON.
fn is_json_stream(bytes: &[u8], want: usize) -> bool {
    let mut r = jsonio::ValReader::new(bytes);
    for _ in 0..want {
        match r.next() {
            Ok(Some(_)) => {}
            Ok(None) => return true,
            Err(_) => return false,
        }
    }
    true
}

fn read_sup(rctx: &Arc<Context>, bytes: &[u8]) -> BoxPuller {
    // Read in the query's context, as Go does, so the named types the
    // input defines are bound there (e.g., for typename).
    let sctx = rctx.sctx.clone();
    let mut values = Vec::new();
    let mut err = None;
    for v in superdb::sup::Reader::new(&sctx, bytes) {
        match v {
            Ok(v) => values.push(v),
            Err(e) => {
                err = Some(Error::from(e));
                break;
            }
        }
    }
    Box::new(ValuesReader::new(rctx, values, err).with_sctx(sctx))
}

fn read_json(rctx: &Arc<Context>, bytes: &[u8]) -> BoxPuller {
    let mut r = jsonio::Reader::new(bytes, 0, jsonio::ReaderOpts::default());
    let mut values = Vec::new();
    let mut err = None;
    loop {
        match r.pull() {
            Ok(Some(batch)) => values.extend(batch),
            Ok(None) => break,
            Err(e) => {
                err = Some(Error::new(e.to_string()));
                break;
            }
        }
    }
    let sctx = r.context().clone();
    Box::new(ValuesReader::new(rctx, values, err).with_sctx(sctx))
}

/// A puller of values read from an input, in batches, followed by the
/// error that ended the input, if any (Go's `sbuf.Dematerializer` over a
/// reader).  Unlike Go's, it returns the values before an error rather
/// than dropping the batch they're in.
struct ValuesReader {
    rctx: Arc<Context>,
    /// The context of the values' types.
    sctx: superdb::Context,
    values: VecDeque<Value>,
    err: Option<Error>,
}

impl ValuesReader {
    fn new(rctx: &Arc<Context>, values: Vec<Value>, err: Option<Error>) -> ValuesReader {
        ValuesReader {
            rctx: rctx.clone(),
            sctx: rctx.sctx.clone(),
            values: values.into(),
            err,
        }
    }

    fn with_sctx(mut self, sctx: superdb::Context) -> ValuesReader {
        self.sctx = sctx;
        self
    }
}

impl Puller for ValuesReader {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.values.clear();
            self.err = None;
            return Ok(None);
        }
        if self.values.is_empty() {
            return match self.err.take() {
                Some(err) => Err(err),
                None => Ok(None),
            };
        }
        let n = self.values.len().min(BATCH_VALUES);
        let mut b = DynamicValueBuilder::new();
        for v in self.values.drain(..n) {
            b.write_value(&self.sctx, &v);
        }
        // write_value translates types from self.sctx; build in the query's.
        Ok(Some(b.build(&self.rctx.sctx)))
    }
}

/// Prefixes a puller's errors with a path (Go's
/// `errorPrefixConcurrentPuller`).
struct ErrorPrefix {
    puller: BoxPuller,
    prefix: String,
}

impl ErrorPrefix {
    fn new(puller: BoxPuller, prefix: &str) -> ErrorPrefix {
        ErrorPrefix {
            puller,
            prefix: prefix.to_string(),
        }
    }
}

impl Puller for ErrorPrefix {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        self.puller.pull(done).map_err(|e| e.prefixed(&self.prefix))
    }
}

/// A running query (Go's `exec.Query`): it builds a compiled DAG and
/// returns the query's outputs from its mux, each a labeled vector or a
/// labeled end of channel (see [`Mux`]).
pub struct Query {
    rctx: Arc<Context>,
    mux: Mux,
}

impl Query {
    /// Builds `main` to run in `rctx`, reading inputs from `env`.
    pub fn new(rctx: &Arc<Context>, env: Arc<Environment>, main: &Main) -> Result<Query> {
        let outputs = Arc::new(Outputs::new());
        let mut b = Builder::new(rctx, env, outputs.clone());
        let leaves = b.build(main)?;
        Ok(Query {
            rctx: rctx.clone(),
            mux: Mux::new(rctx, outputs, leaves),
        })
    }
}

impl Puller for Query {
    /// Returns the next output.  `pull(true)` stops the query by canceling
    /// it, as Go's `Query.Pull` does.  A query that reached a part of the
    /// runtime not ported yet fails (see [`Context::unsupported`]) and is
    /// canceled, so its threads stop.
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.rctx.cancel();
        }
        let res = self.mux.pull(done);
        if let Err(err) = self.rctx.check_unsupported() {
            self.rctx.cancel();
            return Err(err);
        }
        res
    }
}

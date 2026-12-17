//! Queries (Go's `handleQuery` and `handleQueryStatus`).
//!
//! A query compiles and runs on a thread of its own, which pulls its
//! results and hands them to a second thread that writes them, with a
//! progress report every second (Go's goroutine and select loop).  The
//! written bytes reach the response through a channel.  An error before
//! the query starts is an error response; one after is a `QueryError`
//! control message in the results (with `ctrl=true`) and is kept for
//! `/query/status/{id}`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use superdb_client::api;
use superdb_client::queryio;
use superdb_compiler::compiler as comp;
use superdb_compiler::parser::AST;
use superdb_db::compiler::Query;
use superdb_db::database::Progress;
use superdb_runtime::context::Context;
use superdb_vector::{Any, unlabel};

use crate::Core;
use crate::body::ChanWriter;
use crate::handlers::{parse, tri};
use crate::request::{Request, Writer};
use crate::srverr::{Error, Kind};

/// How often a running query reports its progress (Go's
/// `queryStatsInterval`).
const STATS_INTERVAL: Duration = Duration::from_secs(1);

/// How long a query's status stays after it ends, for late requests of
/// it (Go's ten seconds).
const STATUS_LINGER: Duration = Duration::from_secs(10);

/// A query's status (Go's `queryStatus`): done, and its error if it
/// failed after it started.
pub(crate) struct QueryStatus {
    done: tokio::sync::watch::Sender<bool>,
    error: Mutex<String>,
}

impl Core {
    /// Go's `newQueryStatus`.
    fn new_query_status(self: &Arc<Core>, id: &str) -> Arc<QueryStatus> {
        let q = Arc::new(QueryStatus {
            done: tokio::sync::watch::channel(false).0,
            error: Mutex::new(String::new()),
        });
        self.running_queries
            .lock()
            .unwrap()
            .insert(id.to_string(), q.clone());
        q
    }

    /// Go's `queryStatus.Done`: marks the query done and forgets it a
    /// little later.
    fn query_done(self: &Arc<Core>, id: &str, q: &QueryStatus, rt: &tokio::runtime::Handle) {
        q.done.send_replace(true);
        let (c, id) = (self.clone(), id.to_string());
        rt.spawn(async move {
            tokio::time::sleep(STATUS_LINGER).await;
            c.running_queries.lock().unwrap().remove(&id);
        });
    }
}

pub(crate) async fn handle_query_status(c: Arc<Core>, w: Writer, r: Request) -> Response {
    let id = tri!(r.string_from_path(&w, "requestID"));
    let q = c.running_queries.lock().unwrap().get(&id).cloned();
    let Some(q) = q else {
        return w.error(Error::invalid("query not found"));
    };
    let mut rx = q.done.subscribe();
    let _ = rx.wait_for(|done| *done).await;
    let error = q.error.lock().unwrap().clone();
    w.respond(StatusCode::OK, &api::QueryError { error })
}

/// What the query's thread says before the results.
enum Start {
    /// The query failed before it started.
    Failed(Error),
    /// The query started.
    Started,
}

pub(crate) async fn handle_query(c: Arc<Core>, w: Writer, mut r: Request) -> Response {
    let req: api::QueryRequest = tri!(r.unmarshal(&w).await);
    r.logger
        .debug("Running Query", &[("query", req.query.clone().into())]);
    let ctrl = tri!(r.bool_from_query(&w, "ctrl"));
    let (start_tx, start_rx) = tokio::sync::oneshot::channel();
    let (body_tx, mut body_rx) = tokio::sync::mpsc::channel::<Bytes>(8);
    let rt = tokio::runtime::Handle::current();
    // The query's thread gets the runtime context but not the request's
    // (w.ctx), which this handler and then the response body hold, so a
    // client that goes away (dropping them) cancels the query.
    let job = QueryJob {
        c: c.clone(),
        rctx: w.rctx().clone(),
        logger: w.logger.clone(),
        format: w.format.clone(),
        id: r.id.clone(),
    };
    c.spawn_thread("super-query", move || {
        let res = crate::router::catch_panic(|| {
            run_query(&job, req, ctrl, start_tx, body_tx, &rt);
        });
        if let Err(p) = res {
            crate::router::log_panic(&job.c.logger, &job.id, &p);
        }
    });
    match start_rx.await {
        Ok(Start::Started) => {}
        Ok(Start::Failed(e)) => return w.error(e),
        // The query's thread panicked (and logged it) or didn't start.
        Err(_) => return w.empty(StatusCode::OK),
    }
    // Go sets the Content-Type when the results are first written, so a
    // query that writes nothing has none.
    let mut first = match body_rx.recv().await {
        Some(first) => first,
        None => {
            let mut res = w.empty(StatusCode::OK);
            *res.status_mut() = StatusCode::OK;
            return res;
        }
    };
    // Go's net/http buffers the first BUFFER_BEFORE_CHUNKING bytes of a
    // response, so one that ends within them has a Content-Length and
    // isn't chunked, unless the handler flushes, as Go's query writer
    // does after each control message (which only BSUP has).
    let mut ended = false;
    if !(ctrl && w.format == "bsup") {
        let mut buf = first.to_vec();
        while buf.len() <= BUFFER_BEFORE_CHUNKING {
            match body_rx.recv().await {
                Some(b) => buf.extend_from_slice(&b),
                None => {
                    ended = true;
                    break;
                }
            }
        }
        first = Bytes::from(buf);
    }
    let mut res = match ended {
        true => {
            let mut res = w.response(StatusCode::OK, Body::from(first));
            if let Ok(t) = api::format_to_media_type(&w.format) {
                res.headers_mut()
                    .insert("content-type", HeaderValue::from_static(t));
            }
            res
        }
        false => {
            // The stream holds the request's context, so a client that
            // goes away (dropping the stream) cancels the query.
            let ctx = w.ctx.clone();
            let rest = futures_util::stream::unfold((body_rx, ctx), |(mut rx, ctx)| async move {
                rx.recv()
                    .await
                    .map(|b| (Ok::<_, std::io::Error>(b), (rx, ctx)))
            });
            let stream = futures_util::StreamExt::chain(
                futures_util::stream::once(async move { Ok(first) }),
                rest,
            );
            let mut res = w.response(StatusCode::OK, Body::from_stream(stream));
            if let Ok(t) = api::format_to_media_type(&w.format) {
                res.headers_mut()
                    .insert("content-type", HeaderValue::from_static(t));
            }
            res
        }
    };
    // The caller's headers; the status is always OK once a query starts.
    *res.status_mut() = StatusCode::OK;
    res
}

/// Go's net/http `bufferBeforeChunkingSize`.
const BUFFER_BEFORE_CHUNKING: usize = 2048;

/// Compiles `ast` as Go's `runtime.CompileQueryForDB`: a script runs as
/// one (its statements compile as they run); any other query is
/// analyzed, optimized and built here, so that its compilation errors
/// stay a list (for the response's `compilation_errors`).  The flag says
/// whether the query may write to the lake: a script's statements may,
/// and so may a query with a `load`.
fn compile(c: &Core, rctx: &Arc<Context>, ast: &AST) -> Result<(Box<dyn Query>, bool), Error> {
    if ast.script().is_some() {
        let q = c.compiler().new_query(rctx, ast, 0).map_err(Error::from)?;
        return Ok((q, true));
    }
    let env = c.compiler.env().compiler_env();
    let mut main = comp::analyze(ast, &env, false).map_err(|list| {
        // Go's "query text is missing" is a plain error, not a list.
        if list.0.len() == 1 && list.0[0].pos < 0 {
            Error::other(list.to_string())
        } else {
            Error::from(list)
        }
    })?;
    comp::optimize(&mut main, &env, superdb_db::exec::default_parallelism())
        .map_err(Error::other)?;
    // Each operator of the DAG's SUP has its kind (Go's DAG marshaling).
    let writes = main.to_value().map_or(true, |v| {
        superdb::sup::format_value(&v).contains(r#"kind:"LoadOp""#)
    });
    Ok((Box::new(c.compiler.build(rctx, &main)?), writes))
}

/// Why the writer stopped.
enum Msg {
    Vec(Any),
    End(Progress),
    Err(String),
}

/// What a query's thread needs of its request.
struct QueryJob {
    c: Arc<Core>,
    rctx: Arc<Context>,
    logger: crate::Logger,
    format: String,
    id: String,
}

fn run_query(
    job: &QueryJob,
    req: api::QueryRequest,
    ctrl: bool,
    start: tokio::sync::oneshot::Sender<Start>,
    body: tokio::sync::mpsc::Sender<Bytes>,
    rt: &tokio::runtime::Handle,
) {
    let c = &job.c;
    // Counted as a lake operation while it compiles, and while it runs if
    // it writes, so shutdown waits for its writes to finish or roll back.
    let guard = c.job_guard();
    let (q, writes, mut writer) = match prepare(job, req, ctrl, body) {
        Ok(ready) => ready,
        Err(e) => {
            let _ = start.send(Start::Failed(e.with_kind(Kind::Invalid)));
            return;
        }
    };
    if !writes {
        drop(guard);
    }
    let status = c.new_query_status(&job.id);
    let _ = start.send(Start::Started);
    if let Err(e) = stream(&job.logger, &job.rctx, q, &mut writer) {
        writer.write_error(&e);
        *status.error.lock().unwrap() = e;
    }
    c.query_done(&job.id, &status, rt);
    let _ = writer.close();
}

/// Parses and compiles the query and makes the writer of its results.
/// The flag says whether the query may write to the lake.
fn prepare(
    job: &QueryJob,
    req: api::QueryRequest,
    ctrl: bool,
    body: tokio::sync::mpsc::Sender<Bytes>,
) -> Result<(Box<dyn Query>, bool, queryio::Writer<'static>), Error> {
    let mut ast = parse(&req.query)?;
    if let Some(args) = &req.args {
        ast.bind_args(args);
    }
    let (q, writes) = compile(&job.c, &job.rctx, &ast)?;
    let writer = queryio::Writer::new(&job.rctx.sctx, ChanWriter::new(body), &job.format, ctrl)
        .map_err(|e| Error::other(e.to_string()))?;
    Ok((q, writes, writer))
}

/// Pulls the query's results on a thread of their own and writes them
/// as they come, with a progress report every [`STATS_INTERVAL`] (Go's
/// goroutine and select loop).  Returns the error that ended the query,
/// if any, which the caller reports.
fn stream(
    logger: &crate::Logger,
    rctx: &Arc<Context>,
    mut q: Box<dyn Query>,
    writer: &mut queryio::Writer<'static>,
) -> Result<(), String> {
    let (tx, rx) = crossbeam_channel::bounded::<Msg>(0);
    let puller = std::thread::Builder::new()
        .name("super-query-pull".into())
        .stack_size(crate::STACK_SIZE)
        .spawn(move || {
            loop {
                let msg = match q.pull(false) {
                    Ok(Some(vec)) => Msg::Vec(vec),
                    Ok(None) => Msg::End(q.progress()),
                    Err(e) => Msg::Err(e.message().to_string()),
                };
                let last = !matches!(msg, Msg::Vec(_));
                if tx.send(msg).is_err() {
                    // The writer stopped: stop the query.
                    let _ = q.pull(true);
                    return;
                }
                if last {
                    return;
                }
            }
        })
        .map_err(|e| e.to_string())?;
    let warn = |what: &str, e: &superdb_sio::Error| {
        logger.warn(what, &[("error", e.to_string().into())]);
        e.to_string()
    };
    let ticker = crossbeam_channel::tick(STATS_INTERVAL);
    let res = loop {
        crossbeam_channel::select! {
            recv(ticker) -> _ => {
                // A query's progress can't be read while it's pulled, and
                // the runtime meters nothing yet anyway (see
                // superdb_db::exec::RunningQuery::progress).
                if let Err(e) = writer.write_progress(&Progress::default()) {
                    break Err(warn("Error writing progress to client", &e));
                }
            }
            recv(rx) -> msg => match msg {
                Ok(Msg::Vec(vec)) => {
                    if matches!(vec, Any::Control(_)) {
                        continue;
                    }
                    let (inner, label) = unlabel(&vec);
                    let Some(inner) = inner else {
                        // A label without a vector ends its channel.
                        if let Err(e) = writer.write_channel_end(label) {
                            break Err(warn("Error writing channel end to client", &e));
                        }
                        continue;
                    };
                    if let Err(e) = writer.push(label, inner) {
                        break Err(warn("Error writing data to client", &e));
                    }
                }
                Ok(Msg::End(progress)) => {
                    break writer
                        .write_progress(&progress)
                        .map_err(|e| warn("Error writing progress to client", &e));
                }
                Ok(Msg::Err(e)) => {
                    logger.warn("Error from query", &[("error", e.clone().into())]);
                    break Err(e);
                }
                Err(_) => break Ok(()),
            },
        }
    };
    // Stop the puller if it's still running: dropping the receiver fails
    // its next send, and canceling the context ends a pull in progress.
    drop(rx);
    if !puller.is_finished() {
        rctx.cancel();
    }
    let _ = puller.join();
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Which queries count as lake writes, which shutdown waits for (a
    /// read-only query is only canceled).
    #[test]
    fn writes() {
        let dir = tempfile::tempdir().unwrap();
        let c = Core::new(crate::Config {
            root: dir.path().join("lake").display().to_string(),
            ..Default::default()
        })
        .unwrap();
        c.root()
            .create_table("j", Default::default(), 1000, 100, None, false)
            .unwrap();
        let rctx = Context::new(superdb::Context::new());
        let writes = |q: &str| {
            let ast = parse(q).unwrap();
            match compile(&c, &rctx, &ast) {
                Ok((_, w)) => w,
                Err(e) => panic!("{q}: {e}"),
            }
        };
        assert!(!writes("from j | count()"));
        assert!(!writes("values 1"));
        assert!(writes("values {a:1} | load j"));
        assert!(writes("values 1; create table t (a int64)"));
    }
}

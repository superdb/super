//! The MCP stdio transport (Go's `stdio.go`).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crossbeam_channel::{bounded, select, unbounded};
use superdb_runtime::context::Context;

use super::Server;
use super::json::{self, J};

/// What the reader thread reads.
enum Input {
    Line(Vec<u8>),
    Eof,
    Err(std::io::Error),
}

/// A pending tool call (Go's `call`).
struct Call {
    ctx: Arc<Context>,
    /// Canceled by a notifications/cancelled from the client.  The call
    /// holds its own flag, as Go's call does, since a later call with the
    /// same request ID replaces this one in [`Shared::calls`].
    canceled: Arc<AtomicBool>,
}

/// The state shared with the worker thread (Go's `stdio`).
struct Shared {
    server: Arc<Server>,
    /// The transport's context: canceling it stops the transport.
    ctx: Arc<Context>,
    /// Protects the output, which is also used to write the responses
    /// of other requests.
    out: Mutex<Box<dyn Write + Send>>,
    /// Pending tool calls by request ID.
    calls: Mutex<HashMap<Vec<u8>, Call>>,
    /// The contexts of all pending tool calls, which a canceled transport
    /// cancels (Go's child contexts), including calls whose entries in
    /// `calls` a call with the same ID replaced.
    live: Mutex<Vec<Weak<Context>>>,
}

/// The error of a transport whose context was canceled (Go's
/// `context.Canceled`).
pub const CANCELED: &str = "context canceled";

/// Runs the MCP stdio transport (Go's `Server.Serve`), reading
/// newline-delimited JSON-RPC messages from `r` and writing responses to
/// `w` until `r` reaches EOF or `ctx` is canceled.  Tool calls run one at
/// a time, in order, while other requests (e.g., ping) and notifications
/// (e.g., a cancellation) are handled as they arrive, so a long-running
/// query can be canceled.
///
/// Unlike Go's, which notices a canceled `ctx` only after reading a line,
/// this returns as soon as `ctx` is canceled (e.g., by SIGINT while the
/// client is idle), after canceling and finishing pending tool calls.  A
/// write to a closed output (EPIPE) cancels `ctx`, as Go's SIGPIPE does.
pub fn serve(
    server: Arc<Server>,
    ctx: &Arc<Context>,
    r: impl Read + Send + 'static,
    w: impl Write + Send + 'static,
) -> Result<(), String> {
    let shared = Arc::new(Shared {
        server,
        ctx: ctx.clone(),
        out: Mutex::new(Box::new(w)),
        calls: Mutex::new(HashMap::new()),
        live: Mutex::new(Vec::new()),
    });
    // The reader runs on its own thread so a canceled context ends the
    // transport while a read blocks.  (The thread is left blocked in its
    // read when the transport returns; the process exits soon after.)
    let (line_tx, line_rx) = unbounded();
    std::thread::Builder::new()
        .name("mcp-stdin".into())
        .spawn(move || {
            let mut r = BufReader::new(r);
            loop {
                let mut line = Vec::new();
                let res = r.read_until(b'\n', &mut line);
                let msg = match res {
                    Ok(0) => Input::Eof,
                    Ok(_) if line.last() != Some(&b'\n') => {
                        // A last line without a newline, then EOF.
                        let _ = line_tx.send(Input::Line(line));
                        Input::Eof
                    }
                    Ok(_) => Input::Line(line),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        let _ = line_tx.send(Input::Line(line));
                        Input::Err(e)
                    }
                };
                let end = !matches!(msg, Input::Line(_));
                if line_tx.send(msg).is_err() || end {
                    return;
                }
            }
        })
        .map_err(|e| e.to_string())?;
    // The worker runs tool calls in order.
    let (queue_tx, queue_rx) = bounded::<Box<dyn FnOnce() + Send>>(64);
    let worker = std::thread::Builder::new()
        .name("mcp-calls".into())
        .spawn(move || {
            for f in queue_rx {
                f();
            }
        })
        .map_err(|e| e.to_string())?;
    let result = loop {
        let input = select! {
            recv(line_rx) -> msg => msg.unwrap_or(Input::Eof),
            recv(ctx.done()) -> _ => break Err(CANCELED.to_string()),
        };
        match input {
            Input::Line(line) => {
                let line = json::trim_space(&line);
                if !line.is_empty() {
                    handle(&shared, &queue_tx, line);
                }
                if ctx.err().is_err() {
                    break Err(CANCELED.to_string());
                }
            }
            Input::Eof => break Ok(()),
            Input::Err(e) => break Err(e.to_string()),
        }
    };
    if result.is_err() {
        // A canceled transport cancels its pending tool calls (Go's
        // child contexts).
        for c in shared.live.lock().unwrap().iter() {
            if let Some(ctx) = c.upgrade() {
                ctx.cancel();
            }
        }
    }
    // Finish pending tool calls before returning.
    drop(queue_tx);
    let _ = worker.join();
    result
}

/// Go's `stdio.handle`.
fn handle(
    shared: &Arc<Shared>,
    queue: &crossbeam_channel::Sender<Box<dyn FnOnce() + Send>>,
    line: &[u8],
) {
    if let Ok(req) = super::decode_request(line) {
        if req.is_notification() && req.method == "notifications/cancelled" {
            cancel(shared, req.params);
            return;
        }
        if !req.is_notification() && req.method == "tools/call" {
            enqueue(
                shared,
                queue,
                req.id.unwrap_or_default().to_vec(),
                line.to_vec(),
            );
            return;
        }
    }
    let ctx = Context::new(superdb::Context::new());
    if let Some(resp) = shared.server.handle(&ctx, "", line) {
        write(shared, &resp);
    }
}

/// Go's `stdio.enqueue`: queues the tool call in `line` with request ID
/// `id`.
fn enqueue(
    shared: &Arc<Shared>,
    queue: &crossbeam_channel::Sender<Box<dyn FnOnce() + Send>>,
    id: Vec<u8>,
    line: Vec<u8>,
) {
    let ctx = Context::new(superdb::Context::new());
    if shared.ctx.err().is_err() {
        ctx.cancel();
    }
    {
        let mut live = shared.live.lock().unwrap();
        live.retain(|c| c.strong_count() > 0);
        live.push(Arc::downgrade(&ctx));
    }
    let canceled = Arc::new(AtomicBool::new(false));
    shared.calls.lock().unwrap().insert(
        id.clone(),
        Call {
            ctx: ctx.clone(),
            canceled: canceled.clone(),
        },
    );
    let s = shared.clone();
    let f = move || {
        let resp = s.server.handle(&ctx, "", &line);
        ctx.cancel();
        let canceled = {
            let mut calls = s.calls.lock().unwrap();
            // Go deletes the entry of the call's ID, even if a later call
            // with the same ID replaced it, and reads the call's own flag.
            calls.remove(&id);
            canceled.load(Ordering::SeqCst)
        };
        drop(ctx);
        // The spec says not to respond to a canceled request.
        if !canceled && let Some(resp) = resp {
            write(&s, &resp);
        }
    };
    // As in Go, this blocks while the queue is full.
    let _ = queue.send(Box::new(f));
}

/// Go's `stdio.cancel`.
fn cancel(shared: &Shared, params: Option<&[u8]>) {
    const PARAMS: json::Decoder = json::Decoder {
        struct_name: "",
        go_type: "",
        fields: &[("requestId", json::FieldType::Raw)],
    };
    let Ok(p) = PARAMS.decode(params.unwrap_or_default(), &|_, _| Ok(())) else {
        return;
    };
    let key = p.raw(0).unwrap_or_default();
    if let Some(c) = shared.calls.lock().unwrap().get(key) {
        c.canceled.store(true, Ordering::SeqCst);
        c.ctx.cancel();
    }
}

/// Go's `stdio.write`.  An encoding error can't be reported to the
/// client, which reads from the stream we failed to write, but a closed
/// output cancels the transport.
fn write(shared: &Shared, resp: &J) {
    let mut b = resp.encode();
    b.push(b'\n');
    let mut out = shared.out.lock().unwrap();
    if let Err(e) = out.write_all(&b).and_then(|_| out.flush())
        && e.kind() == std::io::ErrorKind::BrokenPipe
    {
        shared.ctx.cancel();
    }
}

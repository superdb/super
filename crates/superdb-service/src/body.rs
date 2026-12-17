//! Bridges between request and response bodies, which tokio drives, and
//! the threads that read and write them synchronously.

use std::io::{self, Read, Write};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use futures_util::StreamExt;
use superdb_runtime::context::Context;
use superdb_runtime::vio::Puller;
use superdb_sio::anyio::BoxReader;
use superdb_vector::{Any, DynamicValueBuilder};

/// A request body as a blocking reader.  A task forwards the body's
/// chunks through a small channel, so a load reads the body as it
/// arrives rather than holding all of it.
pub(crate) struct BodyReader {
    rx: tokio::sync::mpsc::Receiver<io::Result<Bytes>>,
    chunk: Bytes,
}

impl BodyReader {
    /// Starts forwarding `body`.  Call it in the runtime.  Once
    /// `shutdown` turns true, the reader fails with "context canceled"
    /// (never a clean end, which would commit a partial load), so a
    /// write in progress rolls back rather than wait for a client that
    /// may never send the rest.
    ///
    /// The task ends, dropping the body, when the reader is dropped, and
    /// the [`BodyTask`] says when it has: await it before responding, so
    /// that the server sees the unread body and can drain it, or close
    /// the connection after the response (see `server::Unread`).
    pub fn new(
        body: Body,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> (BodyReader, BodyTask) {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let task = tokio::spawn(async move {
            let mut s = body.into_data_stream();
            loop {
                let chunk = tokio::select! {
                    chunk = s.next() => match chunk {
                        Some(chunk) => chunk.map_err(io::Error::other),
                        None => return,
                    },
                    _ = shutdown.wait_for(|v| *v) => Err(io::Error::other("context canceled")),
                    // The reader is gone, so the rest of the body is
                    // the server's.
                    _ = tx.closed() => return,
                };
                let failed = chunk.is_err();
                if tx.send(chunk).await.is_err() || failed {
                    return;
                }
            }
        });
        let reader = BodyReader {
            rx,
            chunk: Bytes::new(),
        };
        (reader, BodyTask(task))
    }
}

/// The task that forwards a [`BodyReader`]'s body.
pub(crate) struct BodyTask(tokio::task::JoinHandle<()>);

impl BodyTask {
    /// Waits for the task to end, which it does once the body ends or
    /// its reader is dropped.
    pub async fn done(self) {
        let _ = self.0.await;
    }
}

impl Read for BodyReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.chunk.is_empty() {
            match self.rx.blocking_recv() {
                None => return Ok(0),
                Some(chunk) => self.chunk = chunk?,
            }
        }
        let n = buf.len().min(self.chunk.len());
        buf[..n].copy_from_slice(&self.chunk.split_to(n));
        Ok(n)
    }
}

/// A blocking writer of a response body: it buffers what's written and
/// sends it to the response when the buffer fills, on `flush`, and when
/// dropped.  A write fails once the client has gone away.
pub(crate) struct ChanWriter {
    tx: tokio::sync::mpsc::Sender<Bytes>,
    buf: Vec<u8>,
}

/// How much a [`ChanWriter`] buffers before sending.
const CHUNK: usize = 32 << 10;

impl ChanWriter {
    pub fn new(tx: tokio::sync::mpsc::Sender<Bytes>) -> ChanWriter {
        ChanWriter {
            tx,
            buf: Vec::new(),
        }
    }

    fn send(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let b = Bytes::from(std::mem::take(&mut self.buf));
        self.tx
            .blocking_send(b)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "client went away"))
    }
}

impl Write for ChanWriter {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(b);
        if self.buf.len() >= CHUNK {
            self.send()?;
        }
        Ok(b.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send()
    }
}

impl Drop for ChanWriter {
    fn drop(&mut self) {
        let _ = self.send();
    }
}

/// The values a reader reads, as vectors of up to [`BATCH`] values; a
/// read error ends the input and is kept as a warning (Go's
/// `warningsReader` over a reader's puller).
pub(crate) struct WarningsReader {
    rctx: Arc<Context>,
    reader: Option<BoxReader>,
    pub warnings: Vec<String>,
}

/// The values in a vector of a load.
const BATCH: usize = 1024;

impl WarningsReader {
    pub fn new(rctx: &Arc<Context>, reader: BoxReader) -> WarningsReader {
        WarningsReader {
            rctx: rctx.clone(),
            reader: Some(reader),
            warnings: Vec::new(),
        }
    }
}

impl Puller for WarningsReader {
    fn pull(&mut self, done: bool) -> superdb_runtime::Result<Option<Any>> {
        if done {
            self.reader = None;
            return Ok(None);
        }
        let Some(reader) = &mut self.reader else {
            return Ok(None);
        };
        let sctx = self.rctx.sctx.clone();
        let mut b = DynamicValueBuilder::new();
        let mut n = 0;
        while n < BATCH {
            match reader.read() {
                Ok(Some(v)) => {
                    b.write_value(&sctx, &v);
                    n += 1;
                }
                Ok(None) => {
                    self.reader = None;
                    break;
                }
                Err(e) => {
                    // warningsReader turns the error into a warning and
                    // the end of the input.  Go's puller drops the
                    // batch's values before the error; they're kept, as
                    // the runtime's file scan keeps them
                    // (port/DIVERGENCES.md).
                    self.reader = None;
                    self.warnings.push(e.to_string());
                    break;
                }
            }
        }
        if n == 0 {
            return Ok(None);
        }
        Ok(Some(b.build(&self.rctx.sctx)))
    }
}

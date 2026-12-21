//! Query results over HTTP (Go's `api/queryio`).
//!
//! The service writes a query's results in the format the client accepts.
//! In BSUP, with control messages on (`?ctrl=T`), it marks them with
//! control messages: [`QueryChannelSet`] before values of an output
//! channel, [`QueryChannelEnd`] when a channel ends, [`QueryStats`] with
//! the query's progress, and [`QueryError`] if the query fails.  The
//! [`Writer`] writes them (the service's side) and the [`Scanner`] reads
//! them back into labeled vectors (the client's side).

use std::io::{Read, Write};
use std::sync::Arc;

use superdb::bsup::{Item, Reader};
use superdb::marshal::TypeStyle;
use superdb::{Marshal, Marshaler, Value};
use superdb_db::database::{Progress, QueryResults};
use superdb_runtime::context::Context;
use superdb_runtime::error::{Error, Result};
use superdb_runtime::vio::Puller;
use superdb_sio::Writer as _;
use superdb_sio::anyio;
use superdb_vector::{Any, DynamicValueBuilder, Labeled};

use crate::api::{
    FromValue, QueryChannelEnd, QueryChannelSet, QueryError, QueryStats, QueryWarning,
    add_progress, binds, type_name,
};

/// The most values the scanner puts in a vector.
const BATCH_VALUES: usize = 10_000;

/// Reads a query's results, as the service writes them in BSUP with
/// control messages, into labeled vectors (Go's `queryio.NewScanner`).
///
/// It returns each batch of values labeled with its channel, and a channel
/// end as a labeled end of stream ([`Labeled`] with no vector).  The
/// progress is the sum of the service's [`QueryStats`].  At the end of the
/// stream, on an error, or when pulled with `done`, it drops the input,
/// which closes the response.
pub struct Scanner<R: Read> {
    rctx: Arc<Context>,
    reader: Option<Reader<R>>,
    channel: String,
    progress: Progress,
    /// A control message read after values, to handle after returning them.
    pending: Option<Value>,
}

impl<R: Read> Scanner<R> {
    /// Returns a scanner of the results read from `r`, whose types are
    /// entered in `rctx.sctx`.
    pub fn new(rctx: &Arc<Context>, r: R) -> Scanner<R> {
        Scanner {
            rctx: rctx.clone(),
            reader: Some(Reader::with_context(r, rctx.sctx.clone())),
            channel: String::new(),
            progress: Progress::default(),
            pending: None,
        }
    }

    /// Reads the next batch of values, up to a control message, or the
    /// next control message.  `None` is the end of the input.
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        if let Some(ctrl) = self.pending.take() {
            return Ok(Some(Batch::Control(ctrl)));
        }
        let Some(reader) = &mut self.reader else {
            return Ok(None);
        };
        let mut b = DynamicValueBuilder::new();
        let mut n = 0;
        loop {
            match reader.next_item().map_err(|e| Error::new(e.to_string()))? {
                None => break,
                Some(Item::Control(v)) if n == 0 => return Ok(Some(Batch::Control(v))),
                Some(Item::Control(v)) => {
                    self.pending = Some(v);
                    break;
                }
                Some(Item::Value(v)) => {
                    b.write_value(&self.rctx.sctx, &v);
                    n += 1;
                }
            }
            // Return what the frames read so far hold rather than wait
            // for the next frame, which a streaming query may be slow to
            // send.
            if n >= BATCH_VALUES || reader.buffered() == 0 {
                break;
            }
        }
        if n == 0 {
            return Ok(None);
        }
        Ok(Some(Batch::Values(b.build(&self.rctx.sctx))))
    }
}

enum Batch {
    Values(Any),
    Control(Value),
}

impl<R: Read + Send> Puller for Scanner<R> {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.reader = None;
            self.pending = None;
            return Ok(None);
        }
        loop {
            if let Err(e) = self.rctx.err() {
                self.reader = None;
                return Err(e);
            }
            let batch = match self.next_batch() {
                Ok(Some(b)) => b,
                Ok(None) => {
                    self.reader = None;
                    return Ok(None);
                }
                Err(e) => {
                    self.reader = None;
                    return Err(e);
                }
            };
            let ctrl = match batch {
                Batch::Values(vec) => {
                    return Ok(Some(Any::Labeled(Arc::new(Labeled::new(
                        Some(vec),
                        self.channel.clone(),
                    )))));
                }
                Batch::Control(v) => v,
            };
            match unmarshal_control(&ctrl) {
                Ok(Control::ChannelSet(c)) => self.channel = c.channel,
                Ok(Control::ChannelEnd(c)) => {
                    return Ok(Some(Any::Labeled(Arc::new(Labeled::new(None, c.channel)))));
                }
                Ok(Control::Stats(s)) => add_progress(&mut self.progress, &s.progress),
                Ok(Control::Error(e)) => {
                    self.reader = None;
                    return Err(Error::new(e.error));
                }
                Ok(Control::Warning) => {
                    self.reader = None;
                    return Err(Error::new("unsupported control message: *api.QueryWarning"));
                }
                Err(e) => {
                    self.reader = None;
                    return Err(Error::new(e));
                }
            }
        }
    }
}

impl<R: Read + Send> QueryResults for Scanner<R> {
    fn progress(&self) -> Progress {
        self.progress
    }

    fn close(self: Box<Self>) -> superdb_db::Result<()> {
        Ok(())
    }
}

/// A control message.
enum Control {
    ChannelSet(QueryChannelSet),
    ChannelEnd(QueryChannelEnd),
    Stats(QueryStats),
    Error(QueryError),
    Warning,
}

/// Go's `unmarshalControl`: decodes a control message by its type's name,
/// as Go's unmarshaler, bound to the control types, does.
fn unmarshal_control(v: &Value) -> std::result::Result<Control, String> {
    let wrap = |e: String| format!("unable to unmarshal control message: {e} ");
    let name = type_name(v).unwrap_or("");
    let is = |go: &str| binds(name, "github.com/superdb/super/api", go);
    let ctrl = if is("QueryChannelSet") {
        Control::ChannelSet(QueryChannelSet::from_value(v).map_err(wrap)?)
    } else if is("QueryChannelEnd") {
        Control::ChannelEnd(QueryChannelEnd::from_value(v).map_err(wrap)?)
    } else if is("QueryStats") {
        Control::Stats(QueryStats::from_value(v).map_err(wrap)?)
    } else if is("QueryError") {
        Control::Error(QueryError::from_value(v).map_err(wrap)?)
    } else if is("QueryWarning") {
        {
            QueryWarning::from_value(v).map_err(wrap)?;
            Control::Warning
        }
    } else {
        return Err(wrap(format!(
            "no binding for control message {}",
            superdb::sup::format_value(v)
        )));
    };
    Ok(ctrl)
}

/// Writes a query's results in a format, with control messages if asked
/// for (Go's `queryio.Writer`), as the service writes a query's response.
/// Only BSUP carries control messages; other formats leave them out.
pub struct Writer<'w> {
    sctx: superdb::Context,
    channel: String,
    start: i64,
    out: Out<'w>,
    ctrl: bool,
}

enum Out<'w> {
    Bsup(Box<BsupWriter<Box<dyn Write + Send + 'w>>>),
    /// A JSON array of the values (Go's `jsonio.ArrayWriter`).
    JsonArray {
        w: Box<dyn Write + Send + 'w>,
        wrote: bool,
    },
    Any(anyio::BoxWriter<'w>),
}

impl<'w> Writer<'w> {
    /// Go's `NewWriter`: a writer of `format` to `w`, writing control
    /// messages if `ctrl`.  `w` is flushed after each control message (Go's
    /// `http.Flusher`), so that a client sees it at once.
    pub fn new(
        sctx: &superdb::Context,
        w: impl Write + Send + 'w,
        format: &str,
        ctrl: bool,
    ) -> std::result::Result<Writer<'w>, superdb_sio::Error> {
        let w: Box<dyn Write + Send + 'w> = Box::new(w);
        let out = match format {
            "bsup" => Out::Bsup(Box::new(BsupWriter::new(w))),
            "json" => Out::JsonArray { w, wrote: false },
            "ndjson" => Out::Any(anyio::new_writer(sctx, w, &writer_opts("json"))?),
            f => Out::Any(anyio::new_writer(sctx, w, &writer_opts(f))?),
        };
        Ok(Writer {
            sctx: sctx.clone(),
            channel: String::new(),
            start: now(),
            out,
            ctrl,
        })
    }

    /// Writes `vec` on `channel`, first writing a [`QueryChannelSet`] if
    /// the channel changed (Go's `Push`).
    pub fn push(
        &mut self,
        channel: &str,
        vec: &Any,
    ) -> std::result::Result<(), superdb_sio::Error> {
        if self.channel != channel {
            self.channel = channel.to_string();
            self.write_control(&QueryChannelSet {
                channel: channel.to_string(),
            })?;
        }
        let vals = superdb_vector::to_values(vec)?;
        match &mut self.out {
            Out::Bsup(w) => w.write_batch(&vals),
            Out::JsonArray { w, wrote } => {
                for v in &vals {
                    let v = defused(&self.sctx, v)?;
                    let mut buf = Vec::new();
                    buf.push(if *wrote { b',' } else { b'[' });
                    *wrote = true;
                    let mut jw = superdb_sio::jsonio::Writer::new(
                        &mut buf,
                        superdb_sio::jsonio::WriterOpts::default(),
                    );
                    jw.write(&v)?;
                    w.write_all(buf.trim_ascii())?;
                }
                Ok(())
            }
            Out::Any(w) => w.write_batch(&vals),
        }
    }

    /// Writes a [`QueryChannelEnd`] for `channel` (Go's `WriteChannelEnd`).
    pub fn write_channel_end(
        &mut self,
        channel: &str,
    ) -> std::result::Result<(), superdb_sio::Error> {
        self.write_control(&QueryChannelEnd {
            channel: channel.to_string(),
        })
    }

    /// Writes a [`QueryStats`] of `progress` (Go's `WriteProgress`).
    pub fn write_progress(
        &mut self,
        progress: &Progress,
    ) -> std::result::Result<(), superdb_sio::Error> {
        self.write_control(&QueryStats {
            start_time: self.start,
            update_time: now(),
            progress: *progress,
        })
    }

    /// Writes a [`QueryError`] (Go's `WriteError`, which ignores a failure
    /// to write it).
    pub fn write_error(&mut self, err: &str) {
        let _ = self.write_control(&QueryError {
            error: err.to_string(),
        });
    }

    /// Writes the control message `v`, if control messages are on and the
    /// format carries them (Go's `WriteControl`).
    pub fn write_control<T: Marshal>(
        &mut self,
        v: &T,
    ) -> std::result::Result<(), superdb_sio::Error> {
        if !self.ctrl {
            return Ok(());
        }
        if let Out::Bsup(w) = &mut self.out {
            w.write_control(v)?;
        }
        Ok(())
    }

    /// Ends the output (Go's `Close`).
    pub fn close(&mut self) -> std::result::Result<(), superdb_sio::Error> {
        match &mut self.out {
            Out::Bsup(w) => w.close(),
            Out::JsonArray { w, wrote } => {
                w.write_all(if *wrote { b"]\n" } else { b"[]\n" })?;
                w.flush()?;
                Ok(())
            }
            Out::Any(w) => w.close(),
        }
    }
}

/// The options of the service's writers of other formats: Go's zero
/// `anyio.WriterOpts`, so SUP is one value per line.
fn writer_opts(format: &str) -> anyio::WriterOpts {
    let mut opts = anyio::WriterOpts {
        format: format.to_string(),
        ..Default::default()
    };
    opts.sup.pretty = 0;
    opts
}

fn defused(sctx: &superdb::Context, v: &Value) -> std::result::Result<Value, superdb_sio::Error> {
    Ok(v.defuse(sctx)?)
}

/// Nanoseconds since the Unix epoch (Go's `nano.Now`).
fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
}

/// A BSUP writer of column frames, one per batch, with control messages
/// marshaled with simple type names (Go's `queryio.BSUPWriter`).
pub struct BsupWriter<W: Write> {
    writer: Option<superdb::bsup::Writer<W>>,
    marshaler: Marshaler,
}

impl<W: Write> BsupWriter<W> {
    /// Go's `NewBSUPWriter`.
    pub fn new(w: W) -> BsupWriter<W> {
        let opts = superdb::bsup::WriterOptions {
            frame_values: usize::MAX,
            frame_bytes: usize::MAX,
            column_frames: true,
            ..Default::default()
        };
        let mut marshaler = Marshaler::new(&superdb::Context::new());
        marshaler.decorate(TypeStyle::Simple);
        BsupWriter {
            writer: Some(superdb::bsup::Writer::with_options(w, opts)),
            marshaler,
        }
    }

    fn writer(&mut self) -> std::result::Result<&mut superdb::bsup::Writer<W>, superdb_sio::Error> {
        self.writer
            .as_mut()
            .ok_or_else(|| superdb_sio::Error::new("write after close"))
    }

    /// Writes `vals` in a frame of their own.
    pub fn write_batch(&mut self, vals: &[Value]) -> std::result::Result<(), superdb_sio::Error> {
        let w = self.writer()?;
        for v in vals {
            w.write_value(v)?;
        }
        w.end_frame()?;
        Ok(())
    }

    /// Writes the control message `v`, marshaled, and flushes the output.
    pub fn write_control<T: Marshal>(
        &mut self,
        v: &T,
    ) -> std::result::Result<(), superdb_sio::Error> {
        let val = self.marshaler.marshal(v)?;
        let w = self.writer()?;
        w.write_control(&val)?;
        w.get_mut().flush()?;
        Ok(())
    }

    /// Ends the output.
    pub fn close(&mut self) -> std::result::Result<(), superdb_sio::Error> {
        if let Some(w) = self.writer.take() {
            w.finish()?.flush()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use superdb_vector::unlabel;

    use super::*;

    fn vec_of(sctx: &superdb::Context, sup: &str) -> Any {
        let vals: Vec<Value> = superdb::sup::Reader::new(sctx, sup.as_bytes())
            .map(|v| v.unwrap())
            .collect();
        superdb_vector::from_values(sctx, &vals).unwrap()
    }

    /// What the scanner returns: (label, SUP values), with `None` for a
    /// channel end.
    type Scanned = Vec<(String, Option<Vec<String>>)>;

    fn scan(rctx: &Arc<Context>, b: &[u8]) -> (Scanned, Result<()>) {
        let mut s = Scanner::new(rctx, b);
        let mut out = Vec::new();
        loop {
            match s.pull(false) {
                Ok(Some(vec)) => {
                    let (inner, label) = unlabel(&vec);
                    out.push((
                        label.to_string(),
                        inner.map(|v| {
                            superdb_vector::to_values(v)
                                .unwrap()
                                .iter()
                                .map(superdb::sup::format_value)
                                .collect()
                        }),
                    ));
                }
                Ok(None) => return (out, Ok(())),
                Err(e) => return (out, Err(e)),
            }
        }
    }

    #[test]
    fn bsup_round_trip() {
        let sctx = superdb::Context::new();
        let mut buf = Vec::new();
        let mut w = Writer::new(&sctx, &mut buf, "bsup", true).unwrap();
        w.push("main", &vec_of(&sctx, "{a:1} {a:2}")).unwrap();
        w.push("main", &vec_of(&sctx, "3")).unwrap();
        w.push("x", &vec_of(&sctx, "\"s\"")).unwrap();
        w.write_channel_end("x").unwrap();
        let p = Progress {
            values_scanned: 5,
            bytes_scanned: 7,
            ..Default::default()
        };
        w.write_progress(&p).unwrap();
        w.write_progress(&p).unwrap();
        w.write_channel_end("main").unwrap();
        w.close().unwrap();
        drop(w);

        let rctx = Context::new(superdb::Context::new());
        let mut s = Scanner::new(&rctx, &buf[..]);
        let mut got = Vec::new();
        while let Some(vec) = s.pull(false).unwrap() {
            let (inner, label) = unlabel(&vec);
            got.push((
                label.to_string(),
                inner.map(|v| {
                    superdb_vector::to_values(v)
                        .unwrap()
                        .iter()
                        .map(superdb::sup::format_value)
                        .collect::<Vec<_>>()
                }),
            ));
        }
        assert_eq!(
            got,
            vec![
                ("main".into(), Some(vec!["{a:1}".into(), "{a:2}".into()])),
                ("main".into(), Some(vec!["3".into()])),
                ("x".into(), Some(vec!["\"s\"".into()])),
                ("x".into(), None),
                ("main".into(), None),
            ]
        );
        let progress = s.progress();
        assert_eq!((progress.values_scanned, progress.bytes_scanned), (10, 14));
        // After the end, the scanner stays ended.
        assert!(s.pull(false).unwrap().is_none());

        // The control messages are named as Go's service names them.
        let mut r = superdb::bsup::Reader::new(&buf[..]);
        let mut names = Vec::new();
        while let Some(item) = r.next_item().unwrap() {
            if let superdb::bsup::Item::Control(v) = item {
                names.push(superdb::sup::Formatter::new().format(&v));
            }
        }
        assert_eq!(
            names[0],
            "type QueryChannelSet={channel:string}\n{channel:\"main\"}::QueryChannelSet"
        );
        assert!(
            names[3].starts_with("type Progress={bytes_scanned:int64,"),
            "{}",
            names[3]
        );
        assert!(
            names[3].contains(
                "\ntype QueryStats={start_time:timestamp,update_time:timestamp,Progress:Progress}\n"
            ),
            "{}",
            names[3]
        );
    }

    #[test]
    fn errors_and_controls() {
        let sctx = superdb::Context::new();
        let mut buf = Vec::new();
        let mut w = Writer::new(&sctx, &mut buf, "bsup", true).unwrap();
        w.push("main", &vec_of(&sctx, "1")).unwrap();
        w.write_error("boom");
        w.push("main", &vec_of(&sctx, "2")).unwrap();
        w.close().unwrap();
        drop(w);
        let rctx = Context::new(superdb::Context::new());
        let (got, res) = scan(&rctx, &buf);
        assert_eq!(got, vec![("main".to_string(), Some(vec!["1".to_string()]))]);
        assert_eq!(res.unwrap_err().message(), "boom");

        // A warning and an unknown control message are errors, as in Go.
        let mut buf = Vec::new();
        let mut w = Writer::new(&sctx, &mut buf, "bsup", true).unwrap();
        w.write_control(&QueryWarning {
            warning: "w".into(),
        })
        .unwrap();
        w.close().unwrap();
        drop(w);
        let (_, res) = scan(&rctx, &buf);
        assert_eq!(
            res.unwrap_err().message(),
            "unsupported control message: *api.QueryWarning"
        );
        let mut buf = Vec::new();
        let mut bw = superdb::bsup::Writer::new(&mut buf);
        bw.write_control(&Value::Int64(1)).unwrap();
        bw.finish().unwrap();
        let (_, res) = scan(&rctx, &buf);
        assert!(
            res.unwrap_err()
                .message()
                .starts_with("unable to unmarshal control message: "),
        );

        // Without ctrl, no control messages are written.
        let mut buf = Vec::new();
        let mut w = Writer::new(&sctx, &mut buf, "bsup", false).unwrap();
        w.push("x", &vec_of(&sctx, "1")).unwrap();
        w.write_channel_end("x").unwrap();
        w.write_error("e");
        w.close().unwrap();
        drop(w);
        let (got, res) = scan(&rctx, &buf);
        res.unwrap();
        assert_eq!(got, vec![(String::new(), Some(vec!["1".to_string()]))]);

        // Pulling with done ends the scan.
        let mut s = Scanner::new(&rctx, &buf[..]);
        assert!(s.pull(true).unwrap().is_none());
        assert!(s.pull(false).unwrap().is_none());
    }

    #[test]
    fn other_formats() {
        let sctx = superdb::Context::new();
        let out = |format: &str, sup: &[&str]| {
            let mut buf = Vec::new();
            let mut w = Writer::new(&sctx, &mut buf, format, true).unwrap();
            for s in sup {
                w.push("main", &vec_of(&sctx, s)).unwrap();
            }
            w.write_channel_end("main").unwrap();
            w.close().unwrap();
            drop(w);
            String::from_utf8(buf).unwrap()
        };
        assert_eq!(
            out("json", &["{a:1} {a:\"<\"}", "2"]),
            "[{\"a\":1},{\"a\":\"<\"},2]\n"
        );
        assert_eq!(out("json", &[]), "[]\n");
        assert_eq!(out("ndjson", &["{a:1}", "[1,2]"]), "{\"a\":1}\n[1,2]\n");
        assert_eq!(out("sup", &["{a:{b:1}}", "2"]), "{a:{b:1}}\n2\n");
        assert_eq!(out("csv", &["{a:1,b:\"x\"}"]), "a,b\n1,x\n");
        assert!(Writer::new(&sctx, Vec::new(), "nope", false).is_err());
    }
}

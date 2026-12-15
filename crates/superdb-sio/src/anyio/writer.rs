//! Writers by format name (Go's `sio/anyio/writer.go`).

use std::io::Write;

use superdb::{Context, Value};

use crate::{Error, Writer, csvio, jsonio, lineio, supio, zeekio};

/// The options of a writer (Go's `anyio.WriterOpts`).
#[derive(Clone, Debug)]
pub struct WriterOpts {
    /// The format name (`-f`): one of "bsup", "csv", "json", "line",
    /// "null", "sup", "tsv" and "zeek" ("" is "sup").  "arrows", "db" and
    /// "parquet" aren't ported yet.
    pub format: String,
    /// The number of values in a BSUP frame (`-framecap`).
    pub bsup_frame_cap: usize,
    /// Writes BSUP row frames rather than column frames (`-rows`).
    pub bsup_rows: bool,
    pub csv: csvio::WriterOpts,
    pub json: jsonio::WriterOpts,
    pub sup: supio::WriterOpts,
}

impl Default for WriterOpts {
    fn default() -> WriterOpts {
        WriterOpts {
            format: "bsup".into(),
            bsup_frame_cap: 10_000,
            bsup_rows: false,
            csv: csvio::WriterOpts::default(),
            json: jsonio::WriterOpts::default(),
            sup: supio::WriterOpts {
                pretty: 2,
                superfused: false,
            },
        }
    }
}

/// A writer that owns its output.
pub type BoxWriter<'w> = Box<dyn Writer + Send + 'w>;

/// Go's `anyio.NewWriter`: a writer of `opts.format` to `w`.  Writers of
/// formats that can't show values of super types get defused values (see
/// `superdb::Value::defuse`), whose new types are created in `sctx`.
pub fn new_writer<'w, W: Write + Send + 'w>(
    sctx: &Context,
    w: W,
    opts: &WriterOpts,
) -> Result<BoxWriter<'w>, Error> {
    let defused = |w: BoxWriter<'w>| -> BoxWriter<'w> {
        Box::new(Defuser {
            sctx: sctx.clone(),
            writer: w,
        })
    };
    Ok(match opts.format.as_str() {
        "bsup" => Box::new(BsupWriter::new(w, opts)),
        "csv" => defused(Box::new(csvio::Writer::new(w, opts.csv))),
        "json" => defused(Box::new(JsonWriter(jsonio::Writer::new(
            w,
            opts.json.clone(),
        )))),
        "line" => defused(Box::new(lineio::Writer::new(w))),
        "null" => Box::new(NullWriter),
        "sup" | "" => {
            let sw: BoxWriter<'w> = Box::new(supio::Writer::new(w, opts.sup.clone()));
            if opts.sup.superfused { sw } else { defused(sw) }
        }
        "tsv" => defused(Box::new(csvio::Writer::new(
            w,
            csvio::WriterOpts {
                delim: '\t',
                ..opts.csv
            },
        ))),
        "zeek" => defused(Box::new(zeekio::Writer::new(w))),
        f @ ("arrows" | "db" | "parquet") => {
            return Err(Error::unsupported(format!("{f} output")));
        }
        f => return Err(Error::new(format!("unknown format: {f}"))),
    })
}

/// Go's `defuser`: defuses each value before writing it.
struct Defuser<'w> {
    sctx: Context,
    writer: BoxWriter<'w>,
}

impl Writer for Defuser<'_> {
    fn write(&mut self, val: &Value) -> Result<(), Error> {
        if crate::util::contains_super(val) {
            return self.writer.write(&val.defuse(&self.sctx)?);
        }
        self.writer.write(val)
    }

    fn close(&mut self) -> Result<(), Error> {
        self.writer.close()
    }
}

struct JsonWriter<W: Write>(jsonio::Writer<W>);

impl<W: Write> Writer for JsonWriter<W> {
    fn write(&mut self, val: &Value) -> Result<(), Error> {
        self.0.write(val)
    }

    fn close(&mut self) -> Result<(), Error> {
        self.0.get_mut().flush()?;
        Ok(())
    }
}

struct NullWriter;

impl Writer for NullWriter {
    fn write(&mut self, _: &Value) -> Result<(), Error> {
        Ok(())
    }

    fn close(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

/// A BSUP writer, which buffers values into frames until it's closed.
struct BsupWriter<W: Write> {
    writer: Option<superdb::bsup::Writer<W>>,
    /// The number of values after which a frame ends, checked after each
    /// batch (Go's `-framecap`).
    frame_cap: usize,
}

impl<W: Write> BsupWriter<W> {
    fn new(w: W, opts: &WriterOpts) -> BsupWriter<W> {
        // Go's column and row writers both end a frame after the pushed
        // vector that brings it to the frame cap (so every vector ends a
        // frame with a cap of 0), and neither ends one for its size, so
        // the frame ends are left to write_batch.
        let bopts = superdb::bsup::WriterOptions {
            frame_values: usize::MAX,
            frame_bytes: usize::MAX,
            column_frames: !opts.bsup_rows,
            ..Default::default()
        };
        BsupWriter {
            writer: Some(superdb::bsup::Writer::with_options(w, bopts)),
            frame_cap: opts.bsup_frame_cap,
        }
    }
}

impl<W: Write> Writer for BsupWriter<W> {
    fn write(&mut self, val: &Value) -> Result<(), Error> {
        self.write_batch(std::slice::from_ref(val))
    }

    fn write_batch(&mut self, vals: &[Value]) -> Result<(), Error> {
        let Some(w) = &mut self.writer else {
            return Err(Error::new("write after close"));
        };
        if vals.is_empty() {
            return Ok(());
        }
        for v in vals {
            w.write_value(v)?;
        }
        if w.frame_len() >= self.frame_cap {
            w.end_frame()?;
        }
        Ok(())
    }

    fn close(&mut self) -> Result<(), Error> {
        if let Some(w) = self.writer.take() {
            w.finish()?.flush()?;
        }
        Ok(())
    }
}

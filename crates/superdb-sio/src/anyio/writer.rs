//! Writers by format name (Go's `sio/anyio/writer.go`).

use std::fmt;
use std::io::Write;
use std::sync::Arc;

use superdb::{Context, Value};
use superdb_vector::Any;

use crate::{Error, Writer, csvio, jsonio, lineio, supio, zeekio};

/// The options of a writer (Go's `anyio.WriterOpts`).
#[derive(Clone, Debug)]
pub struct WriterOpts {
    /// The format name (`-f`): one of "arrows", "bsup", "csv", "json",
    /// "line", "null", "parquet", "sup", "tsv" and "zeek" ("" is "sup").
    /// "db" isn't ported yet.
    pub format: String,
    /// The number of values in a BSUP frame (`-framecap`).
    pub bsup_frame_cap: usize,
    /// Writes BSUP row frames rather than column frames (`-rows`).
    pub bsup_rows: bool,
    pub csv: csvio::WriterOpts,
    pub json: jsonio::WriterOpts,
    pub sup: supio::WriterOpts,
    /// Makes the vector defuser of writers of formats that can't show
    /// values of super types (see [`NewDefuse`]).  Without one, they
    /// defuse each value as they write it.
    pub defuse: Option<NewDefuse>,
}

/// Go's `expr.NewSuperDefuse` for [`new_writer`], which can't call it
/// here, as it lives in superdb-runtime: a function that returns a
/// defuser of vectors whose new types are created in the given context.
#[derive(Clone)]
pub struct NewDefuse(pub Arc<dyn Fn(&Context) -> VectorDefuse + Send + Sync>);

/// A defuser of vectors (Go's `expr.Evaluator` from `NewSuperDefuse`).
pub type VectorDefuse = Box<dyn FnMut(&Any) -> Any + Send>;

impl fmt::Debug for NewDefuse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("NewDefuse")
    }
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
                color: false,
            },
            defuse: None,
        }
    }
}

/// A writer that owns its output.
pub type BoxWriter<'w> = Box<dyn Writer + Send + 'w>;

/// Go's `anyio.NewWriter`: a writer of `opts.format` to `w`.  Writers of
/// formats that can't show values of super types get defused vectors (see
/// [`WriterOpts::defuse`]) or values (see `superdb::Value::defuse`), whose
/// new types are created in `sctx`, which must be the type context of the
/// vectors written.
pub fn new_writer<'w, W: Write + Send + 'w>(
    sctx: &Context,
    w: W,
    opts: &WriterOpts,
) -> Result<BoxWriter<'w>, Error> {
    let defused = |w: BoxWriter<'w>| -> BoxWriter<'w> {
        Box::new(Defuser {
            sctx: sctx.clone(),
            defuse: opts.defuse.as_ref().map(|f| (f.0)(sctx)),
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
        "arrows" => defused(Box::new(crate::arrowio::Writer::new(w))),
        "parquet" => defused(Box::new(crate::parquetio::new_writer(w))),
        f @ "db" => {
            return Err(Error::unsupported(format!("{f} output")));
        }
        f => return Err(Error::new(format!("unknown format: {f}"))),
    })
}

/// Go's `defuser`: defuses each vector before pushing it (or, without a
/// vector defuser, each value before writing it).
struct Defuser<'w> {
    sctx: Context,
    defuse: Option<VectorDefuse>,
    writer: BoxWriter<'w>,
}

impl Writer for Defuser<'_> {
    fn write(&mut self, val: &Value) -> Result<(), Error> {
        if crate::util::contains_super(val) {
            return self.writer.write(&val.defuse(&self.sctx)?);
        }
        self.writer.write(val)
    }

    fn push(&mut self, vec: &Any) -> Result<(), Error> {
        match &mut self.defuse {
            Some(defuse) => self.writer.push(&defuse(vec)),
            None => crate::write_vec(self, vec),
        }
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

    fn push(&mut self, _: &Any) -> Result<(), Error> {
        Ok(())
    }

    fn close(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

/// A BSUP writer (Go's `bsup.NewWriterWithOpts`): a column writer that
/// encodes the vectors pushed to it into column frames, or a row writer
/// (`-rows`).  Values written one at a time are pushed as vectors.
struct BsupWriter<W: Write> {
    writer: Option<superdb_vector::bsup::Writer<W>>,
    /// The context of the vectors of values written.
    sctx: Context,
}

impl<W: Write> BsupWriter<W> {
    fn new(w: W, opts: &WriterOpts) -> BsupWriter<W> {
        let bopts = superdb_vector::bsup::WriterOpts {
            frame_cap: opts.bsup_frame_cap as u64,
            rows: opts.bsup_rows,
        };
        BsupWriter {
            writer: Some(superdb_vector::bsup::new_writer(w, bopts)),
            sctx: Context::new(),
        }
    }
}

impl<W: Write> Writer for BsupWriter<W> {
    fn write(&mut self, val: &Value) -> Result<(), Error> {
        self.write_batch(std::slice::from_ref(val))
    }

    fn write_batch(&mut self, vals: &[Value]) -> Result<(), Error> {
        match superdb_vector::from_values(&self.sctx, vals) {
            Some(vec) => self.push(&vec),
            None => Ok(()),
        }
    }

    fn push(&mut self, vec: &Any) -> Result<(), Error> {
        let Some(w) = &mut self.writer else {
            return Err(Error::new("write after close"));
        };
        Ok(w.push(vec)?)
    }

    fn close(&mut self) -> Result<(), Error> {
        if let Some(w) = self.writer.take() {
            w.close()?.flush()?;
        }
        Ok(())
    }
}

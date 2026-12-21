//! Output flags (Go's `cli/outputflags`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use superdb_sio::anyio::WriterOpts;

use super::auto::Bytes;
use crate::emitter;
use crate::goflag::FlagSet;
use crate::terminal;

/// The flags that say how and where to write output.  After
/// [`Flags::init`], [`Flags::opts`] holds the writer options.
#[derive(Default)]
pub struct Flags {
    /// The output format before `init`, which may change it.  Set it
    /// before `set_flags` to change the default (as `super db` does).
    pub format: Rc<RefCell<String>>,
    is_format_set: Rc<Cell<bool>>,
    color: Rc<Cell<bool>>,
    framecap: Rc<Cell<u64>>,
    noheader: Rc<Cell<bool>>,
    pretty: Rc<Cell<i64>>,
    output_file: Rc<RefCell<String>>,
    rows: Rc<Cell<bool>>,
    split: Rc<RefCell<String>>,
    split_size: Rc<Cell<i64>>,
    unbuffered: Rc<Cell<bool>>,
    force_binary: Rc<Cell<bool>>,
    json_pretty: Rc<Cell<bool>>,
    json_shortcut: Rc<Cell<bool>>,
    superfused: Rc<Cell<bool>>,
    sup_pretty: Rc<Cell<bool>>,
    sup_shortcut: Rc<Cell<bool>>,
    /// The writer options, set by `init`.
    opts: RefCell<WriterOpts>,
    /// The output file after `init` ("" for standard output).
    file: RefCell<String>,
    /// The branch or commit the `db` format marks as HEAD (Go's
    /// `WriterOpts.DB.Head`).
    pub db_head: RefCell<String>,
}

impl Flags {
    /// Defines the format and other output flags (Go's `SetFlags`).
    pub fn set_flags(&mut self, fs: &mut FlagSet) {
        self.set_format_flags(fs);
        self.set_other_flags(fs);
    }

    fn set_other_flags(&mut self, fs: &mut FlagSet) {
        self.color = fs.bool_var(
            "color",
            true,
            "enable/disable color formatting for -S and db text output",
        );
        self.framecap = fs.uint64_var("framecap", 10000, "number of values per BSUP frame");
        self.noheader = fs.bool_var("noheader", false, "omit header for CSV and TSV output");
        self.pretty = fs.int_var(
            "pretty",
            2,
            "tab size to pretty print JSON and Super JSON output (0 for newline-delimited output",
        );
        self.output_file = fs.string_var("o", "", "write data to output file");
        self.rows = fs.bool_var(
            "rows",
            false,
            "output BSUP in row format instead of columns",
        );
        self.split = fs.string_var(
            "split",
            "",
            "split output into one file per data type in this directory (but see -splitsize)",
        );
        let (v, cell) = Bytes::zero();
        self.split_size = cell;
        fs.var(
            Box::new(v),
            "splitsize",
            "if >0 and -split is set, split into files at least this big rather than by data type",
        );
        self.unbuffered = fs.bool_var("unbuffered", false, "disable output buffering");
    }

    /// Defines the format flags (Go's `SetFormatFlags`).
    pub fn set_format_flags(&mut self, fs: &mut FlagSet) {
        if self.format.borrow().is_empty() {
            *self.format.borrow_mut() = "bsup".into();
        }
        let usage = format!(
            "format for output data [arrows,bsup,csv,db,json,line,parquet,sup,tsv,zeek] (default {})",
            self.format.borrow()
        );
        let (format, is_set) = (self.format.clone(), self.is_format_set.clone());
        fs.func("f", &usage, move |s| {
            *format.borrow_mut() = s.to_string();
            is_set.set(true);
            Ok(())
        });
        self.force_binary = fs.bool_var(
            "B",
            false,
            "allow Super Binary to be sent to a terminal output",
        );
        self.json_pretty = fs.bool_var(
            "J",
            false,
            "use formatted JSON output independent of -f option",
        );
        self.json_shortcut = fs.bool_var(
            "j",
            false,
            "use line-oriented JSON output independent of -f option",
        );
        self.superfused = fs.bool_var(
            "superfused",
            false,
            "display super values (super values are otherwise auto-defused)",
        );
        self.sup_pretty = fs.bool_var(
            "S",
            false,
            "use formatted Super JSON output independent of -f option",
        );
        self.sup_shortcut = fs.bool_var(
            "s",
            false,
            "use line-oriented Super JSON output independent of -f option",
        );
    }

    /// Settles the writer options from the flags (Go's `Init`).
    pub fn init(&self) -> Result<(), String> {
        let mut opts = WriterOpts {
            format: self.format.borrow().clone(),
            bsup_frame_cap: self.framecap.get() as usize,
            bsup_rows: self.rows.get(),
            ..WriterOpts::default()
        };
        opts.csv.no_header = self.noheader.get();
        opts.sup.superfused = self.superfused.get();
        // Go's writers treat a negative indent as zero.
        let pretty = self.pretty.get().max(0) as usize;
        opts.json.pretty = pretty;
        opts.sup.pretty = pretty;
        let mut output_file = self.output_file.borrow().clone();
        let is_format_set = self.is_format_set.get();
        if self.json_shortcut.get() || self.json_pretty.get() {
            if is_format_set || self.sup_shortcut.get() || self.sup_pretty.get() {
                return Err("cannot use -j or -J with -f, -s, or -S".into());
            }
            opts.format = "json".into();
            if !self.json_pretty.get() {
                opts.json.pretty = 0;
            }
        } else if self.sup_shortcut.get() || self.sup_pretty.get() {
            if is_format_set {
                return Err("cannot use -s or -S with -f".into());
            }
            opts.format = "sup".into();
            if !self.sup_pretty.get() {
                opts.sup.pretty = 0;
            }
        } else if !is_format_set {
            let f = superdb_sio::anyio::format_from_extension(&output_file);
            if !f.is_empty() {
                opts.format = f.into();
            }
            let ext = go_ext(&output_file);
            if ext == ".jsonl" || ext == ".ndjson" {
                opts.json.pretty = 0;
            }
        }
        if output_file == "-" {
            output_file.clear();
        }
        if output_file.is_empty()
            && self.split.borrow().is_empty()
            && !is_format_set
            && is_binary(&opts.format)
            && !self.force_binary.get()
            && terminal::stdout_is_terminal()
        {
            opts.format = "sup".into();
            opts.sup.pretty = 0;
        }
        *self.file.borrow_mut() = output_file;
        *self.opts.borrow_mut() = opts;
        Ok(())
    }

    /// The writer options (after `init`).
    pub fn opts(&self) -> WriterOpts {
        WriterOpts {
            defuse: Some(superdb_runtime::expr::writer_defuse()),
            ..self.opts.borrow().clone()
        }
    }

    /// The output file, "" for standard output (after `init`).
    pub fn file_name(&self) -> String {
        self.file.borrow().clone()
    }

    /// Opens the output writer for values in `sctx` (Go's `Open`).
    pub fn open(&self, sctx: &superdb::Context) -> Result<Box<dyn emitter::Output>, String> {
        let opts = self.opts();
        let file = self.file_name();
        let unbuffered = self.unbuffered.get();
        let split = self.split.borrow().clone();
        if !split.is_empty() {
            let size = self.split_size.get();
            if size > 0 {
                return emitter::SizeSplitter::new(sctx, &split, &file, opts, size as u64)
                    .map(|s| Box::new(s) as Box<dyn emitter::Output>);
            }
            return emitter::Split::new(sctx, &split, &file, unbuffered, opts)
                .map(|s| Box::new(s) as Box<dyn emitter::Output>);
        }
        let mut opts = opts;
        let color = file.is_empty() && self.color.get() && terminal::stdout_is_terminal();
        if color {
            opts.json.color = true;
            opts.sup.color = true;
        }
        if opts.format == "db" {
            let db = superdb_client::dbio::WriterOpts {
                head: self.db_head.borrow().clone(),
                color,
            };
            return emitter::open_db_file(sctx, &file, unbuffered, db);
        }
        emitter::open_file(sctx, &file, unbuffered, &opts)
    }
}

/// Go's `filepath.Ext`.
pub fn go_ext(path: &str) -> &str {
    let base = path.rsplit('/').next().unwrap_or(path);
    base.rfind('.').map_or("", |i| &base[i..])
}

fn is_binary(format: &str) -> bool {
    matches!(format, "arrows" | "bsup" | "parquet")
}

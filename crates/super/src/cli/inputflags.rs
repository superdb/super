//! Input flags (Go's `cli/inputflags`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use superdb_sio::anyio::ReaderOpts;

use crate::goflag::FlagSet;

/// The flags that say how to read inputs.
#[derive(Default)]
pub struct Flags {
    pub dynamic: Rc<Cell<bool>>,
    pub static_: Rc<Cell<bool>>,
    opts: Rc<RefCell<ReaderOpts>>,
    input_cap: Rc<Cell<i64>>,
    json_input_cap_bytes: Rc<Cell<i64>>,
    json_maps: Rc<Cell<bool>>,
    format: Rc<RefCell<String>>,
    /// The default of `-i` (Go sets `ReaderOpts.Format` before
    /// `SetFlags`, as `super db load` does with "auto").
    default_format: String,
}

impl Flags {
    /// Flags whose `-i` defaults to `format` (Go sets
    /// `ReaderOpts.Format` before `SetFlags`).
    pub fn with_default_format(format: &str) -> Flags {
        Flags {
            default_format: format.into(),
            ..Default::default()
        }
    }

    /// Defines the flags in `fs` (Go's `SetFlags`).
    pub fn set_flags(&mut self, fs: &mut FlagSet) {
        let opts = self.opts.clone();
        opts.borrow_mut().csv.delim = ',';
        fs.func(
            "csv.delim",
            "CSV field delimiter (default \",\")",
            move |s| {
                if s.len() != 1 {
                    return Err("CSV field delimiter must be exactly one character".into());
                }
                opts.borrow_mut().csv.delim = char::from(s.as_bytes()[0]);
                Ok(())
            },
        );
        self.dynamic = fs.bool_var("dynamic", false, "disable static type checking of inputs");
        self.format = fs.string_var(
            "i",
            &self.default_format,
            "format of input data [auto,arrows,bsup,csv,json,line,parquet,sup,tsv,zeek]",
        );
        self.input_cap = fs.int_var("inputcap", 0, "limit size of batched units of input");
        self.json_input_cap_bytes = fs.int_var(
            "json.inputcapbytes",
            0,
            "limit size in bytes of batched units of JSON input",
        );
        self.json_maps = fs.bool_var(
            "json.maps",
            false,
            "read JSON objects that look like maps (many keys that seldom repeat) as maps",
        );
        self.static_ = fs.bool_var(
            "static",
            false,
            "statically type check all inputs (reading into memory inputs that can be read only once)",
        );
    }

    /// Checks the flags after parsing (Go's `Init`).
    pub fn init(&self) -> Result<(), String> {
        if self.dynamic.get() && self.static_.get() {
            return Err("-static and -dynamic flags cannot both be enabled".into());
        }
        Ok(())
    }

    /// The reader options the flags give (Go's `ReaderOpts`).  The format
    /// is empty unless `-i` was given.
    pub fn reader_opts(&self) -> ReaderOpts {
        let mut opts = self.opts.borrow().clone();
        opts.format = self.format.borrow().clone();
        // Go keeps these as ints; a negative cap means no cap, as zero.
        opts.input_cap = self.input_cap.get().max(0) as usize;
        opts.json.input_cap_bytes = self.json_input_cap_bytes.get().max(0) as usize;
        opts.json.maps = self.json_maps.get();
        // Go's queries read BSUP with as many concurrent readers as the
        // compiler's parallelism, GOMAXPROCS by default; Rust's default
        // counts cores, not their hyper-threads.
        opts.concurrent_readers = superdb_sio::anyio::default_concurrent_readers();
        opts
    }
}

//! SuperDB's query engine compiled to WebAssembly, for browsers: the
//! book's playground and SuperLens (and super-ts's `WasmClient`).  It
//! replaces the Go builds of `book/super-example/main.go` and SuperLens's
//! `wasm/main.go`, with the union of their functions, under the same
//! names and with the same arguments:
//!
//! ```text
//! run({program, input, inputs, useLoaded, inputFormat, outputFormat,
//!      limit, superfused, flags}) -> Promise<Uint8Array | string>
//! setInputs(inputs) -> number
//! parse(program) -> {ast, error}
//! version() -> string
//! ```
//!
//! `inputs` is an array of `{name, size, read}`, where `read(offset,
//! length)` returns the `length` bytes of the file at `offset` (fewer at
//! its end), as a `Uint8Array` or a promise of one.  The engine reads a
//! file through a synchronous `read` as queries need it (random access:
//! Parquet reads only the columns a query needs, BSUP only the frames),
//! so files needn't fit in its memory.  A file whose `read` returns a
//! promise is read into memory first, since the engine runs a query
//! synchronously (see the crate's README).  `setInputs` keeps its inputs
//! for queries run with `useLoaded`.  Each input is registered under its
//! name (made unique), so a query can name it (`from 'data.json'`); a
//! query that doesn't start with `from` scans them all.
//!
//! `input` is text (a string), bytes (a `Uint8Array`) or a
//! `ReadableStream` of bytes.  With `inputs` or `useLoaded` (SuperLens) it
//! is one more input, named "input"; otherwise (the book, super-ts) it is
//! standard input, which the query scans.
//!
//! `flags`, if a string, holds the super flags of a book example
//! (separated by spaces; see Go's mdtest/spqflags): the query runs with
//! them and the defaults they don't override, as mdtest runs the example,
//! `outputFormat` is ignored, and the debug output follows the main
//! output as SUP, as the `super` command writes it to standard error.
//!
//! BSUP, Parquet and Arrow output is a `Uint8Array`; text is a string.
//! A positive `limit` stops output after about that many values, with a
//! `QueryWarning` control message in BSUP output saying so.  Super values
//! are defused unless `superfused` is true.

mod alloc;
mod files;
mod flags;
mod typer;

use std::cell::RefCell;
use std::io::Write;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use js_sys::{Array, Promise, Reflect, Uint8Array};
use superdb_compiler::compiler as comp;
use superdb_compiler::parser::{self, AST};
use superdb_compiler::semantic::UNUSED_INPUT;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_sio::anyio::{self, ReaderOpts, WriterOpts};
use superdb_vector::{Any, unlabel};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use crate::files::{Data, Files, JsFile, Local, Read0};

/// The version, from SUPER_VERSION when it was built (e.g., `git
/// describe`), else the crate's.
const VERSION: &str = match option_env!("SUPER_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

thread_local! {
    /// The inputs of the last call to setInputs.
    static LOADED: std::cell::RefCell<Files> = std::cell::RefCell::new(Files::default());
}

/// Installs the panic hook when the module starts.  A panic aborts the
/// module (WebAssembly has no unwinding here), so the query's caller sees
/// a trap; the hook first hands the panic's message, as "panic: ...", to
/// `globalThis.__superdb_panic__` if it's a function (SuperLens's worker
/// keeps it for its crash report), else to `console.error`.
#[wasm_bindgen(start)]
fn start() {
    std::panic::set_hook(Box::new(|info| {
        let msg = info.payload_as_str().unwrap_or("unknown panic").to_string();
        let at = info
            .location()
            .map(|l| format!(" (at {}:{})", l.file(), l.line()))
            .unwrap_or_default();
        let text = JsValue::from_str(&format!("panic: {msg}{at}"));
        let global = js_sys::global();
        let hook = get(&global, "__superdb_panic__");
        if let Some(f) = hook.dyn_ref::<js_sys::Function>() {
            let _ = f.call1(&JsValue::NULL, &text);
        } else if let Some(f) = get(&get(&global, "console"), "error").dyn_ref::<js_sys::Function>()
        {
            let _ = f.call1(&JsValue::NULL, &text);
        }
    }));
}

/// The version of the engine.
#[wasm_bindgen]
pub fn version() -> String {
    VERSION.to_string()
}

/// Keeps `inputs` for queries run with `useLoaded`, and returns how many
/// there are.
#[wasm_bindgen(js_name = setInputs)]
pub fn set_inputs(inputs: JsValue) -> Result<u32, JsError> {
    let mut files = Files::default();
    add_inputs(&mut files, &inputs).map_err(|e| JsError::new(&e))?;
    let n = files.files.len() as u32;
    LOADED.with(|l| *l.borrow_mut() = files);
    Ok(n)
}

/// Parses `program` and returns `{ast, error}`: the AST as JSON values
/// (as `super compile` marshals it), or the parse error.
#[wasm_bindgen]
pub fn parse(program: &str) -> JsValue {
    let out = js_sys::Object::new();
    match parser::parse_text(program) {
        Ok(ast) => {
            let sctx = superdb::Context::new();
            let buf = Shared::default();
            let opts = WriterOpts {
                format: "json".into(),
                ..WriterOpts::default()
            };
            let mut res = Ok(());
            match anyio::new_writer(&sctx, buf.clone(), &opts) {
                Ok(mut w) => {
                    for op in ast.parsed() {
                        let v = superdb_compiler::ast::Marshal::marshal(op);
                        res = res.and_then(|()| w.write(&v).map_err(|e| e.to_string()));
                    }
                    res = res.and_then(|()| w.close().map_err(|e| e.to_string()));
                }
                Err(e) => res = Err(e.to_string()),
            }
            let buf = std::mem::take(&mut *buf.0.lock().unwrap());
            let text = String::from_utf8_lossy(&buf);
            let ops = Array::new();
            for line in text.lines().filter(|l| !l.trim().is_empty()) {
                if let Ok(v) = js_sys::JSON::parse(line) {
                    ops.push(&v);
                }
            }
            let _ = Reflect::set(&out, &"ast".into(), &ops);
            let err = match res {
                Ok(()) => JsValue::NULL,
                Err(e) => js_sys::Error::new(&e).into(),
            };
            let _ = Reflect::set(&out, &"error".into(), &err);
        }
        Err(e) => {
            let _ = Reflect::set(&out, &"ast".into(), &JsValue::NULL);
            let _ = Reflect::set(&out, &"error".into(), &js_sys::Error::new(&e.to_string()));
        }
    }
    out.into()
}

/// Runs a query (see the crate's documentation).
///
/// It reads its inputs asynchronously, then runs the query in a callback
/// of the promise that reading them settles, so that if the query ends
/// the module (a panic, which is a WebAssembly trap here, or the
/// browser's stack overflow), the promise `run` returns rejects with that
/// error rather than never settling.
#[wasm_bindgen]
pub fn run(opts: JsValue) -> Promise {
    // The options and inputs as they are now: a setInputs after run
    // returns doesn't change this run's.
    let started = Opts::from_js(&opts).and_then(Opts::start);
    let started = match started {
        Ok(s) => s,
        Err(e) => return Promise::reject(&js_error(e)),
    };
    let prepared: Rc<RefCell<Option<Prepared>>> = Rc::default();
    let slot = prepared.clone();
    let read = wasm_bindgen_futures::future_to_promise(async move {
        *slot.borrow_mut() = Some(started.prepare().await.map_err(js_error)?);
        Ok(JsValue::UNDEFINED)
    });
    let query = Closure::once_into_js(move |_: JsValue| -> Result<JsValue, JsValue> {
        let p = prepared.borrow_mut().take();
        let p = p.ok_or_else(|| js_error("internal error: no query to run".into()))?;
        Ok(match p.run().map_err(js_error)? {
            Output::Bytes(b) => Uint8Array::from(b.as_slice()).into(),
            Output::Text(s) => JsValue::from_str(&s),
        })
    });
    // Promise.then, called directly: js-sys's then takes a callback that
    // returns nothing.
    let then: js_sys::Function = Reflect::get(&read, &"then".into())
        .expect("a promise has then")
        .unchecked_into();
    then.call1(&read, &query)
        .expect("then doesn't throw")
        .unchecked_into()
}

/// A query whose inputs are ready.
struct Prepared {
    opts: Opts,
    files: Files,
    lens: bool,
}

impl Prepared {
    fn run(self) -> Result<Output, String> {
        if self.lens {
            self.opts.run_lens(self.files)
        } else {
            self.opts.run_book(self.files)
        }
    }
}

fn js_error(msg: String) -> JsValue {
    js_sys::Error::new(&msg).into()
}

enum Output {
    Bytes(Vec<u8>),
    Text(String),
}

/// The arguments of run.
struct Opts {
    program: String,
    input: JsValue,
    inputs: JsValue,
    use_loaded: bool,
    input_format: String,
    output_format: String,
    limit: usize,
    superfused: bool,
    flags: Option<String>,
}

fn get(o: &JsValue, k: &str) -> JsValue {
    Reflect::get(o, &k.into()).unwrap_or(JsValue::UNDEFINED)
}

impl Opts {
    fn from_js(o: &JsValue) -> Result<Opts, String> {
        if !o.is_object() {
            return Err("run takes an object of options".into());
        }
        let string = |k: &str| get(o, k).as_string().unwrap_or_default();
        let limit = get(o, "limit").as_f64().unwrap_or(0.0);
        Ok(Opts {
            program: string("program"),
            input: get(o, "input"),
            inputs: get(o, "inputs"),
            use_loaded: get(o, "useLoaded").is_truthy(),
            input_format: string("inputFormat"),
            output_format: string("outputFormat"),
            limit: if limit > 0.0 { limit as usize } else { 0 },
            superfused: get(o, "superfused").is_truthy(),
            flags: get(o, "flags").as_string(),
        })
    }

    /// Takes the query's inputs as they are when run is called:
    /// setInputs's (a copy, which this run's input is added to) or its own.
    fn start(self) -> Result<Started, String> {
        // SuperLens's inputs, or the book's (and super-ts's) standard
        // input.
        let lens = self.use_loaded || Array::is_array(&self.inputs);
        let files = if self.use_loaded {
            LOADED.with(|l| l.borrow().clone())
        } else {
            let mut f = Files::default();
            if !self.inputs.is_undefined() && !self.inputs.is_null() {
                add_inputs(&mut f, &self.inputs)?;
            }
            f
        };
        Ok(Started {
            opts: self,
            files,
            lens,
        })
    }
}

/// A query whose inputs have been taken but not yet read.
struct Started {
    opts: Opts,
    files: Files,
    lens: bool,
}

impl Started {
    /// Gets the query's inputs ready: reads its standard input and the
    /// inputs whose read function returns a promise.  This runs in a
    /// future, where a panic would leave run's promise pending, so it
    /// allocates fallibly.
    async fn prepare(self) -> Result<Prepared, String> {
        let Started {
            opts,
            mut files,
            lens,
        } = self;
        if let Some(text) = read_input(&opts.input).await? {
            if lens {
                files.add("input", Data::Bytes(text.into()));
            } else {
                files.stdin = Some(text.into());
            }
        }
        // Read into memory the inputs whose read function returns a
        // promise, which the engine can't wait for.  The bytes are kept
        // in each input's JsFile, which setInputs's inputs share, so
        // LOADED itself never changes here.
        buffer_async_inputs(&files).await?;
        Ok(Prepared { opts, files, lens })
    }
}

impl Opts {
    /// Runs a book example (or a super-ts query) over standard input.
    fn run_book(&self, files: Files) -> Result<Output, String> {
        let mut ast = parser::parse_text(&self.program).map_err(|e| e.to_string())?;
        let mut q = QueryOpts {
            reader_opts: ReaderOpts::default(),
            reader_format: "auto".into(),
            default_format: String::new(),
            static_: false,
            dynamic: false,
            writer: WriterOpts {
                format: if self.output_format.is_empty() {
                    "bsup".into()
                } else {
                    self.output_format.clone()
                },
                ..WriterOpts::default()
            },
            superfused: true,
            debug: false,
            limit: 0,
        };
        if let Some(flags) = &self.flags {
            let f = flags::parse(flags)?;
            q.static_ = f.static_;
            q.dynamic = f.dynamic;
            q.writer = f.writer;
            q.debug = true;
        } else {
            q.writer.sup.pretty = 0;
        }
        // Writers defuse, as the super command's do.
        q.writer.defuse = Some(superdb_runtime::expr::writer_defuse());
        if files.stdin.is_some() {
            if ast.script().is_some() {
                return Err(
                    "file arguments cannot be used with a script of multiple statements".into(),
                );
            }
            ast.prepend_file_scan(&["stdio:stdin".to_string()]);
        }
        let format = q.writer.format.clone();
        let out = run_query(&ast, files, &q).map_err(|(e, _)| e)?;
        Ok(output(&format, out))
    }

    /// Runs a SuperLens query over its inputs.
    fn run_lens(&self, files: Files) -> Result<Output, String> {
        let format = if self.output_format.is_empty() {
            "bsup".to_string()
        } else {
            self.output_format.clone()
        };
        let reader_opts = ReaderOpts {
            input_cap: JSON_BATCH_VALUES,
            ..ReaderOpts::default()
        };
        let q = QueryOpts {
            reader_opts,
            reader_format: String::new(),
            // The Format menu applies only to files whose extension
            // doesn't imply a format.
            default_format: if self.input_format.is_empty() {
                "auto".into()
            } else {
                self.input_format.clone()
            },
            static_: false,
            dynamic: false,
            writer: WriterOpts {
                format: format.clone(),
                defuse: Some(superdb_runtime::expr::writer_defuse()),
                // A value to a line, as Go's anyio.WriterOpts{Format: "sup"}.
                sup: superdb_sio::supio::WriterOpts {
                    pretty: 0,
                    superfused: false,
                    color: false,
                },
                ..WriterOpts::default()
            },
            superfused: self.superfused,
            debug: false,
            limit: self.limit,
        };
        let paths = files.paths();
        let parsed = parser::parse_text(&self.program).map_err(|e| e.to_string())?;
        let scan = !paths.is_empty() && !starts_with_from(parsed.parsed());
        let mut ast = parsed.clone();
        if scan {
            if ast.script().is_some() {
                return Err(
                    "a script of multiple statements must name its inputs (e.g., from 'file.json')"
                        .into(),
                );
            }
            ast.prepend_file_scan(&paths);
        }
        let out = match run_query(&ast, files.clone(), &q) {
            Ok(out) => out,
            // The query names its own sources (e.g., in a SQL FROM
            // clause or a fork), which can't be combined with the implied scan of
            // the inputs, so run it without the scan, unless a path of
            // the fork reads the scan.  Any other error is the query's or
            // an input's.
            Err((e, true))
                if scan
                    && (e.contains("parent") || e.contains(UNUSED_INPUT))
                    && !starts_with_unsourced_path(parsed.parsed()) =>
            {
                run_query(&parsed, files, &q).map_err(|(e, _)| e)?
            }
            Err((e, _)) => return Err(e),
        };
        Ok(output(&format, out))
    }
}

/// The most values the JSON reader puts in a batch in SuperLens (Go's
/// SuperLens `jsonBatchValues`): large records would otherwise take much
/// of the engine's 4 GB.
const JSON_BATCH_VALUES: usize = 1024;

fn output(format: &str, out: Vec<u8>) -> Output {
    match format {
        "bsup" | "parquet" | "arrows" => Output::Bytes(out),
        _ => Output::Text(String::from_utf8_lossy(&out).into_owned()),
    }
}

/// Whether a query begins with a from operator, in which case it names
/// its own inputs.
fn starts_with_from(seq: &[superdb_compiler::ast::Op]) -> bool {
    use superdb_compiler::ast::Op;
    match seq.first() {
        Some(Op::FromOp(_)) => true,
        Some(Op::ScopeOp(s)) => starts_with_from(&s.body),
        _ => false,
    }
}

/// Whether a query begins with a fork or switch that has a path that
/// doesn't begin with a source, so it reads the implied scan.
fn starts_with_unsourced_path(seq: &[superdb_compiler::ast::Op]) -> bool {
    use superdb_compiler::ast::Op;
    match seq.first() {
        Some(Op::ScopeOp(s)) => starts_with_unsourced_path(&s.body),
        Some(Op::ForkOp(f)) => !f.paths.iter().all(|p| starts_with_source(p)),
        Some(Op::SwitchOp(_)) => true,
        _ => false,
    }
}

fn starts_with_source(seq: &[superdb_compiler::ast::Op]) -> bool {
    use superdb_compiler::ast::Op;
    match seq.first() {
        Some(Op::FromOp(_)) => true,
        Some(Op::ScopeOp(s)) => starts_with_source(&s.body),
        Some(Op::ForkOp(f)) => f.paths.iter().all(|p| starts_with_source(p)),
        Some(Op::SQLOp(s)) => sql_has_from(&s.body),
        _ => false,
    }
}

fn sql_has_from(body: &superdb_compiler::ast::SQLQueryBody) -> bool {
    use superdb_compiler::ast::SQLQueryBody::*;
    match body {
        SQLQuery(q) => sql_has_from(&q.body),
        SQLSelect(s) => s.from.is_some(),
        SQLUnion(u) => sql_has_from(&u.left) && sql_has_from(&u.right),
        SQLValues(_) => false,
    }
}

/// Adds the inputs in the JavaScript array `inputs` to `files`.
fn add_inputs(files: &mut Files, inputs: &JsValue) -> Result<(), String> {
    if !Array::is_array(inputs) {
        return Err("inputs must be an array".into());
    }
    for v in Array::from(inputs).iter() {
        let name = get(&v, "name").as_string().unwrap_or_default();
        let size = get(&v, "size").as_f64();
        let read = get(&v, "read");
        let (Some(size), true) = (size, read.is_function()) else {
            return Err(format!("input {name:?}: needs a read function and a size"));
        };
        // The size of a File is an integer below 2^53.
        if !(size >= 0.0 && size.fract() == 0.0 && size <= 9007199254740991.0) {
            // As JavaScript writes it (Rust writes "inf" and "NaN").
            let size: String = js_sys::Number::from(size)
                .to_string_with_radix(10)
                .map(String::from)
                .unwrap_or_default();
            return Err(format!(
                "input {name:?}: size must be a whole number of bytes, not {size}"
            ));
        }
        let read: js_sys::Function = read.unchecked_into();
        files.add(&name, Data::Js(Arc::new(JsFile::new(size as u64, read))));
    }
    Ok(())
}

/// The bytes of `input`: text, bytes, or a `ReadableStream` of bytes.
/// Blank text (or none) is no input.  It allocates fallibly (see
/// [`Started::prepare`]).
async fn read_input(input: &JsValue) -> Result<Option<Vec<u8>>, String> {
    if input.is_undefined() || input.is_null() {
        return Ok(None);
    }
    if let Some(s) = input.dyn_ref::<js_sys::JsString>() {
        if s.trim().length() == 0 {
            return Ok(None);
        }
        // Encoded in JavaScript, which throws if it can't, rather than in
        // the module, which can't fail an allocation without trapping.
        let encoder = web_sys::TextEncoder::new().map_err(|e| js_string(&e))?;
        let encode: js_sys::Function = Reflect::get(&encoder, &"encode".into())
            .map_err(|e| js_string(&e))?
            .unchecked_into();
        let b = encode.call1(&encoder, s).map_err(|_| too_large("input"))?;
        return Ok(Some(copy_bytes(b.unchecked_ref(), Vec::new())?));
    }
    if let Some(b) = input.dyn_ref::<Uint8Array>() {
        return Ok(Some(copy_bytes(b, Vec::new())?));
    }
    if let Some(stream) = input.dyn_ref::<web_sys::ReadableStream>() {
        let reader: web_sys::ReadableStreamDefaultReader = stream.get_reader().unchecked_into();
        let mut out = Vec::new();
        loop {
            let chunk = JsFuture::from(reader.read())
                .await
                .map_err(|e| js_string(&e))?;
            if get(&chunk, "done").is_truthy() {
                break;
            }
            let value = get(&chunk, "value");
            match value.dyn_ref::<Uint8Array>() {
                Some(b) => out = copy_bytes(b, out)?,
                None => return Err("only string or ReadableStream accept as input".into()),
            }
        }
        return Ok(Some(out));
    }
    Err("only string or ReadableStream accept as input".into())
}

/// The error for input that can't be read into memory.
fn too_large(what: &str) -> String {
    format!("{what} too large to read into memory")
}

/// Appends `b` to `out`, failing rather than trapping if there's no room.
fn copy_bytes(b: &Uint8Array, mut out: Vec<u8>) -> Result<Vec<u8>, String> {
    let n = b.length() as usize;
    let at = out.len();
    let end = at.checked_add(n).ok_or_else(|| too_large("input"))?;
    if end > out.capacity() {
        // Grow by at least half, as a Vec would, but fallibly.
        let want = end.max(at.saturating_add(at / 2)) - at;
        if out.try_reserve_exact(want).is_err() {
            // Handled, so not why a later trap happens.
            alloc::forget_failure();
            out.try_reserve_exact(n).map_err(|_| {
                alloc::forget_failure();
                too_large("input")
            })?;
        }
    }
    out.resize(end, 0);
    b.copy_to(&mut out[at..]);
    Ok(out)
}

fn js_string(e: &JsValue) -> String {
    if let Some(s) = e.as_string() {
        return s;
    }
    get(e, "message")
        .as_string()
        .unwrap_or_else(|| format!("{e:?}"))
}

/// The most operators a query may have (see [`run_query`]'s check).
const MAX_OPS: usize = 1_000;

/// The most bytes read from a file at once when it's read into memory.
const ASYNC_CHUNK: u64 = 8 << 20;

/// Reads into memory each input whose read function returns a promise
/// (the engine reads synchronously; see the crate's README), keeping the
/// bytes in the input's [`JsFile`].  The first time it sees an input, it
/// calls its read for a byte to learn which kind of read function it has.
/// Runs that need a file at once share one read of it.
///
/// This runs in a future, where a panic (a WebAssembly trap here) would
/// leave `run`'s promise pending forever, so it allocates fallibly and
/// doesn't panic.
async fn buffer_async_inputs(files: &Files) -> Result<(), String> {
    for (name, data) in &files.files {
        let Data::Js(f) = data else {
            continue;
        };
        if f.is_sync() || f.size == 0 || f.buffered().is_some() {
            continue;
        }
        let pending = f.loading.0.borrow().clone();
        let promise = match pending {
            Some(p) => p,
            None => {
                let (file, name) = (f.clone(), name.clone());
                let p = wasm_bindgen_futures::future_to_promise(async move {
                    let res = load(&file, &name).await;
                    *file.loading.0.borrow_mut() = None;
                    res.map(|()| JsValue::UNDEFINED).map_err(JsValue::from)
                });
                *f.loading.0.borrow_mut() = Some(p.clone());
                p
            }
        };
        JsFuture::from(promise)
            .await
            .map_err(|e| e.as_string().unwrap_or_else(|| js_string(&e)))?;
    }
    Ok(())
}

/// Learns which kind of read function `f` has, and if it returns
/// promises, reads the whole file into memory.
async fn load(f: &JsFile, name: &str) -> Result<(), String> {
    let first = match f.call(0, 1).map_err(|e| format!("{name}: {e}"))? {
        Read0::Bytes(_) => {
            f.set_sync();
            return Ok(());
        }
        Read0::Promise(p) => p,
    };
    JsFuture::from(first)
        .await
        .map_err(|e| format!("{name}: {}", files::read_error(e)))?;
    let too_large = || {
        format!(
            "{name}: file too large to read into memory ({} bytes); give a read function that returns bytes, not a promise, to read it in place",
            f.size
        )
    };
    let size = usize::try_from(f.size).map_err(|_| too_large())?;
    let mut out: Vec<u8> = Vec::new();
    out.try_reserve_exact(size).map_err(|_| {
        alloc::forget_failure();
        too_large()
    })?;
    while out.len() < size {
        let off = out.len();
        let want = (size - off).min(ASYNC_CHUNK as usize);
        let promise = match f
            .call(off as u64, want)
            .map_err(|e| format!("{name}: {e}"))?
        {
            Read0::Promise(p) => p,
            Read0::Bytes(b) => Promise::resolve(&JsValue::from(b)),
        };
        let v: JsValue = JsFuture::from(promise)
            .await
            .map_err(|e| format!("{name}: {}", files::read_error(e)))?;
        let b = v
            .dyn_into::<Uint8Array>()
            .map_err(|_| format!("{name}: couldn't read this file: read's promise resolved to something other than a Uint8Array"))?;
        let n = (b.length() as usize).min(want);
        if n == 0 {
            return Err(format!(
                "{name}: the browser returned less of this file than it should have; if it has changed since it was opened, open it again"
            ));
        }
        // Within the capacity reserved, so this doesn't allocate.
        out.resize(off + n, 0);
        b.subarray(0, n as u32).copy_to(&mut out[off..]);
    }
    f.set_buffered(out.into());
    Ok(())
}

/// How to run a query.
struct QueryOpts {
    reader_opts: ReaderOpts,
    /// The format the compiler reads every file in, if not empty (Go's
    /// `env.ReaderOpts.Format`, which `-i` sets): else a file's
    /// extension decides, or default_format.
    reader_format: String,
    default_format: String,
    static_: bool,
    dynamic: bool,
    writer: WriterOpts,
    superfused: bool,
    /// Write the debug output, as SUP, after the main output (the book).
    debug: bool,
    limit: usize,
}

/// A buffer that two writers share.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Compiles and runs `ast` over `files` and returns its output, or an
/// error and whether it came from compiling the query.
fn run_query(ast: &AST, files: Files, q: &QueryOpts) -> Result<Vec<u8>, (String, bool)> {
    let files = Arc::new(Local(files));
    let mut env = Environment::new();
    env.reader_opts = q.reader_opts.clone();
    env.opener = Some(files.clone());
    let env = Arc::new(env);
    let cenv = comp::Environment {
        db: None,
        file_typer: Some(comp::FileTyperRef(Rc::new(typer::Typer {
            files,
            reader_opts: q.reader_opts.clone(),
            static_: q.static_,
        }))),
        default_format: q.default_format.clone(),
        dynamic: q.dynamic,
        fuse_input: false,
        reader_format: q.reader_format.clone(),
        static_: q.static_,
        runtime: Some(comp::RuntimeEnvRef(env.clone())),
    };
    if ast.script().is_some() {
        return Err((
            "a script of multiple statements isn't supported in the browser yet".into(),
            true,
        ));
    }
    let compile = || -> Result<superdb_dag::Main, String> {
        let mut main = comp::analyze(ast, &cenv, false).map_err(|e| e.to_string())?;
        comp::optimize(&mut main, &cenv, 1)?;
        // Each operator pulls from the one before it, a few frames deeper
        // on the stack: in a browser, some 3,000 in a row overflow it.
        let n = superdb_compiler::optimizer::count_ops(&mut main);
        if n > MAX_OPS {
            return Err(format!(
                "query has too many operators ({n}; the limit in the browser is {MAX_OPS})"
            ));
        }
        Ok(main)
    };
    let main = compile().map_err(|e| (e, true))?;
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let mut query = Query::new(&rctx, env, &main).map_err(|e| (e.to_string(), true))?;
    let buf = Shared::default();
    let res = copy(&mut query, &rctx, buf.clone(), q);
    let _ = query.pull(true);
    drop(query);
    res.map_err(|e| (e, false))?;
    let out = std::mem::take(&mut *buf.0.lock().unwrap());
    Ok(out)
}

/// Pulls the query's output into `buf`: the main output in the writer's
/// format and, for the book, the debug output after it as SUP.
fn copy(
    query: &mut Query,
    rctx: &superdb_runtime::Context,
    buf: Shared,
    q: &QueryOpts,
) -> Result<(), String> {
    let sctx = &rctx.sctx;
    let mut w = anyio::new_writer(sctx, buf.clone(), &q.writer).map_err(|e| e.to_string())?;
    let mut debug: Option<anyio::BoxWriter<'static>> = None;
    let mut defuse = (!q.superfused).then(|| (superdb_runtime::expr::writer_defuse().0)(sctx));
    let mut n = 0;
    let mut warning = None;
    let res = loop {
        let vec = match query.pull(false) {
            Ok(Some(v)) => v,
            Ok(None) => break Ok(()),
            Err(e) => break Err(e.to_string()),
        };
        if matches!(vec, Any::Control(_)) {
            continue;
        }
        let (vec, label) = unlabel(&vec);
        let Some(vec) = vec else {
            continue;
        };
        match label {
            "main" => {
                let defused;
                let vec = match &mut defuse {
                    Some(d) => {
                        defused = d(vec);
                        &defused
                    }
                    None => vec,
                };
                if let Err(e) = w.push(vec) {
                    break Err(e.to_string());
                }
                n += vec.len() as usize;
                if q.limit > 0 && n >= q.limit {
                    warning = Some(format!(
                        "showing the first {n} values; refine the query to see the rest"
                    ));
                    break Ok(());
                }
            }
            "debug" if q.debug => {
                // As the super command writes debug values: plain SUP,
                // not defused.
                let w = debug.get_or_insert_with(|| {
                    Box::new(superdb_sio::supio::Writer::new(
                        buf.clone(),
                        superdb_sio::supio::WriterOpts {
                            pretty: 0,
                            superfused: true,
                            color: false,
                        },
                    ))
                });
                if let Err(e) = w.push(vec) {
                    break Err(e.to_string());
                }
            }
            _ => {}
        }
    };
    let closed = w.close().map_err(|e| e.to_string());
    if let Some(mut d) = debug {
        let _ = d.close();
    }
    res?;
    closed?;
    if let Some(msg) = warning
        && q.writer.format == "bsup"
    {
        write_warning(buf, &msg)?;
    }
    Ok(())
}

/// Appends a BSUP control message with a QueryWarning (as Go's
/// `queryio.BSUPWriter.WriteControl` writes it) to `buf`.
fn write_warning(buf: Shared, msg: &str) -> Result<(), String> {
    use superdb::{Type, Value};
    let sctx = superdb::Context::new();
    let rec = Value::record([("warning", Value::String(msg.to_string()))]);
    let inner = rec.try_typ(&sctx).map_err(|e| e.to_string())?;
    let Type::Named(named) = sctx
        .lookup_type_named("QueryWarning", &inner)
        .map_err(|e| e.to_string())?
    else {
        return Err("internal error: QueryWarning isn't a named type".into());
    };
    let v = Value::Named(named, Box::new(rec));
    let mut w = superdb::bsup::Writer::new(buf);
    w.write_control(&v).map_err(|e| e.to_string())?;
    w.finish().map_err(|e| e.to_string())?;
    Ok(())
}

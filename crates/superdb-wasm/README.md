# superdb-wasm

SuperDB's query engine (the Rust compiler and runtime) compiled to
WebAssembly for browsers.  It replaces the two Go builds of `super` for
`GOOS=js GOARCH=wasm`: the book's playground (`book/super-example`, which
loads it as `book/src/super.wasm`) and SuperLens (whose
`scripts/build-wasm-rust.sh` builds it).  super-ts's `WasmClient` runs on
it too.

## Building

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.130 --locked
crates/superdb-wasm/build.sh [OUT]       # default OUT: target/superdb-wasm/pkg
```

`OUT` gets `superdb_wasm_bg.wasm` and `superdb_wasm.js`, wasm-bindgen's
ES-module glue (its `web` target), which works in browsers, workers and
Node.  With binaryen's `wasm-opt` in `PATH` the script also shrinks the
module (`-Oz`).  No C compiler or Go is needed.

The crate is a workspace of its own (excluded from the root one) so that its
`[patch]` of the `zstd` crate applies to it alone: parquet and arrow-ipc
decompress zstd with the `zstd` crate, which binds zstd's C library, and
building that for wasm32 needs clang.  `port/patches/zstd-ruzstd` stands
in for it here with the pure-Rust ruzstd decoder.  It decodes only: nothing
in the browser writes zstd (the Parquet and Arrow writers don't compress).

`make test-wasm` builds it and runs every book example through it in Node
(`tests/book.mjs`), comparing with the native `super`.

## API

The union of the Go builds' functions, under their names and arguments:

```js
import init, {run, setInputs, parse, version} from "./superdb_wasm.js"
await init({module_or_path: "super.wasm"})   // or a WebAssembly.Module, or bytes

await run({program, input, inputs, useLoaded, inputFormat, outputFormat, limit, superfused, flags})
setInputs(inputs)   // -> number of inputs
parse(program)      // -> {ast, error}
version()           // -> string
```

- `inputs`: an array of `{name, size, read}`, where `read(offset, length)`
  returns the file's bytes from `offset` (fewer only at its end), as a
  `Uint8Array` or a promise of one.  Each is registered under its name,
  made unique (`data.json`, `data (2).json`), so a query can name it
  (`from 'data.json'`); a query that doesn't start with `from` scans them
  all, and if that fails because the query names its own sources (a SQL
  `FROM` or a `from` in a `fork`), it runs without the scan, as SuperLens's Go engine does, unless
  another path of the `fork` reads the scan.
- `setInputs` keeps its inputs for `run({useLoaded: true, ...})`.
- `input`: a string, `Uint8Array` or `ReadableStream`.  With `inputs` or
  `useLoaded` (SuperLens) it is one more input, named `input`; otherwise
  (the playground, super-ts) it is standard input, which the query scans.
- `inputFormat` is the format of inputs whose names don't imply one
  (SuperLens's Format menu); `outputFormat` defaults to `bsup`.
- `flags`, a string, holds a book example's super flags (Go's
  `mdtest/spqflags`): the query runs with them and the defaults they don't
  override, and the debug output follows the main output as SUP.
- BSUP, Parquet and Arrow output is a `Uint8Array`, text a string.  A
  positive `limit` stops after about that many values, with a
  `QueryWarning` control message in BSUP output.  Super values are defused
  unless `superfused`.
- A query's error rejects the promise with an `Error` whose message is
  the one `super` prints.

## Reading files: synchronous random access, or buffering

The engine runs a query synchronously, as the native one does on each of
its threads: its readers are `std::io::Read + Seek` (and BSUP's are
positional), and Parquet asks for a footer and then for the column chunks
a query needs.  A JavaScript `read` that returns bytes at once
(SuperLens's, which uses `FileReaderSync` in its worker) plugs straight in:
each read the engine makes calls it, with a 1 MiB read-ahead for formats
read from start to end, so a file is never held whole in memory and
Parquet and BSUP read only what a query needs.

A `read` that returns a promise can't be waited for in the middle of a
synchronous read.  The ways to wait are:

1. **Make the engine async**: every reader and operator would have to be
   `async`, or a query run as a state machine that yields on each read.
   That rewrites the runtime (and parquet-rs's synchronous reader), for
   the browser alone.
2. **Block on the promise from another thread** (SharedArrayBuffer and
   `Atomics.wait`): needs WebAssembly threads, which need the page to be
   cross-origin isolated (COOP and COEP headers).  SuperLens's
   `public/_headers` sends neither, and the book is served by GitHub Pages,
   which can't.
3. **JSPI** (JavaScript Promise Integration), which suspends WebAssembly
   on a promise: not in every browser yet, and wasm-bindgen doesn't
   support it.
4. **Read the file into memory first**, asynchronously, then run the query
   synchronously over the bytes.

This crate does 4 for promise-returning reads and keeps the synchronous
path for the rest: before a query runs, `run` (which is async) calls the
`read` of each input it hasn't seen yet for one byte; if that returns a
promise, it reads the whole file that way, 8 MiB at a time, and the query
then reads it from memory.  The bytes are kept with the input, so an
input given to `setInputs` is read in once, by the first run that needs
it (runs that need it at once share that read), and a run never changes
`setInputs`'s inputs (a run's own `input` is only that run's).  `run`
takes its options and `setInputs`'s inputs when it's called, so a
`setInputs` right after it doesn't change that run.  So every caller works, the ones with a synchronous
`read` (SuperLens) keep true random access, and an asynchronous one costs
memory: a file must fit in the engine's 4 GB, or the run fails with "file
too large to read into memory" (as does an `input` too big to copy in).
A synchronous `read` has no such limit: files over 4 GB are read in place.
An input's `size` must be a whole number of bytes.  When JSPI is everywhere, `read` could await in place
(the reader would wrap a suspending import), with no change to the API.

## One thread

WebAssembly in a browser has threads only with SharedArrayBuffer, so only
on cross-origin isolated pages (see above).  The runtime's
`single-thread` feature, which this crate turns on, runs a query on the
caller's thread: the operators that pull their parents from threads of
their own (the mux's pumps, fork's and switch's router, combine, merge and
the joins' race) take turns instead, and the BSUP, JSON and Parquet
readers read serially.  A branch of a fork that is pulled less often than
another has what it hasn't taken queued in memory (see
`superdb-runtime/src/op/router_st.rs`).  Sorts don't spill (there's no
disk), so they hold their input in memory.

A panic aborts the module (wasm32-unknown-unknown has no unwinding), after
the panic hook hands its message to `globalThis.__superdb_panic__` or
`console.error`: the query's WebAssembly trap (a `RuntimeError`) rejects
`run`'s promise.  The query runs in a `then` callback of the promise that
reading its inputs settles, so that this, and the browser's own stack
overflow (a `RangeError`), reject the promise rather than escaping as an
uncaught error.  Reading the inputs, which runs in a future, doesn't panic
(it allocates fallibly), since a trap there would leave the promise
pending.

**The module restarts itself** after either, or after any other error
that a JavaScript function the module called threw through it (e.g.,
output too long for a JavaScript string): the aborted call never
released what it held, so `superdb_wasm.js` (wasm-bindgen's glue, which
`build.sh` wraps in `js/restart.js`) discards that instance, makes a new
one from the compiled module (about 2 ms; its memory is new, so nothing
leaks), gives it the inputs `setInputs` last gave (those read with
promises are read again), and rejects the call with an ordinary `Error`:
"query or data nested too deeply for the browser; it has restarted, so
other queries can run", "out of memory (needed N MB more, with M MB in
use); ...", "the query engine failed (...); ...", or "the query engine
crashed (...); ...".  Runs under way on the old instance fail with "the
query engine restarted while this query ran; run it again", and their
inputs' `read`s fail, so they stop reading.  If the new instance can't be
made (the browser may not have freed the old one's memory yet), the call
says "it couldn't restart yet, and will try again on the next query", and
the next call does.  Callers needn't reload anything: the book's playground shows
the error, and SuperLens's worker reports it as a query's error.

The JavaScript engine's stack (about 1 MB in V8), not the module's (8 MiB,
set by `build.sh`), is what deep recursion overflows, so the wasm build
has lower limits: values nest at most 1,000 levels (JSON and the schemas
of Parquet files too) and their types 1,504; a query's parentheses,
brackets and the like nest at most 250 levels and its expressions 1,000
(so a filter of up to 1,000 terms, `x==1 or x==2 or ...`, is fine); a
query has at most 1,000 operators in a row and 1,000 in all once its
operator calls are expanded (counting functions' and constants'); and a
user-defined function recurses at most 500 calls, past which it returns
`error("stack overflow in function ...")` as native super does at 10,000.
The limits give native super's errors in the common cases; a query that
overflows the stack anyway restarts the module (above).  See
port/DIVERGENCES.md.

## Not in the browser

HTTP and HTTPS inputs (superdb-runtime's `http` feature, which is off: no
sockets, and its TLS needs C), S3, and databases (`super db`, superdb-db).
A query that reads a URL fails with "HTTP inputs are not available in this
build of super"; one that
names a file that isn't an input fails with "file does not exist".
Scripts of several statements need superdb-db, so they fail too.

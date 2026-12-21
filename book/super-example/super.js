// The playground's engine: SuperDB's Rust query engine compiled to
// WebAssembly (crates/superdb-wasm), loaded from /super.wasm with the
// JavaScript glue that wasm-bindgen makes for it (pkg/superdb_wasm.js,
// built by `make` in book/).
import init, {parse, run} from './pkg/superdb_wasm.js';

class Super {
  /**
   * Instantiates a new `Super` instance from a given wasm file URL.
   * @static
   * @param {string} url - The URL of the wasm file to instantiate.
   * @returns {Promise<Super>} A promise that resolves to a new `Super` instance.
   */
  static async instantiate(url) {
    await init({module_or_path: url});
    return new Super();
  }

  /**
   * Executes a query using the provided options and returns the result.
   * @async
   * @param {Object} opts - The options for the query.
   * @param {string} [opts.query] - The program to execute.
   * @param {string | ReadableStream} [opts.input] - The input data for the query.
   * @param {'auto' | 'arrows' | 'bsup' | 'csv' | 'json' | 'line' | 'parquet' | 'sup' | 'tsv' | 'zeek' | 'zjson'} [opts.inputFormat] - The format of the input data.
   * @param {'arrows' | 'bsup' | 'csv' | 'json' | 'line' | 'parquet' | 'sup' | 'tsv' | 'zeek' | 'zjson'} [opts.outputFormat] - The desired format of the output data.
   * @param {string[]} [opts.flags] - The super flags of a docs example (see mdtest/spqflags).  If given, the query runs with these flags and the defaults they don't override, and outputFormat is ignored.
   * @returns {Promise<string | Uint8Array>} A promise that resolves to the query's output.
   */
  run(args) {
    return run({
      input: args.input,
      inputFormat: args.inputFormat,
      program: args.query,
      outputFormat: args.outputFormat,
      flags: args.flags?.join(' '),
    });
  }

  /**
   * Parses the given query string and returns the result.
   * @param {string} query - The query string to parse.
   * @returns {{ast: any, error: Error | null}} The parsed result.
   */
  parse(query) {
    return parse(query);
  }
}

let db;

Super.instantiate(document.location.origin + '/super.wasm')
  .then((instance) => db = instance);

export async function super_(...args) {
  function waitFor(func) {
    return new Promise((resolve) => {
      function check() {
        if (func()) resolve();
        setTimeout(check, 25);
      }
      check();
    });
  }

  await waitFor(() => db);
  try {
    return await db.run(...args);
  } catch (e) {
    // A WebAssembly trap (a panic) or the browser's stack overflow comes
    // as an Error that says so, and the engine restarts itself (see
    // crates/superdb-wasm/README.md).
    // Show an error as the super command does, without an "Error: " prefix.
    return e instanceof Error ? e.message : String(e);
  }
}

// Tests of the module's JavaScript API that the book's examples don't
// cover: inputs read with promises, setInputs, errors, and limits.
//
//   node crates/superdb-wasm/tests/api.mjs PKG
//
// PKG is wasm-bindgen's output directory (--target web).  Each test gets
// a fresh instance of the module.  It exits nonzero if any test fails.

import { readFileSync } from "node:fs"
import { dirname, resolve } from "node:path"
import { fileURLToPath, pathToFileURL } from "node:url"
import { gunzipSync } from "node:zlib"

const [pkg] = process.argv.slice(2)
if (!pkg) {
  console.error("usage: node api.mjs PKG")
  process.exit(2)
}
const glue = pathToFileURL(resolve(pkg, "superdb_wasm.js")).href
const bytes = readFileSync(resolve(pkg, "superdb_wasm_bg.wasm"))
const data = (name) => {
  const b = readFileSync(resolve(dirname(fileURLToPath(import.meta.url)), "data", name))
  return name.endsWith(".gz") ? gunzipSync(b) : b
}
let instances = 0

async function fresh() {
  const mod = await import(`${glue}?${instances++}`)
  const exports = await mod.default({ module_or_path: bytes })
  return { mod, memory: exports.memory }
}

// Settles p, failing if it takes longer than ms (a run that never settles).
function within(p, ms = 20000) {
  let timer
  return Promise.race([
    p.finally(() => clearTimeout(timer)),
    new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error(`still pending after ${ms} ms`)), ms)
    }),
  ])
}

async function rejection(p) {
  try {
    const v = await within(p)
    return { value: v }
  } catch (e) {
    return { error: e }
  }
}

function file(name, text, { async = false, delay = 0 } = {}) {
  const b = new TextEncoder().encode(text)
  return {
    name,
    size: b.length,
    read: (off, len) => {
      const s = b.slice(off, off + len)
      if (!async) return s
      return new Promise((res) => setTimeout(() => res(s), delay))
    },
  }
}

const tests = {
  // An input read with promises that can't fit in memory fails the run
  // with an error, rather than trapping in the future that reads it and
  // leaving the promise pending.
  async "an async input too big for memory is an error"() {
    const { mod } = await fresh()
    for (const size of [3.9e9, 5e9]) {
      const read = async (_off, len) => new Uint8Array(Math.min(len, 1 << 20))
      const r = await rejection(mod.run({ program: "count()", outputFormat: "sup", inputs: [{ name: "f.json", size, read }] }))
      if (!r.error || !/file too large to read into memory/.test(r.error.message)) {
        throw new Error(`size ${size}: ${r.error ? r.error.message : "no error"}`)
      }
    }
    // And the module still works.
    expect(await within(mod.run({ program: "values 1+1", input: "", outputFormat: "sup" })), "2\n")
  },

  // Recursion and nesting deeper than the browser's stack would allow give
  // error values or errors, as native super's limits do, and don't leak.
  async "deep recursion and nesting don't overflow the stack"() {
    const { mod, memory } = await fresh()
    const udf = { program: 'fn overflow(n): (overflow(n+1)) values overflow(this)', input: "1", outputFormat: "sup" }
    expect(await within(mod.run(udf)), 'error("stack overflow in function \\"overflow\\"")\n')
    const deep = "[".repeat(5000) + "1" + "]".repeat(5000)
    const before = memory.buffer.byteLength
    for (let i = 0; i < 50; i++) {
      await within(mod.run(udf))
      const r = await rejection(mod.run({ program: "count()", input: deep, outputFormat: "sup" }))
      if (!r.error || r.error instanceof RangeError) throw new Error(`nesting 5000: ${r.error ?? r.value}`)
      const q = await rejection(mod.run({ program: "values " + deep, input: "", outputFormat: "sup" }))
      if (!q.error || q.error instanceof RangeError || !/nested too deeply/.test(q.error.message)) {
        throw new Error(`query nested 5000: ${q.error ?? q.value}`)
      }
    }
    const grew = (memory.buffer.byteLength - before) / 1048576
    if (grew > 32) throw new Error(`memory grew ${grew} MB over 50 runs`)
  },

  // A useLoaded run's own input isn't added to setInputs's inputs.
  async "a useLoaded run's input doesn't stay"() {
    const { mod } = await fresh()
    mod.setInputs([file("f.sup", "{a:1}\n{a:2}\n", { async: true })])
    expect(await within(mod.run({ useLoaded: true, input: "{a:3}", program: "count()", outputFormat: "sup" })), "3\n")
    expect(await within(mod.run({ useLoaded: true, program: "count()", outputFormat: "sup" })), "2\n")
  },

  // A run still reading its inputs doesn't undo a later setInputs.
  async "a pending run doesn't overwrite a newer setInputs"() {
    const { mod } = await fresh()
    mod.setInputs([file("a.sup", "{a:1}\n", { async: true, delay: 50 })])
    const pending = mod.run({ useLoaded: true, program: "values a", outputFormat: "sup" })
    await new Promise((r) => setTimeout(r, 10))
    mod.setInputs([file("b.sup", "{b:2}\n")])
    expect(await within(pending), "1\n")
    expect(await within(mod.run({ useLoaded: true, program: "values b", outputFormat: "sup" })), "2\n")
  },

  // Data read with promises is read once and kept for later runs.
  async "an async input is read once"() {
    const { mod } = await fresh()
    const f = file("f.sup", "{a:1}\n{a:2}\n", { async: true })
    let calls = 0
    const read = f.read
    f.read = (o, l) => (calls++, read(o, l))
    mod.setInputs([f])
    expect(await within(mod.run({ useLoaded: true, program: "count()", outputFormat: "sup" })), "2\n")
    const after = calls
    expect(await within(mod.run({ useLoaded: true, program: "sum(a)", outputFormat: "sup" })), "3\n")
    if (calls !== after) throw new Error(`read ${calls - after} more times`)
  },

  // A query that names its own inputs, anywhere in it, runs without the
  // implied scan of the inputs.
  async "queries that name their inputs"() {
    const { mod } = await fresh()
    mod.setInputs([file("a.sup", "{a:1}\n{a:2}\n"), file("b.sup", "{b:1}\n")])
    for (const [program, want] of [
      ["select a from a.sup", "{a:1}\n{a:2}\n"],
      ["const x=1 select a from a.sup", "{a:1}\n{a:2}\n"],
      ["select a from (from a.sup)", "{a:1}\n{a:2}\n"],
      ["fork (from a.sup) (from b.sup) | sort this", "{a:1}\n{a:2}\n{b:1}\n"],
      ["op o: (from a.sup) o", "{a:1}\n{a:2}\n"],
      ["count()", "3\n"],
    ]) {
      expect(await within(mod.run({ useLoaded: true, program, outputFormat: "sup" })), want)
    }
    // Without the scan, these would drop the inputs that the other paths read.
    for (const program of [
      "fork (pass) (from a.sup)",
      "const x=1 fork (from a.sup) (select a)",
      "switch a case 1 (from a.sup) default (pass)",
    ]) {
      const msg = await failure(mod.run({ useLoaded: true, program, outputFormat: "sup" }))
      if (!msg.includes("from operator doesn't use its input")) throw new Error(`${program}: ${msg}`)
    }
  },

  // A query naming a file that isn't an input fails to compile with "file
  // does not exist", as native super's does (const-from-err.yaml).
  async "a missing file is a compile error"() {
    const { mod } = await fresh()
    const r = await rejection(
      mod.run({ program: "const x = [values {x:1},2 | put y[(from noa.json | bar+1)]:=1]\nvalues x", outputFormat: "sup" }),
    )
    const msg = r.error?.message ?? ""
    for (const want of ["file does not exist", "cannot read data in constant expression", 'no such field "bar"']) {
      if (!msg.includes(want)) throw new Error(`no ${JSON.stringify(want)} in: ${msg || r.value}`)
    }
  },
  // A read of 1 MiB or more after the read-ahead window is used up starts
  // the window over (round 2's regression: the next small read panicked).
  async "a value over 1 MiB in a file read in place"() {
    const { mod } = await fresh()
    const b = new TextEncoder().encode('{"a":"' + "x".repeat(3 << 20) + '"}\n' + '{"b":1}\n'.repeat(10))
    expect(await within(mod.run({ program: "count()", inputs: [syncFile("f.json", b)], outputFormat: "sup" })), "11\n")
  },

  // A file of 4 GiB or more read in place isn't cut short.  A Parquet file
  // is split around a gap that makes it 4 GiB + 10 bytes long: the reader
  // reads its footer past 4 GiB and its data at the start, so it doesn't
  // read the gap.
  async "a file over 4 GiB read in place"() {
    const { mod } = await fresh()
    const pq = data("a12.parquet")
    const tail = pq.readUInt32LE(pq.length - 8) + 8
    const head = pq.subarray(0, pq.length - tail)
    const end = pq.subarray(pq.length - tail)
    const size = 2 ** 32 + 10
    const read = (off, len) => {
      const out = new Uint8Array(Math.min(len, size - off))
      for (let i = 0; i < out.length; i++) {
        const at = off + i
        out[i] = at < head.length ? head[at] : at >= size - end.length ? end[at - (size - end.length)] : 0
      }
      return out
    }
    expect(await within(mod.run({ program: "values a", inputs: [{ name: "f.parquet", size, read }], outputFormat: "sup" })), "1\n2\n")
  },

  // Text, bytes and streams too big to copy into the module are errors.
  async "input too big for memory is an error"() {
    const { mod } = await fresh()
    let msg = await failure(mod.run({ program: "count()", input: new Uint8Array(2.5e9), outputFormat: "sup" }))
    if (!/too large to read into memory/.test(msg)) throw new Error(`Uint8Array: ${msg}`)
    const chunk = new Uint8Array(64 << 20)
    let left = 80
    const input = new ReadableStream({ pull: (c) => (left-- > 0 ? c.enqueue(chunk) : c.close()) })
    msg = await failure(mod.run({ program: "count()", input, outputFormat: "sup" }))
    if (!/too large to read into memory/.test(msg)) throw new Error(`stream: ${msg}`)
    expect(await within(mod.run({ program: "values 1+1", input: "", outputFormat: "sup" })), "2\n")
  },

  // A size that isn't a number of bytes is an error, not an empty file.
  async "a bad size is an error"() {
    const { mod } = await fresh()
    for (const size of [NaN, -1, -Infinity, 1.5]) {
      const msg = await failure(mod.run({ program: "count()", inputs: [{ name: "f.json", size, read: () => new Uint8Array(0) }], outputFormat: "sup" }))
      if (!msg.includes(`size must be a whole number of bytes, not ${size}`)) throw new Error(`size ${size}: ${msg}`)
    }
  },

  // run takes its options and setInputs's inputs when it's called.
  async "setInputs after run doesn't change the run"() {
    const { mod } = await fresh()
    const enc = (s) => new TextEncoder().encode(s)
    mod.setInputs([syncFile("a.sup", enc("{a:1}"))])
    const p = mod.run({ useLoaded: true, program: "values a", outputFormat: "sup" })
    mod.setInputs([syncFile("b.sup", enc("{b:2}"))])
    expect(await within(p), "1\n")
  },

  // Runs at once that need a file read with promises share one read of it.
  async "concurrent runs read an async input once"() {
    const { mod } = await fresh()
    const b = new TextEncoder().encode("{a:1}\n".repeat(1000))
    let calls = 0
    mod.setInputs([{ name: "a.sup", size: b.length, read: async (o, l) => (calls++, b.slice(o, o + l)) }])
    const runs = [1, 2, 3].map(() => within(mod.run({ useLoaded: true, program: "count()", outputFormat: "sup" })))
    expect((await Promise.all(runs)).join(""), "1000\n1000\n1000\n")
    // A byte to learn the kind of read function, then the file.
    if (calls !== 2) throw new Error(`${calls} reads`)
  },

  // Types and schemas nested deeper than the browser's stack allows are
  // errors, as are queries with more operators than it allows.
  async "deep types and long queries don't overflow the stack"() {
    const { mod } = await fresh()
    let msg = await failure(mod.run({ program: "count()", inputs: [syncFile("a.bsup", data("arrays-3000.bsup.gz"))], outputFormat: "sup" }))
    if (!/a\.bsup/.test(msg)) throw new Error(`BSUP: ${msg}`)
    msg = await failure(mod.run({ program: "count()", inputs: [syncFile("r.parquet", data("records-3000.parquet.gz"))], outputFormat: "sup" }))
    if (!/Parquet schema nested too deeply/.test(msg)) throw new Error(`Parquet: ${msg}`)
    msg = await failure(mod.run({ program: "values 1 " + "| where true ".repeat(6000), input: "", outputFormat: "sup" }))
    if (!/too many operators in a row/.test(msg)) throw new Error(`operators: ${msg}`)
    const body = Array(400).fill("put x:=x+1").join(" | ")
    msg = await failure(mod.run({ program: `op f: ( ${body} ) values {x:1} ` + "| f ".repeat(20), input: "", outputFormat: "sup" }))
    if (!/too many operators/.test(msg)) throw new Error(`op calls: ${msg}`)
  },

  // A long left-deep chain, as in a filter of many terms, isn't nesting
  // (which the browser bounds at 250).
  async "a filter of 999 terms"() {
    const { mod } = await fresh()
    const where = "where " + Array.from({ length: 999 }, (_, i) => `x==${i}`).join(" or ")
    expect(await within(mod.run({ program: where, input: "{x:3} {x:1000}", outputFormat: "sup" })), "{x:3}\n")
  },
  // A BSUP file whose super footer's fused type is too deep for the
  // browser (a union for each level of values nested up to 600 deep) has
  // no static type, but reads.
  async "a BSUP input with a deep fused type"() {
    const { mod } = await fresh()
    const inputs = [syncFile("x.bsup", data("ladder-600.bsup.gz"))]
    expect(await within(mod.run({ program: "count()", inputs, outputFormat: "sup" })), "600\n")
    // A filter, which the file's zone maps can't prune without the type.
    expect(await within(mod.run({ program: 'where a=="s" | count()', inputs, outputFormat: "sup" })), "1\n")
  },

  // BSUP output of values whose fused types are too deep for the browser
  // (a union for each level of records nested up to 600 or 900 deep) gives
  // frames the fused type any and the super footer none, and reads back.
  async "BSUP output with deep fused types"() {
    const { mod } = await fresh()
    for (const n of [600, 900]) {
      const input = Array.from({ length: n }, (_, k) => "{a:".repeat(k + 1) + '"s"' + "}".repeat(k + 1)).join("\n")
      const out = await within(mod.run({ program: "values this", input, inputFormat: "sup", outputFormat: "bsup" }))
      const b = out instanceof Uint8Array ? out : new TextEncoder().encode(out)
      expect(await within(mod.run({ program: "count()", inputs: [syncFile("o.bsup", b)], outputFormat: "sup" })), `${n}\n`)
    }
  },

  // A named type nested too deeply is a plain error.
  async "named types nested too deeply"() {
    const { mod } = await fresh()
    for (const n of [1504, 1505, 2000]) {
      const decls = "type n0=int64 " + Array.from({ length: n }, (_, i) => `type n${i + 1}=n${i}`).join(" ")
      const msg = await failure(mod.run({ program: decls + ` values cast(1,<n${n}>)`, input: "", outputFormat: "sup" }))
      if (!/type nested more than \d+ deep/.test(msg)) throw new Error(`${n}: ${msg}`)
    }
  },

  // Operators in functions' bodies and constants' queries count too.
  async "too many operators in a function or constant"() {
    const { mod } = await fresh()
    const body = Array(400).fill("put x:=x+1").join(" | ")
    for (const q of [`fn g(): ((values {x:1} ${"| f ".repeat(20)})) values g()`, `const c = (values {x:1} ${"| f ".repeat(20)}) values c`]) {
      const msg = await failure(mod.run({ program: `op f: ( ${body} ) ${q}`, input: "", outputFormat: "sup" }))
      if (!/too many operators/.test(msg)) throw new Error(msg)
    }
  },

  // A query that overflows the browser's stack anyway (here, recursion
  // times expression nesting) fails with an Error, and the module
  // restarts: later runs work, with setInputs's inputs, and restarts
  // don't leak.
  async "the module restarts after a stack overflow"() {
    const { mod } = await fresh()
    mod.setInputs([syncFile("a.sup", new TextEncoder().encode("{a:1}"))])
    const deep = { program: `fn f(n): (n<=0 ? 0 : ${"abs(".repeat(10)}f(n-1)${")".repeat(10)}) values f(499)`, input: "", outputFormat: "sup" }
    const r = await rejection(mod.run(deep))
    if (!r.error || r.error instanceof RangeError || !/nested too deeply for the browser/.test(r.error.message)) {
      throw new Error(`first: ${r.error ? `${r.error.constructor.name}: ${r.error.message}` : r.value}`)
    }
    expect(await within(mod.run({ useLoaded: true, program: "values a", outputFormat: "sup" })), "1\n")
    globalThis.gc?.()
    const before = process.memoryUsage().rss
    for (let i = 0; i < 300; i++) await rejection(mod.run(deep))
    globalThis.gc?.()
    await new Promise((res) => setTimeout(res, 50))
    globalThis.gc?.()
    const grew = (process.memoryUsage().rss - before) / 1048576
    if (grew > 256) throw new Error(`memory grew ${Math.round(grew)} MB over 300 restarts`)
    expect(await within(mod.run({ useLoaded: true, program: "values a", outputFormat: "sup" })), "1\n")
  },

  // A restart whose new instance can't be made (as when the browser
  // hasn't freed the old one's memory) is tried again by the next call.
  async "a restart that fails is tried again"() {
    const { mod } = await fresh()
    mod.setInputs([syncFile("a.sup", new TextEncoder().encode("{a:1}"))])
    const Instance = WebAssembly.Instance
    let fail = true
    WebAssembly.Instance = function (m, imports) {
      if (fail) {
        fail = false
        throw new RangeError("WebAssembly.Instance(): Out of memory: Cannot allocate Wasm memory")
      }
      return new Instance(m, imports)
    }
    let r
    try {
      r = await rejection(mod.run(DEEP))
    } finally {
      WebAssembly.Instance = Instance
    }
    if (!r.error || r.error instanceof RangeError || !/will try again/.test(r.error.message)) {
      throw new Error(`first: ${r.error ? `${r.error.constructor.name}: ${r.error.message}` : r.value}`)
    }
    for (let i = 0; i < 3; i++) {
      expect(await within(mod.run({ useLoaded: true, program: "values a", outputFormat: "sup" })), "1\n")
    }
  },

  // An error thrown through the module by a function it calls (here, SUP
  // output longer than V8's longest string) ends the instance too.
  async "an error thrown through the module restarts it"() {
    const { mod } = await fresh()
    const r = await rejection(mod.run(TOO_LONG))
    if (!r.error || !/has restarted/.test(r.error.message)) {
      throw new Error(`first: ${r.error ? `${r.error.constructor.name}: ${r.error.message}` : "no error"}`)
    }
    expect(await within(mod.run({ program: "values 1", input: "", outputFormat: "sup" })), "1\n")
  },

  // SQL that names a JSON or CSV file knows its columns, and a pipe query
  // doesn't look for them.
  async "SQL knows the columns of JSON and CSV files"() {
    const { mod } = await fresh()
    const inputs = [file("a.json", '{"k":"x","a":1}\n'), file("b.csv", "k,b\nx,y\n")]
    const run = (program) => within(mod.run({ program, inputs, outputFormat: "sup" }))
    expect(await run("SELECT * FROM a.json JOIN b.csv USING (k)"), '{k:"x",a:1,b:"y"}\n')
    expect(await run("from b.csv | values c"), 'error("no such field c")\n')
    const err = (await rejection(run("SELECT c FROM b.csv"))).error
    if (!err || !/"c" is not a column or table/.test(err.message)) throw new Error(`misspelled: ${err?.message}`)
    let bytes = 0
    const read = (_off, len) => {
      bytes += len
      return new Uint8Array(len).fill(0x20)
    }
    const big = { name: "big.json", size: 2e8, read }
    const r = await rejection(mod.run({ program: "SELECT * FROM big.json", inputs: [big], outputFormat: "sup" }))
    if (!r.error || !/reading all of big.json \(200 MB\) first/.test(r.error.message)) {
      throw new Error(`big: ${r.error ? r.error.message : r.value}`)
    }
    if (bytes > 1e7) throw new Error(`read ${bytes} bytes of big.json`)
  },

  // A run stops reading when it reaches its limit, rather than reading
  // the rest of the file and holding its values in memory.
  async "a limit stops reading"() {
    const { mod } = await fresh()
    const file = syncFile("a.json", new TextEncoder().encode('{"a":1}\n'.repeat(4 << 20)))
    let bytes = 0
    const read = (off, len) => {
      const b = file.read(off, len)
      bytes += b.length
      return b
    }
    const out = await within(mod.run({ program: "", inputs: [{ ...file, read }], outputFormat: "bsup", limit: 1000 }))
    if (bytes > file.size / 4) throw new Error(`read ${bytes} of ${file.size} bytes`)
    const n = await within(mod.run({ program: "count()", inputs: [syncFile("a.bsup", out)], outputFormat: "sup" }))
    if (Number(n) < 1000 || Number(n) > 10000) throw new Error(`returned ${n} values`)
  },

  // A run that a restart ended stops reading its inputs.
  async "a run ended by a restart stops reading"() {
    const { mod } = await fresh()
    let reads = 0
    const size = 256 << 20
    const slow = {
      name: "b.json",
      size,
      read: (off, len) => {
        reads++
        return new Promise((res) => setTimeout(() => res(new Uint8Array(Math.min(len, size - off)).fill(0x20)), 5))
      },
    }
    const long = mod.run({ program: "count()", inputs: [slow], outputFormat: "sup" })
    long.catch(() => {})
    await new Promise((res) => setTimeout(res, 100))
    if (reads === 0) throw new Error("the long run hasn't read")
    await rejection(mod.run(DEEP))
    const at = reads
    const r = await rejection(long)
    if (!r.error || !/restarted while this query ran/.test(r.error.message)) {
      throw new Error(`long run: ${r.error ? r.error.message : r.value}`)
    }
    await new Promise((res) => setTimeout(res, 300))
    if (reads > at + 1) throw new Error(`${reads - at} reads after the restart`)
  },

  // An input's getters run on the input itself (a getter of a class's
  // private field fails on any other object).
  async "inputs with getters"() {
    const { mod } = await fresh()
    class Input {
      #b
      name = "a.sup"
      constructor(b) {
        this.#b = b
      }
      get size() {
        return this.#b.length
      }
      read = (off, len) => this.#b.slice(off, off + len)
    }
    const b = new TextEncoder().encode("{a:1}")
    expect(await within(mod.run({ program: "values a", inputs: [new Input(b)], outputFormat: "sup" })), "1\n")
    mod.setInputs([new Input(b)])
    expect(await within(mod.run({ useLoaded: true, program: "values a", outputFormat: "sup" })), "1\n")
  },

  // A call made after an import threw through the module, before the run
  // it threw in has failed, goes to a new instance.
  async "a call after an import threw goes to a new instance"() {
    const { mod } = await fresh()
    const r = mod.run(TOO_LONG)
    let settled = false
    r.then(
      () => (settled = true),
      () => (settled = true),
    )
    const errors = []
    let calls = 0
    await new Promise((done) => {
      const step = () => {
        try {
          mod.parse("values 1")
        } catch (err) {
          errors.push(err.message)
        }
        if (settled || ++calls > 1e6) done()
        else queueMicrotask(step)
      }
      queueMicrotask(step)
    })
    if (errors.length) throw new Error(`parse failed: ${errors[0]}`)
    const err = (await rejection(r)).error
    if (!err || !/has restarted/.test(err.message)) throw new Error(`run: ${err?.message}`)
  },

  // When an import throws through the module, the run it threw in gets its
  // error, and other runs under way are told the module restarted.
  async "other runs are told the module restarted"() {
    const { mod } = await fresh()
    const size = 64 << 20
    const slow = {
      name: "b.json",
      size,
      read: (off, len) => new Promise((res) => setTimeout(() => res(new Uint8Array(Math.min(len, size - off)).fill(0x20)), 5)),
    }
    const other = mod.run({ program: "count()", inputs: [slow], outputFormat: "sup" })
    other.catch(() => {})
    const [a, b] = await Promise.all([rejection(mod.run(TOO_LONG)), rejection(other)])
    if (!a.error || !/failed \(Cannot create a string/.test(a.error.message)) throw new Error(`the run: ${a.error?.message}`)
    if (!b.error || !/restarted while this query ran/.test(b.error.message)) throw new Error(`the other: ${b.error?.message}`)
  },
}

// A query whose SUP output is longer than V8's longest string.
const TOO_LONG = {
  program: "fn dbl(s, n): (n==0 ? s : dbl(s||s, n-1)) values dbl('x', 20)",
  input: "1\n".repeat(520),
  outputFormat: "sup",
}

// A query that overflows the browser's stack.
const DEEP = {
  program: `fn f(n): (n<=0 ? 0 : ${"abs(".repeat(10)}f(n-1)${")".repeat(10)}) values f(499)`,
  input: "",
  outputFormat: "sup",
}

// An input whose read function returns bytes.
function syncFile(name, b) {
  return { name, size: b.length, read: (off, len) => b.subarray(off, off + len) }
}

// A run's error message, failing if it succeeded or overflowed the stack.
async function failure(p) {
  const r = await rejection(p)
  if (!r.error) throw new Error(`no error: ${JSON.stringify(r.value)}`)
  if (r.error instanceof RangeError || r.error instanceof WebAssembly.RuntimeError) {
    throw new Error(`${r.error.constructor.name}: ${r.error.message}`)
  }
  return r.error.message
}

function expect(got, want) {
  if (got !== want) throw new Error(`got ${JSON.stringify(got)}, want ${JSON.stringify(want)}`)
}

// A trap in the module's own microtasks escapes as an uncaught error (and
// leaves a run pending, which within reports): note it and go on.
let uncaught = []
process.on("uncaughtException", (e) => uncaught.push(e.message))
process.on("unhandledRejection", (e) => uncaught.push(e?.message ?? String(e)))

let failed = 0
for (const [name, t] of Object.entries(tests)) {
  uncaught = []
  try {
    await t()
    if (uncaught.length) throw new Error(`uncaught: ${uncaught.join("; ")}`)
    console.log(`ok   ${name}`)
  } catch (e) {
    failed++
    console.log(`FAIL ${name}: ${e.message}`)
  }
}
console.log(`${Object.keys(tests).length - failed} passed, ${failed} failed`)
process.exit(failed ? 1 : 0)

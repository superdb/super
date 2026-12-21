// Runs every mdtest-spq example of the book through the WebAssembly module
// (as the book's playground runs it) and through the native super command
// (as mdtest runs it), and compares their output.
//
//   node crates/superdb-wasm/tests/book.mjs PKG SUPER [BOOK]
//
// PKG is wasm-bindgen's output directory (--target web), SUPER the native
// super binary, and BOOK the book's directory (default: book).  An
// example's output is what super writes to stdout and stderr together, or
// its error; the module's is what run returns, or the message it rejects
// with (as the playground shows it).  It prints each example that differs
// and exits nonzero if any does, except the ones in SKIP, which need what
// a browser doesn't have.

import { spawnSync } from "node:child_process"
import { readdirSync, readFileSync, statSync } from "node:fs"
import { join, relative, resolve } from "node:path"
import { pathToFileURL } from "node:url"

const [pkg, superArg, book = "book"] = process.argv.slice(2)
const superBin = superArg && resolve(superArg)
if (!pkg || !superArg) {
  console.error("usage: node book.mjs PKG SUPER [BOOK]")
  process.exit(2)
}

// Examples that can't run in a browser, by file and line, with why.
const SKIP = {}

const mod = await import(pathToFileURL(resolve(pkg, "superdb_wasm.js")).href)
await mod.default({ module_or_path: readFileSync(resolve(pkg, "superdb_wasm_bg.wasm")) })

function* markdownFiles(dir) {
  for (const name of readdirSync(dir).sort()) {
    const p = join(dir, name)
    if (statSync(p).isDirectory()) yield* markdownFiles(p)
    else if (name.endsWith(".md")) yield p
  }
}

// The mdtest-spq examples of a Markdown file: {line, spq, input, flags, fails}.
function examples(text) {
  const out = []
  const lines = text.split("\n")
  for (let i = 0; i < lines.length; i++) {
    const m = lines[i].match(/^(\s*)(```+|~~~+)\s*(mdtest-spq\b.*)$/)
    if (!m) continue
    const [, indent, fence, info] = m
    // mdBook's classes: the info string split on space, tab and comma.
    const words = info.split(/[ \t,]+/).filter(Boolean)
    if (words[0] !== "mdtest-spq") continue
    const body = []
    let j = i + 1
    for (; j < lines.length; j++) {
      if (lines[j].trim().startsWith(fence[0].repeat(fence.length)) && lines[j].trim().replace(/[`~]/g, "") === "") break
      body.push(lines[j].startsWith(indent) ? lines[j].slice(indent.length) : lines[j])
    }
    const content = body.join("\n") + "\n"
    // Sections are separated by one or more "#"-prefixed lines.
    const sections = content.split(/(?:^#.*\n)+/m)
    if (sections.length === 4) {
      out.push({
        line: i + 1,
        spq: sections[1],
        input: sections[2],
        expected: sections[3],
        flags: words.slice(1).filter((w) => w.startsWith("-")),
        fails: words.includes("fails"),
      })
    }
    i = j
  }
  return out
}

function runNative(ex, cwd) {
  const args = ["-i=auto", ...spqArgs(ex.flags), "-c", ex.spq]
  const hasInput = ex.input.trim() !== ""
  if (hasInput) args.push("-")
  const r = spawnSync("sh", ["-c", 'exec "$0" "$@" 2>&1', superBin, ...args], {
    input: hasInput ? ex.input : "",
    cwd,
    encoding: "utf8",
    timeout: 60000,
  })
  return { out: r.stdout, ok: r.status === 0 }
}

// mdtest/spqflags's Args: the flags and the defaults they don't override.
function spqArgs(flags) {
  const kinds = [
    ["-static", ["-static", "-dynamic"]],
    ["-s", ["-s", "-S", "-j", "-J", "-f=csv", "-f=line", "-f=tsv"]],
    ["", ["-superfused"]],
  ]
  const out = []
  for (const [def, fs] of kinds) {
    const f = flags.find((f) => fs.includes(f)) ?? def
    if (f) out.push(f)
  }
  return out
}

async function runWasm(ex) {
  try {
    const out = await mod.run({ program: ex.spq, input: ex.input, flags: ex.flags.join(" ") })
    return { out: typeof out === "string" ? out : new TextDecoder().decode(out), ok: true }
  } catch (e) {
    return { out: e instanceof Error ? e.message : String(e), ok: false }
  }
}

let total = 0
let same = 0
let skipped = 0
const differ = []
const start = performance.now()
let wasmMs = 0
for (const file of markdownFiles(join(book, "src"))) {
  const rel = relative(book, file)
  for (const ex of examples(readFileSync(file, "utf8"))) {
    total++
    const id = `${rel}:${ex.line}`
    if (SKIP[id]) {
      skipped++
      continue
    }
    const native = runNative(ex, join(book, "src"))
    const t = performance.now()
    const wasm = await runWasm(ex)
    wasmMs += performance.now() - t
    // An error is compared as the message super prints, without the
    // final newline.
    const n = native.ok ? native.out : native.out.trimEnd()
    const w = wasm.ok ? wasm.out : wasm.out.trimEnd()
    if (native.ok === wasm.ok && n === w) {
      same++
    } else {
      differ.push({ id, ex, native, wasm })
    }
  }
}
for (const d of differ) {
  console.log(`--- ${d.id} ${d.ex.flags.join(" ")}`)
  console.log(`query: ${JSON.stringify(d.ex.spq)}`)
  console.log(`native (${d.native.ok ? "ok" : "fails"}): ${JSON.stringify(d.native.out)}`)
  console.log(`wasm   (${d.wasm.ok ? "ok" : "fails"}): ${JSON.stringify(d.wasm.out)}`)
}
console.log(
  `${total} examples: ${same} the same, ${differ.length} different, ${skipped} skipped ` +
    `(${Math.round(performance.now() - start)} ms, ${Math.round(wasmMs)} ms in wasm)`,
)
process.exit(differ.length ? 1 : 0)

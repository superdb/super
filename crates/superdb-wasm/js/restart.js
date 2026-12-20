
// The module's API, over the glue above.  When a call ends the module, a
// WebAssembly trap (a RuntimeError: a panic, or running out of memory),
// the browser's own stack overflow (a RangeError, or in Firefox an
// InternalError), or any other error that a function the module called
// threw through it, what the module held is never released, so it can't
// be used again.  These functions then make a new instance of the compiled
// module, which has memory of its own, give it the inputs setInputs last
// gave, and fail the call with an ordinary Error that says what happened,
// so later calls work.  If the new instance can't be made (e.g., the
// browser hasn't yet freed the old one's memory), the next call tries
// again.  Each instance has a glue of its own (makeGlue), so a callback of
// the old one's that runs later can't reach the new one, and the reads of
// queries still running on the old one fail, which ends them.

const RESTARTED = "the query engine restarted while this query ran; run it again"

// The instance calls go to.  Its glue is null if it couldn't be made.
let current = engine(null)
current.glue = makeGlue(current)
// What was compiled, for new instances.
let compiled
// The argument setInputs last succeeded with, if it has.
let loaded

function engine(glue) {
  let kill
  const died = new Promise((_, reject) => (kill = reject))
  died.catch(() => {})
  // dead: the instance can't be used.  unwound: what an import threw
  // through the instance, which ends it.  restarted: the error that runs
  // under way get when another call restarts the module.
  return { glue, died, kill, dead: false, unwound: undefined, restarted: undefined }
}

// Called by makeGlue with the imports it gives the instance of engine e:
// an import that throws unwinds the module's stack without releasing what
// it held, so it ends the instance.  (Imports whose errors the module
// handles catch them, and don't throw.)
function wrapImports(e, imports) {
  for (const ns of Object.values(imports)) {
    for (const [name, f] of Object.entries(ns)) {
      if (typeof f !== "function") continue
      ns[name] = function (...args) {
        try {
          return f.apply(this, args)
        } catch (err) {
          if (e.unwound === undefined) {
            e.unwound = err
            // The run whose call threw usually fails with err, which
            // restarts the module and fails the other runs with
            // e.restarted.  If none does (err was thrown in the middle of
            // a run's step, which never ends), the runs fail with err.
            setTimeout(() => e.restarted === undefined && e.kill(err), 0)
          }
          e.dead = true
          throw err
        }
      }
    }
  }
  return imports
}

/**
 * Loads the module (see wasm-bindgen's `init`).
 */
export default async function init(module_or_path) {
  const exports = await current.glue.init(module_or_path)
  compiled = current.glue.module()
  return exports
}

/**
 * Loads the module synchronously (see wasm-bindgen's `initSync`).
 */
export function initSync(module) {
  const exports = current.glue.initSync(module)
  compiled = current.glue.module()
  return exports
}

export function parse(program) {
  return call((g) => g.parse(program))
}

export function version() {
  return call((g) => g.version())
}

export function start() {
  call((g) => g.start())
}

export function setInputs(inputs) {
  const n = call((g, e) => g.setInputs(guardInputs(e, inputs)))
  loaded = { inputs }
  return n
}

export function run(opts) {
  let e
  let p
  try {
    e = live()
    try {
      e.glue.allocFailed()
    } catch {}
    if (opts && Array.isArray(opts.inputs)) opts = { ...opts, inputs: guardInputs(e, opts.inputs) }
    p = e.glue.run(opts)
  } catch (err) {
    return Promise.reject(e ? crashed(e, err) : err)
  }
  // A run that was under way when another ended the module fails too.
  return Promise.race([p, e.died]).then(
    (v) => {
      // An import threw through the instance in another run's call, and
      // this one went on.
      if (e.unwound !== undefined) {
        crashed(e, e.unwound)
        throw e.restarted
      }
      return v
    },
    (err) => {
      if (err === e.restarted) throw err
      throw crashed(e, e.unwound ?? err)
    },
  )
}

function call(f) {
  const e = live()
  try {
    const v = f(e.glue, e)
    if (e.unwound !== undefined) throw e.unwound
    return v
  } catch (err) {
    throw crashed(e, e.unwound ?? err)
  }
}

// live returns the instance to use, making one if the last restart
// couldn't.
function live() {
  // An import threw through the current instance, and the call it threw
  // in hasn't restarted the module yet.
  if (current.dead && current.glue !== null) restart(current)
  if (current.glue !== null) return current
  try {
    install()
  } catch (err) {
    throw new Error(`the query engine couldn't restart (${err.message}); try again`, { cause: err })
  }
  return current
}

// Inputs whose reads fail once the instance of e is dead, so that a query
// still running on it stops reading (the module handles a read's error as
// it does any other).  Each is a plain object with the input's name and
// size (read once, from the input, so getters see it as this) and a read
// that calls the input's.
function guardInputs(e, inputs) {
  if (!Array.isArray(inputs)) return inputs
  return inputs.map((input) => {
    if (input === null || typeof input !== "object") return input
    let name, size, read
    try {
      ;({ name, size, read } = input)
    } catch {
      return input
    }
    if (typeof read !== "function") return input
    return {
      name,
      size,
      read(...args) {
        if (e.dead) throw new Error(RESTARTED)
        return read.apply(input, args)
      },
    }
  })
}

function isBroken(e, err) {
  return (
    e.unwound !== undefined ||
    err instanceof WebAssembly.RuntimeError ||
    err instanceof RangeError ||
    (err instanceof Error && err.name === "InternalError")
  )
}

// crashed restarts the module if err ended it, and returns the error to
// report.
function crashed(e, err) {
  if (!isBroken(e, err)) return err
  let why
  if (err instanceof WebAssembly.RuntimeError) {
    why = trapped(e, err)
  } else if (err instanceof RangeError || err.name === "InternalError") {
    why = "query or data nested too deeply for the browser"
  } else {
    why = `the query engine failed (${err.message})`
  }
  return new Error(`${why}; ${restart(e)}`, { cause: err })
}

// What a trap means: an allocation that failed (WebAssembly gives a module
// at most 4 GB), or else a panic or bug.
function trapped(e, err) {
  const memory = e.glue?.exports()?.memory
  const mb = memory ? Math.round(memory.buffer.byteLength / 1048576) : 0
  let failed = 0
  try {
    failed = e.glue.allocFailed()
  } catch {}
  if (failed > 0) {
    return `out of memory (needed ${Math.max(1, Math.round(failed / 1048576))} MB more, with ${mb} MB in use)`
  }
  if (mb >= 3584) return `out of memory (the engine had ${mb} MB)`
  return `the query engine crashed (${err.message})`
}

// restart ends the instance of e and makes a new one, if it's still the
// current one, and says what happened.
function restart(e) {
  e.dead = true
  if (current === e && compiled !== undefined) {
    try {
      install()
    } catch {
      // The next call tries again.
      current = engine(null)
    }
  }
  if (e.restarted === undefined) {
    e.restarted = new Error(RESTARTED)
    e.kill(e.restarted)
  }
  return current.glue !== null
    ? "it has restarted, so other queries can run"
    : "it couldn't restart yet, and will try again on the next query"
}

// install makes a new instance from the compiled module, gives it the
// inputs setInputs last gave, and makes it the current one.  It throws if
// the instance can't be made.
function install() {
  const e = engine(null)
  const glue = makeGlue(e)
  glue.initSync({ module: compiled })
  e.glue = glue
  current = e
  if (loaded) {
    try {
      glue.setInputs(guardInputs(e, loaded.inputs))
    } catch {
      loaded = undefined
    }
  }
}

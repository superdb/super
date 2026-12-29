# Rust development plan: the team on the Rust code base

This is the plan for the phase after cutover (PORT.md, "Cutover"), when
the whole team moves to this repo.  The work then turns to performance
projects and new features.  The aim of this plan is to let the team
move fast without losing what the port established: results that match
Go except where we decided otherwise, and speed at least Go's.

Most of this can start before cutover.  Items marked **(now)** are
worth doing while the port finishes, because they get harder to
recover later.

## 1. Go stays the oracle

The port's best bug finder has been running Go and Rust on the same
input and comparing the results.  Keep that working after cutover.

* **Pin super-go.**  At cutover, tag the last Go release and keep a
  built binary of it at a fixed commit.  The `SUPER=` comparison
  tests (which read the ztests and book in this repo, not Go's tree),
  the interop tests, and the fuzzers keep using it.
  Without SUPER set, these tests pass without checking anything, so CI
  must always set it.
* **Results, not plans.**  The tests no longer compare parse trees or
  query plans with Go's, so the optimizer can change without listing each
  difference from Go.  `crates/superdb-compiler/tests/plans.rs` compares
  plans with saved copies of Rust's own instead.
* **Triage DIVERGENCES.md (now).**  It has about 240 entries.  Once
  Rust deliberately differs, it is the record of where Go stops being
  the answer, and without it people will "fix" Rust back to a Go bug.
  Give each entry one status:
  - *Go bug, fixed in Rust.*  Rust is right; Go is never the answer
    here.
  - *Deliberate difference.*  A design choice (for example, Arrow IPC
    metadata layout, lagged journal deletes).  Steve and Noah confirm each.
  - *Shared bug, not yet fixed.*  Go and Rust are both wrong (for
    example, the fork-join hangs).  These go on the backlog (section 6).
  Then reorganize the file by area, with the status in each heading,
  so it can be searched.
* **When Rust adds features Go doesn't have,** the comparison tests
  skip them by construction, since Go errors on the syntax.  New
  features need their own tests and fuzzing; see section 2.

## 2. Make the review harnesses permanent (now)

Each deep review during the port built fuzzers and differential tests
that found real bugs.  Some became committed tests, but the strongest
versions live only in reviewers' scratch directories, which get
deleted.  Collect them before they're lost.

* **One command:** `cargo xtask fuzz <family> [--scale quick|full]
  [--seed N]`, with every failure printing a minimal repro and its
  seed.  Families, each with a known bug it found:

  | Family | Compares | Found |
  |---|---|---|
  | `prune` | pruned vs unpruned BSUP scans, files and lakes, random filters over mixed-type multi-frame files | bool and `::any` frames skipped; reversed super-frame order |
  | `order` | BSUP input vs the same data as SUP, for order-sensitive queries (head, tail, uniq, sort stability, fork) | unordered scans changing results |
  | `json` | JSON input vs SUP input, and vs Go, over many operators | fused super vectors leaking into results |
  | `bsup-bytes` | Rust BSUP output vs Go's, byte for byte, including `-superfused` | encoder order of super vectors |
  | `parquet` | Go and Rust writing and reading Parquet and Arrow for every mappable type | five Go bugs; type mapping |
  | `corrupt` | mutated BSUP, Parquet, Arrow and JSON files: errors, never panics or hangs | a decode-thread panic hanging super |
  | `journal` | concurrent commits, tail moves and fault injection on file and S3 storage | lost updates, clobbered tables |

* **CI:** `quick` scale on every PR (a few minutes in total); `full`
  scale nightly, with any failing seed filed as an issue.
* **Test rules, from what flaked during the port:** no fixed sleeps
  (wait on an event); no wall-clock comparisons in unit tests
  (`ops::tests::merge_cost_is_not_per_value` fails under load: count
  work instead of timing it); a new test must fail without its fix.

## 3. Performance tracking

Performance during the port was checked by hand with hyperfine on a
shared machine whose load average often passed 20, so measurements were
noisy and small regressions could slip through.  Before the
performance projects start:

* **A fixed benchmark set,** versioned in the repo, with its data
  fetched by a script: GitHub archive (JSON and BSUP), the 5M-row
  generated files (JSON, BSUP, Parquet), var.json (many record types),
  e100k, a DuckDB-written Parquet file, a lake with many small
  objects, and `super -c 'values 1'` for startup.  Each case records
  wall time, CPU time and peak RSS.
* **A quiet machine.**  A dedicated instance (not the shared port box)
  runs the set on every PR and nightly.  It compares against main and
  against the pinned Go, and comments on the PR when a case moves
  beyond a threshold (for example, 10% slower, or 20% more memory).
* **Known performance work to seed the backlog:**
  - Allocator: mimalloc keeps memory freed by decode threads, so
    Parquet on DuckDB-style files peaks at about 2× Go's RSS (about
    20 MB per decode thread, not growing with the data).  Measured in
    port/notes/memory.md with `make bench` (`cargo xtask bench`), which
    is the start of the fixed benchmark set above: no allocator setting
    saves the memory within 3% of speed everywhere.  Turning off
    transparent huge pages (`--features alloc-no-thp`) saves 2-4× on
    most queries but costs up to 40% on short queries that build big
    hash tables.  Decided: mimalloc with its default settings, no THP
    or purge tuning, as no setting met the 3% budget everywhere.  The
    measurement features and the bench stay.
  - Live heap above Go's: e100k BSUP to JSON (the BSUP reader's 256 MiB
    read-ahead) and JSON to BSUP (the BSUP writer); a sort's peak
    doesn't follow `-sortmem`.  See port/notes/memory.md.
  - Per-vector runtime cost: `pass` with `-inputcap 1` is about 4×
    slower than with large batches, from SUP input as well as JSON.
  - var.json to BSUP: 1.3× Go's wall time with a third of its CPU.
    Likely the BSUP writer runs on one thread.
  - Parquet row-group statistics: Go skips row groups by their
    statistics; Rust reads them all.
  - UDF recursion on string input (`fn loop(v): loop(v+1)`) takes
    about 100 s; Go is instant.

## 4. Onboarding map

The Rust layout doesn't mirror Go's package for package, so someone
who knows the Go code won't find things by name.  Write ONBOARDING.md
with:

* **Crate map with Go equivalents.**  A first cut, to be checked and
  filled in:

  | Crate | Holds | Go equivalent |
  |---|---|---|
  | `superdb` | values, types and contexts of the ADM; SUP and BSUP encodings, row and column frames, zone maps | root package, `sup`, `bsup` |
  | `superdb-vector` | vectors, super vectors, defuse, `vbuild`, `vhash` | `vector` |
  | `superdb-dag` | the DAG between compiler and runtime | `compiler/dag` |
  | `superdb-compiler` | parser, semantic pass, optimizer, pruner | `compiler` |
  | `superdb-runtime` | operators, expressions, rungen, exec, BSUP and JSON readers | `runtime`, `runtime/vam`, `runtime/exec` |
  | `superdb-sio` | input and output formats, `anyio` detection | `sio` |
  | `superdb-db` | storage engines, journal, tables, branches, commits, writer | `db`, `pkg/storage` |
  | `superdb-service` | `super db serve`, MCP | `service` |
  | `superdb-client` | HTTP client, query I/O | `api/client`, `api/queryio` |
  | `superdb-regexp` | Go-compatible regular expressions | Go's `regexp` |
  | `super` | the `super` command and `gentoken` | `cmd/super`, `cmd/gentoken` |
  | `xtask` | ztest runner, pass and skip lists | `ztest` |

* **Core concepts, a page each:** values and types in a context;
  vectors, super types, fuse and defuse; BSUP row and column frames and
  zone maps; pushdown (projection, filters, ordering); the journal and
  commit protocol, including why giving up after retries is by design.
* **How to work:** the Makefile targets; running a single ztest;
  comparing with Go (`SUPER=`); running a fuzz family; where
  DIVERGENCES.md fits; the benchmark set.

## 5. How work runs

PORT.md, "After parity", already says human review resumes once the
port matches Go.  In more detail:

* Humans review humans' PRs, and Noah or Nibs review any PR that
  changes a format, the journal protocol, or a public interface.
* An agent's PR still gets a deep review before a human sees it: every
  check, a fresh reviewer, a repro for each finding, and tests that
  fail without their fix.  The human review then focuses on design.
* Every PR that changes behavior says whether it matches Go, fixes a
  Go bug, or is a deliberate difference, and updates DIVERGENCES.md if
  so.
* Performance PRs include the benchmark set's before-and-after numbers
  from the quiet machine.

## 6. Backlog to seed

Already listed in PORT.md, "After parity": the parser on rust-peg,
morsel-driven parallelism, done handling in the router and the merge,
and what counts as a fit in a cast to a union.  Also deferred during the
port:

* **Commit contention.**  Optimistic locking can starve a writer.  The
  branch commit retry limit is 100 as a stopgap; a design that bounds
  waiting is wanted.
* **Mixed Go and Rust writers on S3.**  A Go tail move deletes entries
  immediately and takes no lock, so with a concurrent Go `vacate` a
  Rust commit can be reported as landed when it was lost.  Goes away
  when Go is retired.
* **Graceful shutdown.**  `super` exits on SIGINT without joining its
  threads.
* **Set order after display defuse,** and sort and top over super(all)
  keys.
* **Nested INTERVAL columns in Parquet** (top-level ones work).
* **Client and service paths onto vectors:** client query I/O and
  `LoadBody`.
* **rustfs in CI,** so the S3 tests run there (an 85 MB download, so
  it needs a cache).
* **S3 reads from a read plan.**  The S3 reader rounds every read to
  8 KiB cached blocks, so it fetches more bytes than Go: one Parquet
  column 54 MB against Go's 35 MB (the same number of GETs), and a
  one-field projection of a 24-object BSUP table 513 MB against
  88 MB.  Keep that simple cache for now.  The right fix is to
  precompute every read a query will make and build range requests
  from that plan, merging nearby ranges and splitting big ones.
  That's easy for Parquet, whose column-chunk ranges come from the
  footer and the projection, and harder for BSUP, which needs the
  frame index, zone maps and projection.  Don't tune the block size
  or add exact-range special cases to the cache in the meantime.
* **Form-specialized arithmetic and comparison loops.**  Go generates
  a loop for every operator, number kind and pair of operand forms
  (flat, dict, view, const) in genarithfuncs.go and
  gencomparefuncs.go.  The port replaced them with generic loops that
  pick the form per slot: arith.rs's `Nums::get` matches on it, and
  compare.rs's `compare_forms` calls a boxed closure that does two
  recursive `int_value`-style lookups per slot.  Results match Go
  (`forms_agree`), but hot filters and arithmetic over big inputs are
  likely slower.  Benchmark against Go first (e.g. `where x > 5` and
  `+` over e100k).  If the gap is real, write each loop once, generic
  over a per-form accessor, and match on the form pair outside the
  loop, so the compiler emits one specialized loop per combination,
  as Go's generator does, with no generated source.
* **Revisit macOS TLS trust.**  The platform verifier links
  CoreFoundation and Security, about 1.6 ms of startup on every run;
  consider loading them only on first HTTPS use.

## 7. Decisions needed

For Steve and Noah, before the team starts:

1. Which divergences are deliberate (section 1).
2. Where the quiet benchmark machine lives, and the regression
   thresholds (section 3).
3. The CI budget for nightly full-scale fuzzing (section 2).
4. The allocator trade-off: memory or speed (section 3).
5. Which PRs need Noah's or Nibs's review beyond the default
   (section 5).

# Porting super to Rust

This file is the plan and the process for porting the `super` command
from Go (superdb/super) to Rust (this repo).  It is written for the team
and for the AI agents doing much of the work.  Keep it short and current:
update the plan tables when tasks start and finish, and put history in
PRs, not here.

## Goal and end state

The `super` binary, the BSUP/serde library crate, and eventually the
database and service are implemented here.  The Go repo keeps working
until cutover, then freezes.

Cutover happens when

* every ztest and book example in the pinned super tree passes, or is on
  the skip list with a reason the team accepted,
* the Rust `super` is at least as fast as Go `super` on the benchmark set
  (see Performance), and
* superlens and super-ts work against the Rust service.

## Principles

1. **The tests are the spec.**  super's 1,370 ztests and the book's
   examples define correct behavior.  A port task is done when its tests
   pass and nothing that passed before fails.  We don't hand-maintain
   status where the test runner can report it.

2. **Port, don't redesign.**  Keep Go's architecture: the vectorized
   runtime, the AST → DAG → runtime pipeline, the package boundaries.
   Translate into idiomatic Rust where the language requires it
   (ownership, traits for interfaces, `Result` errors, macros for Go's
   code generators), but save redesigns until after parity.  A faithful
   structure makes Rust/Go differences easy to debug.  Each Rust module
   lists its Go source in the plan tables below.

3. **Split the work at serialized seams so tracks run in parallel.**  Go
   can already serialize both the AST (`super compile`) and the DAG
   (`super compile -dag`, `-O` for optimized) as super-structured values,
   which this crate can read as BSUP via serde.  That gives two
   independent tracks from day one:
   * **Compiler track:** Rust parser and analyzer, checked by diffing
     their AST and DAG against Go's for every query in the test corpus.
   * **Runtime track:** a Rust runtime that executes DAGs compiled by Go,
     checked by running the ztests.
   The tracks meet when the Rust compiler feeds the Rust runtime.

4. **Plan only near-term work in detail.**  The phases and tracks below
   are fixed.  Break down tasks only for the next wave; later work stays
   one line until it's next.

## Repo layout

Convert this repo to a Cargo workspace.  Each crate is a unit of
ownership for parallel work as well as a unit of compilation.

| Crate (dir)              | Go source                                   | Notes |
|--------------------------|---------------------------------------------|-------|
| `superdb` (crates/superdb) | root pkg (types, values, Context), `sup`, `bsup`, `scode` | Existing crate; keeps its serde API and Rust 1.75 MSRV |
| `superdb-vector`         | `vector`                                    | |
| `superdb-dag`            | `compiler/dag`                              | The seam: both tracks depend on it |
| `superdb-compiler`       | `compiler/{parser,ast,semantic,optimizer,sfmt,describe}` | |
| `superdb-runtime`        | `runtime/*`, `compiler/rungen`              | rungen builds the runtime from the DAG, so it lives here |
| `superdb-sio`            | `sio/*`                                     | One module per format |
| `superdb-regexp`         | Go's `regexp`, `regexp/syntax`, `unicode`   | Go's regexps, shared by the compiler and the runtime |
| `superdb-db`             | `db`, `dbid`, `pkg/storage`, `runtime/database.go` | P4: storage engines, the `Database` trait, journals, table and branch stores so far |
| `superdb-client`         | `api`, `api/client`, `api/queryio`, `sio/dbio` | P4: skeleton |
| `superdb-service`        | `service`, `service/mcp`                    | P4: skeleton |
| `super` (bin)            | `cmd/super`, `cli`                          | |
| `xtask`                  | `ztest`, `mdtest`                           | Test runner and reports |

Only the `superdb` library crate keeps the old MSRV; the other crates
can use current stable, which arrow and parquet need anyway.

## Testing

**ztests and book copied from Go, at the pin.**  `ztests/` holds
super's ztests and the data they read, at the same paths as in Go's
tree (Go's `runtime/ztests/op/count.yaml` is
`ztests/runtime/ztests/op/count.yaml`, so test ids are Go's), and
`book/` holds super's book.  They were copied from Go's tree at the
commit in `port/SUPER_PIN`, and since the cutover they're edited here;
see `ztests/README.md`.  The tests run Go's `super` (`SUPER`), built at
the pin, but read nothing from Go's source tree.

**Runner** (`cargo xtask ztest`):

* The Rust `super` binary runs the tests: SPQ-style tests' queries with
  `-c`, and script-style tests with `super` first on PATH.  (Until the
  Rust compiler was done, and for a few days after the cutover, Go's
  `super` compiled the SPQ-style tests' queries.)
* Until a few days after the cutover, tests also compared the Rust
  compiler's parse trees (`--diff-ast`) and query plans (`--diff-dag`)
  with Go's for every query in the corpus (the ztests plus the book
  examples).  Now `crates/superdb-compiler/tests/plans.rs` compares plans
  with saved ones.

**Book examples** (`cargo xtask mdtest`): a port of Go's `mdtest`
runner, over the `mdtest-*` blocks in the Markdown files of `book/`,
with the same block kinds and semantics.  Every example runs with the
Rust `super` (or `--super`) first on PATH.  The two `mdtest-go-example`
blocks are vetted with `go vet` in `$SUPER_SRC`, a Go tree at the pin;
without it they're reported as not run.  Ids are
`<file>:<line>`; `port/mdtest.pass` is their pass list, with the same
`--check` and `--update` as the ztests'.  Every failing example must be
on `port/mdtest.skip` (a divergence on purpose, with its reason) or
`port/mdtest.pending` (waiting for another branch, with its owner), or
`--check` fails, as it does when a skip or pending example passes.
`--update` moves pending examples that pass to the pass list.

**Pass list** (`port/ztests.pass`): every test expected to pass.  CI
fails if one of them fails.  `cargo xtask ztest --update` adds the tests
that newly pass.  A task's PR includes its additions, which is the
record that it's done.

**Skip list** (`port/ztests.skip`): tests we deliberately won't pass,
with a one-line reason each.  The team approves every entry.

**Report** (`cargo xtask ztest --report`): pass counts by Go directory,
e.g. `runtime/ztests 212/547`.  This is the progress dashboard.

**Rust unit tests** are for internals the ztests can't reach directly
(vector encodings, varint and compression edge cases).  Check that each
new one fails against a broken implementation before relying on it.
Check once that the runner itself can fail, with a deliberately wrong
expected output in its own test suite.

**Differential tests** run queries and inputs through both the Rust code
and Go's `super`, found by the `SUPER` environment variable, on the
corpus in `ztests/` and `book/`.  Without
`SUPER` they pass without checking anything.  Many generate random
queries or inputs from fixed seeds.

**Test scale** (`SUPER_TEST_SCALE`): the randomized differential tests
run a small number of random cases by default, which `make test-ci` and
everyday `cargo test` use.  `SUPER_TEST_SCALE=full` runs all of them
(more seeds, inputs and random queries), several times as many Go runs:

    make test-full SUPER=~/repo/super-pin/dist/super

The nightly workflow and deep reviews run at full scale.
`SUPER_TEST_SCALE=quick`, which `make test-quick` and a pull request's CI
use, is the small scale with fewer cases yet in the slowest tests, whose
module comments say what they leave out.  Hand-written queries, the ztests
and the book's examples run at every scale, but at the quick scale some
run on fewer or smaller inputs, and the tests that also use the ztests as
a corpus take a sample (`superdb_testutil::sample`).

A new randomized test takes its counts from
`superdb_testutil::scaled(small, full)`; keep its small count to a few
seconds of CI time.  If it can't be, `scaled3` gives the quick scale a
count of its own, which should still cover every kind of case.  Prefer
fewer Go runs to fewer cases: compile a query once for all its inputs.

`make` runs the test programs side by side (`crates/testrun`), so a
test can't assume that the machine is otherwise idle: give a hang's time
limit plenty of room, and measure CPU time, not elapsed time.  A program
that other load can fail goes on testrun's `ALONE` list.  testrun names the
programs still running every minute, and kills one that takes 30 minutes.

**Differential fuzzing** (later): generate queries and inputs, run both
Go and Rust `super`, and compare outputs.  This catches what the ztests
miss.

## Performance

No per-task scaling gates.  Instead, keep a benchmark set of queries
over real data (including large lakes like the ones Gilles reports
from).  Run Go and Rust `super` on it at the end of each phase and
report the ratio per query.  Treat a query that's slower in Rust than in
Go as a bug to fix before cutover, not a merge blocker during the port.

## Divergences

Record every intended difference from Go, and every Go bug found while
porting, in `port/DIVERGENCES.md`, with a repro.  Don't fix Go bugs in
Go: Go is headed for retirement at cutover.  Fix them in Rust, so the port behaves
correctly rather than copying Go's bug.  Where a ztest, a comparison
harness or Go's own output encodes the bug, the Rust test lists that
case as an expected difference, and a ztest goes on the skip list with
a reason that points to its DIVERGENCES entry.

## Phases

Each phase ends with something that works on its own.

### P0: Foundation

| Id    | Task | Go source | Rust dest | Done when | Status |
|-------|------|-----------|-----------|-----------|--------|
| P0-1  | Convert to a Cargo workspace; move the library into crates/superdb | — | workspace | Existing tests pass; CI green | done (#6) |
| P0-2  | SUP parser (values and types) | `sup/{lexer,parser*,analyzer,builder}.go` | superdb::sup | Every ztest input and output in SUP parses and re-formats byte-for-byte as Go does | done (#19) |
| P0-3  | Match Go's Context type interning and type IDs | root pkg `context.go`, `type.go` | superdb | BSUP output identical to Go's on the tests/data corpus | done (#16) |
| P0-4  | ztest runner, pass/skip lists, report, CI against pinned super | `ztest` | xtask | Runner runs the corpus and reports; negative-control test fails as expected | done (#9) |
| P0-5  | DAG seam: read `super compile -dag -f bsup` into Rust `dag` types | `compiler/dag` | superdb-dag | Every ztest query's DAG round-trips (Go → Rust → BSUP → equal) | done (#10) |
| P0-6  | AST seam: same for the AST | `compiler/ast` | superdb-compiler::ast | Every ztest query's AST round-trips | done (#11) |
| P0-7  | Vector package | `vector` | superdb-vector | Unit tests; ready to use from runtime | done (#12) |
| P0-8  | JSON reader/writer | `sio/jsonio` | superdb-sio | `sio/jsonio` ztests (needs runtime pass-through; until then, round trip) | done (#17) |
| P0-9  | Benchmark harness, Go vs Rust | — | xtask | Runs the set and prints ratios | on hold: nothing to compare until a Rust super exists |

P0-5 decides whether the runtime track can start before the compiler.
Do it first after P0-1.  Go's marshaling of interface-typed fields may
need a small adapter on the Rust side.

### P1: Thin vertical slice (runtime track)

The Rust runtime runs Go-compiled DAGs for the simplest pipelines:
file scan, `values`, `where`, `head`, `tail`, `count`, `pass`, writing
SUP.  This proves rungen, the vector evaluator interfaces, and the
operator protocol before the work fans out.

Done when: a chosen set of ~50 basic `runtime/ztests` passes with Go
compilation.

Status: done (#21).  53
`runtime/ztests` pass (`cargo xtask ztest`, whose default is now the
Rust runtime), and every other SPQ ztest in the corpus fails with a
"not yet supported" error rather than wrong output.  The DAG isn't
cached yet: each test runs `super compile`.

#### Runtime design

Proposed; needs sign-off from Steve and Noah before P1 starts.

Go's runtime is already pull-based and batched.  An operator is a
`vio.Puller`, `Pull(done bool) (vector.Any, error)`, and a batch is a
vector, not a set of records.  Operators run synchronously inside
`Pull`.  Goroutines appear only at a few boundaries: fan-out
(`runtime/op/router.go`, for fork and switch), fan-in (`combine.go`,
`merge.go`) and parallel scans (`filescan.go`).  The port keeps that
structure:

* **Operators** implement a synchronous `Puller` trait that mirrors
  Go's: a `done` flag that tells upstream to stop early (how `head`
  works), and end of stream that isn't final, since subqueries reuse
  one pipeline for several streams.  No async in operators or
  expression evaluation.
* **Concurrency** uses a plain thread where Go starts a goroutine,
  connected by bounded channels (crossbeam).  There are few such
  places per query, so one thread each is fine.
* **I/O** that is truly asynchronous (S3, HTTP, the service) uses
  tokio at the edges and hands batches to the operators through
  channels.
* **Batches** are immutable vectors from `superdb-vector`, shared
  across fork and switch branches with `Arc` rather than copied.
* **Buffering, not scheduling, prevents diamond deadlocks.**  When
  fork feeds two branches that meet again (a join, say) and one side
  is drained before the other, the other edge needs enough buffering
  (unbounded or spilling) for the fork to keep going; no scheduler can
  fix that.  P1 checks what Go does on such DAGs and ports it.
  Finding: Go's joins read both parents concurrently into unbounded
  buffers until one ends (`pullRace`), so a fork into a join doesn't
  hang, but a fork into a merge can (port/DIVERGENCES.md).  Port the
  joins' buffering.  The Rust merge queues what its other parents send
  while it waits for one, which avoids the hang but can queue a fast
  parent's whole input while it waits for a slow one.

This keeps each operator a straight translation of Go's, which is what
lets many sessions port operators in parallel.  P1 proves the trait,
the thread-and-channel plumbing and the EOS/done protocol on simple
pipelines before the operators fan out in P2.

Considered and deferred: a morsel-driven scheduler, where a fixed pool
of workers advances operators written as resumable state machines that
return `Pending` instead of blocking.  It's a reasonable design for a
mature engine, but not for the port.  Without a waker it busy-polls,
and with one it is a hand-built async runtime.  Every operator would
have to keep its progress (a join's build loop, a sort) outside the
stack, which is hardest for subqueries that run nested pipelines from
inside expression evaluation.  And it would make the operator code
differ from Go's, everywhere.  See After parity.

### P2: Fan-out

After P1, these streams are independent and can run in parallel, with
one owner per row:

* **Runtime expressions:** by family in `runtime/expr` and
  `runtime/expr/function` (arith, compare, cast, string, time,
  regexp/grep/grok, network, type functions, JSON parse, …).
* **Runtime operators:** by group in `runtime/op` (sort/top, aggregate,
  joins, fuse/infer, unnest, subquery, switch/fork/merge, …).
* **Compiler, parser:** port `parser.peg` (2,827 lines; pigeon with left
  recursion).  The grammar is one file, so it has one owner.  Done when
  `--diff-ast` is clean across the corpus, error positions and messages
  included.  Started early, during P0, since it needs only the AST
  types; done (#18).  It runs on a small Rust copy of pigeon's runtime
  rather than rust-peg, because Go's error positions depend on pigeon
  tracking failures inside `&`/`!` predicates, which rust-peg doesn't
  (see After parity).
* **Compiler, semantic and optimizer:** done when `--diff-dag` and the
  optimized `--diff-dag` are clean.  Done: the semantic pass (#22) and
  the optimizer (#24).  Each remaining difference is logged in
  DIVERGENCES.md, and queries whose constants need the runtime are
  refused until the compiler feeds the Rust runtime.
* **I/O formats:** csv, parquet, arrow, zeek, line, BSUP/SUP I/O
  wrappers, `anyio` detection.  Done when each `sio/*/ztests` passes.

Ported to `superdb-runtime` so far (rungen rejects anything else with a
"not yet supported" error):

* Operators: aggregate (#23), combine, fork, merge, switch (both forms)
  (#29), count, file scan, filter, head, null scan, output, pass, tail,
  values (#21), sort, top (#30), hash and nested loop joins (#31),
  unnest, including `unnest ... into (...)`, put, drop, rename, cut
  (#34), uniq, skip, distinct, debug, fuse, superfuse and infer.
* Expressions: `this` and dotted paths, primitive, record and type
  literals, `and`, `or`, `!`, the comparisons `==` `!=` `<` `<=` `>`
  `>=` (#21), `in`, array, set and map expressions, indexing and
  slices (#32), function calls: casts, type, value, string, math, regexp
  and grok functions, flatten and fuse (#26, #27), the aggregate
  functions (#23), and subqueries (correlated and materialized), which
  give the `unnest` expression and `(query)` values; arithmetic
  (`+ - * / %` and unary minus), `??`, and conditionals (`?:` and
  CASE), user-defined functions and operators, lambdas and `map`, and
  materialized queries.
* Search and pattern matching: `search` terms (strings, globs,
  regexps, numbers, IPs, nets and other values), grep, `~` and `like`
  (regexp and string matches), match expressions and type assertions.
* The robot scan (`from` with a computed source) and HTTP inputs, with
  `from`'s HTTP options.
* Not yet: the `get` and `deref` functions, and the database's
  operators and scans (load, delete and table scans; see P4), among
  others; `cargo xtask ztest` lists each failing test's first
  unsupported part.

Detailed rows for whichever streams are starting go here when they
start.

### P3: Integration

Rust compiler + Rust runtime = the Rust `super` binary.  Done when every
`compiler/` and `runtime/` ztest passes with Rust compilation, plus the
`cmd/super` ztests, script-style ztests and book examples.  Go keeps
taking features (see Go development and repo endgame below).

### P4: Database and service

`db`, `service`, `api`, the `super db` commands.  Done when their
ztests pass and superlens and super-ts work against the Rust service.

### Cutover

See the end-state criteria.  The Rust code moves into superdb/super,
keeping both histories, and the Go code is mirrored to super-go (see
the end of this file).

### After parity

Once the port matches Go, human review resumes and the work turns to
performance, redesigns that take advantage of Rust, and new features.
RUST-DEV-PLAN.md is the plan for that phase.  Work deliberately put
off until then, so the port can match Go exactly:

* **Parser on rust-peg.**  Replace the hand-written pigeon runtime with
  rust-peg, so the parser stands on a maintained generator instead of
  a one-off runtime that carries pigeon's quirks.  Expect some error
  positions to differ from Go's.
* **Morsel-driven parallelism.**  If profiling, or a service running
  many queries at once, shows too many threads or too little use of
  the cores, consider a morsel scheduler behind the same `Puller`
  trait: a fixed worker pool, pipelines split into partitions that
  run on all cores, and an exchange between them (as in HyPer or
  DataFusion).
* **Done handling in the router.**  A join over the branches of one
  fork hangs when a `head` in a branch and another after the join both
  pass done, or when one side fails, and a subquery body hangs when it
  passes done after a fork or switch merges (e.g., `values (unnest a |
  fork (pass) (pass) | head 1)`), because a stale done from one stream
  is taken for the next.  Go hangs too.  Fix it in the router's done
  handling, perhaps by tagging done with a stream number so the router
  drops a stale one (port/DIVERGENCES.md, "joins: hangs on a fork into
  a join (shared with Go, not yet fixed)" and "subquery: done after a
  fork or switch merges hangs (shared with Go, not yet fixed)").  The
  router thread a fork spawns is detached and never joined, because a
  join could hang on a parent pull that's blocked; once the hang is
  fixed, have `Mux::drop` join it, and put the fork case back in
  tests/udf_leak.rs.
* **Done handling in the merge.**  The unit test
  `op::merge::tests::done_then_next_stream` is ignored because it
  flakes: a parent sometimes gets no done at all, though the query
  stops reading long before that parent's stream could end.  Find out
  whether the merge drops a done on its way upstream; fix the merge,
  or the test if its reasoning is wrong, and turn the test back on.
  Look at it together with the router's done handling.
* **Cast to a union: values that fit several members.**  A cast to a
  union picks the one member a value fits (port/DIVERGENCES.md, "cast:
  best fit in a union"), but a value that fits several members is an
  error today, as in Go: `"5"::(int64|float64)`, `1::(int8|uint8)` and
  `true::(int64|string)`.  The book leaves the rule open.  Union
  members are stored in canonical type-ID order (unsigned ints, signed
  ints, duration, time, floats, bool, bytes, string, ip, net), not as
  written, so "first fit in type order" gives surprises such as
  `true::(int64|string)` giving `1` and `5::(timestamp|float64)` giving
  a 1970 time.  The leading candidate is "members of the value's own
  kind first, then type order".  The rule also matters for a future
  JSON reader that decodes straight into a sum type.  Questions to
  settle with it:
  - Should a lossy cast count as a fit?  Today any cast that succeeds
    does: `1.5::(int64|ip)` gives `1`, `1e300::(float32|ip)` gives
    `+Inf` and `"5.5"::(duration|ip|net)` gives `5ns`.
  - Should the structural match for records and arrays give way to a
    member that fits?  It runs first, as in Go, so
    `{a:"1.2.3.4"}::({a:int64}|{a:ip})` picks `{a:int64}` and gives a
    nested error rather than `{a:1.2.3.4}`.

## How a task runs

1. Pick a row whose dependencies are done.  Put your name in its Status
   (`active: noah`).  Work on a branch in its own worktree.  An agent
   commits to its own branch but never pushes or opens a PR; a person
   reviews the branch and pushes it.
2. Edit only the Rust destination listed for the task.  If you need to
   change another task's code, or the shared `superdb` / `superdb-dag`
   crates, stop and raise it with the owner.  Changes to the shared
   crates go through one owner at a time.
3. Done means: the "done when" tests pass and are added to the pass
   list; nothing previously passing fails; `cargo fmt`, `cargo clippy
   -D warnings` and `cargo test` are clean; any divergence is recorded.
   No `unsafe` without a comment saying why and the reviewer's OK.
4. Open a small PR (a person opens it, from the pushed branch).  Set
   Status to `review`, then `done` on merge.  **During the port, the
   coordinating agent's deep review is the review gate:** Steve merges
   on it, without a human review.  A deep review runs every check
   above, reads the whole diff, hunts for bugs with a fresh reviewer
   that sees the code but not the author's account of it, reproduces
   each finding before reporting it, and confirms that each new test
   fails without its fix.  Human review by Noah or Nibs resumes once
   the port is complete and working.
5. At the end of each phase, run one batched independent review (a
   different model or a fresh agent) over the code for that phase.
   Verify every finding before patching, and patch on top of main.

## Go development and repo endgame

* **Until cutover:** Go development continues, features included; Go
  isn't frozen at P3.  Every Go change already lands with ztests, so
  moving port/SUPER_PIN picks it up as new or changed tests, and the
  port ports the new features after each pin bump.
* **Cutover: hard freeze, and Rust moves into superdb/super.**  No
  repo renames: superdb/super keeps its history, stars, issues, PR
  links and release tags.  This repo freezes too: nothing merges here
  from the last import (step 3) until it's archived (step 4).  A PR
  still open then moves once the merge is on superdb/super's main:
  push its branch there, open it again (no rebase), and close it here
  with a link to the new one before step 4.  In order:
  1. Tag the last Go commit in superdb/super (`go-final`) and cut the
     last Go release from it.  Go history stays reachable in super.
  2. Mirror superdb/super to superdb/super-go (`git clone --mirror`,
     then push), so every branch and tag comes along.  super-go is the
     pinned oracle (see RUST-DEV-PLAN.md) and is archived, or takes
     fixes only.  Released Go module versions stay fetchable through
     the tags in super; if super-go ever ships Go fixes, change its
     `go.mod` module path to the new repo first.
  3. In superdb/super, on a cutover branch: move each Go file that
     `make import-tests` copies to `ztests/` to its path there
     (`destination()` in crates/xtask/src/import.rs), keep every other
     Go file this repo also has at the same path (`book/`, and
     top-level files such as LICENSE.md and CHANGELOG.md), and delete
     the rest of the Go tree.  Then merge this repo's main with
     `--allow-unrelated-histories --no-commit -s ours` and
     `git read-tree -u --reset` to it, so the result is exactly this
     repo's tree.  The Rust history and `git blame` survive, and so
     does the Go history of the book, the ztests and those top-level
     files: deleted and added back instead, every line of them would
     blame the commit that copied them here (super-rs#86 for most,
     super-rs#102 for CHANGELOG.md, CONTRIBUTING.md,
     code_of_conduct.md and AGENTS.md).  The ztests and the book
     already live in this repo (`ztests/`, `book/`, with the book's
     markdown-lint workflow), so super keeps the tests and docs that
     define it: before the merge, run `make import-tests
     GO_TREE=<checkout at go-final>` once more, update the pass lists,
     and land that here.  After cutover, edit them here; there is
     nothing left to import.  Land the merge by pushing the cutover
     branch to main once its PR is approved (GitHub then marks the PR
     merged), or turn on merge commits just for this PR.  Never Squash
     and merge: that drops this repo's history.  Then move CI
     and the release process over.  CI builds the comparison `super`
     from superdb/super at `port/SUPER_PIN`: once the Go tree is gone,
     point it at super-go (or the `go-final` tag).
  4. Archive superdb/super-rs right after the merge (don't delete it),
     so nothing more lands here and links to its PRs keep working.
  Open issues stay in superdb/super, where they already are.

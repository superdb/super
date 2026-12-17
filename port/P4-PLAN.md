# P4 plan: database and service

Scope and plan for PORT.md's P4: `db`, `service`, `api`, the client and
the `super db` commands.  Written from super-pin at e57d93de (the pin in
port/SUPER_PIN) and super-rs at 1b6ae73.  Line counts are non-test Go
lines unless marked.

## Summary

* About 18,500 lines of Go in scope (table below), plus the BSUP vector
  loader (about 2,100 lines) if P2/P3 don't port it first.
* 13 work units.  Estimate: **21 session-days** (range 17–28), or
  **9–11 calendar days** with 4–5 sessions running in parallel.  The
  critical path is storage → journal and commits → table write path →
  SQL script/exec → service → ztest burndown.
* All 177 db/service ztests are script tests (`super db ...`, `curl`),
  which the Rust `super` binary (P3, #39) can now run.  Units also
  prove themselves with Rust tests that cross-check a lake against Go:
  Go writes and Rust reads, and Rust writes and Go reads.
* The HTTP API is a second seam, like the DAG was for P1/P2: the Rust
  service can be tested with Go's client (`super db -attach http://...`
  and `curl`), and the Rust client against Go's `super db serve`, so the
  two halves run in parallel.
* Steve's decisions are in section 6; a few scope questions remain
  open there.

## 1. Go inventory

### Packages

| Go package | Lines | What it does | Depends on |
|---|---:|---|---|
| `pkg/storage` (+`mock`) | 865 (+160) | `Engine` interface: Get, Put, PutIfNotExists, Delete, DeleteByPrefix, Size, Exists, List.  Engines: file, S3, HTTP (read only), stdio, internal; `Router` by URI scheme; `URI` (Windows paths too) | `pkg/s3io`, `pkg/fs` |
| `pkg/s3io` | 431 | S3 via aws-sdk-go v1: ranged reader, multipart writer, list, stat, remove | aws-sdk-go |
| `pkg/fs` (part) | ~150 | `OpenFile`, atomic replace (temp file + rename) for config files | |
| `dbid` | 90 | Parse table/commit IDs from names or UUIDs | |
| `db/journal` | 841 | Append-only log of BSUP entries (`N.bsup`), `HEAD`/`TAIL` text files, `snap.bsup`, `N.base.bsup`; `Store` is a key→entry table (Add/Update/Delete) replayed from the log | storage, bsupio |
| `db/tables` | 175 | Table configs (name, id, sort keys, objectcap, framecap, type, sql) in a journal store | journal |
| `db/branches` | 141 | Branch configs (name → commit) in a journal store per table | journal |
| `db/commits` | 1,106 | Commit objects (`<id>.bsup`: a Commit action and Add/Delete actions), snapshots (`<id>.snap.bsup`), bases after vacate (`<id>.base.bsup`), patches, path walks, ARC caches | data, sbuf, bsupbytes |
| `db/data` | 191 | Data object metadata (id, type, min, max, count, size), partitions, `<id>.bsup` paths | sam `extent` |
| `db` (root) | 2,033 | `Root` (create/open, table cache), `Table`, `Branch` (load, delete, delete-where, merge, revert, compact, vacate, vacuum), `Writer` (sorts and cuts vectors into data objects, BSUP column frames), `cast` | all of the above, vcache, runtime expr |
| `db/api` | 443 | `runtime.Database` implemented on a local `Root` | db |
| `runtime/database.go` | 41 | The `Database` interface the CLI uses, local (`db/api`) or remote (`api/client`) | |
| runtime db ops | ~1,800 | `tablescanner`, `slicer`, `lister`, `metascanner` (`:tables`, `:branches`, `:objects`, `:log`, ...), `deleter`, `load`, `put` (put-if-absent into a table), `lookup`, `deref` (refs into SQL tables), `pruner`, `vcache` (cached, seekable data objects), `projection`, sam `extent` | db, bsup loader |
| `bsup/loader` + `bsup/seekable.go` | ~2,100 | Column frames straight into vectors, with projection; also used by Go's `sio/bsupio` | vector |
| compiler db paths | ~900 | semantic (`env.TableID`, `CommitObject`, `TableType`, `TableKey`, `ListTables`), optimizer (`pruner.go` 368, sort keys, parallelize), `describe` (202), rungen `lookupTable` | db |
| `runtime/exec` | ~1,290 | `Environment` (attached db, reader options), `Script` (CREATE TABLE, DROP TABLE, INSERT, queries; 553), `insert` (271), stats | db, compiler |
| `api` | 254 | Request/response types (`super:` tags), MIME types | |
| `api/client` | 749 | HTTP client: connection, requests, events; auth0 device-code login and token store (290) | api, pkg/browser |
| `api/queryio`, `sio/dbio` | 529 | Query results over HTTP: BSUP/JSON with channel control messages (`QueryChannelSet`, `...End`, `QueryError`, `QueryStats`) | sio |
| `service` | 1,689 | `Core` (gorilla/mux routes, CORS, gzip bodies, portfile), 21 handlers, content negotiation, query streaming, SSE event stream, pprof, `/status`, `/version` | db, exec, queryio |
| `service/auth`, `srverr`, `logger` | 513 | JWT RS256 validation with a JWKS file, token generator (tests), error kinds → HTTP status, zap logging | golang-jwt, zap |
| `service/mcp` | 1,623 | Hand-written MCP server (JSON-RPC), stdio and Streamable HTTP transports, tools: query, list_tables, describe_table, load, create_table, drop_table, health; read-only mode; include files | db, exec |
| `cmd/super/db/*` | 2,239 | 22 subcommands: attach, branch, compact, compile, create, delete, detach, drop, init, load, log, ls, manage, mcp, merge, rename, revert, serve, use, vacate, vacuum | everything |
| `cmd/super/db/internal/dbmanage` | 443 | `manage`: compaction policy and `-monitor` loop | db |
| `cli/{dbflags,commitflags,tableflags}` | ~280 | `-attach`, `-configdir` (`~/.super`), `-use` and HEAD state (`SUPER_HEAD_DIR`), `-user` (`SUPERDB_USER`) | client, db |

Total in scope: about 18,500 lines (2,100 more with the loader).

Go unit tests (lines): db 108, dbid 29, api/client 73, service 709
(`handlers_test`, `auth_test`, `client_test`, `srverr`), pkg/storage 207,
runtime/exec 102, `runtime/op/lookup_test`.  They test Go APIs; port
the ones that check behavior (journal concurrency, handlers, auth,
URIs) as Rust tests rather than translating them.  `service/handlers_test`
and `client_test` run a real HTTP service.

### Storage formats (shared by Go and Rust)

A throwaway lake made with Go `super` (in a temp dir, `HOME` redirected)
has this layout:

```
superdb.bsup                     db.Magic {magic:"SUPERDB", version:8}
tables/{HEAD,TAIL,1.bsup,...}    journal of tables.Config entries
<table-id>/branches/{HEAD,TAIL,N.bsup}   journal of branches.Config
<table-id>/commits/<commit>.bsup         commits.Commit + Add/Delete actions
<table-id>/commits/<commit>.snap.bsup    snapshot: Add actions
<table-id>/commits/<commit>.base.bsup    base snapshot after vacate
<table-id>/data/<object>.bsup            data object: BSUP column frames
```

* IDs are UUIDv7 (Go's new `uuid` std package).  The regexp in
  `db/data` still mentions 27-character KSUIDs; it looks stale.
* Journal files: `HEAD` holds `"N"` (a hint, may lag); `TAIL` holds
  `"tail base"`.  An entry is a BSUP stream of `journal.Add`,
  `journal.Update` or `journal.Delete` wrapping the entry type.
* Every metadata file is BSUP written by `bsupbytes` with
  `StylePackage` named types (`"tables.Config"`, `"journal.Add"`,
  `"commits.Commit"`, `"data.Object"`, `"order.SortKeys"`, ...).  Fields
  include `uuid`, `timestamp`, `type` and `super(all)` (`min`, `max`,
  `meta`).
* Data objects are BSUP files of column frames (`SUPC` magic), one
  object per `objectcap` values, frames of `framecap` values, sorted by
  the table's sort key.  The ztests print data object sizes
  (`"1 value in 87 data bytes"`, `size: 27822`) and commit messages
  quote them, so **the Rust column writer must produce Go's bytes
  exactly**, not just equivalent data.  superdb already has interop
  tests for column frames (crates/superdb/tests/interop.rs); P4 adds
  objects written through the db writer to them.
* Concurrency: no file locks.  Commits race on `PutIfNotExists`
  (`O_EXCL` on files); S3 has no PutIfNotExists in Go, so two writers
  can clobber a journal entry (Go issues #2686, #2546).  Config files
  are replaced via temp file + rename.
* Client state lives in `-configdir` (default `~/.super`): the attached
  database, credentials, and HEAD (`SUPER_HEAD_DIR`).  ztest scripts
  set `HOME` to the test dir, so tests never touch the user's state.

Compatibility goal (decision 5): a lake written by either can be read and
written by the other.  Rust's files need not be byte-identical to Go's.

### HTTP API

Routes (all under auth when enabled): `GET /auth/identity`,
`GET /auth/method`, `POST /compile`, `GET /events` (SSE),
`/mcp` (MCP Streamable HTTP, optional), `POST /query`,
`POST /query/describe`, `GET /query/status/{id}`, `POST /table`,
`DELETE|POST|PUT /table/{table}`,
`GET|DELETE|POST /table/{table}/branch/{branch}` (POST loads data),
`.../compact`, `.../delete`, `.../merge/{child}`, `.../revert/{commit}`,
`POST /table/{table}/revision/{rev}/vacuum`, `GET /table/{table}/stats`,
`POST /table/{table}/vacate`, plus `/status`, `/version` and
`/debug/pprof/*`.  Content negotiation over 10 MIME types (arrow stream,
BSUP, CSV, JSON, line, NDJSON, parquet, SUP, TSV, zeek), CORS, gzip
request bodies, `-portfile` and `-l localhost:0` for tests.

super-ts calls only `POST /query?ctrl=T`, `GET /status` and
`GET /version` (src/client/http.ts); superlens goes through super-ts or
its wasm build.  So the cutover criterion "superlens and super-ts work"
is a small surface; the rest is for the CLI and the ztests.

## 2. Tests

| Where | Count | Needs |
|---|---:|---|
| `db/ztests` | 68 | `super db` on a local lake |
| `db/ztests/s3` | 3 | `rustfs` S3 server (testdata/s3.sh) |
| `service/ztests` | 61 (+9 that don't say `super db`) | HTTP service (`service.sh` runs `super db serve -l localhost:0 -portfile`), `curl` |
| `service/ztests/s3` | 4 | service + rustfs |
| `cmd/super/db/ztests` | 11 | CLI, `mcp` |
| `cmd/super/db/manage/ztests` | 9 | `manage` (compaction) |
| `compiler/ztests`, `compiler/semantic/ztests` | 17 | `super db` for table lookups in the compiler |
| others (`sio/dbio`, `runtime/ztests/op`, `cmd/super`, `cmd/super/dev/vector`) | 4 | |
| **Total** | **177** (+9) of 1,392 | |

* 70 ztests use the HTTP service (`service.sh`); 7 need rustfs.
* Book: 44 `mdtest-command` examples run `super db` (command/db.md,
  database/intro.md, from.md, the SQL statement pages, load.md).
* super-rs today: none of these is on `port/ztests.pass` or
  `port/ztests.skip` (the skip list has no entries yet).  All are script
  tests, so they wait for the P3 binary.
* The runner (xtask) must keep `HOME` set to the test dir for script
  tests, as Go's `ztest.RunShell` does, so `super db attach` in a test
  stays in the test dir.  Check this before the first db ztest runs.
* rustfs comes from a GitHub release (Go's Makefile `bin/rustfs`).  CI
  needs it; locally the 7 S3 tests can be skipped by a ZTEST_TAG or a
  missing-binary check.

## 3. What super-rs has and what's missing

Has (P0–P2):

* BSUP reader and writer, row and column frames, LZ4, zone maps; column
  frames byte-compatible with Go (superdb::bsup).
* `superdb::marshal`: Go-faithful `Marshal` with `TypeStyle::Package`,
  which the metadata files need.  Unmarshal through serde.
* SUP reader/formatter, Context type interning matching Go's IDs.
* Vectors, the synchronous `Puller` runtime with thread-per-boundary,
  crossbeam channels, sort (with spill), aggregate, joins, subqueries.
* The DAG has every db op (`TableScan`, `ListerScan`, `SlicerOp`,
  `CommitMetaScan`, `TableMetaScan`, `DBMetaScan`, `DeleterScan`, load,
  ...).  The Rust compiler parses CREATE TABLE/INSERT and builds db ops,
  but its environment is never "attached", so db lookups fail ("deletion
  requires database", "load operator cannot be used without an attached
  database").
* `uuid` (v7), `blake3`, `crossbeam-channel`, `tempfile` already in the
  workspace.

Missing:

* `superdb-db` and `superdb-service` crates (named in PORT.md, empty).
* A storage engine abstraction, file engine, S3 engine.
* The BSUP vector loader (column frames → vectors with projection) and
  seekable reads.  Rust decodes column frames into values; table scans
  can use that at first (correct, slower), but the loader matters for
  performance and for parity with `super -i bsup` reading.  **Check
  whether the P2 I/O formats session or P3 takes it**; if not it's unit
  P4-4b.
* Any HTTP server or client, any async runtime, JWT, SSE.
* The `super` binary and CLI flag plumbing (P3), which the `super db`
  subcommands hang off.
* `runtime/exec` (Environment, Script): partly P3 (non-db queries),
  partly P4 (the SQL statements and attached-db parts).
* arrow/parquet (P2 left them "not yet supported"); 2 service ztests
  load parquet and arrows.
* File locking: not needed; Go has none.  `OpenOptions::create_new`
  is `O_EXCL`.

## 4. Work units

Crates: `superdb-db` (storage, journal, commits, db, db ops' table
side), `superdb-service` (service, MCP), `superdb-client` (api types,
client, queryio; small, shared by CLI and service tests).  The db core
stays synchronous: no tokio in `superdb-db`, so it fits the runtime's
threads and stays usable from a plain library.  Async lives only in the
service and, if decision 3 picks an async library, inside the S3
engine.

| Id | Unit | Go source | Rust dest | Depends on | Done when | Est. (session-days) |
|---|---|---|---|---|---|---:|
| P4-0 | Crate skeletons; storage `Engine` trait, `URI`, file engine, mock, atomic replace; `Database` trait | pkg/storage (not S3), pkg/fs replace, runtime/database.go | superdb-db::storage | — | Unit tests ported; Windows-path URI tests | 1 |
| P4-1 | Journal queue and store; tables and branches stores; magic; dbid | db/journal, db/tables, db/branches, dbid, root.go magic | superdb-db::{journal,tables,branches} | P4-0 | Rust reads Go-made journals (incl. snap/base) and writes entries Go reads; concurrent CommitAt test | 1 |
| P4-2 | Commits: actions, object, snapshot, patch, store, path walks; data objects and partitions; extent spans | db/commits, db/data, sam extent | superdb-db::{commits,data} | P4-0 (P4-1 for nothing) | Snapshots of Go-made lakes match Go's `:objects` output; Go reads Rust-written commit objects | 1 |
| P4-3a | Read path: `Root::open`, `Table`, branch lookup, snapshot at a commit | db/root.go, table.go (read) | superdb-db | P4-1, P4-2 | Opens a Go lake; lists tables, branches, objects | 0.5 |
| P4-3b | Write path: create/drop/rename, `Writer` (sort, cut into objects, column frames), load, delete, delete-where, merge, revert, compact, vacate, vacuum, cast; `db/api` local `Database` | db/{branch,table,writer,cast}.go, db/api | superdb-db | P4-3a | Go reads every Rust-written lake op, with the same values as Go's for the same input | 2 |
| P4-4a | Runtime db ops: table scan, slicer, lister, meta scans, deleter, load, put, lookup, deref, pruner, vcache; rungen wiring | runtime/op/*, runtime/vcache, runtime/projection.go, rungen lookupTable | superdb-runtime | P4-3a (P4-3b for load/put/deleter) | Go-compiled DAGs over a Go lake give Go's results (xtask SPQ path with an attached lake) | 2 |
| P4-4b | BSUP vector loader and seekable reader (only if P2/P3 don't port it) | bsup/loader, bsup/seekable.go | superdb (bsup) or superdb-vector | — | Loader unit tests; table scan switched to it | 1.5 |
| P4-5 | Compiler with an attached db: semantic lookups, optimizer pruner, sort keys, parallelize, describe | compiler/semantic, optimizer, describe (db parts) | superdb-compiler | P4-3a (trait only to start) | `--diff-dag` clean on db queries against a lake both compilers see | 1.5 |
| P4-6 | Exec: attached Environment, Script (CREATE/DROP TABLE, INSERT), insert, stats | runtime/exec | superdb-runtime::exec | P4-3b, P4-5, P3's Environment | SQL statement queries match Go via library tests | 1 |
| P4-7 | CLI: `super db` and 22 subcommands, db/commit/table flags, attach/use state, `manage` | cmd/super/db, cli/*flags, dbmanage | super (bin) | P3 binary, P4-3b, P4-6, P4-9 for remote | `db/ztests`, `cmd/super/db/ztests`, `manage/ztests` pass | 2 |
| P4-8 | Service: server, routes, middleware (CORS, gzip, request IDs, logging), content negotiation, query streaming with ctrl channels, SSE events, srverr, JWT auth, `/status`, `/version`, portfile | service, service/{auth,srverr,logger} | superdb-service | P4-3b, P4-6, P4-9's api types | Go's client and `curl` ztests pass against it; super-ts tests pass | 2.5 |
| P4-9 | api types, client, queryio, dbio, remote `Database`; auth0 device login and token store | api, api/client, api/queryio, sio/dbio | superdb-client | P4-0 (trait) | Rust client drives Go's `super db serve` through the CLI's `Database` calls | 1.5 |
| P4-10 | MCP server, stdio and HTTP; `super db mcp` | service/mcp, cmd/super/db/mcp | superdb-service::mcp | P4-8, P4-6 | mcp ztests pass | 1 |
| P4-11 | S3 engine | pkg/storage/s3.go, pkg/s3io | superdb-db::storage::s3 | P4-0 | The 7 s3 ztests pass against rustfs | 1 |
| P4-12 | Burndown and integration: remaining db/service ztests, 44 book examples, super-ts and superlens smoke, Go↔Rust shared-lake tests, skip-list entries | — | all | everything above | P4 done criteria in PORT.md | 3 |
| | **Total** | | | | | **21** (+1.5 for P4-4b) |

### Dependency graph and parallel waves

```
P4-0 ─┬─ P4-1 ─┐
      ├─ P4-2 ─┴─ P4-3a ─┬─ P4-3b ─┬─ P4-6 ─┬─ P4-8 ─ P4-10 ─┐
      │                  ├─ P4-4a ─┘        └─ P4-7 ─────────┤
      │                  └─ P4-5 ──────────────┘              ├─ P4-12
      ├─ P4-9 (client, against Go's service) ─────────────────┤
      └─ P4-11 (S3) ──────────────────────────────────────────┘
P4-4b (loader) any time; P3 binary gates P4-7 and every ztest.
```

* Wave 1 (day 1): P4-0.  P4-9 and P4-11 can start the same day against
  the trait.
* Wave 2 (day 2): P4-1 and P4-2 in parallel; P4-9, P4-11, P4-4b.
* Wave 3 (days 3–5): P4-3a then P4-3b; P4-4a and P4-5 start on P4-3a.
* Wave 4 (days 5–8): P4-6, then P4-7 and P4-8 in parallel; P4-10.
* Wave 5 (days 8–11): P4-12.

Critical path: 1 + 1 + 0.5 + 2 + 1 + 2.5 + 3 = 11 days if everything
goes to plan; 9 if P4-8 starts its routes and streaming against
stubs before P4-6 lands.  The deep-review gate adds a day of latency
per wave unless reviews overlap the next wave's work.

### Estimate method

P2 sessions did about 1,000–2,000 Go lines plus tests per day.  Most of
P4 is plumbing (less algorithmic than P2), but byte compatibility and
cross-checking against Go are extra work in every unit, so I used the
low end of that rate for P4-1/2/3 and the CLI, and the high end for the
service handlers, which are repetitive.  Range: 17 days if the loader
is ported elsewhere and the burndown is light; 28 if the column writer
has byte mismatches, P3's binary is late, or MCP and auth stay in scope
and are fiddlier than they look.

## 5. Rust crates

PORT.md already lets every crate but `superdb` use current stable, so
MSRV 1.75 binds only the `superdb` library.  P4 adds nothing to
`superdb` except, perhaps, the loader (P4-4b), which needs no new
dependency.  If Steve wants `superdb-db` usable on 1.75 too (decision
9), keep it free of tokio and of the S3 library (behind a feature);
the choices below note where 1.75 is at risk.  Verify each with
`cargo +1.75 check` before committing to it.

| Need | Crate | Why | MSRV note |
|---|---|---|---|
| HTTP server | `axum` 0.8 on `tokio` + `hyper` 1, `tower-http` (CORS, decompression) | The standard; streaming bodies and SSE built in; PORT.md already puts tokio at the edges.  Queries run on the existing threads (`spawn_blocking`), results go out through a channel into a streaming body | axum 0.8 ≈ 1.75–1.78; tokio ≈ 1.70 |
| Alternative server | `tiny_http` | Sync, thread per request, no async at all; fine for the CLI-scale load but SSE, CORS, gzip and graceful shutdown are hand-written | low |
| HTTP client | `ureq` (2.x or 3.x) | Synchronous, small, matches the CLI; no tokio in the client | 2.x ≈ 1.67; 3.x newer, check |
| S3 | `object_store` (arrow-rs) with an internal tokio runtime, or `rusty-s3` (signing only) + `ureq` | object_store: credential chain, multipart, list, and `PutMode::Create` (S3 conditional writes), which fixes Go's journal race #2686; pairs with arrow/parquet if P2 adds them.  rusty-s3: small and sync, but we write multipart, retries and the credential chain ourselves.  `aws-sdk-s3` is the heaviest and tracks a recent MSRV | object_store recent ≈ 1.81+; rusty-s3 low |
| JWT | `jsonwebtoken` | RS256 with keys from a JWKS file, as Go's validator does; also signs test tokens (`gentoken`) | ≈ 1.73 |
| JSON | `serde_json` | MCP JSON-RPC, auth0, API JSON error bodies | low |
| Caches | `lru` or a small hand-written ARC | Go's ARC caches (tables, commits, snapshots) aren't observable; an LRU is enough | low |
| Logging | `tracing` + `tracing-subscriber` (JSON), or plain stderr lines | Go logs with zap; no ztest reads the log (`service.sh` prints `db.log` only when the server fails to start), so the format is free | low |
| Browser open (login) | `webbrowser`, or print the URL | `super db auth login` device flow | low |
| Temp files, IDs, time | `tempfile`, `uuid` (v7), existing nano Ts | already in the workspace | — |

## 6. Decisions

Steve decided these on 2026-12-15:

1. **HTTP server stack:** axum + tokio for the service only, with
   queries on the existing runtime threads.
2. **HTTP client:** ureq (sync), so the CLI stays free of tokio.
3. **S3 library:** `object_store`.
4. **Go's S3 journal race (#2686):** fix it in Rust with conditional
   writes (`If-None-Match: *`) and log it in DIVERGENCES.md.
5. **Compatibility contract:** Go and Rust read and write each other's
   lakes, but Rust's files need not be byte-identical to Go's (vector
   shapes and union tag order may differ).  Where a ztest prints object
   sizes or commit messages that quote them, update the expected sizes;
   other tests check the semantics.
6. **Scope at cutover:** MCP and auth0 login with JWT auth stay in P4,
   for parity.  `/debug/pprof` is dropped (no ztest uses it).  Still
   open: the `manage` compaction daemon, the read-only HTTP storage
   engine, and Windows paths in URIs.
7. **BSUP vector loader:** ported in P4-4b: frames, seekable reads
   and locators in `superdb::bsup`, the loader and projections in
   `superdb-vector`, and the runtime's BSUP reader in
   `superdb-runtime::bsupio`, which applies the scan's projection and
   data filter.
8. **runtime/exec split:** P3 (merged as #39) owns plain queries; P4-6
   adds the attached-database parts and the SQL statements.
9. **MSRV for `superdb-db`:** current stable, as PORT.md allows for
   every crate but `superdb`.
10. **When P4 starts:** P3 has landed, so every unit can start.

Also for P4: shut down gracefully on SIGINT and SIGTERM.  Today the Rust
`super` cancels the query and exits without joining its threads; P4's
writers (commits, S3 uploads, the service) must finish or roll back
cleanly before exit.

## 7. Risks

* **P3 is the gate.**  Every db/service ztest needs the Rust `super`
  binary, its flag parsing and `-f` writers.  Mitigation: library-level
  Go↔Rust cross-check tests in each unit, so the burndown finds
  integration bugs, not core ones.
* **Byte identity of data objects.**  Sizes and commit messages in the
  ztests depend on Go's exact column-frame bytes (compression choices,
  frame cuts at `framecap`, zone maps, sort stability for equal keys).
  P0 checked the column writer on the test corpus; the db writer's
  `fastSort` paths and object cutting at `objectcap` are new ways to
  diverge.
* **Sort and merge order.**  Load sorts by the table key; equal-key
  order and the merge of overlapping objects decide output order in
  many db ztests.  The P2 sort port helps; `deterministic-merge.yaml`
  and `overlap.yaml` will tell.
* **Hangs.**  The service streams results while queries run on runtime
  threads; client disconnects must cancel queries (`done`), or threads
  leak.  Fork-join hangs shared with Go (DIVERGENCES.md) can show up in
  the service as stuck requests.
* **Timing in tests.**  `service.sh` waits 5 s for the portfile; the
  Rust server must write it only after it's listening.  `query/status`
  and event tests depend on ordering of events.
* **External tools in CI.**  The service tests need `curl`, `bash`,
  `python3`; the S3 tests need rustfs.  Each is one more thing that
  can break CI rather than the port.
* **Unknowns in the compiler.**  The Go compiler reads the lake while
  compiling (table types, sort keys, commits for time travel), so DAG
  diffs need both compilers to see the same lake; the `--diff-dag`
  harness needs an attached-lake mode.
* **MCP and auth are cheap to port but easy to get subtly wrong**
  (JSON-RPC framing, Streamable HTTP session headers, JWKS key
  rotation).  Few ztests cover them.
* **Safety.**  Every test and every session must run `super db` (Go or
  Rust) with `-attach <tempdir>` and `HOME` pointed at a temp dir, never
  the attached database on Steve's machine (a P0 session once created a
  table in it).  Put this in each unit's brief.

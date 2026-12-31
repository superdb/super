# Triage of DIVERGENCES.md (draft)

This sorts the 335 entries of [DIVERGENCES.md](DIVERGENCES.md), as of
98fc7cf, into the statuses that [RUST-DEV-PLAN.md](../RUST-DEV-PLAN.md)
asks for.  It's a draft for Noah and Steve to confirm.  DIVERGENCES.md
itself hasn't changed.

| Status | Entries | Unsure |
|---|---|---|
| [Open](#open) | 11 | 1 |
| [Deliberate difference](#deliberate-differences) | 96 | 21 |
| [Go bug, fixed in Rust](#go-bugs-fixed-in-rust) | 228 | 19 |

To review it:

1. Decide what to do with each open entry.
2. Confirm or reject each deliberate difference.  The ones marked
   **Unsure** need a closer look.
3. Check the fixed Go bugs marked **Unsure**.  The rest are what
   DIVERGENCES.md already calls them.

The plan's third status is "shared bug, not yet fixed".  Some open
entries are instead things that Rust alone is missing, so "Open" here
covers both.

The open entries were checked against the code on main, most of them by
running their queries in Rust and in the pinned Go.  For the others, the
status comes from what the entry says; the fixes weren't tested again.
Neither were fixes that aren't merged yet.

## Open

### Bugs that Go and Rust share

| Entry | What happens | State |
|---|---|---|
| [optimizer: `sort \| tail` becomes a `top` that returns other values](DIVERGENCES.md#optimizer-sort--tail-becomes-a-top-that-returns-other-values-go-bug) | Wrong results: `values 1,2,null,3 \| sort this desc \| tail 2` gives `1 2`, not `1 null`. | Reproduced.  Fixed by 40c5b0e, which isn't merged.  The heading on main doesn't say it's still open. |
| [joins: hangs on a fork into a join (shared with Go, not yet fixed)](DIVERGENCES.md#joins-hangs-on-a-fork-into-a-join-shared-with-go-not-yet-fixed) | A query that joins the branches of a fork can hang. | Reproduced (2 of 12 runs).  Fixed on `nwt/fork-and-join`, which isn't merged. |
| [subquery: done after a fork or switch merges hangs (shared with Go, not yet fixed)](DIVERGENCES.md#subquery-done-after-a-fork-or-switch-merges-hangs-shared-with-go-not-yet-fixed) | A subquery that stops early after a fork or switch can hang. | Reproduced (3 of 12 runs).  Fixed on the same branch. |
| [SQL: a CTE with a volatile call runs once per reference (shared with Go, to revisit)](DIVERGENCES.md#sql-a-cte-with-a-volatile-call-runs-once-per-reference-shared-with-go-to-revisit) | `uuid()` or `now()` in a CTE runs once for each reference to it, unlike in PostgreSQL. | Reproduced. |
| [demand: a drop that empties a projected record (Go bug, not fixed)](DIVERGENCES.md#demand-a-drop-that-empties-a-projected-record-go-bug-not-fixed) | An error names the wrong field after `drop` on a BSUP file. | Reproduced.  The entry argues against a fix, because it would slow every `drop`. |
| [An option of a named option type (same as Go)](DIVERGENCES.md#an-option-of-a-named-option-type-same-as-go) | Both accept `option(foo)` in a type value where `foo` is an option. The compiler and SUP reader reject it. A bug to fix, or fine as it is? | **Unsure** that it's a bug.  Not run. |

### Missing from Rust

| Entry | What's missing | State |
|---|---|---|
| [functions: not yet ported](DIVERGENCES.md#functions-not-yet-ported) | Casting a string to a timestamp fails the whole query for some date layouts, such as `Mon Jan 2 15:04:05 2006`. | Reproduced; Go reads it.  Fixed by 36b290d, which isn't merged.  The other two items in the entry, `parse_uri` and `compare` on super values, work now. |
| [infer: times in layouts the port of dateparse leaves out](DIVERGENCES.md#infer-times-in-layouts-the-port-of-dateparse-leaves-out) | `infer` fails the whole query on strings such as `192.168.1.1` beside `10.0.0.0/8`. | Reproduced; Go leaves them as strings.  Fixed by cf17462, which isn't merged. |
| [super: -aggmem is checked but not enforced](DIVERGENCES.md#super--aggmem-is-checked-but-not-enforced) | `-aggmem` is accepted, but aggregates never spill to disk. | Confirmed in the code. |
| [Parquet reader: no meta filter](DIVERGENCES.md#parquet-reader-no-meta-filter) | Parquet row groups that a filter rules out are still read.  Results are the same. | Confirmed in the code. |
| [semantic: compile-time evaluation that needs an unported runtime path is an error](DIVERGENCES.md#semantic-compile-time-evaluation-that-needs-an-unported-runtime-path-is-an-error) | Constant expressions that need something Rust lacks are errors. | **Unsure** that it's still needed.  The date layouts above are the only case found. |

### Open parts of other entries

These entries are listed under another status below, but each also
describes something left to do.

| Entry | What's left |
|---|---|
| [cast: 12 AM with fractional seconds is noon](DIVERGENCES.md#cast-12-am-with-fractional-seconds-is-noon-go-bug) | A lowercase `am` still reads 12:30 as half past noon, in Go and Rust (reproduced). |
| [semantic: an assignment in a SQL expression's pipe subquery panics](DIVERGENCES.md#semantic-an-assignment-in-a-sql-expressions-pipe-subquery-panics-go-bug) | Rust reports an error instead of panicking, but assignments there still don't work (reproduced). |
| [rename: renaming nothing in a map keeps its type (Rust behavior we keep)](DIVERGENCES.md#rename-renaming-nothing-in-a-map-keeps-its-type-rust-behavior-we-keep) | `drop` still narrows a map's type when it changes nothing (reproduced in Rust). |
| [lake: `get`, `deref` and `put` miss rows by the types of their keys](DIVERGENCES.md#lake-get-deref-and-put-miss-rows-by-the-types-of-their-keys-go-bug-fixed-in-rust) | A key whose type is a named super type is found only by a key of that type. |
| [runtime: merge deadlocks on a diamond DAG](DIVERGENCES.md#runtime-merge-deadlocks-on-a-diamond-dag-go-bug-fixed-in-rust) | A merge of a slow input and a fast one can hold all of the fast one in memory. |
| [db: a branch commit is tried 100 times, where Go tries 10](DIVERGENCES.md#db-a-branch-commit-is-tried-100-times-where-go-tries-10) | The limit of 100 tries is a stopgap.  On the backlog. |
| [S3 reads: a request per read](DIVERGENCES.md#s3-reads-a-request-per-read-go-bug-fixed-in-rust) | Sparse reads fetch more bytes than Go's.  On the backlog. |
| [storage: the S3 engine](DIVERGENCES.md#storage-the-s3-engine) | AWS SSO, `credential_process` and assumed-role settings aren't read. |
| [db: a commit can land below the tail and be lost (Go bug fixed in Rust)](DIVERGENCES.md#db-a-commit-can-land-below-the-tail-and-be-lost-go-bug-fixed-in-rust) | Go's `vacate` on a file database can lose a commit that Rust is making.  Goes away with Go. |
| [cast: best fit in a union](DIVERGENCES.md#cast-best-fit-in-a-union-go-bug) | What counts as a fit is still on the backlog. |
| [Parquet reader: INTERVAL columns inside other types](DIVERGENCES.md#parquet-reader-interval-columns-inside-other-types) | INTERVAL columns inside other types are on the backlog. |

## Deliberate differences

Each of these needs Noah's or Steve's yes.  [super: SIGINT and SIGTERM end super quietly](DIVERGENCES.md#super-sigint-and-sigterm-end-super-quietly) cites a decision
by Steve, and [service: no /metrics or /debug/pprof](DIVERGENCES.md#service-no-metrics-or-debugpprof) cites decision 6 of P4-PLAN.md.

### Values, types and SUP (11)

| Entry | What differs in Rust | Question |
|---|---|---|
| [Types of different contexts compare by their encodings](DIVERGENCES.md#types-of-different-contexts-compare-by-their-encodings) | Types from two contexts are equal if they encode the same. Go never treats them as equal. |  |
| [Context caches the types it translates](DIVERGENCES.md#context-caches-the-types-it-translates) | Translated types are cached (at most 4,096). Go translates each time. |  |
| [Recursive named types leak](DIVERGENCES.md#recursive-named-types-leak) | A recursive named type is never freed. Go's garbage collector frees it. | **Unsure.** Leaks the types of recursive named types. Keep as a trade-off, or put a fix on the backlog? |
| [Nesting is depth-bounded](DIVERGENCES.md#nesting-is-depth-bounded) | Values nested over 10,000 deep are errors. Go bounds only its vector decoder. |  |
| [Rebinding a typedef name returns an error](DIVERGENCES.md#rebinding-a-typedef-name-returns-an-error) | Rebinding a typedef name returns an error. Go panics. |  |
| [TypeDefsMapper drops its patches and snapshots copy](DIVERGENCES.md#typedefsmapper-drops-its-patches-and-snapshots-copy) | Internal: patches are dropped once bound, and snapshots are copies. |  |
| [TypeDefsMerger isn't ported](DIVERGENCES.md#typedefsmerger-isnt-ported) | `TypeDefsMerger` is left out, since nothing uses it. |  |
| [Marshal: the static types of leaf types](DIVERGENCES.md#marshal-the-static-types-of-leaf-types) | Empty slices of IPs, times, values and types marshal with the types their values would have. Go's static types differ. | One of its cases, `super.Type` marshaling as `null`, is a fixed Go bug. |
| [Marshal of `Vec<u8>`](DIVERGENCES.md#marshal-of-vec) | `Vec<u8>` marshals as an array of `uint8`. Go's `[]byte` marshals as `bytes`. |  |
| [Named types in scopes (new in Rust)](DIVERGENCES.md#named-types-in-scopes-new-in-rust) | Named types have scopes, versions and labels, and global names can't contain dots. Go and Rust can't read each other's databases or call each other's services. |  |
| [Defusing a super value whose subtype is a super type](DIVERGENCES.md#defusing-a-super-value-whose-subtype-is-a-super-type) | A super value inside a super value is defused all the way. Go stops after one level. | **Unsure.** Rust defuses a nested super value all the way. Could be filed as a fixed Go bug, like the next entry. |

### BSUP and vectors (7)

| Entry | What differs in Rust | Question |
|---|---|---|
| [normalize_map uses a stable sort](DIVERGENCES.md#normalize_map-uses-a-stable-sort) | A map with duplicate keys keeps the first entry. Which one Go keeps is unspecified. |  |
| [BytesTable::append on empty offsets](DIVERGENCES.md#bytestableappend-on-empty-offsets) | Appending to an empty table gives correct offsets. Go's come out one short. | **Unsure.** Go's zero-value table is misaligned, but Go never hits it. Could be filed as a fixed Go bug. |
| [BSUP root vector order (allowed to vary)](DIVERGENCES.md#bsup-root-vector-order-allowed-to-vary) | The order of vectors in a mixed-type BSUP frame is unspecified, so bytes can differ. |  |
| [BSUP reader: frames decoded on several threads for every query, in order](DIVERGENCES.md#bsup-reader-frames-decoded-on-several-threads-for-every-query-in-order) | BSUP frames are decoded on several threads and delivered in order. |  |
| [BSUP of constant vectors differs in bytes](DIVERGENCES.md#bsup-of-constant-vectors-differs-in-bytes) | The entry says BSUP output of literals has different bytes. | **Unsure.** Its four examples now give the same bytes in Go and Rust. Delete it? |
| [BSUP reader: stricter than Go on corrupt files, in its own words](DIVERGENCES.md#bsup-reader-stricter-than-go-on-corrupt-files-in-its-own-words) | Corrupt BSUP files that Go partly reads are errors. | **Unsure.** Rust rejects some corrupt files that Go reads. Also covers Go panics and hangs that Rust fixes. |
| [BSUP reader: a type name bound two ways in one stream](DIVERGENCES.md#bsup-reader-a-type-name-bound-two-ways-in-one-stream) | One type name bound to two types in a stream is an error. Go silently drops the second name. |  |

### Compiler (12)

| Entry | What differs in Rust | Question |
|---|---|---|
| [parser: nesting is bounded, and the stack grows](DIVERGENCES.md#parser-nesting-is-bounded-and-the-stack-grows) | Queries nested over 10,000 levels are errors. Go has no limit. |  |
| [parser: input must be UTF-8](DIVERGENCES.md#parser-input-must-be-utf-8) | A query file that isn't UTF-8 fails when it's read, before parsing. |  |
| [parser: expected-token lists aren't tracked](DIVERGENCES.md#parser-expected-token-lists-arent-tracked) | The parser doesn't keep lists of expected tokens. Go discards its lists. |  |
| [srcfiles: a cut multibyte character in an error's source line](DIVERGENCES.md#srcfiles-a-cut-multibyte-character-in-an-errors-source-line) | A cut multibyte character in an error's source line prints as U+FFFD. |  |
| [semantic: a `from` that doesn't use its input is an error](DIVERGENCES.md#semantic-a-from-that-doesnt-use-its-input-is-an-error) | A constant `from` that has input is an error. Go rereads the source for each input value. |  |
| [semantic: a table's name wins over a declaration in table.column (changed in Rust)](DIVERGENCES.md#semantic-a-tables-name-wins-over-a-declaration-in-tablecolumn-changed-in-rust) | In `t.id`, a table in FROM wins over a CTE, constant or other declaration named `t`. |  |
| [optimizer: projections are sorted](DIVERGENCES.md#optimizer-projections-are-sorted) | Projections are sorted. Go's order is random. |  |
| [optimizer: typeof, kind and is load only the types they need](DIVERGENCES.md#optimizer-typeof-kind-and-is-load-only-the-types-they-need) | `typeof`, `kind` and `is` load only the types they need. The pinned Go loads all the data for `is`. | **Unsure.** Tracks a Go change made after the pinned commit, and lists bugs in that change that Rust doesn't have. |
| [semantic: a filter on the row of a ref is a semi-join](DIVERGENCES.md#semantic-a-filter-on-the-row-of-a-ref-is-a-semi-join) | A filter on `deref(r)` runs as a semi-join when that's cheaper than looking up each ref. The pinned Go looks up each ref. | **Unsure.** Built on a Go change that wasn't merged, and lists bugs in that change that Rust doesn't have. |
| [compiler and runtime: regexps are parsed by a port of Go's `regexp/syntax`](DIVERGENCES.md#compiler-and-runtime-regexps-are-parsed-by-a-port-of-gos-regexpsyntax) | Regexps are parsed by a port of Go's parser, so they match Go. | **Unsure.** The entry says it isn't a difference in behavior. |
| [optimizer: `sort \| skip \| head` becomes a `top` and `skip`](DIVERGENCES.md#optimizer-sort--skip--head-becomes-a-top-and-skip) | `sort \| skip m \| head n` becomes `top` and `skip` when m+n is at most 10,000. Results are the same. |  |
| [compiler: tables a glob or regexp matches are in name order](DIVERGENCES.md#compiler-tables-a-glob-or-regexp-matches-are-in-name-order) | Tables matched by a glob or regexp are scanned in name order. Go's order is random. |  |

### Operators and scheduling (9)

| Entry | What differs in Rust | Question |
|---|---|---|
| [The mux buffers small vectors](DIVERGENCES.md#the-mux-buffers-small-vectors) | Small vectors are sent to the output without waiting, up to 64 at a time. |  |
| [runtime: fork and switch nesting is bounded by threads](DIVERGENCES.md#runtime-fork-and-switch-nesting-is-bounded-by-threads) | Forks use threads, so very deep nesting fails with an error. | **Unsure.** A limit on fork nesting (about 2,045 levels on macOS) that Go doesn't have. |
| [aggregate: groups of different key types in first-seen order](DIVERGENCES.md#aggregate-groups-of-different-key-types-in-first-seen-order) | Groups with different key types come out in first-seen order. Go's order is random. |  |
| [aggregate: quantile and float sums on arm64 (Go machine dependence)](DIVERGENCES.md#aggregate-quantile-and-float-sums-on-arm64-go-machine-dependence) | Quantile and float sums round as Go does on amd64. Go on arm64 can differ in the last digit. |  |
| [sort: done passes upstream, vectors held as they come, runs without names](DIVERGENCES.md#sort-done-passes-upstream-vectors-held-as-they-come-runs-without-names) | Sort passes done upstream, sorts vectors in place, counts all its memory toward the limit and leaves no temporary files behind. |  |
| [rename: renaming nothing in a map keeps its type (Rust behavior we keep)](DIVERGENCES.md#rename-renaming-nothing-in-a-map-keeps-its-type-rust-behavior-we-keep) | A rename that changes nothing in a map keeps the map's type. Go narrows it. |  |
| [subquery: empty vectors from the body are skipped](DIVERGENCES.md#subquery-empty-vectors-from-the-body-are-skipped) | A subquery skips empty vectors from its body. |  |
| [subquery: evaluating many values at once gives the per-value results](DIVERGENCES.md#subquery-evaluating-many-values-at-once-gives-the-per-value-results) | Subqueries evaluated a vector at a time give the same results as one value at a time. Go's can differ. |  |
| [fuse and superfuse: types fused in the order of their first values](DIVERGENCES.md#fuse-and-superfuse-types-fused-in-the-order-of-their-first-values) | Fuse combines types in the order of their first values. The output is the same. |  |

### Functions, casts and expressions (3)

| Entry | What differs in Rust | Question |
|---|---|---|
| [math: results match Go on arm64](DIVERGENCES.md#math-results-match-go-on-arm64) | Math results match Go on arm64 on every platform. The last digit can differ from Go on amd64. |  |
| [functions: regexp "expression too large" comes sooner](DIVERGENCES.md#functions-regexp-expression-too-large-comes-sooner) | Some large regexps, mostly with repeated Unicode classes, are rejected as too large. | **Unsure.** Some regexps Go accepts are too large in Rust. |
| [parse_uri: non-UTF-8 bytes become U+FFFD](DIVERGENCES.md#parse_uri-non-utf-8-bytes-become-ufffd) | Percent escapes in a URI that aren't UTF-8 become U+FFFD. |  |

### Text formats and format detection (7)

| Entry | What differs in Rust | Question |
|---|---|---|
| [jsonio: batches are parsed in parallel and delivered in input order](DIVERGENCES.md#jsonio-batches-are-parsed-in-parallel-and-delivered-in-input-order) | JSON batches come out in input order. Go's come out in the order they finish. |  |
| [jsonio: invalid UTF-8 in strings becomes U+FFFD when read](DIVERGENCES.md#jsonio-invalid-utf-8-in-strings-becomes-ufffd-when-read) | Invalid UTF-8 in JSON strings and keys becomes U+FFFD, so some distinct keys become duplicates. |  |
| [jsonio: Unicode tables for NFC and the duplicate field message](DIVERGENCES.md#jsonio-unicode-tables-for-nfc-and-the-duplicate-field-message) | NFC and message quoting use Rust's Unicode tables, whose version can differ from Go's. | **Unsure.** Approximates Go's `IsPrint`, and the Unicode version can differ. |
| [lineio: invalid UTF-8 becomes U+FFFD when read](DIVERGENCES.md#lineio-invalid-utf-8-becomes-ufffd-when-read) | Invalid UTF-8 in line input becomes U+FFFD. |  |
| [csvio: invalid UTF-8 in a header becomes U+FFFD](DIVERGENCES.md#csvio-invalid-utf-8-in-a-header-becomes-ufffd) | Invalid UTF-8 in a CSV header becomes U+FFFD. |  |
| [anyio: detection replays more of a stream than Go's](DIVERGENCES.md#anyio-detection-replays-more-of-a-stream-than-gos) | Format detection looks at 16 MiB of a stream, against about 10 MB in Go. |  |
| [anyio: format detection of an input that fails to read](DIVERGENCES.md#anyio-format-detection-of-an-input-that-fails-to-read) | A read error during format detection is reported as itself. Go sometimes calls it bad syntax. | **Unsure.** Mostly error wording, with one fixed Go bug (an input that fails before its first byte reads as empty). |

### Arrow and Parquet (8)

| Entry | What differs in Rust | Question |
|---|---|---|
| [Arrow IPC output isn't byte-identical to Go's](DIVERGENCES.md#arrow-ipc-output-isnt-byte-identical-to-gos) | Arrow IPC metadata is laid out differently. Go and Rust read each other's files. |  |
| [Parquet output isn't byte-identical to Go's](DIVERGENCES.md#parquet-output-isnt-byte-identical-to-gos) | Parquet metadata differs, and files are slightly larger. Go and Rust read each other's files. |  |
| [Parquet reader: row groups are decoded in parallel, delivered in order](DIVERGENCES.md#parquet-reader-row-groups-are-decoded-in-parallel-delivered-in-order) | Parquet row groups are decoded in parallel and delivered in file order. |  |
| [Parquet reader: INTERVAL columns inside other types](DIVERGENCES.md#parquet-reader-interval-columns-inside-other-types) | A Parquet INTERVAL column inside a struct, list or map is rejected. | **Unsure.** Nested INTERVAL columns are rejected. The entry says it isn't worth fixing, but the dev plan lists it as backlog. |
| [Parquet reader: a stored Arrow schema](DIVERGENCES.md#parquet-reader-a-stored-arrow-schema) | A stored Arrow schema is ignored, so Rust reads some Parquet files that Go rejects. |  |
| [Arrow reader: a uuid extension on the wrong storage](DIVERGENCES.md#arrow-reader-a-uuid-extension-on-the-wrong-storage) | An Arrow field wrongly marked as a UUID is read as its storage type. Go fails. |  |
| [Parquet and Arrow readers: corrupt input](DIVERGENCES.md#parquet-and-arrow-readers-corrupt-input) | Errors for corrupt Parquet and Arrow files are worded differently. |  |
| [Arrow IPC: the error for metadata that isn't a flatbuffer message](DIVERGENCES.md#arrow-ipc-the-error-for-metadata-that-isnt-a-flatbuffer-message) | The error for invalid Arrow metadata is worded differently. |  |

### Databases and storage (9)

| Entry | What differs in Rust | Question |
|---|---|---|
| [storage: smaller differences in the engines](DIVERGENCES.md#storage-smaller-differences-in-the-engines) | Small internal differences in the storage engines, such as no HTTP engine. |  |
| [db commits: snapshots and commit objects list data objects in ID order](DIVERGENCES.md#db-commits-snapshots-and-commit-objects-list-data-objects-in-id-order) | Snapshots and commits list data objects in ID order. Go's order is random. |  |
| [db data: dead code left out](DIVERGENCES.md#db-data-dead-code-left-out) | Dead Go code isn't ported. |  |
| [journal store: smaller differences](DIVERGENCES.md#journal-store-smaller-differences) | Unreadable snapshots are ignored, bad entries are errors, and snapshots are written whole. | **Unsure.** A mixed list. It says the first four items are Go bugs or crash-safety gaps. |
| [super db load: no progress display](DIVERGENCES.md#super-db-load-no-progress-display) | `super db load` shows no progress on a terminal. | **Unsure.** The display isn't ported. Leave it out for good, or put it on the backlog? |
| [super db load: inputs that fail to open are skipped, a signal ends a load at once](DIVERGENCES.md#super-db-load-inputs-that-fail-to-open-are-skipped-a-signal-ends-a-load-at-once) | A signal ends a load at once and prints nothing. Go prints "context canceled". |  |
| [storage: the S3 engine](DIVERGENCES.md#storage-the-s3-engine) | The S3 engine aborts unfinished uploads, refuses some odd keys, defaults to us-east-1 and words some errors differently. | **Unsure.** A mixed list: some Go bugs fixed, some choices, and some AWS settings Rust doesn't read. |
| [db: a branch commit is tried 100 times, where Go tries 10](DIVERGENCES.md#db-a-branch-commit-is-tried-100-times-where-go-tries-10) | A branch commit is tried 100 times. Go tries 10. | **Unsure.** 100 tries is described as a stopgap. The dev plan has the real fix on its backlog. |
| [db: table folders](DIVERGENCES.md#db-table-folders) | Folder names, `drop -r` and name errors differ from the pinned Go and, in a few ways, from Go's later folder support. |  |

### Service, client and MCP (12)

| Entry | What differs in Rust | Question |
|---|---|---|
| [queryio: JSON output of super values](DIVERGENCES.md#queryio-json-output-of-super-values) | The service's JSON output defuses values first. | **Unsure.** Doesn't say how Go differs. |
| [super db attach: errors from opening a browser aren't shown](DIVERGENCES.md#super-db-attach-errors-from-opening-a-browser-arent-shown) | `super db attach` hides errors from opening a browser. |  |
| [super db manage: -log.filemode rotate appends](DIVERGENCES.md#super-db-manage--logfilemode-rotate-appends) | `super db manage -log.filemode rotate` appends and never rotates. | **Unsure.** This entry says log rotation may still be ported. The matching service entry says to leave it to the system. |
| [client: the address in a connection error](DIVERGENCES.md#client-the-address-in-a-connection-error) | Some connection errors have different wording or name a different address. |  |
| [service: no /metrics or /debug/pprof](DIVERGENCES.md#service-no-metrics-or-debugpprof) | The service has no `/metrics` or `/debug/pprof`. |  |
| [service: -log.filemode=rotate appends](DIVERGENCES.md#service--logfilemoderotate-appends) | The service's `-log.filemode=rotate` appends and never rotates. |  |
| [service: GET / ignores Range and conditional headers](DIVERGENCES.md#service-get--ignores-range-and-conditional-headers) | `GET /` ignores `Range` and conditional headers. |  |
| [service: JSON and timestamp parse error messages](DIVERGENCES.md#service-json-and-timestamp-parse-error-messages) | JSON and timestamp errors have the Rust parsers' wording. |  |
| [service: a slow event subscriber is dropped](DIVERGENCES.md#service-a-slow-event-subscriber-is-dropped) | A subscriber more than 1,024 events behind is dropped. Go queues events without limit. |  |
| [service: a malformed request's 400 has a Date and Content-Length](DIVERGENCES.md#service-a-malformed-requests-400-has-a-date-and-content-length) | A malformed request's 400 response also has `Date` and `Content-Length`. |  |
| [service: a lingering close reads and ends when the client closes](DIVERGENCES.md#service-a-lingering-close-reads-and-ends-when-the-client-closes) | A closing connection ends as soon as the client closes. Go always waits 500 ms. |  |
| [mcp: include files that aren't UTF-8](DIVERGENCES.md#mcp-include-files-that-arent-utf-8) | Invalid UTF-8 in an MCP include file becomes U+FFFD. |  |

### Command line (7)

| Entry | What differs in Rust | Question |
|---|---|---|
| [super: -version without a tag to describe or without git](DIVERGENCES.md#super--version-without-a-tag-to-describe-or-without-git) | Without a tag or git, `-version` prints the crate's version. |  |
| [super: the profiling flags do nothing](DIVERGENCES.md#super-the-profiling-flags-do-nothing) | `-cpuprofile`, `-memprofile` and `-trace` are accepted and do nothing. | **Unsure.** `-cpuprofile`, `-memprofile` and `-trace` are accepted and ignored. Drop the flags instead? |
| [super: queries run with a path per physical core](DIVERGENCES.md#super-queries-run-with-a-path-per-physical-core) | Queries use one path per physical core. Go uses logical CPUs. |  |
| [super: a closed output pipe ends super quietly](DIVERGENCES.md#super-a-closed-output-pipe-ends-super-quietly) | A closed output pipe ends `super` with SIGPIPE and no message. Go prints an error. |  |
| [super: standard input named twice is read once](DIVERGENCES.md#super-standard-input-named-twice-is-read-once) | Standard input named twice is read once. Go fails if it's a regular file. |  |
| [super: SIGINT and SIGTERM end super quietly](DIVERGENCES.md#super-sigint-and-sigterm-end-super-quietly) | SIGINT and SIGTERM end `super` without printing "context canceled". The entry cites Steve's decision. |  |
| [super db manage: YAML errors](DIVERGENCES.md#super-db-manage-yaml-errors) | YAML config errors have no file excerpt, and syntax errors are worded differently. |  |

### HTTP inputs (6)

| Entry | What differs in Rust | Question |
|---|---|---|
| [HTTP inputs: the reason phrase of an error status](DIVERGENCES.md#http-inputs-the-reason-phrase-of-an-error-status) | HTTP error statuses show the standard reason phrase, not the server's. |  |
| [HTTP inputs: the request's User-Agent and connection errors](DIVERGENCES.md#http-inputs-the-requests-user-agent-and-connection-errors) | HTTP requests send ureq's `User-Agent`, and some connection errors are worded differently. |  |
| [HTTP inputs: proxies](DIVERGENCES.md#http-inputs-proxies) | Plain HTTP goes through a proxy with CONNECT. A proxy that refuses CONNECT to port 80 fails. |  |
| [HTTP inputs: query bytes a request target can't hold](DIVERGENCES.md#http-inputs-query-bytes-a-request-target-cant-hold) | Characters not allowed in a URL's query are percent-encoded. Go sends them raw. |  |
| [HTTP inputs: hosts Go dials and Rust doesn't](DIVERGENCES.md#http-inputs-hosts-go-dials-and-rust-doesnt) | Non-ASCII host names and IPv6 addresses with zones fail. | **Unsure.** Non-ASCII hosts and IPv6 zones fail in Rust. A choice, or a gap to fill? |
| [HTTPS: a server certificate that is itself a root](DIVERGENCES.md#https-a-server-certificate-that-is-itself-a-root) | A server certificate that is itself a trusted root is usually rejected. |  |

### WebAssembly (5)

| Entry | What differs in Rust | Question |
|---|---|---|
| [WebAssembly: no HTTP or S3 inputs, no scripts, no lake](DIVERGENCES.md#webassembly-no-http-or-s3-inputs-no-scripts-no-lake) | WebAssembly has no HTTP, S3, scripts or databases. |  |
| [WebAssembly: one thread, and sort doesn't spill](DIVERGENCES.md#webassembly-one-thread-and-sort-doesnt-spill) | WebAssembly runs on one thread, and sort stays in memory. |  |
| [WebAssembly: zstd decompression only, in pure Rust](DIVERGENCES.md#webassembly-zstd-decompression-only-in-pure-rust) | WebAssembly reads zstd but can't write it. |  |
| [WebAssembly: a panic restarts the module](DIVERGENCES.md#webassembly-a-panic-restarts-the-module) | A panic in WebAssembly restarts the module and fails the query. |  |
| [WebAssembly: lower limits on nesting and recursion](DIVERGENCES.md#webassembly-lower-limits-on-nesting-and-recursion) | WebAssembly has lower nesting and recursion limits. |  |

## Go bugs, fixed in Rust

Rust is right and Go is wrong, so Go's behavior is never the answer here.

### Unsure (19)

These are also in the lists by area below.

| Entry | Question |
|---|---|
| [SUP float formatting at the int64 limits](DIVERGENCES.md#sup-float-formatting-at-the-int64-limits) | Go is wrong only on arm64. Rust matches Go on amd64. |
| [cast: best fit in a union](DIVERGENCES.md#cast-best-fit-in-a-union-go-bug) | The entry cites Steve's rulings, but RUST-DEV-PLAN.md still lists what counts as a fit as backlog. |
| [aggregate: sum, min and max of signed and unsigned values](DIVERGENCES.md#aggregate-sum-min-and-max-of-signed-and-unsigned-values-go-bug) | Go's result depends on input order. Rust's rules (wrapping mixed integer sums, `uint64` extremes) are design choices to confirm. |
| [aggregate: union of more than 1 GiB of values](DIVERGENCES.md#aggregate-union-of-more-than-1-gib-of-values-go-bug) | Rust returns an error past 1 GiB where Go drops values. Is an error the behavior you want? |
| [sort: a guessed sort key orders as top's does (Go inconsistency)](DIVERGENCES.md#sort-a-guessed-sort-key-orders-as-tops-does-go-inconsistency) | The heading says "Go inconsistency". Rust's `sort` follows Go's `top`. |
| [csvio, tsv and zeekio: values formatted with Go's SUP formatter bugs](DIVERGENCES.md#csvio-tsv-and-zeekio-values-formatted-with-gos-sup-formatter-bugs) | Only repeats two fixed SUP formatter bugs in the CSV, TSV and Zeek writers. |
| [cast: an empty container cast to a string keeps its type](DIVERGENCES.md#cast-an-empty-container-cast-to-a-string-keeps-its-type) | Follows from the fix that keeps an empty container's type. Casts now give `"[]::[int64]"` where Go gives `"[]"`. |
| [arith: a narrow integer result out of its type's range](DIVERGENCES.md#arith-a-narrow-integer-result-out-of-its-types-range-go-bug-fixed-in-rust) | Rust wraps a narrow integer that overflows, where an error or a wider type was also possible. |
| [super: debug output isn't colored](DIVERGENCES.md#super-debug-output-isnt-colored) | The heading doesn't call it a bug. Go's color codes can end up in a file. |
| [db data: object sort order compares bounds by value only](DIVERGENCES.md#db-data-object-sort-order-compares-bounds-by-value-only) | The heading doesn't call it a bug. Go's order of data objects is inconsistent. |
| [db: a scan of overlapping objects opens them as needed](DIVERGENCES.md#db-a-scan-of-overlapping-objects-opens-them-as-needed) | The heading doesn't call it a bug. Go fails with "too many open files". |
| [service: a load keeps the values before a read error](DIVERGENCES.md#service-a-load-keeps-the-values-before-a-read-error) | Follows from the SUP read-error fix. The heading doesn't call it a bug. |
| [service: Go resets a closing connection whose body arrives late](DIVERGENCES.md#service-go-resets-a-closing-connection-whose-body-arrives-late) | The heading doesn't call it a bug. Go can reset a connection before the client reads the response. |
| [db: a journal's TAIL is written only if unchanged since the move read it](DIVERGENCES.md#db-a-journals-tail-is-written-only-if-unchanged-since-the-move-read-it) | The heading doesn't call it a bug. Go can set a journal's tail back. |
| [db: a create that fails partway leaves the table's storage](DIVERGENCES.md#db-a-create-that-fails-partway-leaves-the-tables-storage) | The heading doesn't call it a bug. Go leaves a failed create's files behind. |
| [db: a journal entry whose write outcome was lost, or whose HEAD wasn't written](DIVERGENCES.md#db-a-journal-entry-whose-write-outcome-was-lost-or-whose-head-wasnt-written) | The heading doesn't call it a bug. A crash can leave Go's journal unwritable. |
| [mcp: a truncated load's "after N values" counts the values before the error](DIVERGENCES.md#mcp-a-truncated-loads-after-n-values-counts-the-values-before-the-error) | Follows from the SUP read-error fix. The heading doesn't call it a bug. |
| [Arrow writer: a map key that can be null (Go panics or writes it)](DIVERGENCES.md#arrow-writer-a-map-key-that-can-be-null-go-panics-or-writes-it) | The heading doesn't call it a bug. Go panics or writes a file others can't read, and Rust returns an error. |
| [HTTP options: header names in any case](DIVERGENCES.md#http-options-header-names-in-any-case) | The heading doesn't call it a bug. Go sends malformed requests for some lowercase header names. |

### Values, types and SUP: fixed (26)

- [TypeDefs loops: shared parts and named types reached twice](DIVERGENCES.md#typedefs-loops-shared-parts-and-named-types-reached-twice-go-bug)
- [DecodeTypeValue panics on option(none)](DIVERGENCES.md#decodetypevalue-panics-on-optionnone-go-bug)
- [An empty IP body is malformed](DIVERGENCES.md#an-empty-ip-body-is-malformed-go-bug)
- [Defining named types concurrently](DIVERGENCES.md#defining-named-types-concurrently-go-bugs)
- [SUP: union elements in a container of a known type](DIVERGENCES.md#sup-union-elements-in-a-container-of-a-known-type-go-bug)
- [SUP: an empty container at the top level loses its type](DIVERGENCES.md#sup-an-empty-container-at-the-top-level-loses-its-type-go-bug)
- [SUP lexer fails on primitives longer than 64KB](DIVERGENCES.md#sup-lexer-fails-on-primitives-longer-than-64kb-go-bug)
- [SUP string escapes of UTF-16 surrogates](DIVERGENCES.md#sup-string-escapes-of-utf-16-surrogates-go-bug)
- [SUP: a type redefined in one block hangs](DIVERGENCES.md#sup-a-type-redefined-in-one-block-hangs-go-bug)
- [SUP: types only in type values aren't always declared](DIVERGENCES.md#sup-types-only-in-type-values-arent-always-declared-go-bug-fixed-in-rust)
- [SUP analyzer panics on incomplete input](DIVERGENCES.md#sup-analyzer-panics-on-incomplete-input-go-bug)
- [SUP integers out of the range of their types](DIVERGENCES.md#sup-integers-out-of-the-range-of-their-types-go-bug)
- [SUP durations and times wrap on overflow](DIVERGENCES.md#sup-durations-and-times-wrap-on-overflow-go-bug)
- [SUP decorators without types](DIVERGENCES.md#sup-decorators-without-types-go-bug)
- [SUP super values whose subtypes don't fit them](DIVERGENCES.md#sup-super-values-whose-subtypes-dont-fit-them-go-bug)
- [SUP float formatting at the int64 limits](DIVERGENCES.md#sup-float-formatting-at-the-int64-limits) (**unsure**)
- [SUP output defuses batches of values](DIVERGENCES.md#sup-output-defuses-batches-of-values-go-bug)
- [Defusing a map loses its entries](DIVERGENCES.md#defusing-a-map-loses-its-entries-go-bug)
- [superdefuse: super values under a super value aren't defused](DIVERGENCES.md#superdefuse-super-values-under-a-super-value-arent-defused-go-bug-fixed-in-rust)
- [SUP durations with two minus signs](DIVERGENCES.md#sup-durations-with-two-minus-signs-go-bug)
- [NFC: Go counts Hangul vowel and trailing jamo as non-starters](DIVERGENCES.md#nfc-go-counts-hangul-vowel-and-trailing-jamo-as-non-starters-go-bug)
- [NFC: Go composes across the starter U+FF9E](DIVERGENCES.md#nfc-go-composes-across-the-starter-uff9e-go-bug)
- [SUP formats -0.0 as `0.`](DIVERGENCES.md#sup-formats--00-as-0-go-bug)
- [superdefuse: union subtypes among other values](DIVERGENCES.md#superdefuse-union-subtypes-among-other-values-go-bug)
- [SUP: deeply nested errors and maps fail to read](DIVERGENCES.md#sup-deeply-nested-errors-and-maps-fail-to-read-go-bug)
- [sup: the lexer's lookahead at the end of input depends on reads](DIVERGENCES.md#sup-the-lexers-lookahead-at-the-end-of-input-depends-on-reads-go-bug-fixed-in-rust)

### BSUP and vectors: fixed (17)

- [bitvec: Append after Shorten reads a stale bit](DIVERGENCES.md#bitvec-append-after-shorten-reads-a-stale-bit-go-bug)
- [tags_from_rle fails on a run past its tags](DIVERGENCES.md#tags_from_rle-fails-on-a-run-past-its-tags-go-bug)
- [BSUP loader: a projected union member that's a union](DIVERGENCES.md#bsup-loader-a-projected-union-member-thats-a-union-go-bug-fixed-in-rust)
- [demand: a type-only projection of a map has no keys](DIVERGENCES.md#demand-a-type-only-projection-of-a-map-has-no-keys-go-bug-fixed-in-rust)
- [bsup: an out-of-range size of 2^63 or more prints as negative](DIVERGENCES.md#bsup-an-out-of-range-size-of-263-or-more-prints-as-negative-go-bug-fixed-in-rust)
- [BSUP loader: projecting into an option keeps the old type](DIVERGENCES.md#bsup-loader-projecting-into-an-option-keeps-the-old-type-go-bug-fixed-in-rust)
- [BSUP loader: projecting into an error](DIVERGENCES.md#bsup-loader-projecting-into-an-error-go-bug-fixed-in-rust)
- [BSUP loader: an option in a named union panics Go](DIVERGENCES.md#bsup-loader-an-option-in-a-named-union-panics-go-go-bug-not-in-rust)
- [dev vector copy: only the first frame is copied](DIVERGENCES.md#dev-vector-copy-only-the-first-frame-is-copied-go-bug-fixed-in-rust)
- [BSUP column frames: the order of a frame's vectors varies from run to run](DIVERGENCES.md#bsup-column-frames-the-order-of-a-frames-vectors-varies-from-run-to-run-go-bug-fixed-in-rust)
- [-framecap past 2^32 - 1 wraps](DIVERGENCES.md#-framecap-past-232---1-wraps-go-bug-fixed-in-rust)
- [vbuild and BSUP: -0 becomes 0](DIVERGENCES.md#vbuild-and-bsup--0-becomes-0-go-bug-fixed-in-rust)
- [optimizer: zone-map pruning skips frames holding a matching bool](DIVERGENCES.md#optimizer-zone-map-pruning-skips-frames-holding-a-matching-bool-go-bug-fixed-in-rust)
- [bsup: zone-map pruning skips frames holding a matching value of super(all)](DIVERGENCES.md#bsup-zone-map-pruning-skips-frames-holding-a-matching-value-of-superall-go-bug-fixed-in-rust)
- [bsup: zone-map pruning skips frames whose container equals an `in` literal](DIVERGENCES.md#bsup-zone-map-pruning-skips-frames-whose-container-equals-an-in-literal-go-bug-fixed-in-rust)
- [bsup: a pushed-down filter reads the super frames of a file backward](DIVERGENCES.md#bsup-a-pushed-down-filter-reads-the-super-frames-of-a-file-backward-go-bug-fixed-in-rust)
- [Vector merge: a Dynamic of one vector](DIVERGENCES.md#vector-merge-a-dynamic-of-one-vector-go-bug-fixed-in-rust)

### Compiler: fixed (38)

- [parser: queries that panic Go's parser are parse errors](DIVERGENCES.md#parser-queries-that-panic-gos-parser-are-parse-errors-go-bug)
- [parser: DISTINCT spelled with U+0130](DIVERGENCES.md#parser-distinct-spelled-with-u0130-go-bug)
- [parser: time is linear in the nesting, not exponential](DIVERGENCES.md#parser-time-is-linear-in-the-nesting-not-exponential-go-bug)
- [srcfiles: a file after one without a final newline is off by one](DIVERGENCES.md#srcfiles-a-file-after-one-without-a-final-newline-is-off-by-one-go-bug)
- [semantic: comparing expressions panics on some operators](DIVERGENCES.md#semantic-comparing-expressions-panics-on-some-operators-go-bug)
- [semantic: comparing map expressions ignores their lengths](DIVERGENCES.md#semantic-comparing-map-expressions-ignores-their-lengths-go-bug)
- [semantic: `drop this` panics](DIVERGENCES.md#semantic-drop-this-panics-go-bug)
- [semantic: an out-of-range ordinal panics](DIVERGENCES.md#semantic-an-out-of-range-ordinal-panics-go-bug)
- [semantic: a function reference used as a value panics](DIVERGENCES.md#semantic-a-function-reference-used-as-a-value-panics-go-bug)
- [semantic: an assignment in a SQL expression's pipe subquery panics](DIVERGENCES.md#semantic-an-assignment-in-a-sql-expressions-pipe-subquery-panics-go-bug)
- [semantic: duplicate function parameters panic](DIVERGENCES.md#semantic-duplicate-function-parameters-panic-go-bug)
- [semantic: an ORDER BY ordinal over a dynamic select panics](DIVERGENCES.md#semantic-an-order-by-ordinal-over-a-dynamic-select-panics-go-bug)
- [semantic: compile-time evaluation of `pass` or `count` panics](DIVERGENCES.md#semantic-compile-time-evaluation-of-pass-or-count-panics-go-bug)
- [semantic: a type query yielding a type value of type any fails](DIVERGENCES.md#semantic-a-type-query-yielding-a-type-value-of-type-any-fails-go-bug)
- [semantic: compile-time evaluation reports the runtime's error where Go's panics](DIVERGENCES.md#semantic-compile-time-evaluation-reports-the-runtimes-error-where-gos-panics-go-bug)
- [semantic: an expression on each value that refers to `this` is folded](DIVERGENCES.md#semantic-an-expression-on-each-value-that-refers-to-this-is-folded-go-bug)
- [semantic: column names derived from subqueries are on one line](DIVERGENCES.md#semantic-column-names-derived-from-subqueries-are-on-one-line-go-bug)
- [semantic: a subquery whose from fails panics](DIVERGENCES.md#semantic-a-subquery-whose-from-fails-panics-go-bug)
- [semantic: formatting some operators in a subquery's column name panics](DIVERGENCES.md#semantic-formatting-some-operators-in-a-subquerys-column-name-panics-go-bug)
- [optimizer: `sort | tail` past the limit of `top` reverses the sort](DIVERGENCES.md#optimizer-sort--tail-past-the-limit-of-top-reverses-the-sort-go-bug)
- [optimizer: skip runs in each parallel path](DIVERGENCES.md#optimizer-skip-runs-in-each-parallel-path-go-bug-fixed-in-rust)
- [optimizer: a parallel file scan loses the order of its values](DIVERGENCES.md#optimizer-a-parallel-file-scan-loses-the-order-of-its-values-go-bug-fixed-in-rust)
- [optimizer: volatile calls in a user-defined function are dropped or repeated](DIVERGENCES.md#optimizer-volatile-calls-in-a-user-defined-function-are-dropped-or-repeated-go-bug-fixed-in-rust)
- [optimizer: a filter on a join input of one operator panics](DIVERGENCES.md#optimizer-a-filter-on-a-join-input-of-one-operator-panics-go-bug)
- [optimizer: a filter on `this` after a join panics](DIVERGENCES.md#optimizer-a-filter-on-this-after-a-join-panics-go-bug)
- [optimizer: put and rename over projected scans](DIVERGENCES.md#optimizer-put-and-rename-over-projected-scans-go-bug-fixed-in-rust)
- [optimizer: putting a field loses the type of its record](DIVERGENCES.md#optimizer-putting-a-field-loses-the-type-of-its-record-go-bug-fixed-in-rust)
- [optimizer: a put's later LHS drops an earlier RHS's field](DIVERGENCES.md#optimizer-a-puts-later-lhs-drops-an-earlier-rhss-field-go-bug-fixed-in-rust)
- [optimizer: a regexp match of a surrogate escape becomes a match of U+FFFD](DIVERGENCES.md#optimizer-a-regexp-match-of-a-surrogate-escape-becomes-a-match-of-ufffd-go-bug-fixed-in-rust)
- [compiler: globs with non-ASCII characters match nothing](DIVERGENCES.md#compiler-globs-with-non-ascii-characters-match-nothing-go-bug-fixed-in-rust)
- [sfmt: compile -C panics on infer, shapes and assert](DIVERGENCES.md#sfmt-compile--c-panics-on-infer-shapes-and-assert-go-bug-fixed-in-rust)
- [sfmt: LIKE, NOT LIKE, IN, and NOT IN print with spaces](DIVERGENCES.md#sfmt-like-not-like-in-and-not-in-print-with-spaces-go-bug-fixed-in-rust)
- [sfmt: operands print in the parentheses they need](DIVERGENCES.md#sfmt-operands-print-in-the-parentheses-they-need-go-bug-fixed-in-rust)
- [describe: an aggregation key that isn't a field](DIVERGENCES.md#describe-an-aggregation-key-that-isnt-a-field-go-bug-fixed-in-rust)
- [describe: a query that ends in a switch](DIVERGENCES.md#describe-a-query-that-ends-in-a-switch-go-bug-fixed-in-rust)
- [describe: repeated output names clear the wrong channel](DIVERGENCES.md#describe-repeated-output-names-clear-the-wrong-channel-go-bug-fixed-in-rust)
- [optimizer: an unordered scan changes the results of head, tail, uniq, distinct and sort](DIVERGENCES.md#optimizer-an-unordered-scan-changes-the-results-of-head-tail-uniq-distinct-and-sort-go-bug-fixed-in-rust)
- [join: a subquery in the body of an operator runs once per input value](DIVERGENCES.md#join-a-subquery-in-the-body-of-an-operator-runs-once-per-input-value-go-bug-fixed-in-rust)

### Operators and scheduling: fixed (35)

- [uniq compares super values in their fused layout](DIVERGENCES.md#uniq-compares-super-values-in-their-fused-layout-go-bug)
- [distinct passes the first row of a key inserted, not the first row](DIVERGENCES.md#distinct-passes-the-first-row-of-a-key-inserted-not-the-first-row-go-bug)
- [runtime: a SUP read error discards its batch's earlier values](DIVERGENCES.md#runtime-a-sup-read-error-discards-its-batchs-earlier-values-go-bug-fixed-in-rust)
- [runtime: merge deadlocks on a diamond DAG](DIVERGENCES.md#runtime-merge-deadlocks-on-a-diamond-dag-go-bug-fixed-in-rust)
- [runtime: a combine pulled after done hangs or leaks the old stream](DIVERGENCES.md#runtime-a-combine-pulled-after-done-hangs-or-leaks-the-old-stream-go-bug-fixed-in-rust)
- [runtime: done after EOS or head 0 in a branch hangs a fork or switch](DIVERGENCES.md#runtime-done-after-eos-or-head-0-in-a-branch-hangs-a-fork-or-switch-go-bug-fixed-in-rust)
- [aggregate: sum, min and max of signed and unsigned values](DIVERGENCES.md#aggregate-sum-min-and-max-of-signed-and-unsigned-values-go-bug) (**unsure**)
- [aggregate: NaNs inside containers make different groups](DIVERGENCES.md#aggregate-nans-inside-containers-make-different-groups-go-bug)
- [aggregate: nets that differ in host bits make different groups](DIVERGENCES.md#aggregate-nets-that-differ-in-host-bits-make-different-groups-go-bug)
- [aggregate: union of more than 1 GiB of values](DIVERGENCES.md#aggregate-union-of-more-than-1-gib-of-values-go-bug) (**unsure**)
- [aggregate: any with a filter takes a dropped value's none](DIVERGENCES.md#aggregate-any-with-a-filter-takes-a-dropped-values-none-go-bug)
- [aggregate: dcount counts values of different types as one](DIVERGENCES.md#aggregate-dcount-counts-values-of-different-types-as-one-go-bug-fixed-in-rust)
- [aggregate: sum's partial result loses strings](DIVERGENCES.md#aggregate-sums-partial-result-loses-strings-go-bug)
- [aggregate: collect out of order within a batch](DIVERGENCES.md#aggregate-collect-out-of-order-within-a-batch-go-bug-fixed-in-rust)
- [aggregate: fuse with a filter fuses in none](DIVERGENCES.md#aggregate-fuse-with-a-filter-fuses-in-none-go-bug-fixed-in-rust)
- [sort: a guessed sort key orders as top's does (Go inconsistency)](DIVERGENCES.md#sort-a-guessed-sort-key-orders-as-tops-does-go-inconsistency) (**unsure**)
- [sort, top and merge: super values in sort keys order as their defused values](DIVERGENCES.md#sort-top-and-merge-super-values-in-sort-keys-order-as-their-defused-values-go-bug)
- [sort: JSON keys fused into super values order by encoding](DIVERGENCES.md#sort-json-keys-fused-into-super-values-order-by-encoding-go-bug)
- [top: a limit near the int64 maximum compacts after every vector](DIVERGENCES.md#top-a-limit-near-the-int64-maximum-compacts-after-every-vector-go-bug)
- [sort: spilled sorts order values of different types differently](DIVERGENCES.md#sort-spilled-sorts-order-values-of-different-types-differently-go-bug)
- [joins: full joins drop unmatched rows](DIVERGENCES.md#joins-full-joins-drop-unmatched-rows-go-bug-fixed-in-rust)
- [rename: computed field names crash Go](DIVERGENCES.md#rename-computed-field-names-crash-go-go-bug-fixed-in-rust)
- [rename: renaming nothing drops a record's type name](DIVERGENCES.md#rename-renaming-nothing-drops-a-records-type-name-go-bug-fixed-in-rust)
- [rename: fields of nested named records aren't renamed](DIVERGENCES.md#rename-fields-of-nested-named-records-arent-renamed-go-bug-fixed-in-rust)
- [put, drop and rename: records in unions](DIVERGENCES.md#put-drop-and-rename-records-in-unions-go-bug-fixed-in-rust)
- [subquery: a body that passes done before it pulls its value hangs](DIVERGENCES.md#subquery-a-body-that-passes-done-before-it-pulls-its-value-hangs-go-bug-fixed-in-rust)
- [unnest: an error for a non-array value goes in a record only among fused arrays](DIVERGENCES.md#unnest-an-error-for-a-non-array-value-goes-in-a-record-only-among-fused-arrays-go-bug-fixed-in-rust)
- [fork: a failing branch can panic Go's Mux](DIVERGENCES.md#fork-a-failing-branch-can-panic-gos-mux-go-bug)
- [subquery: an error constant from a subquery panics](DIVERGENCES.md#subquery-an-error-constant-from-a-subquery-panics-go-bug-fixed-in-rust)
- [uniq: done returns the pending run, and `uniq | head` in a subquery loses later rows, or hangs](DIVERGENCES.md#uniq-done-returns-the-pending-run-and-uniq--head-in-a-subquery-loses-later-rows-or-hangs-go-bug-fixed-in-rust)
- [debug: a filter that's false for a whole vector panics](DIVERGENCES.md#debug-a-filter-thats-false-for-a-whole-vector-panics-go-bug-fixed-in-rust)
- [fuse and superfuse: a map of super values](DIVERGENCES.md#fuse-and-superfuse-a-map-of-super-values-go-bug-fixed-in-rust)
- [infer: output order is random and depends on batches](DIVERGENCES.md#infer-output-order-is-random-and-depends-on-batches-go-bug-fixed-in-rust)
- [infer: an option's none adds an empty string](DIVERGENCES.md#infer-an-options-none-adds-an-empty-string-go-bug-fixed-in-rust)
- [infer: a cast can change more than strings](DIVERGENCES.md#infer-a-cast-can-change-more-than-strings-go-bug-fixed-in-rust)

### Functions, casts and expressions: fixed (34)

- [Ripping a super vector gives each value as it is](DIVERGENCES.md#ripping-a-super-vector-gives-each-value-as-it-is-go-bug)
- [resolve: a union of refs keeps unresolved members in its type](DIVERGENCES.md#resolve-a-union-of-refs-keeps-unresolved-members-in-its-type-go-bug-fixed-in-rust)
- [functions: panics on arguments of named types](DIVERGENCES.md#functions-panics-on-arguments-of-named-types-go-bug)
- [functions: other panics and stack overflows](DIVERGENCES.md#functions-other-panics-and-stack-overflows-go-bug)
- [functions: wrong results](DIVERGENCES.md#functions-wrong-results-go-bug)
- [defuse: union members of one type stay apart](DIVERGENCES.md#defuse-union-members-of-one-type-stay-apart-go-bug)
- [defuse and superdefuse: types of empty containers](DIVERGENCES.md#defuse-and-superdefuse-types-of-empty-containers-go-bug)
- [cast: a type name may not be empty](DIVERGENCES.md#cast-a-type-name-may-not-be-empty-go-bug)
- [downcast: downcasts to map types panic](DIVERGENCES.md#downcast-downcasts-to-map-types-panic-go-bug)
- [cast: out-of-range numbers are errors](DIVERGENCES.md#cast-out-of-range-numbers-are-errors-go-bug)
- [cast: a string cast to net keeps its unmasked address](DIVERGENCES.md#cast-a-string-cast-to-net-keeps-its-unmasked-address-go-bug)
- [cast: best fit in a union](DIVERGENCES.md#cast-best-fit-in-a-union-go-bug) (**unsure**)
- [cast: 12 AM with fractional seconds is noon](DIVERGENCES.md#cast-12-am-with-fractional-seconds-is-noon-go-bug)
- [min and max of strings in nested constants](DIVERGENCES.md#min-and-max-of-strings-in-nested-constants-go-bug-fixed-in-rust)
- [slice: fused bounds over fused JSON take other rows' elements](DIVERGENCES.md#slice-fused-bounds-over-fused-json-take-other-rows-elements-go-bug-fixed-in-rust)
- [slice: a start past the end panics](DIVERGENCES.md#slice-a-start-past-the-end-panics-go-bug-fixed-in-rust)
- [array and set expressions: spreading a value of a named type panics](DIVERGENCES.md#array-and-set-expressions-spreading-a-value-of-a-named-type-panics-go-bug-fixed-in-rust)
- [array and set expressions: spreading an empty list of a union type panics](DIVERGENCES.md#array-and-set-expressions-spreading-an-empty-list-of-a-union-type-panics-go-bug-fixed-in-rust)
- [index and dot: a lookup in a map with error keys panics](DIVERGENCES.md#index-and-dot-a-lookup-in-a-map-with-error-keys-panics-go-bug-fixed-in-rust)
- [search: keywords miss case variants of another length](DIVERGENCES.md#search-keywords-miss-case-variants-of-another-length-go-bug-fixed-in-rust)
- [grep: a pattern of a named string type panics](DIVERGENCES.md#grep-a-pattern-of-a-named-string-type-panics-go-bug-fixed-in-rust)
- [upcast: a view of named values to an option type recurses forever](DIVERGENCES.md#upcast-a-view-of-named-values-to-an-option-type-recurses-forever-go-bug-fixed-in-rust)
- [downcast: a result per element panics in a batch](DIVERGENCES.md#downcast-a-result-per-element-panics-in-a-batch-go-bug-fixed-in-rust)
- [cast: an empty container cast to a string keeps its type](DIVERGENCES.md#cast-an-empty-container-cast-to-a-string-keeps-its-type) (**unsure**)
- [upcast: a union in an array to an array of a super type panics](DIVERGENCES.md#upcast-a-union-in-an-array-to-an-array-of-a-super-type-panics-go-bug-fixed-in-rust)
- [arith: a narrow integer result out of its type's range](DIVERGENCES.md#arith-a-narrow-integer-result-out-of-its-types-range-go-bug-fixed-in-rust) (**unsure**)
- [arith: float16 and float32 results aren't rounded to their type](DIVERGENCES.md#arith-float16-and-float32-results-arent-rounded-to-their-type-go-bug-fixed-in-rust)
- [arith: a division by zero changes the type of the vector's other quotients](DIVERGENCES.md#arith-a-division-by-zero-changes-the-type-of-the-vectors-other-quotients-go-bug-fixed-in-rust)
- [arith and unary minus: an operand that can't be cast to the promoted type panics](DIVERGENCES.md#arith-and-unary-minus-an-operand-that-cant-be-cast-to-the-promoted-type-panics-go-bug-fixed-in-rust)
- [UDFs: recursion through a subquery has no depth limit](DIVERGENCES.md#udfs-recursion-through-a-subquery-has-no-depth-limit-go-bug-fixed-in-rust)
- [UDFs: an overflow lowers the depth limit for later calls](DIVERGENCES.md#udfs-an-overflow-lowers-the-depth-limit-for-later-calls-go-bug-fixed-in-rust)
- [UDFs: a recursive call changes the arguments of the call it re-enters](DIVERGENCES.md#udfs-a-recursive-call-changes-the-arguments-of-the-call-it-re-enters-go-bug-fixed-in-rust)
- [vam: field access and `under` fail on dict-encoded type values](DIVERGENCES.md#vam-field-access-and-under-fail-on-dict-encoded-type-values-go-bug-fixed-in-rust)
- [functions and operators on an empty array's elements](DIVERGENCES.md#functions-and-operators-on-an-empty-arrays-elements-go-bug-fixed-in-rust)

### Text formats and format detection: fixed (17)

- [jsonio: sonic misreads top-level strings on 64-byte boundaries](DIVERGENCES.md#jsonio-sonic-misreads-top-level-strings-on-64-byte-boundaries-go-bug-fixed-in-rust)
- [jsonio: error line numbers count blank lines twice](DIVERGENCES.md#jsonio-error-line-numbers-count-blank-lines-twice-go-bug-fixed-in-rust)
- [jsonio: an error discards its batch's earlier values](DIVERGENCES.md#jsonio-an-error-discards-its-batchs-earlier-values-go-bug-fixed-in-rust)
- [jsonio: projection finds keys with invalid UTF-8 by their names](DIVERGENCES.md#jsonio-projection-finds-keys-with-invalid-utf-8-by-their-names-go-bug)
- [jsonio: named map keys panic in Go's JSON writer](DIVERGENCES.md#jsonio-named-map-keys-panic-in-gos-json-writer-go-bug-fixed-in-rust)
- [zeekio: the writer's type error shows a Go struct](DIVERGENCES.md#zeekio-the-writers-type-error-shows-a-go-struct-go-bug-fixed-in-rust)
- [zeekio: the writer escapes a code point, not its UTF-8 bytes](DIVERGENCES.md#zeekio-the-writer-escapes-a-code-point-not-its-utf-8-bytes-go-bug-fixed-in-rust)
- [zeekio: the reader decodes `\x` with one bad hex digit](DIVERGENCES.md#zeekio-the-reader-decodes-x-with-one-bad-hex-digit-go-bug-fixed-in-rust)
- [zeekio: the reader escapes a U+FFFD in a string that isn't UTF-8](DIVERGENCES.md#zeekio-the-reader-escapes-a-ufffd-in-a-string-that-isnt-utf-8-go-bug-fixed-in-rust)
- [csvio: a quoted field in a final line without a newline](DIVERGENCES.md#csvio-a-quoted-field-in-a-final-line-without-a-newline-go-bug-fixed-in-rust)
- [csvio: a `\r` before a delimiter ends the line](DIVERGENCES.md#csvio-a-r-before-a-delimiter-ends-the-line-go-bug-fixed-in-rust)
- [anyio: CSV and TSV detection fails on a first line over 4 KiB](DIVERGENCES.md#anyio-csv-and-tsv-detection-fails-on-a-first-line-over-4-kib-go-bug-fixed-in-rust)
- [csvio, tsv and zeekio: values formatted with Go's SUP formatter bugs](DIVERGENCES.md#csvio-tsv-and-zeekio-values-formatted-with-gos-sup-formatter-bugs) (**unsure**)
- [anyio: gzip input](DIVERGENCES.md#anyio-gzip-input-go-bugs-fixed-in-rust)
- [csvio and tsv: an endless line of NUL bytes is read forever](DIVERGENCES.md#csvio-and-tsv-an-endless-line-of-nul-bytes-is-read-forever-go-bug-fixed-in-rust)
- [csvio, tsv and zeekio: a duplicate flattened column panics](DIVERGENCES.md#csvio-tsv-and-zeekio-a-duplicate-flattened-column-panics-go-bug-fixed-in-rust)
- [jsonio: JSON detection reads on after a syntax error](DIVERGENCES.md#jsonio-json-detection-reads-on-after-a-syntax-error-go-bug-fixed-in-rust)

### Arrow and Parquet: fixed (11)

- [parquetio: a scalar column on a projected path isn't read](DIVERGENCES.md#parquetio-a-scalar-column-on-a-projected-path-isnt-read-go-bug-fixed-in-rust)
- [Arrow day-time intervals: Go writes and reads the milliseconds wrong](DIVERGENCES.md#arrow-day-time-intervals-go-writes-and-reads-the-milliseconds-wrong-go-bug-fixed-in-rust)
- [Arrow reader: every fixed-size list gets the first lists' values](DIVERGENCES.md#arrow-reader-every-fixed-size-list-gets-the-first-lists-values-go-bug-fixed-in-rust)
- [Parquet writer: Arrow decimals panic in Go](DIVERGENCES.md#parquet-writer-arrow-decimals-panic-in-go-go-bug-fixed-in-rust)
- [Arrow reader: a nullable union field panics in Go](DIVERGENCES.md#arrow-reader-a-nullable-union-field-panics-in-go-go-bug-fixed-in-rust)
- [Arrow writer: an option member of a nullable union](DIVERGENCES.md#arrow-writer-an-option-member-of-a-nullable-union-go-bug-fixed-in-rust)
- [Arrow reader: a union child that's a union panics in Go](DIVERGENCES.md#arrow-reader-a-union-child-thats-a-union-panics-in-go-go-bug-fixed-in-rust)
- [Arrow reader: two unions of one super type, children in different orders](DIVERGENCES.md#arrow-reader-two-unions-of-one-super-type-children-in-different-orders-go-bug)
- [Parquet reader: an empty fixed-size binary array panics in Go](DIVERGENCES.md#parquet-reader-an-empty-fixed-size-binary-array-panics-in-go-go-bug-fixed-in-rust)
- [Arrow writer: a map key that can be null (Go panics or writes it)](DIVERGENCES.md#arrow-writer-a-map-key-that-can-be-null-go-panics-or-writes-it) (**unsure**)
- [Arrow reader: union children of one type](DIVERGENCES.md#arrow-reader-union-children-of-one-type-go-bug-fixed-in-rust)

### Databases and storage: fixed (29)

- [storage: writes are all or nothing (crash-unsafe journal HEAD, Go bug fixed in Rust)](DIVERGENCES.md#storage-writes-are-all-or-nothing-crash-unsafe-journal-head-go-bug-fixed-in-rust)
- [db: branches listed in a varying order](DIVERGENCES.md#db-branches-listed-in-a-varying-order-go-bug)
- [db merge: both branches delete an object, and Go corrupts the branch](DIVERGENCES.md#db-merge-both-branches-delete-an-object-and-go-corrupts-the-branch-go-bug-fixed-in-rust)
- [db data: object sort order compares bounds by value only](DIVERGENCES.md#db-data-object-sort-order-compares-bounds-by-value-only) (**unsure**)
- [db: a scan of overlapping objects opens them as needed](DIVERGENCES.md#db-a-scan-of-overlapping-objects-opens-them-as-needed) (**unsure**)
- [db revert: the earliest commit after a vacate can't be reverted](DIVERGENCES.md#db-revert-the-earliest-commit-after-a-vacate-cant-be-reverted-go-bug-fixed-in-rust)
- [db patches: an object deleted and added back](DIVERGENCES.md#db-patches-an-object-deleted-and-added-back-go-bug-fixed-in-rust)
- [db delete: an object named twice is deleted twice](DIVERGENCES.md#db-delete-an-object-named-twice-is-deleted-twice-go-bug-fixed-in-rust)
- [db: an empty superdb.bsup panics](DIVERGENCES.md#db-an-empty-superdbbsup-panics-go-bug-fixed-in-rust)
- [journal store: a commit from a shared store can land below the tail](DIVERGENCES.md#journal-store-a-commit-from-a-shared-store-can-land-below-the-tail-go-bug-fixed-in-rust)
- [journal store: a load during a move of the tail can miss entries](DIVERGENCES.md#journal-store-a-load-during-a-move-of-the-tail-can-miss-entries-go-bug-fixed-in-rust)
- [db: a table scan in unnest's `into` panics Go](DIVERGENCES.md#db-a-table-scan-in-unnests-into-panics-go-go-bug-not-in-rust)
- [db: `from :branches` fails while a table is dropped](DIVERGENCES.md#db-from-branches-fails-while-a-table-is-dropped-go-bug-fixed-in-rust)
- [db init: a bad magic file makes init wipe the tables journal](DIVERGENCES.md#db-init-a-bad-magic-file-makes-init-wipe-the-tables-journal-go-bug-fixed-in-rust)
- [db delete-where: fails whenever another writer moves the tip during the delete](DIVERGENCES.md#db-delete-where-fails-whenever-another-writer-moves-the-tip-during-the-delete-go-bug-fixed-in-rust)
- [db commit messages: "..." after each object past the tenth](DIVERGENCES.md#db-commit-messages--after-each-object-past-the-tenth-go-bug-fixed-in-rust)
- [db stats: the span of a time key whose max is null](DIVERGENCES.md#db-stats-the-span-of-a-time-key-whose-max-is-null-go-bug-fixed-in-rust)
- [db writes: objects of a failed or retried write stay in storage](DIVERGENCES.md#db-writes-objects-of-a-failed-or-retried-write-stay-in-storage-go-bug-fixed-in-rust)
- [db vacuum: deletes objects another branch still holds](DIVERGENCES.md#db-vacuum-deletes-objects-another-branch-still-holds-go-bug-fixed-in-rust)
- [db SQL tables: a nullable column of a named union type loses its name](DIVERGENCES.md#db-sql-tables-a-nullable-column-of-a-named-union-type-loses-its-name-go-bug-fixed-in-rust)
- [db on S3: concurrent commits lose each other (Go bug #2686, fixed in Rust)](DIVERGENCES.md#db-on-s3-concurrent-commits-lose-each-other-go-bug-2686-fixed-in-rust)
- [S3 reads: a request per read](DIVERGENCES.md#s3-reads-a-request-per-read-go-bug-fixed-in-rust)
- [db: a commit can land below the tail and be lost (Go bug fixed in Rust)](DIVERGENCES.md#db-a-commit-can-land-below-the-tail-and-be-lost-go-bug-fixed-in-rust)
- [db: a journal's TAIL is written only if unchanged since the move read it](DIVERGENCES.md#db-a-journals-tail-is-written-only-if-unchanged-since-the-move-read-it) (**unsure**)
- [db: a create that fails partway leaves the table's storage](DIVERGENCES.md#db-a-create-that-fails-partway-leaves-the-tables-storage) (**unsure**)
- [db: a journal entry whose write outcome was lost, or whose HEAD wasn't written](DIVERGENCES.md#db-a-journal-entry-whose-write-outcome-was-lost-or-whose-head-wasnt-written) (**unsure**)
- [lake: `get`, `deref` and `put` miss rows by the types of their keys](DIVERGENCES.md#lake-get-deref-and-put-miss-rows-by-the-types-of-their-keys-go-bug-fixed-in-rust)
- [db: a rename can replace another table](DIVERGENCES.md#db-a-rename-can-replace-another-table-go-bug-fixed-in-rust)
- [db: a create that loses a race doesn't say the table exists](DIVERGENCES.md#db-a-create-that-loses-a-race-doesnt-say-the-table-exists-go-bug-fixed-in-rust)

### Service, client and MCP: fixed (18)

- [client: removing a remote branch](DIVERGENCES.md#client-removing-a-remote-branch-go-bug-fixed-in-rust)
- [client: remote query stats count the response stream](DIVERGENCES.md#client-remote-query-stats-count-the-response-stream-go-bug-fixed-in-rust)
- [client: event stream parsing](DIVERGENCES.md#client-event-stream-parsing-go-bug-fixed-in-rust)
- [client: service version](DIVERGENCES.md#client-service-version-go-bug-fixed-in-rust)
- [client: table names with quotes](DIVERGENCES.md#client-table-names-with-quotes-go-bug-fixed-in-rust)
- [client: table names with + in vacate and vacuum](DIVERGENCES.md#client-table-names-with--in-vacate-and-vacuum-go-bug-fixed-in-rust)
- [client: token refresh and bad URLs](DIVERGENCES.md#client-token-refresh-and-bad-urls-go-bug-fixed-in-rust)
- [client: "invalid token" from the auth method](DIVERGENCES.md#client-invalid-token-from-the-auth-method-go-bug-fixed-in-rust)
- [client: load input errors](DIVERGENCES.md#client-load-input-errors-go-bug-fixed-in-rust)
- [dbio: values that are not database types](DIVERGENCES.md#dbio-values-that-are-not-database-types-go-bug-fixed-in-rust)
- [service: a load keeps the values before a read error](DIVERGENCES.md#service-a-load-keeps-the-values-before-a-read-error) (**unsure**)
- [service: Go's JSON results end at a commit from `from t:log`](DIVERGENCES.md#service-gos-json-results-end-at-a-commit-from-from-tlog)
- [service: Go resets a closing connection whose body arrives late](DIVERGENCES.md#service-go-resets-a-closing-connection-whose-body-arrives-late) (**unsure**)
- [mcp: SIGINT or SIGTERM stops an idle stdio server](DIVERGENCES.md#mcp-sigint-or-sigterm-stops-an-idle-stdio-server-go-bug)
- [mcp: the read-only check names the first write in the query](DIVERGENCES.md#mcp-the-read-only-check-names-the-first-write-in-the-query-go-bug)
- [mcp: format "table" keeps vertical tabs and form feeds in values](DIVERGENCES.md#mcp-format-table-keeps-vertical-tabs-and-form-feeds-in-values-go-bug)
- [mcp: a truncated load's "after N values" counts the values before the error](DIVERGENCES.md#mcp-a-truncated-loads-after-n-values-counts-the-values-before-the-error) (**unsure**)
- [super db -stats against a service counts the response's frames](DIVERGENCES.md#super-db--stats-against-a-service-counts-the-responses-frames-go-bug)

### Command line: fixed (2)

- [super: debug output isn't colored](DIVERGENCES.md#super-debug-output-isnt-colored) (**unsure**)
- [super: -h with an unknown command name panics](DIVERGENCES.md#super--h-with-an-unknown-command-name-panics-go-bug-fixed-in-rust)

### HTTP inputs: fixed (1)

- [HTTP options: header names in any case](DIVERGENCES.md#http-options-header-names-in-any-case) (**unsure**)

## Entries to correct or merge

- [BSUP of constant vectors differs in bytes](DIVERGENCES.md#bsup-of-constant-vectors-differs-in-bytes): out of date.  Rust and the pinned Go now write the same
  bytes for all four of its examples, so it can probably be deleted.
- [functions: not yet ported](DIVERGENCES.md#functions-not-yet-ported): only the date layouts are left, and 36b290d deletes it
  along with [infer: times in layouts the port of dateparse leaves out](DIVERGENCES.md#infer-times-in-layouts-the-port-of-dateparse-leaves-out).
- [client: remote query stats count the response stream](DIVERGENCES.md#client-remote-query-stats-count-the-response-stream-go-bug-fixed-in-rust) and [super db -stats against a service counts the response's frames](DIVERGENCES.md#super-db--stats-against-a-service-counts-the-responses-frames-go-bug) describe the same bug.
- [super db manage: -log.filemode rotate appends](DIVERGENCES.md#super-db-manage--logfilemode-rotate-appends) and [service: -log.filemode=rotate appends](DIVERGENCES.md#service--logfilemoderotate-appends) describe the same difference, but give
  different reasons for it.
- [sort: JSON keys fused into super values order by encoding](DIVERGENCES.md#sort-json-keys-fused-into-super-values-order-by-encoding-go-bug): says Rust's JSON reader builds plain values, but
  [jsonio: batches are parsed in parallel and delivered in input order](DIVERGENCES.md#jsonio-batches-are-parsed-in-parallel-and-delivered-in-input-order) says it builds fused ones.
- [parser: nesting is bounded, and the stack grows](DIVERGENCES.md#parser-nesting-is-bounded-and-the-stack-grows): says `Value::typ` can overflow the stack, but it grows the
  stack now.
- [runtime: a combine pulled after done hangs or leaks the old stream](DIVERGENCES.md#runtime-a-combine-pulled-after-done-hangs-or-leaks-the-old-stream-go-bug-fixed-in-rust): says the Rust runtime doesn't run subqueries yet.  It does,
  so its queries could be ztests.
- [super: -version without a tag to describe or without git](DIVERGENCES.md#super--version-without-a-tag-to-describe-or-without-git): says the repository has no tag yet, but it has.
- [rename: renaming nothing in a map keeps its type (Rust behavior we keep)](DIVERGENCES.md#rename-renaming-nothing-in-a-map-keeps-its-type-rust-behavior-we-keep): ends with three stray lines from the entry on joins.  `nwt/fork-and-join`,
  which isn't merged, removes them.

## Changes that aren't merged yet

Merging these will change this list.

Entries that change status or go away:

- `nwt/fork-and-join` turns the two hangs into fixed Go bugs.
- 40c5b0e turns [optimizer: `sort | tail` becomes a `top` that returns other values](DIVERGENCES.md#optimizer-sort--tail-becomes-a-top-that-returns-other-values-go-bug) into a fixed Go bug.
- 36b290d deletes [functions: not yet ported](DIVERGENCES.md#functions-not-yet-ported) and [infer: times in layouts the port of dateparse leaves out](DIVERGENCES.md#infer-times-in-layouts-the-port-of-dateparse-leaves-out), and adds two entries: one on
  time zone names and one on `infer` and out-of-range times.
- cf17462 adds an entry on `infer` taking addresses for times.
- `nwt/go-regexp` rewrites [compiler and runtime: regexps are parsed by a port of Go's `regexp/syntax`](DIVERGENCES.md#compiler-and-runtime-regexps-are-parsed-by-a-port-of-gos-regexpsyntax),
  making it a real difference, and removes [optimizer: a regexp match of a surrogate escape becomes a match of U+FFFD](DIVERGENCES.md#optimizer-a-regexp-match-of-a-surrogate-escape-becomes-a-match-of-ufffd-go-bug-fixed-in-rust).
- 53e155e (math functions) rewrites [math: results match Go on arm64](DIVERGENCES.md#math-results-match-go-on-arm64).  Math results would then
  differ from Go's in the last digits.

New entries in open pull requests:

- [#7807](https://github.com/superdb/super/pull/7807): packages and
  imports.
- [#7924](https://github.com/superdb/super/pull/7924): escapes of UTF-16
  surrogate pairs.
- [#7940](https://github.com/superdb/super/pull/7940),
  [#7941](https://github.com/superdb/super/pull/7941) and
  [#7942](https://github.com/superdb/super/pull/7942): three on join keys
  and hash joins.
- [#7944](https://github.com/superdb/super/pull/7944): three, on SQL
  columns of local files, `distinct` and indexing empty arrays.

New entries on branches without pull requests:

- `none-super-all`: none, options and `super(all)`.
- Ten other branches add eleven entries between them, on URLs, MCP,
  sorting, Zeek, CSV, flags, number parsing and casts.

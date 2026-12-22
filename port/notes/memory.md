# Memory: Rust `super` against Go's

Does the Rust `super` use more memory than Go's, where, and why?
Measured December 2026 on the port box (16 vCPUs, 8 cores, 61 GB,
Linux 7.0, transparent huge pages `madvise`), Go at port/SUPER_PIN,
Rust at origin/main 8ace47b.

## Answer

- **Rust's live heap is at or below Go's on every workload but two.**
  Its peak RSS is above Go's mostly because its allocator, mimalloc,
  keeps freed memory resident.  The exceptions are e100k BSUP to JSON
  and JSON to BSUP (see "Live heap").
- **Where RSS is above Go's** (as shipped): DuckDB-shaped Parquet to
  BSUP (179 MB against 89, 2×), the wide DuckDB file (198 against
  162), e100k BSUP to JSON (351 against 204), and a little on `super
  db load` and the lake's count.  Everywhere else Rust's RSS is below
  Go's, often far below (sorts: 270 MB against 2.1 GB).
- **Why, for Parquet:** each decode thread's mimalloc heap keeps the
  memory of the batches it decoded, which the query thread frees, and
  with transparent huge pages it's resident in 2 MiB units.  The excess
  is about 20 MB per decode thread, whatever the file's size: 60 MB on
  one thread, 180 MB on eight, for a 27 MB live heap.  It doesn't grow
  with the data (the 5×-larger wide file has the same excess), where
  Go's RSS does.
- **No setting fixes it within the 3% speed budget.**  Every way of
  giving memory back costs page faults when the memory is used again:
  - Turning transparent huge pages off (`alloc-no-thp`) saves the most:
    RSS 2-4× lower on most workloads, and at or below Go's on all but
    two.  But a query that fills a large heap fast pays a fault per
    4 KiB: `count() by v` over 5M values takes 129,000 faults instead
    of 790 and runs 40% slower (still faster than Go), and e100k BSUP
    and JSON to BSUP about 5% slower.
  - Purging freed memory sooner (mimalloc v3's purge delay is 1 s, so
    a short query never purges) costs 20-40% on the wide Parquet file
    at 0-10 ms.  At 50-250 ms it saves little.
  - jemalloc (background purging, 100 ms decay) and glibc's allocator
    use about as little memory as no-THP mimalloc, but are 8-17%
    slower on e100k and the wide Parquet file (glibc 50% on e100k).
  - In the Parquet reader: fewer decode threads save about 20 MB each
    but cost speed (duck-pass 0.13 s on 4 threads, 0.31 s on 1).
    `mi_collect` on a decode thread when it waits saves 10-20%; forced
    (purging), half, at up to 10× the system time.
- **Decision (Steve, December 2026): mimalloc with its default
  settings, no THP or purge tuning,** because no setting met the 3%
  speed budget everywhere.  Turning off transparent huge pages would
  give 2-4× less memory on most small and medium queries, but cost up
  to 40% on short queries that build big hash tables.  The measurement
  features (`heap-stats`, `alloc-no-thp`, `alloc-jemalloc`,
  `alloc-system`) and `cargo xtask bench` stay, to revisit it.

## Running it

    make bench            # Go ($SUPER) against target/release/super

or, to compare builds and settings:

    cargo xtask bench --go $SUPER \
        --rust shipped=/path/a --rust other=/path/b \
        --env other:MIMALLOC_PURGE_DELAY=10 \
        --heap heap=/path/to/heap-stats/super \
        --runs 5 --max-load 2 [workload filters...]

`cargo xtask bench --list` lists the workloads.  The first run
generates the data (1.3 GB) in ~/.cache/super-bench (`--data`), with
Go's super if given:

- the 5M-row `{k,s,v}` set (`seq` through `values {k:this%100000,
  s:f'key{this%1000}', v:this}`) as BSUP, JSON, Parquet and Arrow;
- the same rows, and a 10-column table of ids, timestamps, strings,
  floats, booleans and nulls, as Parquet in DuckDB's shape
  (122,880-row groups, Snappy, dictionaries, no Arrow schema), written
  with arrow-rs, as neither DuckDB nor pyarrow is on the box;
- the GitHub events e100k.bsup (copied from `--events`, default
  ~/lwbench/e100k.bsup) as BSUP, JSON and SUP.

Database workloads run on a temp lake with a temp HOME.

Each workload runs `--runs` times per binary, interleaved; the table
has medians with the spread ((max-min)/median).  Peak RSS is from
`wait4`'s rusage.  A child's peak RSS counts the RSS it was forked
with, so the harness generates data in a child process and prints the
floor (6 MB).  Peak live heap is from one extra run: for Rust, a build
with `--features heap-stats` (a counting wrapper around the allocator
that writes its peak to `$SUPER_HEAP_STATS` at exit); for Go, the
largest heap at the start of a GC cycle in `GODEBUG=gctrace=1`, which
includes garbage not yet collected, so it's an upper bound on Go's
live peak.  `--max-load` waits for the load average to drop before
each workload.

Allocator builds: `--features alloc-no-thp`, `alloc-jemalloc`,
`alloc-system` (crates/super/src/alloc.rs).  mimalloc's settings can
be tried without a build with `--env NAME:MIMALLOC_...=...`; in code
they go in alloc.rs, as no-THP's do.

## Every workload against Go

5 runs each, interleaved.  **The box was shared and loaded** (other
sessions' builds and tests; load average 9 to 89, median 51), so wall
times are noisy, Go's most (it uses every CPU).  CPU time and RSS are
the steadier columns, and the comparisons that decide were rerun paired
(below).  CPU is user + system.  "shipped" is mimalloc as `super` runs
it (unchanged by this work); "no-THP" is `--features alloc-no-thp`.

| workload | Go wall s | Go CPU s | Go RSS MB | Go heap MB | Rust wall s shipped / no-THP | Rust CPU s shipped / no-THP | Rust RSS MB shipped / no-THP | Rust heap MB |
|---|---|---|---|---|---|---|---|---|
| startup | 0.01 | 0.02 | 40 | 4 | 0.01 / 0.00 | 0.01 / 0.01 | 19 / 17 | 0 |
| duck-pass | 0.72 | 1.59 | 89 | 36 | 0.21 / 0.23 | 0.45 / 0.49 | 179 / 120 | 27 |
| duck-count-by-s | 0.12 | 0.59 | 163 | 112 | 0.11 / 0.12 | 0.20 / 0.20 | 123 / 44 | 9 |
| duckwide-pass | 2.55 | 7.72 | 162 | 103 | 2.04 / 2.03 | 2.66 / 2.65 | 198 / 165 | 39 |
| duckwide-sum-by | 0.18 | 0.90 | 366 | 239 | 0.13 / 0.13 | 0.27 / 0.29 | 195 / 85 | 18 |
| pq-pass | 1.19 | 3.49 | 90 | 39 | 0.27 / 0.26 | 0.83 / 0.80 | 74 / 35 | 11 |
| pq-count-by-s | 0.20 | 1.16 | 113 | 45 | 0.17 / 0.16 | 0.64 / 0.62 | 45 / 32 | 9 |
| arrows-pass | 2.39 | 4.14 | 57 | 14 | 0.24 / 0.23 | 0.26 / 0.26 | 35 / 21 | 1 |
| to-parquet | 9.60 | 7.03 | 87 | 37 | 4.40 / 3.92 | 1.32 / 1.24 | 69 / 44 | 18 |
| e100k-bsup-pass | 9.43 | 43.09 | 753 | 1036 | 1.97 / 2.10 | 3.02 / 3.11 | 527 / 458 | 301 |
| e100k-bsup-count-by | 0.47 | 0.48 | 161 | 112 | 0.44 / 0.27 | 0.33 / 0.21 | 127 / 75 | 28 |
| e100k-json-to-bsup | 1.72 | 3.99 | 422 | 272 | 1.52 / 1.16 | 3.25 / 2.26 | 445 / 397 | 300 |
| e100k-sup-to-bsup | 47.49 | 85.27 | 760 | 430 | 18.02 / 33.95 | 18.90 / 24.25 | 182 / 147 | 110 |
| e100k-bsup-to-json | 4.51 | 5.83 | 204 | 146 | 1.83 / 1.89 | 2.71 / 2.87 | 351 / 303 | 192 |
| e100k-sort | 8.63 | 54.75 | 1371 | 959 | 5.21 / 4.55 | 6.87 / 5.77 | 537 / 466 | 334 |
| g-bsup-pass | 0.40 | 1.05 | 54 | 12 | 0.18 / 0.15 | 0.30 / 0.28 | 38 / 23 | 3 |
| g-json-to-bsup | 2.28 | 4.67 | 59 | 18 | 0.57 / 0.56 | 1.72 / 1.77 | 65 / 30 | 10 |
| g-count-by-k | 0.26 | 0.66 | 199 | 154 | 0.19 / 0.17 | 0.22 / 0.20 | 57 / 30 | 8 |
| g-count-by-v | 0.91 | 2.00 | 664 | 513 | 0.77 / 0.70 | 0.81 / 0.73 | 444 / 415 | 296 |
| g-sort | 8.36 | 63.96 | 2094 | 1900 | 8.44 / 8.42 | 4.94 / 4.90 | 265 / 230 | 227 |
| g-sort-spill | 15.23 | 70.93 | 2102 | 1769 | 8.00 / 8.86 | 7.51 / 7.59 | 272 / 213 | 227 |
| db-load | 1.83 | 1.28 | 152 | 80 | 0.81 / 0.74 | 0.71 / 0.48 | 174 / 139 | 81 |
| db-count-by-s | 0.11 | 0.27 | 72 | 25 | 0.06 / 0.22 | 0.19 / 0.21 | 84 / 29 | 7 |
| db-sort | 3.79 | 13.23 | 1654 | 1257 | 5.50 / 4.41 | 7.09 / 7.52 | 557 / 433 | 405 |
e100k-sup-to-bsup's no-THP wall time fell in the busiest stretch of
the run; the difference is load, not the setting.

## Allocators compared

On a quiet box (load under 2), 3 runs, median wall time and peak RSS.
mi: mimalloc as shipped.  mi-tuned: purge delay 0 and no eager arena
commit, set in code.  mi-p1: purge delay 1 ms and no eager commit.
jemalloc: background thread, dirty and muzzy decay 100 ms.  system:
glibc.  (The box got busy before the 5M-row and database workloads.)

| workload | go | mi | mi-tuned | mi-p1 | jemalloc | system |
|---|---|---|---|---|---|---|
| duck-pass | 0.45 s, 79 MB | 0.14 s, 202 MB | 0.18 s, 118 MB | 0.16 s, 79 MB | 0.17 s, 72 MB | 0.15 s, 71 MB |
| duck-count-by-s | 0.07 s, 135 MB | 0.08 s, 126 MB | 0.08 s, 101 MB | 0.08 s, 40 MB | 0.09 s, 40 MB | 0.08 s, 35 MB |
| duckwide-pass | 1.97 s, 162 MB | 1.80 s, 206 MB | 2.57 s, 114 MB | 2.37 s, 87 MB | 1.94 s, 96 MB | 1.97 s, 88 MB |
| duckwide-sum-by | 0.10 s, 283 MB | 0.09 s, 191 MB | 0.10 s, 147 MB | 0.10 s, 64 MB | 0.12 s, 58 MB | 0.09 s, 51 MB |
| pq-pass | 1.12 s, 89 MB | 0.28 s, 78 MB | 0.31 s, 64 MB | 0.30 s, 32 MB | 0.27 s, 43 MB | 0.27 s, 36 MB |
| pq-count-by-s | 0.16 s, 101 MB | 0.15 s, 48 MB | 0.13 s, 43 MB | 0.15 s, 30 MB | 0.15 s, 41 MB | 0.15 s, 35 MB |
| arrows-pass | 1.95 s, 55 MB | 0.22 s, 36 MB | 0.26 s, 30 MB | 0.23 s, 19 MB | 0.28 s, 20 MB | 0.23 s, 17 MB |
| to-parquet | 2.52 s, 87 MB | 0.83 s, 70 MB | 0.98 s, 55 MB | 1.01 s, 38 MB | 1.00 s, 45 MB | 1.01 s, 45 MB |
| e100k-bsup-pass | 5.32 s, 627 MB | 1.43 s, 543 MB | 1.76 s, 472 MB | 1.82 s, 405 MB | 1.67 s, 409 MB | 2.11 s, 448 MB |
| e100k-bsup-count-by | 0.10 s, 156 MB | 0.06 s, 150 MB | 0.07 s, 121 MB | 0.07 s, 79 MB | 0.07 s, 100 MB | 0.08 s, 98 MB |
| e100k-json-to-bsup | 1.11 s, 388 MB | 0.82 s, 468 MB | 1.00 s, 373 MB | 1.05 s, 298 MB | 0.94 s, 330 MB | 0.93 s, 300 MB |
| e100k-sup-to-bsup | 24.18 s, 458 MB | 13.55 s, 200 MB | 13.68 s, 159 MB | 13.79 s, 133 MB | 14.54 s, 132 MB | 19.27 s, 136 MB |
| e100k-bsup-to-json | 2.99 s, 197 MB | 1.48 s, 363 MB | 1.50 s, 344 MB | 1.52 s, 297 MB | 1.53 s, 280 MB | 2.18 s, 299 MB |
| e100k-sort | 6.87 s, 1374 MB | 3.86 s, 536 MB | 4.78 s, 512 MB | 4.65 s, 435 MB | 4.06 s, 460 MB | 6.11 s, 592 MB |
Paired runs of shipped against no-THP (9 runs, interleaved, load
15-36), median ratio of no-THP to shipped:

| workload | wall | CPU | sys s shipped / no-THP |
|---|---|---|---|
| g-count-by-v | 1.43 | 1.42 | 0.07 / 0.25 |
| e100k-bsup-pass | 1.07 | 1.05 | 0.48 / 0.64 |
| e100k-json-to-bsup | 1.06 | 1.05 | 0.13 / 0.28 |
| e100k-sort | 1.03 | 1.06 | 0.69 / 0.80 |
| duckwide-pass | 1.00 | 1.02 | 0.16 / 0.23 |
| g-sort | 1.00 | 1.01 | 0.18 / 0.24 |
| g-sort-spill | 1.00 | 0.97 | 0.15 / 0.22 |
| db-sort | 0.99 | 0.98 | 0.10 / 0.20 |
| e100k-bsup-to-json | 0.91 | 0.88 | 0.94 / 0.41 |

The g-count-by-v cost is page faults, which don't depend on load: 790
minor faults shipped against 129,000 without huge pages, for a 400 MB
hash table, at about the same RSS (440 against 400 MB).

## Why: Parquet's decode threads

The Parquet reader decodes row groups on up to 8 threads (fewer for
large row groups: its in-flight budget is 16 MB), and the query thread
frees each batch.  mimalloc gives each thread its own pages; a block
freed by another thread goes back to the page it came from, and that
memory is reused only when its own thread allocates again.  So the
memory held is the sum of every decode thread's high-water mark, not
the live peak, and with huge pages each thread's pages take their own
2 MiB ranges.  mimalloc v3's purge delay is 1000 ms (not 10 ms, as v2's
was), so a short query never returns any of it.

duck-pass by decode threads (`taskset`, which sets the reader count),
median peak RSS of 3:

| CPUs | Rust as shipped | Rust no-THP | Go |
|---|---|---|---|
| 1 | 60 MB | 39 MB | 79 MB |
| 2 | 91 MB | 60 MB | 103 MB |
| 4 | 124 MB | 98 MB | 99 MB |
| 8 | 181 MB | 117 MB | 98 MB |
| 16 | 189 MB | 124 MB | 97 MB |

Rust's live heap is 27 MB throughout (Go's heap at GC, 36 MB).

Settings in code take effect: mimalloc reads its options before main,
so alloc.rs sets the option and also calls `prctl(PR_SET_THP_DISABLE)`
itself, which mimalloc does only when the option comes from the
environment (by main, its first arena is already advised for huge
pages).  The `alloc-no-thp` test checks both and fails without them.

## Live heap

The counting allocator's peaks against Go's heap at GC:

- **e100k BSUP to JSON: 192 MB against Go's 146** (Go's RSS 204).  The
  BSUP reader decodes frames on several threads ahead of the query, up
  to 256 MiB (`DEFAULT_BUDGET` in superdb-runtime's bsupio.rs).  JSON
  output is slower than decoding, so the frames pile up.  With one
  frame at a time the peak is 127 MB, Go's.  Lowering the budget alone
  helps less than expected (32 MiB: 156 MB), so the frame accounting is
  worth a look.  Not changed here: it's the parallel reader's design.
- **Sort: 227 MB whatever `-sortmem` is** (1 GiB, 64 MiB or 8 MiB,
  equal to the byte), though it does spill at 64 MiB.  The peak isn't
  the sort's run, so something else (its input or merge) holds it.  Go
  takes 1.8-1.9 GB on the same sorts, so it's not a regression, but
  `-sortmem` doesn't bound Rust's memory as it reads.
- **e100k JSON to BSUP: 300 MB against Go's 272.**  Reading alone
  (`count()`) peaks at 82 MB, and BSUP to BSUP at 291-326 MB, so the
  BSUP writer holds about 220 MB of e100k's 100,000 events.  Go's 272
  includes garbage, so its live peak is lower still.  Not looked into
  further.
- Everything else is below Go's heap, often far below.

## macOS

There are no transparent huge pages on macOS, so no-THP does nothing
there, and mimalloc's purge delay is the same.  The per-thread
retention should show the same way; `make bench` on the Mac (with
SUPER set, and e100k.bsup given by `--events`) would tell.  Not
measured.

## Noise

`--raw FILE` writes every run as a TSV line, with the load average.
Spread on the quiet runs was mostly under 10% for Rust's wall time and
under 5% for RSS; on the loaded runs, 20-50% for wall time, 10-30% for
CPU and 5-20% for RSS.  RSS varies run to run by the threads'
interleaving even on a quiet box (duck-pass 175-202 MB).

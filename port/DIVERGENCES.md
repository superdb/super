# Divergences from Go

This file records every intended difference between the Rust port and
the Go implementation (pinned at e57d93de1), and every Go bug found
while porting, as PORT.md's "Divergences" section requires.  Each entry
says what differs, why, and where.  While Go is still open, Go bugs
should also be fixed in Go with a ztest so both sides stay on one spec;
an entry says when that hasn't happened yet.

## bitvec: Append after Shorten reads a stale bit (Go bug)

- What: Go's `Bits.Shorten` leaves the bits past the new length set,
  and `Bits.Append(false)` doesn't clear the bit it appends, so the
  stale bit shows through.
  - `NewTrue(10); Shorten(2); Append(false)` gives `111` in Go and
    `110` in Rust.
  - `NewTrue(130); Shorten(65); Append(false); Append(false)` gives
    `TrueCount` 67 in Go and 65 in Rust.
- Why: Rust's `append` writes the bit with `set_to`, which clears as
  well as sets.  Rust's behavior is the correct one.
- Where: `crates/superdb-vector/src/bitvec.rs` (`Bits::append`); Go's
  `vector/bitvec/bits.go`.  Latent in Go: its only caller of `Shorten`
  (`runtime/expr/cast/bool.go`) doesn't `Append` afterwards.  Not yet
  fixed in Go.

## normalize_map uses a stable sort

- What: when a map body has duplicate keys, Rust keeps the first entry
  of each key in input order.  Go sorts with `sort.Slice`, which isn't
  stable, so which duplicate Go keeps is unspecified.
- Why: the result should be deterministic.
- Where: `crates/superdb-vector/src/scode.rs` (`normalize_map`); Go's
  `NormalizeMap` in `complex.go`.

## BytesTable::append on empty offsets

- What: on a table with no offsets, Rust's `append` pushes the leading
  0 before the value's end offset.  Go's `BytesTable.Append` doesn't, so
  appending to a zero-value Go `BytesTable` (nil offsets) misaligns the
  offsets, and its `Len` comes out one short.  Go's
  `NewBytesTableEmpty` starts with the leading 0, so its own callers
  don't hit this.
- Why: a `Default` Rust table must be usable.
- Where: `crates/superdb-vector/src/bytes.rs` (`BytesTable::append`);
  Go's `vector/bytes.go`.

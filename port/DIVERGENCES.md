# Divergences from Go

This file records every intended difference between the Rust port and
the Go implementation (pinned at e57d93de1), and every Go bug found
while porting, as PORT.md's "Divergences" section requires.  Each entry
says what differs, why, and where.  Go bugs are fixed in Rust, not in
Go and not copied; a test that compares with Go lists them as expected
differences.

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

## Types of different contexts compare by their encodings

- What: Go compares types by pointer, so types of two contexts are
  never equal.  Rust compares types of one context by ID, as Go does in
  effect, but types of two contexts by their type-value encodings
  (after a hash check), so `{a:int64}` read by two readers is one type.
- Why: `superdb` values are trees that carry their types, and serde
  users compare values from different readers and writers without
  translating them.  It also keeps comparing recursive named types
  finite: a named type compares by name and encoding, never by walking
  its body.
- Where: `crates/superdb/src/types.rs` (`PartialEq for Type` and
  `NamedType`).

## Context caches the types it translates

- What: `Context::translate_type` caches each foreign type it
  translates, keyed by the foreign context and type ID.  Go's
  `TranslateType` encodes and decodes the type every time.
- Why: the BSUP writer translates the type of every value it writes
  into its own context, and values from a reader keep the reader's
  context.  The cache holds at most 4096 translations and is emptied
  when full, since the entries of a context that's gone are never used
  again (e.g., a value built in a fresh context per call).  The writer
  builds the values whose types it infers (`Writer::write_untyped`)
  in its own context, so it doesn't translate them at all.
- Where: `crates/superdb/src/context.rs` (`translate_type`,
  `MAX_TRANSLATED`).

## Recursive named types leak

- What: a recursive named type (e.g., `type list={next:list|null}`)
  holds an `Arc` cycle, so its context's types are never freed.
- Why: Go's garbage collector frees cycles; `Arc` doesn't, and weak
  references would cost every type access.  Contexts are few and
  long-lived, as in Go.  So code that runs per value mustn't translate
  types into a fresh context: SUP formatting checks a container's
  values against its type instead of creating their types, and defuses
  a value of a super type without creating types
  (`Value::defuse_for_display`), where Go defuses it in a fresh context.
- Where: `crates/superdb/src/types.rs` (`NamedType`),
  `crates/superdb/src/sup.rs`.

## Type decoding is depth-bounded

- What: decoding a type value or a typedefs table fails past
  `MAX_TYPE_DEPTH` (2000) levels of nesting.  Go recurses without a
  bound.
- Why: a malformed or hostile input shouldn't overflow the stack.
- Where: `crates/superdb/src/context.rs` (`decode_type_value`),
  `crates/superdb/src/typedefs.rs` (`TypeDefsMapper`, `MAX_TYPE_DEPTH`).

## Rebinding a typedef name returns an error

- What: `TypeDefsBuilder` returns `Error::Redefined` when a typedef
  binds a name that's already bound to a different type, where Go's
  `TypeDefsBuilder` panics.  `Context::lookup_type_named` returns the
  same error, as Go's does.
- Why: a library shouldn't panic on input.
- Where: `crates/superdb/src/typedefs.rs` (`check_binding`).

## TypeDefsMapper drops its patches and snapshots copy

- What: Rust's `TypeDefsMapper` removes the patches of a block of
  mutually recursive named types once they're bound; Go keeps them.
  `TypeDefsBuilder::snapshot` copies the table, where Go's
  `TypeDefsSnapshot` shares its storage.
- Why: Rust can't share the builder's growing buffer without unsafe
  code, and stale patches are never read again.
- Where: `crates/superdb/src/typedefs.rs`.

## TypeRef and TypeDefsMerger aren't ported

- What: `superdb` has no ref types (`TypeRef`, typedef code 11, type
  value code 59) and no `TypeDefsMerger`.  A ref typedef or type value
  is a decoding error.
- Why: nothing ported uses them yet.
- Where: `crates/superdb/src/typedefs.rs`, `crates/superdb/src/context.rs`.

## DecodeTypeValue panics on option(none) (Go bug)

- What: Go's `Context.DecodeTypeValue` calls `LookupTypeOption`, which
  panics when the inner type is `none`, `missing` or an option, so the
  type value `0x3a1f` (`option(none)`) panics Go.  Rust returns an
  error.
  - Repro: `c.DecodeTypeValue([]byte{super.TypeValueOption,
    byte(super.IDNone)})` panics with `&{}`.
- Why: input shouldn't panic the decoder.
- Where: `crates/superdb/src/context.rs` (`decode_type_value`,
  `try_lookup_type_option`); test `option_of_none_type_value_is_an_error`.
  Go's `context.go`.  Not yet fixed in Go.

## An empty IP body is malformed (Go bug)

- What: Go decodes an `ip` value with an empty body as its zero
  `netip.Addr` (`netip.Addr.UnmarshalBinary` accepts it), and Go's SUP
  formatter prints that as `invalid IP`, which Go's own SUP reader
  rejects.  Rust rejects the empty body when it decodes the value
  ("malformed BSUP: bad ip body"), as it does any body that isn't 4 or 16
  bytes, so `Value::Ip` holds an `IpAddr`.
  - Repro: `super.Marshal(super.NewContext(), struct{ A netip.Addr }{})`
    formats as `{A:invalid IP}`, and `echo '{A:invalid IP}' | super -i
    sup -s -` fails with `syntax error at "invalid"`.
  - Rust ports a Go `netip.Addr` that may be zero as an
    `Option<IpAddr>` (`None` marshals as `null`).
- Why: a value Rust accepts must print as SUP that reads back.
- Where: `crates/superdb/src/value.rs` (`decode_ip`), test
  `empty_ip_is_an_error`.  superdb-vector's `scode::decode_ip` fails
  the same way (Go's `DecodeIP` panics on a body of another bad length);
  test `bad_ip_bodies_are_errors`.  Not yet fixed in Go.

## tags_from_rle fails on a run past its tags (Go bug)

- What: Go's `TagsFromRLE` indexes past its slice of tags, and panics,
  when a run of tag 1 extends past the `n` tags.  Rust's
  `superdb_vector::tags_from_rle` returns an error, and
  `Union::from_rle`, `Union::none_rle` and `OptionVec::from_rle` check
  the runs and fail the same way.  `Union::none_rle` checks them against
  its `length`.  (Go's `NewUnionFromRLE` defers the
  panic until the tags are decoded.)  As in Go, a run of tag 0 past the
  tags, or an empty run of tag 1 after them, is not an error.
  - Repro: `vector.TagsFromRLE([]uint32{4}, 3)` panics with an index
    out of range.
- Why: malformed input shouldn't panic.
- Where: `crates/superdb-vector/src/union.rs` (`tags_from_rle`,
  `none_runs`), `crates/superdb-vector/src/option.rs`; test
  `tags_from_rle_malformed_runs`.  Go's `vector/union.go`.  Not yet
  fixed in Go.

## Marshal: the static types of leaf types

- What: the static type Rust gives a leaf type (`Marshal::lookup_type`,
  used for an empty slice's element type) is the type of its values.
  Go's `Marshaler.lookupType` special-cases none of these types (only
  `encodeAny` does), so it differs:
  - `netip.Addr`: Go's is the record of its unexported fields,
    `{addr:{hi:uint64,lo:uint64},z:{value:{isV6:bool,zoneV6:string}}}`;
    Rust's (`IpAddr`) is `ip`.
  - `nano.Ts`: Go's is `int64`; Rust's (`Timestamp`) is `timestamp`.
  - `super.Value`: Go's is `{typ:null,base:uint8,len:uint64}`; Rust's
    is `super(all)`.
  - `super.Type` (Go bug, fixed in Rust): Go's is `null`, though
    `lookupType` means to give it `super(all)`: it compares the
    interface's package path with `"super"`, where the path is
    `github.com/superdb/super`, so the check never matches.  Rust gives
    it `type`, the type of the type values it marshals as.
    - Repro: `super.Marshal(super.NewContext(), []super.Type{})` has
      type `[null]` in Go; `marshal(&Context::new(), &Vec::<Type>::new())`
      has type `[type]` in Rust (test `empty_slices_have_static_types`).
    - Effect on comparisons with Go: none in the DAG corpus (no Go DAG
      struct has a `super.Type` field; 1329 queries round-trip
      identically in each of the three modes).
  Go's static type of a struct also includes its unexported fields and
  those tagged `json:"-"`, which it doesn't encode; a Rust type's
  `lookup_type` lists the fields it encodes.
- Why: these are the types the values marshal as, and nothing ported
  depends on Go's (superdb-dag marshals none of these types).
- Where: `crates/superdb/src/marshal.rs`; Go's `marshal.go`.  The
  package-path bug isn't fixed in Go yet.

## Defining named types concurrently (Go bugs)

- What: a thread declares and binds named types while it holds its
  context's binder, a reentrant lock that other threads defining or
  looking up named types (`decode_type_value`, `translate_type`,
  `TypeDefsMapper`, `lookup_type_named`, marshal's schema tracer) wait
  for.  So a thread never sees a name another thread declared and hasn't
  bound.  Go lets them interleave, which has three bugs:
  - Go compares an inner type with a still-unbound named type's, so
    concurrent decodes of a valid type value fail spuriously ("bad type
    value encoding").  Repro: 4 threads decoding the type value of `foo`
    (a record of 200 fields) into a shared fresh context, 2000 times:
    Go fails some decodes; Rust fails none.
  - Two threads mapping the same mutually recursive types from
    different roots (`A={b:B|null}` and `B={a:A|null}` from typedefs
    tables that list `A` first and `B` first) each declare their root,
    since `declareBlock` declares only the names a root's loop revisits,
    and wait for the other's: Go deadlocks (reproduced with two
    TypeDefsMappers).  In Rust both succeed: 0 failures in 1000 rounds
    each of two mappers and two type-value decodes, test
    `concurrent_mutually_recursive_mappers_succeed` and
    `concurrent_mutually_recursive_decodes_succeed`.
  - When defining a named type fails (a malformed or conflicting type
    value or table, or a binding that's a cycle or contains a super
    type), Go binds its name, and those declared for it, to `missing`
    for good, so later valid definitions of them fail as
    redefinitions.  Rust forgets those names (their typedefs stay in the
    table, bound to `missing`, so IDs already handed out stay valid), so
    a later valid definition succeeds.  Translations made while a
    thread holds the binder aren't cached, so no cached type refers to
    a forgotten name.  Test `failed_definitions_forget_their_names`,
    `failed_binding_leaves_no_type_of_forgotten_names`,
    `failed_mapping_forgets_its_names` and `stress_concurrent_definitions`
    (8 threads decoding valid and malformed type values of the same
    names, 300 rounds, then sequential lookups).
- What: a thread looking up a name it declared and hasn't bound (e.g.,
  the type value `foo={x:foo=int64}`, which defines `foo` inside its own
  definition) fails.  Go returns an error for that type value too.
- What: `declare_type_named` returns a `NamedPatch` guard, which
  `bind_type_named` consumes.  The declaring thread holds the binder
  until it binds the type or drops the guard, which forgets the name
  (and those declared after it) and frees the binder, as a panic does.
  The guard isn't `Send`, so a named type can't be bound by another
  thread than the one that declared it.  Go allows that, and a Go
  declarer that never binds leaves waiters blocked.
- What: `Context::reset` waits for a thread binding named types and
  panics if called by one.  In Go, a reset during a binding corrupts the
  typedefs (Rust panicked with "type binding protocol violation" or
  wrote past the reset table).
- Why: concurrent valid inputs must succeed, and a bad input mustn't
  break a shared context.  Holding a context-wide lock while defining
  named types serializes those definitions, which are rare (a named type
  is defined once per context).  Looking up types without names, and
  cached translations, don't take it.
- Where: `crates/superdb/src/context.rs` (`Binder`, `declare_type_named`,
  `bind_type_named`, `retract_from`, `decode`, `reset`),
  `crates/superdb/src/typedefs.rs` (`lookup_named`),
  `crates/superdb/src/schema.rs`; Go's `context.go`.  Not yet fixed in
  Go.

## An option of a named option type (same as Go)

- What: as in Go, an option type's inner type can't be an option type
  itself, but the check doesn't look through names, so `option(foo)`
  with `foo=option(int64)` is accepted, and so is the type value
  `list=option(list)` (an option whose inner type is the named type
  bound to it).  Go's `LookupTypeOption` checks only the inner type's
  own kind; `Context::try_lookup_type_option` does the same.
  - Repro: Go's `DecodeTypeValue` of `list=option(list)` succeeds, and
    `LookupTypeOption` of `foo=option(int64)` gives `option(foo)`.
- Why: left as Go has it; rejecting these would mean checking through
  names (after binding, for a recursive one), which Go doesn't do.
- Where: `crates/superdb/src/context.rs` (`try_lookup_type_option`).

## Marshal of Vec<u8>

- What: Go marshals a `[]byte` as `bytes`.  Rust's `Marshal for Vec<T>`
  can't single out `Vec<u8>` (no specialization), so a `Vec<u8>` is an
  array of `uint8`; a type that ports a `[]byte` implements `Marshal`
  itself (e.g., `superdb_dag::TypeDefs`).
- Where: `crates/superdb/src/marshal.rs`.

## SUP formatting of values of named types

- What: `superdb::sup` now leaves out the decorations implied by a
  named type (`{next:null}::list`, not `{next:null::(list|null)}::list`)
  and omits absent optional fields in them, as Go does.  It still
  differs from Go in places, e.g., Go writes an array of a named union
  as `[1.5,{w:2.,h:3.}]::[Shape]` where Rust writes
  `[1.5::Shape_Circle,{w:2.,h:3.}::Shape_Rect]`.  Both parse to the same
  value.
- Where: `crates/superdb/src/sup.rs`.

## jsonio: sonic misreads top-level strings on 64-byte boundaries (Go bug, fixed in Rust)

- What: Go's JSON reader misreads a top-level string when the bytes
  after its opening quote that are in the read buffer are a multiple
  of 64 long.  Strings inside arrays and records are unaffected.
  - Go rejects valid input when such a string crosses the 512 KiB
    read buffer: a 524,220-byte string, a newline, `"` plus 64 `y`s
    plus `tail"`, a newline, then `1` (so the second string's quote
    and its 64 `y`s end at byte 524288) gives `line 2: invalid JSON
    value` and no values in Go.  Rust reads all three values.
  - Go accepts a final string with no closing quote and drops its
    last byte: `"` followed by 64 `z`s, with no newline, reads as a
    63-byte string.  Rust reports `line 1: invalid JSON value`, as Go
    does for every other length.
- Why: sonic's native `advance_string_default` reads an uninitialized
  `ch` when the buffer ends on a 64-byte block boundary inside the
  string.  The Rust port of the skip FSM doesn't have the bug.
- Where: `crates/superdb-sio/src/sonic/skip.rs`; Go's
  `pkg/jsonskip` (vendored sonic native code).  The interop harness
  generates both cases ("sonic bug: ...").  Not yet fixed in Go.

## jsonio: error line numbers count blank lines twice (Go bug, fixed in Rust)

- What: for an error the parser finds in a value (a duplicate field, a
  bad escape, an out-of-range number), Go can report a line too far by
  the number of newlines before the first value of the value's batch.
  `printf '1\n\n\n{"a":1,"a":2}\n' | super -i json -inputcap 1 -s -`
  says `line 7: duplicate field "a"` (the value is on line 4, after
  three newlines); with the default batch size, where it's in the first
  batch, Go says `line 4`.  Rust reports the value's line.
- Why: Go's `preorderErr` adds the newlines in the batch's bytes to the
  batch's start line.  The start line (`lineNumber`) already counts the
  newlines before the batch's first value when that value's first
  non-whitespace byte is in the read buffer as the batch starts: never
  in the first batch (the buffer is empty), usually in later ones, but
  not when the 512 KiB buffer ends before that byte.  With
  `-inputcap 1`, a string of 524,283 `x`s, then `\n\n\n{"a":1,"a":2}\n`
  gives `line 4` in Go, and with 524,282 `x`s, `line 7`.  Rust starts
  from the line of the start of the batch's bytes.
- Where: `crates/superdb-sio/src/jsonio/reader.rs` (`preorder_err`) and
  `stream.rs`; Go's `sio/jsonio/reader.go`.  The interop harness splits
  the input into batches as Go does, tracking Go's start line with the
  value reader, computes Go's line from Rust's, and expects exactly
  that ("error line" cases).  Not yet fixed in Go.

## jsonio: an error discards its batch's earlier values (Go bug, fixed in Rust)

- What: when a value fails to parse, Go's reader returns the error and
  none of the values before it in the same batch (up to 10240 values
  or 16 MiB): `printf '1 2 {"a":1,"a":2}' | super -i json -s -` prints
  only the error.  Rust returns the values before the error, then the
  error.  With `-json.maps`, the values before the error are a batch of
  their own for map detection.
- Why: Go parses a whole batch before returning any of it.  Other
  readers return the values before an error.
- Where: `crates/superdb-sio/src/jsonio/reader.rs` (`pull`, `build`)
  and `stream.rs`; Go's `sio/jsonio/reader.go` and `stream.go`.  The
  interop harness expects Go to return only the values before the
  error's batch.  Not yet fixed in Go.

## jsonio: invalid UTF-8 in strings becomes U+FFFD when read

- What: Go's JSON reader keeps a string's bytes as they are, invalid
  UTF-8 included, and its SUP writer shows each invalid byte as
  `\ufffd`.  Rust replaces each invalid byte with U+FFFD as it reads,
  so the value differs from Go's (SUP shows a real U+FFFD).  JSON
  output is the same for strings because Go's JSON writer makes the
  same replacement.
  Object keys are converted the same way before the duplicate check,
  so keys that are equal only after conversion are an error in Rust
  (`duplicate field ...`, quoting the second key as read), where Go
  keeps them as distinct fields (or map keys with `-json.maps`):
  - keys that differ only in invalid bytes: `{"\xff":1,"\xfe":2}`;
  - an invalid byte against a valid U+FFFD (bytes `ef bf bd`):
    `{"\xff":1,"\xef\xbf\xbd":2}`;
  - a truncated sequence against other invalid bytes:
    `{"\xf0\x9f":1,"\xff\xfe":2}` (each becomes two U+FFFDs).
  Map entries (`-json.maps`) are sorted by the converted keys, so with
  invalid UTF-8 keys their order, and the JSON output, can differ from
  Go's, which sorts by the bytes as read.
- Why: `superdb::Value::String` holds a Rust `String`, which must be
  valid UTF-8, and a record can't have two fields with one name.
- Where: `crates/superdb-sio/src/jsonio/builder.rs` (`to_string`,
  `on_object_key`).

## jsonio: Unicode tables for NFC and the duplicate field message

- What: Go's reader normalizes string values to NFC with
  golang.org/x/text, and quotes field names in `duplicate field`
  errors with `strconv.Quote`, which escapes what `unicode.IsPrint`
  rejects.  Rust uses the `unicode-normalization` crate, whose Unicode
  version can differ from Go's, and approximates `IsPrint` (control,
  non-ASCII space and listed format characters are escaped).  Output
  differs only for code points new in one Unicode version or rare
  format characters.
- Why: the standard library has neither NFC nor Unicode categories.
- Where: `crates/superdb-sio/src/jsonio/builder.rs`,
  `crates/superdb-sio/src/jsonio/mod.rs` (`go_quote`).

## jsonio: named map keys panic in Go's JSON writer (Go bug, fixed in Rust)

- What: Go's JSON writer panics on a map key whose type is a named
  primitive other than string (`map{1::myint:1}`), a named enum or a
  named union.  Rust writes the key as it would the unnamed key: `1`,
  the enum symbol, the untagged decorated value.
- Why: Go's `mapKey` switches on the type's kind, which looks through
  names, then passes the named type to `sup.FormatPrimitive` or
  asserts `*TypeEnum` or `*TypeUnion`.
- Where: `crates/superdb-sio/src/jsonio/writer.rs` (`map_key`); Go's
  `sio/jsonio/writer.go`.  Not yet fixed in Go.

## SUP formats -0.0 as `0.` (Go bug)

- What: `echo -0.0 | super -s -i json -` prints `0.`; `-j` prints
  `-0`.  Found while comparing the JSON reader through SUP.  The Rust
  JSON reader keeps -0.0 and its writer writes `-0`; Rust's SUP
  formatter is superdb's, outside this port.
- Where: Go's `sup` float formatting.  Not yet fixed in Go.

## parser: queries that panic Go's parser are parse errors (Go bug)

- What: Go's generated parser panics on these inputs (a failed type
  assertion in an action), and `super compile` crashes.  Rust reports a
  parse error at the start of the offending action.
  - `sort -r -r` and `top -r -r`: `makeArgMap` returns an error, the
    action returns nil, and `SortOp`/`TopOp` assert it to a map.
  - `? f"x"`: the f-string isn't an `ast.Value`.
  - `values date "2020"`: a double-quoted string isn't `*ast.Primitive`.
  - `? \+foo`, `? \+*`, `? \\foo`, `? \'foo`, `? \-foo`: the head of
    `KeyWord` or `GlobPattern` is a `[]byte`, not a `string`.
  - `aggregate count() with -limit 99999999999999999999`: the limit
    doesn't fit an int, so `UInt` is nil and the action asserts it.
    (`with -limit 99999999999999999999 values 1` is a plain parse error
    in both.)
- Why: crashing is never right, and the rejected inputs are all
  malformed or unsupported.  `parser_corpus.rs` counts these as "Go
  panics" rather than mismatches.
- Where: `crates/superdb-compiler/src/parser/grammar.rs` (calls to
  `go_panic`); Go's `compiler/parser/parser.peg`.

## parser: DISTINCT spelled with U+0130 (Go bug)

- What: `aggregate count(dİstinct x)` (with U+0130, the dotted capital
  I) sets `distinct:true` in Rust and `distinct:false` in Go.  Go's
  case-insensitive keyword match lowers U+0130 to `i` and accepts it,
  but its action then tests the text with `strings.EqualFold(q,
  "distinct")`, which doesn't fold U+0130.
- Why: the keyword matched, so the aggregate is DISTINCT.
- Where: `AggFunc` in `crates/superdb-compiler/src/parser/grammar.rs`
  (test `dotted_capital_i_distinct`); `parser_corpus.rs` expects the
  difference (`expected_ast_difference`).  Go's `parser.peg` line 405.

## parser: nesting is bounded, and the stack grows

- What: Go grows its goroutine stacks, so its parser takes any nesting
  (slowly).  A recursive-descent parser in Rust overflows the thread's
  stack instead, which aborts the process: before this, a release
  build overflowed an 8 MB stack at 4,000 nested parentheses, and a
  2 MB thread (the default for `std::thread::spawn` and tokio's
  workers) at about 930 parentheses or 400 nested `(select`.  Now:
  - Each recursive rule grows the stack when it runs low (`stacker`),
    so the parser never overflows, whatever thread it runs on.
  - Nesting beyond 10,000 levels (`parser::MAX_DEPTH`) is an error,
    `query nested too deeply (over 10000 levels)`, at the position
    where the limit was exceeded.  A level is a recursive rule (an
    expression, type, pipeline or query inside another) or a link of a
    left-deep chain (`a.b.c`, `1+2+3`, `x or y or z`, joins, UNION),
    which nests the chain's first element a level deeper in the AST
    (and each link's element under the links after it), so the depth
    counted is the AST's.  A parenthesized subquery, a query inside
    an expression, takes two, so 4,999 of them nest.  Go accepts these.
  - The AST's `Drop`, `PartialEq` and `Debug`, which recurse through a
    tree, grow the stack too (`crates/superdb-compiler/src/ast/deep.rs`),
    so the deepest tree the parser returns can be handled on a 2 MB
    thread.  (`Clone` shares the tree's nodes, so it doesn't recurse.)
    Only the plain form of `Debug` (`{:?}`) is safe at any depth: the
    alternate form (`{:#?}`) nests a `PadAdapter` per level, as a
    derived `Debug` does, and overflows a 2 MB thread in a debug build
    at about 1,000 levels.  `Marshal` grows the stack, but the
    `superdb::Value` it builds doesn't yet: `Value::typ` recurses, and
    overflows a 2 MB thread in a debug build when marshaling 1,000
    chained ORs.
- Why: a query must never crash the process, and the limit bounds the
  memory and time a query can take.  It's far above any real query's
  nesting; a chain of 10,000 ORs is the likeliest to reach it.
- Where: `Parser::nest`, `Parser::chain` and `Parser::link` in
  `crates/superdb-compiler/src/parser/peg.rs`; tests in
  `tests/parser_limits.rs`.

## parser: time is linear in the nesting, not exponential (Go bug)

- What: where alternatives of Go's grammar begin with the same rule,
  pigeon parses it again for each alternative, so some nestings take
  time exponential in their depth: each level of nested f-strings
  (`values f"{f"{f"{1}"}"}"`) takes about 3.8 times as long as the one
  inside it (10 levels take 166 s in Go), and parenthesized pipelines
  (`values 1 | ((((pass))))`), array types (`<[[[int64]]]>`) and
  record types (`<{a:{a:int64}}>`) each about 2 to 2.7 times, and an
  unclosed `select * from (select * from (` repeated 40 times took
  over four minutes.  Rust parses each in time linear in its depth:
  6,400 nested f-strings in about 30 ms in a release build, and every
  shape in `tests/parser_limits.rs`, closed or not, parses or fails in
  under 100 ms at the depth limit.
- How: the Rust grammar parses a shared prefix once in `BetweenExpr`
  and `ComparisonExpr` (the f-strings), `Type` (folding in
  `TypeUnion` and `TypeList`) and `Tuple` (with the next alternative
  of `Primary`), drops the dead second alternative of
  `SQLQueryOrSetExpr`, and memoizes `LambdaExpr`, which reads ahead
  through all nested parentheses at each level, and the `!Literal`
  of `UnaryPlusOrMinus`, which parses a whole nested f-string at each
  level, and `SQLQuery`, which expressions, pipe operators and table
  expressions each try at every parenthesis of nested ones.  Each
  change is commented in `grammar.rs`.  Reparsing gives the same match
  and records the same failures, so ASTs and error positions are Go's;
  the memo replays the failures and errors that Go's reparse would
  record.  A memo hit takes constant time: the AST's enums hold their
  nodes in `Arc`s, so the memo hands out a clone that shares the tree,
  as Go shares a pointer (see `Parser::memo`).
- Where: `crates/superdb-compiler/src/parser/grammar.rs`,
  `Parser::memo` in `peg.rs`; tests in `tests/parser_limits.rs`.

## parser: input must be UTF-8

- What: Go's parser checks for invalid UTF-8 and reports
  `errInvalidEncoding`.  The Rust parser takes `&str`, so a file of
  invalid UTF-8 is an error when it's read, naming the file, before the
  parser runs.
- Why: Rust strings are UTF-8 by construction.
- Where: `Input::load` in `crates/superdb-compiler/src/srcfiles.rs`.

## parser: expected-token lists aren't tracked

- What: pigeon records the set of expected tokens at the farthest
  failure.  Go's `parser.ParseFiles` discards them and reports only the
  position, so Rust tracks only the position.
- Why: nothing reads them.
- Where: `crates/superdb-compiler/src/parser/peg.rs`.

## srcfiles: a file after one without a final newline is off by one (Go bug)

- What: when `Concat` puts a newline between two inputs (because the
  first doesn't end in whitespace), Go records the second input's
  start at the newline rather than after it.  An error in it reports a
  column one too high and a blank source line:
  `super compile -I a.spq -I b.spq`, with `a.spq` holding `values 1`
  and `b.spq` holding `| ,`, reports column 4 of a blank line in Go and
  column 3 of `| ,` in Rust.
- Why: Rust reports the error where it is.
- Where: `concat` in `crates/superdb-compiler/src/srcfiles.rs` (test
  `separator_doesnt_offset_file`); `files_match_go` in
  `parser_corpus.rs` expects these differences.  Go's
  `compiler/srcfiles/list.go`.

## srcfiles: a cut multibyte character in an error's source line

- What: when the source line an error quotes ends in part of a
  multibyte character, Go prints the raw bytes and Rust prints U+FFFD
  for them.
- Why: a Rust string must be UTF-8.
- Where: `File::line_of_pos` in `crates/superdb-compiler/src/srcfiles.rs`.

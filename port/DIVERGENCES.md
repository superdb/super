# Divergences from Go

This file records every intended difference between the Rust port and
the Go implementation (pinned at e887166fd, where Go is frozen), and
every Go bug found while porting, as PORT.md's "Divergences" section
requires.  Each entry says what differs, why, and where.  Go bugs are
fixed in Rust, not in Go and not copied; a test that compares with Go
lists them as expected differences.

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
  values for their types instead of creating them, and defuses a value
  of a super type without creating types (`Value::defuse_for_display`),
  where Go defuses it in a fresh context.
- Where: `crates/superdb/src/types.rs` (`NamedType`),
  `crates/superdb/src/sup/`.

## Nesting is depth-bounded

- What: values nest at most `superdb::MAX_DEPTH` (10,000) levels
  deep, the bound of Go's BSUP vector decoder (`MaxLocatorDepth`),
  counted as the SUP parser counts them: the value is at level 1, a
  part of a container or the value in an error is a level deeper, and
  the value an option, union, named, ref or super value wraps is at the
  wrapper's level.  Deeper SUP fails to parse ("values or types nested
  more than 10000 deep"), and deeper BSUP (row values and vectors)
  fails to decode, so a query whose result is deeper fails where Go
  outputs it.  Types are bounded by their parts, since a value at each
  level can have several (e.g., a named, record, option and union type
  in `{a?:n1|string}` where `n1` is `{a?:n0|string}`): the BSUP writer
  refuses values nested more than `MAX_DEPTH` levels, and types of
  values and type values nested more than `MAX_TYPE_DEPTH`
  (`4 * MAX_DEPTH + 4`) deep, and writes a value as a row when its
  vectors would be too deep.  The fused types in frame and super frame
  headers can be deeper than the types fused (about twice as deep for
  arrays of differing element types), so readers take BSUP typedefs and
  type values nested `MAX_FUSED_TYPE_DEPTH` (`4 * MAX_TYPE_DEPTH + 4`)
  deep, enough for the fused type of any types a writer writes.  Go has
  no bound but its vector decoder's (its goroutine stacks grow to 1 GB).
- Why: a hostile input shouldn't take unbounded stack.  Everything
  that recurses on a value or type grows the stack as it goes
  (`superdb::stack::grow`, on `stacker`), and values, types, and the
  SUP parser's trees are dropped without recursing, so anything within
  the bound works on a small stack: `crates/superdb/tests/deep.rs`
  runs values nested 9,998 deep through SUP and BSUP on a 2 MB thread.
- Also: Go's SUP lexer takes time quadratic in nesting when it peeks
  at a primitive (it buffers to the next space or comma, so on
  `error(error(...))` it scans to the end at every level).  Rust's
  stops at delimiters too.
- Where: `crates/superdb/src/lib.rs` (`MAX_DEPTH`),
  `crates/superdb/src/sup/parser.rs` (`Parser::nested`),
  `crates/superdb/src/sup/lexer.rs` (`peek_primitive`),
  `crates/superdb/src/value.rs` (`encode`, `decode`),
  `crates/superdb/src/typedefs.rs` (`MAX_TYPE_DEPTH`,
  `MAX_FUSED_TYPE_DEPTH`),
  `crates/superdb/src/bsup/column.rs` (`MAX_DEPTH`).

## TypeDefs loops: shared parts and named types reached twice (Go bug)

- What: Go's `TypeDefs.loops`, which finds the named types in loops
  before a table's types are mapped into a context, walks a type again
  each time it's reached, so it takes time exponential in the depth of
  a type whose parts are shared: `r1={a:r0,b:r0}`, `r2={a:r1,b:r1}`,
  and so on, under a named type.  Forty levels are a table of a few
  hundred bytes that Go would take days to read.  It counts a named type
  reached twice through shared parts as part of a loop, which it isn't.
  It also walks the whole type under each named type of a chain, which
  takes time quadratic in the chain's length.
- Rust: each type is walked once in a walk, a named type is in a loop
  only if it's reached again while its own inner type is being walked,
  and the mapper remembers the types found to reach no loop, so reading
  a table takes time linear in its size.  Likewise `has_any` and
  `contains_super` walk each part of a type once, binding a named type
  doesn't follow a chain of named types it knows ends, and the context
  finds a declared name by its position.
- Where: `crates/superdb/src/typedefs.rs` (`conncomps`, `loops`),
  `crates/superdb/src/context.rs` (`has_any`, `contains_super`,
  `named_cycle`, `declared_at`), `crates/superdb/tests/deep.rs`
  (`shared_parts`, `long_named_chains`).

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

## TypeDefsMerger isn't ported

- What: `superdb` has no `TypeDefsMerger`.
- Why: nothing ported uses it yet.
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
- Issue: [#4857](https://github.com/superdb/super/issues/4857)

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
  `TypeDefsMapper`, `lookup_type_named`, `lookup_by_name`, marshal's
  schema tracer) wait for.  So a thread never sees a name another thread
  declared and hasn't bound.  Go lets them interleave, which has four
  bugs:
  - Go compares an inner type with a still-unbound named type's, so
    concurrent decodes of a valid type value fail spuriously ("bad type
    value encoding").  Repro: 4 threads decoding the type value of `foo`
    (a record of 200 fields) into a shared fresh context, 2000 times:
    Go fails some decodes; Rust fails none.
    Issue: [#7756](https://github.com/superdb/super/issues/7756)
  - Two threads mapping the same mutually recursive types from
    different roots (`A={b:B|null}` and `B={a:A|null}` from typedefs
    tables that list `A` first and `B` first) each declare their root,
    since `declareBlock` declares only the names a root's loop revisits,
    and wait for the other's: Go deadlocks (reproduced with two
    TypeDefsMappers).  In Rust both succeed: 0 failures in 1000 rounds
    each of two mappers and two type-value decodes, test
    `concurrent_mutually_recursive_mappers_succeed` and
    `concurrent_mutually_recursive_decodes_succeed`.
  - Go's `LookupByName` returns a named type another thread hasn't
    bound, so a query that calls `typename` while it reads a file that
    defines the name can crash with a nil pointer dereference.  Repro:
    ztest `typename-concurrent.yaml`, which Go fails 39 times of 40.
    Test `lookup_by_name_waits_for_other_threads`.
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
    Within a query, the semantic pass keeps Go's errors, since the
    query fails anyway: it resolves a name whose declaration failed to
    `missing`, and reports a later declaration of it as another type
    as a redefinition (`(type t = t values 1) | (type t = int64 values
    <t>)`), as Go does (`failed_type_names` in
    `crates/superdb-compiler/src/semantic/`).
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
  itself, but the context's check doesn't look through names, so
  `option(foo)` with `foo=option(int64)` is accepted when decoding a
  type value, and so is the type value `list=option(list)` (an option
  whose inner type is the named type bound to it).  Go's
  `LookupTypeOption` checks only the inner type's own kind;
  `Context::try_lookup_type_option` does the same.  The SUP analyzer,
  the compiler's type expressions and `option_type()` do look through
  names and reject `option(foo)`, as Go does since superdb/super#7817.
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

## SUP: union elements in a container of a known type (Go bug)

- What: in a value of a named type, Go formats the elements of an array,
  set or map whose element type is a union without their member types,
  so Go can't read its own output.  With

      type Shape_Circle=float64
      type Shape_Rect={w:float64,h:float64}
      type Shape=Shape_Circle|Shape_Rect
      type Thing={shapes:[Shape]}

  the value `{shapes:[1.5::Shape_Circle::Shape]}::Thing` is formatted
  by Go as `{shapes:[1.5]::[Shape]}::Thing`, which Go then fails to
  read ("float64" is not in union type ...).  Go's formatter passes
  the parent's "known" flag on to the union's members in `formatElems`
  and `formatMap`, where `formatUnion` resets it because a known union
  type doesn't give a member's type.  Rust resets it there too and
  writes `{shapes:[1.5::Shape_Circle]::[Shape]}::Thing`.
  The same flag also drops a union member record's none optional
  fields, which a known record type would fill back in but a union
  member's can't: `values cast([{a:1,b?:none::string},1],"y")` (y is
  `[int64|{a:int64,b?:string}]`) is `[{a:1},1]::y` in Go, which neither
  reader takes ("{a:int64}" is not in union type ...), and
  `[{a:1,b?:none::string},1]::y` in Rust.  Go keeps the field at the
  top level, nested without a named type, and when the named type
  implies the record's type (`{x:{a:1}}::v`), as Rust does.
  (`union_member_records_keep_none_optional_fields` in
  `crates/superdb/src/sup/mod.rs`.)
- Where: `crates/superdb/src/sup/formatter.rs` (`ElemHelper::known`);
  Go's `sup/formatter.go`.  The SUP harness
  (`crates/xtask/tests/sup.rs`) lists the case as a known difference.
  Not yet fixed in Go.
- Issue: [#7860](https://github.com/superdb/super/issues/7860)

## SUP: an empty container at the top level loses its type (Go bug)

- What: Go formats `[]::[int8]`, `set[]::set[string]` and
  `map{}::map{int64:string}` at the top level as `[]`, `set[]` and
  `map{}`, which read back with element type `none`.  (Inside a value
  they keep their decorators.)  `formatValueAndDecorate` calls
  `decorate` with `empty` false, so the type is taken to be implied by
  the value.  Rust passes whether the container is empty, as
  `formatValue` does.
  For the book's functions/parsing/regexp.md example
  `regexp("bar", "foo")`, whose type is `[string]`, Go gives `[]` and
  Rust gives `[]::[string]`.
- Where: `crates/superdb/src/sup/formatter.rs`
  (`Fmt::value_and_decorate`); Go's `sup/formatter.go`.  The SUP harness
  computes Go's output from Rust's for these.  Not yet fixed in Go.
- Issue: [#6146](https://github.com/superdb/super/issues/6146)

## SUP lexer fails on primitives longer than 64KB (Go bug)

- What: Go's SUP lexer fails with "short buffer" on a primitive token
  longer than its 64KB read size, e.g.
  `python3 -c "print('0x'+'ab'*40000)" | super -i sup -s -`.  Its
  `fill` asks for the token's remaining length rather than its total.
  Rust reads it (up to the lexer's 50MB buffer limit, as Go's).  So
  for /dev/zero, a token of NULs without end, Go's SUP error is
  `short buffer` and Rust's `SUP scanner buffer size exceeded`
  (`sio/anyio/ztests/detector-dev-zero.yaml`).
- Where: `crates/superdb/src/sup/lexer.rs` (`Lexer::fill`); Go's
  `sup/lexer.go`.  Not yet fixed in Go.

## SUP string escapes of UTF-16 surrogates (Go bug)

- What: Go mishandles `\u` escapes of UTF-16 surrogates in SUP
  strings: `"\ud800"` panics Go (slice bounds out of range),
  `"\ud800abcdefg"` reads as `"g"`, and `"é\ud800"` and even the valid
  pair `"é\ud83d\ude00"` fail with "illegal surrogate utf-16 rune
  pair".  Rust decodes a surrogate pair as its rune and a lone
  surrogate as U+FFFD, as Go's encoding/json does.
- Where: `crates/superdb/src/sup/lexer.rs` (`parse_string_bytes`); Go's
  `sup/lexer.go` (`unescapeBytes`).  Not yet fixed in Go.

## SUP: a type redefined in one block hangs (Go bug)

- What: `type a=int64 type a=string 1::a` hangs Go: the second
  declaration waits forever for the first, which isn't bound until the
  block is.  Rust checks the second against the first and fails with
  `type "a" redefined` when they differ.
- Where: `crates/superdb/src/sup/analyzer.rs` (`bind_type_decls`); Go's
  `sup/analyzer.go`.  Not yet fixed in Go.

## Named types in scopes (new in Rust)

- What: Rust has scopes, versions and labels of named types, which the
  pinned Go doesn't: `scope` declarations and references like `p.User@1` in
  SUP, typedefs 12 and 13 and type value codes 61 and 62 in BSUP, and the
  scopes of the database's and API's own types (`superdb.ai/db/tables`
  instead of the name `tables.Config`).  A global type's name can't have a
  dot in it in Rust, and can in Go.  So Go's and Rust's `super` can't read
  each other's databases or call each other's services, and tests compare
  what each does with a database or service of its own.
- Where: `crates/superdb/src/{scope,identity}.rs`, `sup/text.rs`,
  `sup/decls.rs`.  The specification is `book/src/formats`.

## SUP: types only in type values aren't always declared (Go bug, fixed in Rust)

- What: Go writes SUP that can't be read back when the only references to
  a named type are type values in an option (`{a?:some(<t>)}`), in values
  of a named type that was declared earlier, or, for a type of a map's
  values, when the map's keys are type values.  It leaves out the type's
  declaration.  Rust writes it.
- Where: `crates/superdb/src/sup/decls.rs`; Go's `sup/formatter.go`
  (`formatTypeDecls`, `formatTypeValueDecls`).  Not yet fixed in Go.

## SUP analyzer panics on incomplete input (Go bug)

- What: Go's SUP analyzer panics on some malformed input that its
  parser lets through as nil nodes: `error()` ("panic called with nil
  argument").  Rust returns an error ("value expected").  (Go also
  panicked on `1::option(option(int64))` until superdb/super#7817 made
  it an error, as Rust does.)
- Where: `crates/superdb/src/sup/analyzer.rs`; Go's `sup/analyzer.go`.
  Not yet fixed in Go.

## SUP integers out of the range of their types (Go bug)

- What: Go's SUP reader keeps an integer out of the range of its type,
  as in `128::int8`, `-129::int8`, `256::uint8`, `32768::int16`, or
  `4294967296::uint32`, and writes it: `-s` prints `128::int8`, and BSUP
  gets an int8 body of 128, which Rust's BSUP reader rejects ("integer
  out of range for its type").  Rust's SUP reader fails with "value out
  of range for int8: 128".  (It used to truncate as a cast does,
  reading `128::int8` as `-128::int8`.)
- Where: `crates/superdb/src/sup/analyzer.rs` (`build_primitive`); Go's
  `sup/builder.go`.  The SUP harness lists the cases as known
  differences.  Not yet fixed in Go.

## SUP durations and times wrap on overflow (Go bug)

- What: Go's arithmetic wraps when a duration or time is out of the
  range of int64 nanoseconds.  `2562048h` reads as
  `-292y171d23h34m33.709551616s`, `293y` as a negative duration, and
  `1600-01-01T00:00:00Z` or `0001-01-01T00:00:00Z` as a time in 2184.
  Rust fails with "duration overflow: 2562048h" and "time overflow:
  1600-01-01T00:00:00Z (min: 1677-09-21T00:12:43Z)".  For times after
  2262-04-11T23:47:16.854775807Z, both fail with Go's "time overflow"
  message.
- Where: `crates/superdb/src/sup/literal.rs` (`parse_duration`,
  `parse_time`) and `analyzer.rs` (`build_primitive`); Go's
  `pkg/nano/duration.go` and `sup/builder.go`.  The SUP harness lists
  the cases as known differences.  Not yet fixed in Go.

## BSUP root vector order (allowed to vary)

- What: a column frame whose values have more than one type is a
  dynamic of root vectors, one per type, and the BSUP spec leaves their
  order open.  Go's order can vary from run to run: `super -f bsup -c
  'type list={next:list|null} values <list>, <list>,
  {next:null}::list, {next:{next:null}::list}::list'` puts the type
  values' vector first in about 6 runs of 7 and the list values' vector
  first in the rest.  Both files hold the same values.  Rust's column
  writer happens to use order of first appearance, as Go does when it
  reads the same values from a SUP file.
- Why: not a bug.  Writers needn't normalize the order, since nothing
  but byte-for-byte comparison of files would gain from it.  Union
  tags are different: they follow the canonical order of the union's
  member types in files.  The interop tests compare Rust's BSUP with
  Go's byte for byte, so `crates/superdb/tests/data/gen.sh` makes the
  `rec` BSUP files from `rec.expected.sup`, which Go writes the same
  way every time.
- Where: `crates/superdb/src/bsup/writer.rs` (`roots`) and
  `crates/superdb/tests/data/gen.sh`.

## SUP decorators without types (Go bug)

- What: Go's SUP parser takes a decorator whose type is cut off at EOF,
  or that has no type before a `,`, `]`, or `}`, as no decorator.  Its
  analyzer then panics on most (`[1]::[int64`, `1::option(int64`,
  `{a:1}::{a:int64`, `"a"::enum(a,b`, `1::[`, `1::{`, `1::enum(a`,
  `1::error(int64`, `1::super(int64`) and drops the rest silently
  (`1::(int64|string`, `1::(int64`, `1::set[int64`,
  `1::map{int64:string` read as `1`; `{a:"x"::}` as `{a:"x"}`).  Rust
  fails with "incomplete type decorator at EOF", or "syntax error" for
  a decorator without a type.
- Where: `crates/superdb/src/sup/parser.rs` (`match_decorator`); Go's
  `sup/parser-values.go` (`matchDecorator`, which wraps the type in
  `noEOF`).  The SUP harness lists the cases as known differences.  Not
  yet fixed in Go.
- Issues: [#3330](https://github.com/superdb/super/issues/3330), whose
  type value case was fixed in Go by
  [#7134](https://github.com/superdb/super/pull/7134), and
  [#2057](https://github.com/superdb/super/issues/2057)

## SUP super values whose subtypes don't fit them (Go bug)

- What: Go's SUP reader accepts a value of a super type whose subtype
  doesn't fit the value, as in `super(1::(int64|string),<string>)`,
  `super({a:1},<{a:int64,b:int64}>)`, or `super({a:1,b:2},<{a:int64}>)`.
  Defusing one gives an error value ("downcast: type mismatch to
  string") or drops the fields not in the subtype.  Rust's SUP reader
  fails ("value 1::(int64|string) of a super type can't be a value of
  its subtype "string"").  A value fits a subtype as `defuse_to` matches
  them: a union value by its member, a record by the subtype's fields
  (its other fields must be missing or none), containers by their
  elements, and a nested value of a super type by its own subtype (equal
  to the type expected, or one of its union members).
- Where: `crates/superdb/src/value.rs` (`fits_subtype`) and
  `sup/analyzer.rs` (`build`); Go's `sup/analyzer.go`.  The SUP harness
  lists the cases as known differences.  Not yet fixed in Go.
- Issue: [#7454](https://github.com/superdb/super/issues/7454)

## SUP float formatting at the int64 limits

- What: Go's SUP formats a float as an integer and a period when
  `f == float64(int64(f))`.  Go's conversion of an out-of-range float to
  int64 depends on the platform.  On arm64 it saturates, so 2^63 converts
  to the maximum int64 and back to 2^63, and Go formats 2^63 as an
  integer that isn't its value:

      echo '9223372036854775808. 9223372036854775808.::float32' |
        super -i sup -s -

  On arm64 that prints `9223372036854775807.` and
  `9223372036854775807.::float32`.  On amd64 the conversion gives the
  minimum int64, and Go prints `9.223372036854776e+18` and
  `9.223372e+18::float32`.  Rust formats a float as an integer only
  when it's integral and in [-2^63, 2^63), which matches amd64.
- Where: `crates/superdb/src/sup/mod.rs` (`format_float`); Go's
  `sup/formatter.go`.  The SUP harness lists the case "float 2^63" as a
  known difference when `$SUPER` is an arm64 executable.  Not yet fixed
  in Go.

## SUP output defuses batches of values (Go bug)

- What: Go's `super -s` defuses the values of super types in its output
  a batch (vector) at a time, so the type of a defused container can
  depend on the other values in the batch.  Alone,
  `{a:[]::[super(int64|null)]}` is written as `{a:[]}` (an empty array
  defuses to `[none]`), but followed by
  `{a:[super(1::(int64|null),<int64>)]}` it's written as
  `{a:[]::[int64]}`.  The same happens inside one value, since the
  elements of a container are a vector too:
  `[[]::[super(int64|null)],[super(1::(int64|null),<int64>)]]` is
  written as `[[]::[int64],[1]]`.  The defuser in front of Rust's
  writers (the runtime's vector `SuperDefuse`) defuses each value, and
  each part of a value, apart from the others, so Rust writes
  `[[],[1]]`.
- Where: `crates/superdb-runtime/src/expr/superdefuse.rs`, which
  `writer_defuse` hands the writers; Go's
  `runtime/expr/superdefuse.go`.  The SUP harness lists the case as a
  known difference.  Not yet fixed in Go.

## Defusing a map loses its entries (Go bug)

- What: Go's `defuse` (and so `super -s` output) of a map whose keys or
  values are of super types reads each key and value as a value of the
  map's type instead of its key or value type, so
  `map{"k":super(1::(int64|string),<int64>),"j":super("a"::(int64|string),<string>)}`
  is written as `map{}::map{string:int64|string}`, without its entries.
  Rust writes `map{"j":"a","k":1}`.
- Where: `crates/superdb/src/value.rs` (`Defuser::defuse`); Go's
  `runtime/sam/expr/function/defuse.go` (the `TypeMap` case, which also
  tags union members with `u.TagOf(u)`).  Not yet fixed in Go.

## Defusing a super value whose subtype is a super type

- What: a value of a super type whose subtype is itself a super type,
  as in `super(super(1,<int64>),<super(int64)>)`, defuses in Go to the
  inner value of a super type, `super(1,<int64>)`, so Go's `super -s`
  writes that.  Rust defuses the inner value too and writes `1`.  The
  defused value has no super types in it, which is what defusing is
  for, so Rust keeps this.  It predates the SUP reader.
- Where: `crates/superdb/src/value.rs` (`Defuser::defuse_to`); Go's
  `runtime/sam/expr/function/defuse.go`.  The SUP harness lists the
  case as a known difference.

## superdefuse: super values under a super value aren't defused (Go bug, fixed in Rust)

- What: Go's vector `SuperDefuse`, behind the `superdefuse` and `defuse`
  functions and the defusing of function arguments (and in Rust of sort
  keys), returns the values under a super value as they are, so super values in
  its subtype stay: `echo '[2::any]::any' | super -s -superfused -c
  'values superdefuse(this)' -` gives `[2::any]` (and `defuse(this)`
  likewise), where `echo '[2::any]' | ...` gives `[2]`.  The same holds
  for a super type with subtypes, as in
  `super([2::any]::([super(all)]|string),<[super(all)]>)`.  Rust defuses
  the values under a super value in turn, so both give `[2]` with type
  `[int64]`.  In sort keys, this puts `{x:[2::any]::any}` with `{x:[2]}`
  and `{x:[2::any]}`, where it otherwise sorted apart: sorting
  `{s:0,x:[3]} {s:1,x:[2::any]::any} {s:2,x:[2]} {s:3,x:[2::any]}
  {s:4,x:[1.5]} {s:5,x:[1::any]::any}` by `x, s` gives s = 5 1 2 3 0 4
  in Rust and 2 3 0 4 5 1 without the fix.
- Why: a defused value should have no super types in it.
- Where: `SuperDefuse::eval_here` (the `Kind::Super` case) in
  `crates/superdb-runtime/src/expr/superdefuse.rs`; Go's
  `runtime/expr/superdefuse.go` (`eval`, the `KindSuper` case);
  `tests/functions.rs` (`superdefuse_nested_in_super_values`) and
  `tests/sort.rs` (`SUPER_IN_SUPER_VALUES`).  `typeof` still gives the
  subtype of a super value as is (`[super(all)]` for `[2::any]::any`),
  as Go's does, since it computes types without reading values.

## SUP durations with two minus signs (Go bug)

- What: Go's SUP reader takes `--1s` as `-1s`.  Rust fails with a
  syntax error, as it does for `--1`.
- Where: `crates/superdb/src/sup/literal.rs` (`parse_duration`); Go's
  `pkg/nano/duration.go` (`ParseDuration`).  Not yet fixed in Go.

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
- Where: `crates/superdb-sio/src/jsonio/reader.rs` (`pull`, `build`),
  `vector.rs` (`VectorBuilder::build`) and `stream.rs`; Go's
  `sio/jsonio/reader.go` and `stream.go`.  The interop harness expects
  Go to return only the values before the error's batch.  Not yet
  fixed in Go.

## jsonio: batches are parsed in parallel and delivered in input order

- What: Go's JSON reader parses batches on several goroutines and takes
  them in whatever order they finish.  The Rust runtime parses them on
  up to 4 threads too, with the same fused vectors (`jsonvec`, ported:
  super vectors with per-value subtypes, and projection pushdown that
  skips the values of keys a query doesn't use), but delivers the
  batches in input order, so the order is the input's, as with one
  reader.  Values, types, and `-f sup`, JSON and BSUP output (with
  `-superfused` too) are the same as Go's.  As in Go, with a projection
  the values of keys that aren't projected aren't checked further than
  splitting the input checks them: `{"a":1,"b":{"\x":1}}` or
  `{"a":1,"b":1,"b":2}` gives `1` for `values a`, where the value
  reader (and main before this port) reports an invalid escape or a
  duplicate field.
- Why: in-order delivery keeps results the same from run to run.
- Where: `crates/superdb-sio/src/jsonio/vector.rs` (`VectorBuilder`),
  `crates/superdb-sio/src/sonic/visitor.rs` (`skip_container_fast`) and
  `crates/superdb-runtime/src/jsonio.rs`; Go's `sio/jsonio/jsonvec`
  and `sio/jsonio/reader.go`.  The vector builder's tests check it
  against the value reader, with and without projections.

## Ripping a super vector gives each value as it is (Go bug)

- What: Go's `vector.Apply` with `RipSupers` replaces a super vector
  with its fused values (`vector.Fused`), whose type is the fused type,
  and evaluators then return, index or group by those values or show
  them in errors.  So on JSON input, whose vectors are fused (super
  vectors, and records with a super field for a field some values lack),
  Go gives each value in the fused layout rather than as it is: with
  `{"c":{"x":1,"y":2}} {"c":{"y":3,"x":4}}`, `values c ?? 1` gives
  `{x:4,y:3}` for the second; with `{"c":3,"d":1} {"a":1,"c":2}`,
  `values this[0]` gives `missing` for the second; `aggregate union(c)`
  and grouping by `c` give records in the fused field order; and errors
  show `on:` values in that order.  Rust rips a super vector into its
  values downcast to their own types (its subtypes), and a record with
  super fields into its defused values, everywhere but field access by
  name (`dot`), which takes a field from the fused values, as Go does,
  since the field keeps its own super vector.  JSON input then gives what
  the same text read as SUP gives.
- Why: a value's own type is its type; the fused layout is a way of
  storing values, not a change to them.
- Where: `rip_super` in `crates/superdb-runtime/src/expr/superdefuse.rs`,
  used by `apply_all` and `apply_own` in `crates/superdb-runtime/src/expr/mod.rs`
  (and `apply_ripping` in `crates/superdb-vector/src/apply.rs`);
  `apply_fused` in `dot.rs`; Go's `vector/apply.go`.  Tested by
  `crates/super/tests/json_super.rs`.  Not yet fixed in Go.

## uniq compares super values in their fused layout (Go bug)

- What: Go's `uniq` compares each value with the last by its type and
  bytes as `vector.ValueAt` gives them, which for a super vector (JSON
  input) are the fused type and layout, which depend on the other values
  of the vector.  So two equal values in different vectors can differ:
  with `{"a":1} 100 100 {"b":2}` and `-inputcap 2`, `uniq -c` gives
  `{value:100,count:1}` twice.  Rust compares the values defused, each
  with its own type, so it gives `{value:100,count:2}`, as the same text
  read as SUP does.
- Why: a value's own type is its type; the fused layout is a way of
  storing values.
- Where: `crates/superdb-runtime/src/op/uniq.rs`; tested in
  `crates/super/tests/json_super.rs` (at `-inputcap` 1, 2 and 3).

## distinct passes the first row of a key inserted, not the first row (Go bug)

- What: Go's `distinct` inserts the keys of a vector of mixed types
  (a Dynamic) a type at a time and passes the row of each new key that
  it inserts first.  A Dynamic may hold two vectors of one type, e.g., a
  key that's null where the value is null and where its field is null,
  so a later row can pass instead of the first: with
  `{"a":1} null {"b":null}`, `distinct b` gives `{a:1} {b:null}`.  Rust
  passes the first row with each new key, so it gives `{a:1} null`, as
  the same text read as SUP does.
- Why: distinct keeps the first value with each key, in input order.
- Where: `insert` in `crates/superdb-runtime/src/op/distinct.rs`; tested
  in `crates/super/tests/json_super.rs`.

## The mux buffers small vectors

- What: Go's output operators send each vector to the mux on an
  unbuffered channel, so a leaf waits until the mux receives it.  Rust's
  waits for vectors of 64 or more values, but a smaller vector is sent
  without waiting, into a channel that holds up to 64 vectors.  Vectors
  still arrive in the order each leaf sends them, and a leaf's end after
  them.
- Why: Go switches goroutines in well under a microsecond, but handing
  a vector between threads costs a few microseconds of wakeups, which at
  `-inputcap 1` was most of the time of a query that outputs its input
  (6-10 s for 1M values, against 1.3-2 s now).  Large vectors still wait,
  so the channel holds at most 64 vectors of up to 63 values each: few
  values, though their size in bytes isn't bounded (a value may be
  large).
- Where: `Outputs::send` in `crates/superdb-runtime/src/op/mux.rs`.

## jsonio: projection finds keys with invalid UTF-8 by their names (Go bug)

- What: Go's JSON projection builder looks up each key's bytes as read
  in the projection's paths, which are names, so a key with invalid UTF-8
  (whose name has U+FFFD in its place) is never projected:
  `{"a\xff":1,"b":2}` gives `error("no such field \"a\ufffd\"")` for
  `values this["a\ufffd"]`.  Rust looks up the key's name, converted as
  the builder converts it, and gives `1`, as the value reader does.
- Why: the key's name is what the query names.
- Where: `on_object_key` in `crates/superdb-sio/src/jsonio/vector.rs`;
  Go's `sio/jsonio/jsonvec` projection builder.  Not yet fixed in Go.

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
  `on_object_key`) and `vector.rs` (`on_object_key`, `push_str`).

## jsonio: Unicode tables for NFC and the duplicate field message

- What: Go's reader normalizes string values to NFC with
  golang.org/x/text, and quotes field names in `duplicate field`
  errors with `strconv.Quote`, which escapes what `unicode.IsPrint`
  rejects.  Rust uses the `unicode-normalization` crate, stream-safe
  (UAX #15: a CGJ breaks each run of more than 30 non-starters), whose
  Unicode version can differ from Go's, and approximates `IsPrint`
  (control, non-ASCII space and listed format characters are escaped).
  Output differs for code points new in one Unicode version, rare
  format characters, and the two Go bugs below.  The SUP reader and
  grep's pattern use the same NFC.
- Why: the standard library has neither NFC nor Unicode categories.
- Where: `crates/superdb/src/nfc.rs`,
  `crates/superdb-sio/src/jsonio/builder.rs`,
  `crates/superdb-sio/src/jsonio/mod.rs` (`go_quote`).

## NFC: Go counts Hangul vowel and trailing jamo as non-starters (Go bug)

- What: x/text's stream-safe check counts the conjoining jamo U+1161
  to U+1175 and U+11A8 to U+11C2 as non-starters, but they're starters
  (combining class 0) in Unicode and UAX #15.  So Go inserts a CGJ
  (U+034F) into "a" followed by 31 U+1161 (33 code points; Python's
  `unicodedata` and Rust leave its 32), into U+AC00 followed by 30
  U+11A8, and into U+1100, 30 U+0300 and U+1161.  `echo '{"s":"a` then
  31 U+1161 `"}' | super -s -c 'values grep("\u034f", s)' -` gives
  `true`.
- Why: Rust follows the standard (the crate's `stream_safe`).
- Where: `crates/superdb/src/nfc.rs`; golang.org/x/text/unicode/norm.
  Not yet fixed in Go.

## NFC: Go composes across the starter U+FF9E (Go bug)

- What: x/text composes "e" U+FF9E U+0316 U+0301 to U+00E9 U+FF9E
  U+0316, composing the U+0301 with the "e" across U+FF9E (HALFWIDTH
  KATAKANA VOICED SOUND MARK, a starter), which blocks it in Unicode.
  Python's `unicodedata` and Rust leave the string unchanged; likewise
  for "a" and "α" in place of "e".
- Why: Rust follows the standard.
- Where: `crates/superdb/src/nfc.rs`; golang.org/x/text/unicode/norm.
  Not yet fixed in Go.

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
  `-0`.  Found while comparing the JSON reader through SUP.  Go's
  `formatFloat` takes a float equal to its conversion to int64 for an
  integer, and -0 converts to 0.  The Rust JSON reader keeps -0.0, its
  writer writes `-0`, and superdb's SUP formatter writes `-0.` (which
  reads back as -0.0).
- Where: `crates/superdb/src/sup/mod.rs` (`format_float`); Go's
  `sup/formatter.go`.  The SUP harness (`crates/xtask/tests/sup.rs`,
  `go_text`) computes Go's output from Rust's for these.  Not yet fixed
  in Go.  A DAG's literal shows it too: `values -0.0` compiles to the
  primitive `-0.` (Go: `0.`).
- Issue: [#6536](https://github.com/superdb/super/issues/6536)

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
  malformed or unsupported.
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
  (test `dotted_capital_i_distinct`).  Go's `parser.peg` line 405.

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
- Issue: [#3798](https://github.com/superdb/super/issues/3798), most of
  which was fixed in Go by
  [#3823](https://github.com/superdb/super/pull/3823) and
  [#3851](https://github.com/superdb/super/pull/3851).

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
  `separator_doesnt_offset_file`).  Go's `compiler/srcfiles/list.go`.

## srcfiles: a cut multibyte character in an error's source line

- What: when the source line an error quotes ends in part of a
  multibyte character, Go prints the raw bytes and Rust prints U+FFFD
  for them.
- Why: a Rust string must be UTF-8.
- Where: `File::line_of_pos` in `crates/superdb-compiler/src/srcfiles.rs`.

## semantic: comparing expressions panics on some operators (Go bug)

- What: SQL matches a SELECT expression to a GROUP BY key by comparing
  their semantic trees (`eqOp`, `eqExpr` in Go's
  `compiler/semantic/compare.go`).  Go panics on the `count` and `pass`
  operators (and on `infer` and function references, which the
  translator doesn't make there):
  `select (values 1 | count) as x from (values {a:1}) group by (values 1 | count)`
  panics with `(*sem.CountOp)`.  Rust compares them.
- Why: a panic on any input is a bug.
- Where: `eq_op`, `eq_expr` in
  `crates/superdb-compiler/src/semantic/compare.rs`; the queries are in
  `ztests/compiler/ztests/plans`.

## semantic: comparing map expressions ignores their lengths (Go bug)

- What: Go's `eqExpr` compares two map expressions entry by entry over
  the first one's entries only.  When the first is longer it indexes
  past the end of the second and panics
  (`select map{1:2,3:4} as x from (values {a:1}) group by map{1:2}`);
  when it's shorter, `map{1:2}` matches the group key `map{1:2,3:4}`,
  so `select map{1:2} as x ... group by map{1:2,3:4}` gives `x` the
  key's value, `map{1:2,3:4}`.  Rust compares the lengths first.
- Why: the map literals differ.
- Where: `eq_expr` in `crates/superdb-compiler/src/semantic/compare.rs`;
  the queries are in `ztests/compiler/ztests/plans`.

## semantic: `drop this` panics (Go bug)

- What: Go's `drop` checks its arguments with `lvalsToPaths`, which
  returns no paths for `this`; the checker then asserts the result to a
  `[]path` and panics.  Rust reports the translator's error, "cannot use
  'this' as a field reference".
- Why: a panic on any input is a bug.
- Where: the `DropOp` case of `ck_op` in
  `crates/superdb-compiler/src/semantic/checker.rs` and of
  `sem_op` in `op.rs`; `ztests/compiler/ztests/plans`.

## semantic: an out-of-range ordinal panics (Go bug)

- What: Go's `isOrdinal` panics when an integer literal in GROUP BY or
  ORDER BY doesn't fit an `int`
  (`select a from (values {a:1}) group by 99999999999999999999`).  Rust
  treats it as an expression, whose literal reports "invalid integer".
- Why: a panic on any input is a bug.
- Where: `is_ordinal` in `crates/superdb-compiler/src/semantic/sql.rs`;
  `ztests/compiler/ztests/plans`.

## semantic: a function reference used as a value panics (Go bug)

- What: Go's dagen panics on a `sem.FuncRef` that reaches an expression
  position, as in `values (&upper)`, `fn f(g): g values f(&upper)` or
  `fn f(g): [g] values f(&upper)`.  Rust reports "function reference
  used as a value".
- Why: a panic on any input is a bug.
- Where: `Dagen::expr` in
  `crates/superdb-compiler/src/semantic/dagen.rs`;
  `ztests/compiler/ztests/plans`.

## semantic: an assignment in a SQL expression's pipe subquery panics (Go bug)

- What: Go's `lval` panics when the SQL scope is set, and a pipe
  subquery inside a SQL expression inherits it, so any assignment there
  panics: `select (values 1 | put x:=1) as y from (values {a:1})`, and
  likewise with `cut`, `rename`, `count() by k:=this`, `where exists
  (...)`, `order by (...)` and `[values 1 | put x:=1]`.  Rust reports
  "assignments in a pipe subquery of a SQL expression are not
  supported", and not also "illegal left-hand side of assignment".
- Why: a panic on any input is a bug.
- Where: `lval` in `crates/superdb-compiler/src/semantic/expr.rs`;
  `ztests/compiler/ztests/plans`.

## semantic: duplicate function parameters panic (Go bug)

- What: Go accepts `fn f(x,x): x` and `lambda x,x: x`, and panics with
  "duplicate field" when one is called (`fn f(x,x): x values f(1,2)`,
  `values (lambda x,x: x)(1,2)`).  Rust reports "duplicate parameter",
  as Go does for `op f x, x:`, where the function or lambda is
  declared, so it also rejects what Go accepts: a function with
  duplicate parameters that's never called (`fn f(x,x): 1 values 1`)
  or is called with only function arguments
  (`fn f(g,g): g(1) values f(&upper,&lower)`).
- Why: a panic on any input is a bug.
- Where: `check_lambda_params` in
  `crates/superdb-compiler/src/semantic/op.rs`, `resolve_call` in
  `resolver.rs`; `ztests/compiler/ztests/plans`.

## semantic: an ORDER BY ordinal over a dynamic select panics (Go bug)

- What: Go dereferences a nil table when an ORDER BY ordinal refers to
  the output of a select whose columns aren't known
  (`select t.* from (values {a:1,b:2}) order by 1`).  Rust reports
  "column 1 is out of range".  (`select * from (values 1) order by 1`
  panics in Go the same way; Rust reports its earlier error, that `*`
  can't be used for dynamic inputs.)
- Why: a panic on any input is a bug.
- Where: `resolve_ordinal_outer` in
  `crates/superdb-compiler/src/semantic/sql.rs`;
  `ztests/compiler/ztests/plans`.

## semantic: compile-time evaluation of `pass` or `count` panics (Go bug)

- What: Go's evaluator panics on a `pass` or `count` operator in a
  constant subquery (`const x = (values 1 | pass) values x`,
  `head (values 1 | pass)`).  Rust's evaluator lets the runtime run
  them, so the first is `values 1` and the second `head 1`.
- Why: a panic on any input is a bug.
- Where: `Evaluator::op` in
  `crates/superdb-compiler/src/semantic/evaluator.rs`;
  `ztests/compiler/ztests/plans`.

## semantic: a type query yielding a type value of type any fails (Go bug)

- What: Go's type query declaration takes `Value.Under` of the value
  its query yields, which doesn't look under a value of type `any`, so
  `type T = (values upcast(<int64>, <any>)) values <T>` fails with
  "type query for \"T\" must yield a single type value: 0x08::all" (the
  type value's bytes shown as a value of type `all`).  Rust looks under
  the `any` and binds T to int64.
- Why: the query yields a type value, and the error shows bytes, not a
  value.
- Where: `type_query_decl` in
  `crates/superdb-compiler/src/semantic/op.rs`;
  `crates/super/tests/const_eval.rs`.

## semantic: compile-time evaluation reports the runtime's error where Go's panics (Go bug)

- What: Go's compile-time evaluation recovers from a runtime panic and
  yields `error("evalAtCompileTime")`.  Its runtime panics evaluating a
  subquery that refers to a field the checker found missing, so a type
  query such as `type T = (values {x:1} | values a) values <T>` reports
  `type query for "T": error("evalAtCompileTime")`, next to the checker's
  "no such field" error.  The Rust runtime doesn't panic, and reports the
  value it evaluates: `error("no such field a")` (and
  `{a:error("no such field a")}` for `cut a`, `error("cannot access
  field 'a' of int64")` on an int64).  The checker's errors are the same.
- Why: a panic is a bug; the value says what went wrong.
- Where: `eval_at_compile_time` in
  `crates/superdb-runtime/src/rungen/mod.rs` (which doesn't catch
  panics); `crates/super/tests/const_eval.rs`.

## semantic: compile-time evaluation that needs an unported runtime path is an error

- What: Go evaluates constant expressions (`const`, type query
  declarations, operator arguments such as `head`'s, f-strings in
  `from`, LIKE and grep patterns, constant indexes) at compile time by
  generating a DAG and running it with the runtime, and so does Rust.
  Where the Rust runtime reaches a part of Go's it doesn't have yet
  ("not yet supported by the Rust runtime: ..."), the semantic pass
  reports that error at the expression wherever its value matters,
  including where Go would only try to evaluate it (an f-string in
  `from`, a grep pattern, an index), since going on would make a
  different DAG than Go's.  No such error is reported for an expression
  with an error already reported (`const x = 1 == "a" values x`, where
  Go reports only the checker's error), and one the checker still holds
  waits until analysis ends, since the checker may yet drop its error.
- Why: temporary, until the runtime has every path; no query in the
  corpus reaches one.
- Where: `eval` and `is_unsupported` in
  `crates/superdb-compiler/src/semantic/evaluator.rs`.

## semantic: an expression on each value that refers to `this` is folded (Go bug)

- What: where Go tries to evaluate an expression at compile time but
  the operator evaluates it for each value (a grep pattern, an index of
  `this`, an f-string in `from` with a parent, the HTTP options of the
  scan it makes), Go evaluates an expression that refers to `this` with
  `this` as an error value and uses the result for every value.  So
  `echo '"a" "b"' | super -s -c "where grep(is_error(this) ? 'a' : 'b',
  this)" -` gives "a", where the same test as a comparison, `where
  (is_error(this) ? 'a' : 'b') == this`, gives "b";
  `values {a:1} | values this[is_error(this) ? 'a' : 'b']` gives 1; and
  `values 1 | from f"{is_error(this) ? 'a.json' : 'b.json'}"` is
  rejected as a constant f-string with a parent.  Rust leaves such an
  expression for the runtime to evaluate for each value: a `grep` call,
  an `IndexExpr`, a `RobotScan`.  At the top of a query, where `this`
  is null, `values this[is_error(this) ? 'a' : 'b']` is then the
  checker's "indexed entity is not indexable".
- Why: `this` is each input value there, not an error.
- Where: `maybe_eval` (its `per_value`) in
  `crates/superdb-compiler/src/semantic/evaluator.rs`;
  `ztests/compiler/ztests/plans`.

## semantic: a `from` that doesn't use its input is an error

- What: Go reads a constant file, glob or URL again for each input value,
  so with a file `a.json` of two values, `super -c "from a.json" a.json`
  gives four.  A table or a named query drops its input and is read once
  (`from a | from b`), except in the body of an operator, where some are
  internal errors.  Rust rejects a constant `from` with any input: ops
  before it, files on the command line, or the input of the `fork`,
  `switch`, `unnest`, declared operator or scope whose body it starts.  It
  may start the main query, a subquery, a named query or a join's right
  side.  An f-string that isn't constant, and a URL with an HTTP option
  that isn't, are still read for each value.
- Why: the input could only be a count of times to repeat the source,
  which is seldom meant.  A subquery (`unnest [from a.json]`) says so.
- Where: `has_input`, `has_from_parent` and `in_body` in
  `crates/superdb-compiler/src/semantic/op.rs`; checked by
  `ztests/compiler/ztests/from-unused-input.yaml` and
  `ztests/db/ztests/from-unused-input.yaml`.
- Issue: [#4657](https://github.com/superdb/super/issues/4657)

## semantic: column names derived from subqueries are on one line (Go bug)

- What: Go names a column derived from a subquery by formatting the
  subquery with its multi-line operator formatter, so the name has
  indentation and newlines: `select (select 1)` names the column
  "(  select 1\n)", and `select exists (select 1)` names it
  "exists(  select 1\n)".  Rust writes the name on one line with
  single spaces, as it would be typed: `(select 1)`, `[values 1]`,
  `exists (select 1)`, `1 in (select 1)`, `(values 1 | put x:=1)`.
  Nested and piped bodies collapse the same way, and a multi-line SQL
  subquery with joins and group by becomes one line.  Repro:
  `super -f sup -c 'select (select 1)'`.
- Why: a column name with leading spaces and an embedded newline is a
  bug, and SQL users expect `select (select 1)` to work without AS.
  Only the derived name changes: the formatter is a straight port of
  Go's, and the one-line form replaces each newline or indent with a
  space, or with nothing after an opening bracket or before a closing
  one, and spells `exists(` as `exists (`.
- Where: `ast_expr_one_line` in
  `crates/superdb-compiler/src/semantic/sfmt.rs`, used by
  `derive_name_from_expr` in `expr.rs`;
  `ztests/compiler/ztests/plans`; `tests/subquery_names.rs`.
- Also: Go's translator rewrites `cut a` to `cut a:=a` in the AST before
  it names the column, so its name for `values {(values {a:1} | cut a)}`
  is "(  values {a:1}\n  | cut a:=a\n)".  Rust rewrites a copy, and
  names the column as typed, "(values {a:1} | cut a)".  The one-line
  form joins the formatter's lines; a newline decoded in an f-string's
  text stays in the name, as in Go (`values {(values f"x\ny")}`), so
  such a name isn't strictly one line.
- Issue: [#6085](https://github.com/superdb/super/issues/6085)

## semantic: a subquery whose from fails panics (Go bug)

- What: when a subquery's `from` fails (`values (from /a/)`, `values
  [from /a/]`, `where exists (from /a/)`, `values {(from /a/)}`), its
  body is empty, and Go's `isCorrelated` indexes the empty body and
  panics.  Rust reports the from's error, as Go does for `values (from
  /a/ | values 1)`: "cannot use regular expression with from operator
  on local file system".
- Why: a panic on any input is a bug.
- Where: `is_correlated` in
  `crates/superdb-compiler/src/semantic/expr.rs`;
  `ztests/compiler/ztests/plans`.

## semantic: a table's name wins over a declaration in table.column (changed in Rust)

- What: in `let t = (...) select t.id from t`, `t.id` is the table's
  column.  In Go it's the field `id` of the named query `t` run as a
  scalar subquery, which is an error if `t` has more than one value and
  that one value for every row of a join if it doesn't.  The same goes
  for any table that a FROM clause names with an alias or by reading a
  CTE, a named query, or a database table, and for a constant, a type,
  or an operator's parameter, e.g.,
  `const t = 5 select t.id from (values (1)) t(id)`, which is an error
  in Go.  So a SQL subquery's reference to a table of
  an outer query fails to compile ("correlated subqueries not currently
  supported"), as without the declaration, where Go gives the
  declaration's value.  Likewise, `t.id` must be in the GROUP BY clause
  to be selected next to an aggregate.  As in Go, `t.id` is still the
  declaration if the table is only named after a file, and where the SQL
  scope doesn't reach: in a lambda, in an operator's argument, in a
  subquery's pipe operators, and, if `t` is a table of an outer query,
  in a subquery's VALUES or JOIN ON or if the subquery has declarations.
- Why: the errors are quiet (a join on such a column has no rows), and an
  alias is also what PostgreSQL and DuckDB pick over a CTE's or an
  argument's name.  Issues #6971 and #6622.  If the table also has a
  record column `t` with a field `id`, `t.id` is the table's column
  `id`, as in those databases, though it's the record's field if `t`
  isn't declared.
- Where: `Translator::resolve_named_table` in
  `crates/superdb-compiler/src/semantic/scope.rs`; Go's `dottedBaseCase`
  in `compiler/semantic/expr.go`.  The test is
  `compiler/ztests/sql/declared-table-names.yaml`.

## semantic: formatting some operators in a subquery's column name panics (Go bug)

- What: Go's operator formatter has no case for `skip`, `assert`,
  `shapes` and `infer` and panics on them, and it panics formatting a
  bare `count`, whose record is nil.  So naming a column after a
  subquery that uses one panics: `values {(values 1 | skip 1)}`.  Rust
  formats them (`(values 1 | skip 1)`, `(values 1 | count)`).  It also
  formats a pipe join without a condition, and a `:name` metadata
  source, where Go would panic.
- Why: a panic on any input is a bug.
- Where: `Canon::op_inner` and `Canon::fmt_from_item` in
  `crates/superdb-compiler/src/semantic/sfmt.rs`;
  `ztests/compiler/ztests/plans`.

## optimizer: `sort | tail` past the limit of `top` reverses the sort (Go bug)

- What: Go's `replaceSortAndHeadOrTailWithTop` reverses the sort's
  expressions in place for a `tail` before it checks the limit, so when
  the count is over 1048576 and it keeps the `sort` and `tail`, the
  sort's order is reversed: `from 'x.json' | sort a | tail 2000000`
  sorts `a` descending and returns the smallest values.  Rust reverses
  the order only in the `top` that replaces them.
- Why: the query returns the wrong values.
- Where: `replace_sort_and_head_or_tail_with_top` in
  `crates/superdb-compiler/src/optimizer/mod.rs`;
  `ztests/compiler/ztests/plans`.

## optimizer: skip runs in each parallel path (Go bug, fixed in Rust)

- What: Go's `concurrentPath` doesn't end the parallel section at a
  `skip`, as it does at `head`, `tail`, `uniq` and `distinct`, so a
  parallelized scan runs `skip` in each path, each skipping the first
  values of its own share of the input:
  `seq 1 3000 > s.txt; super -s -c 'skip 1023 | count()' s.txt` gives
  1977, 1677, 977 or others from run to run (`super compile -C -dag -O
  -P 4 'from s.txt | skip 1023 | count()'` shows the scatter).  Rust
  ends the section at `skip`, so it runs once on the whole input.
- Why: the query returns the wrong values.
- Where: `concurrent_path` in
  `crates/superdb-compiler/src/optimizer/parallelize.rs`; Go's
  `compiler/optimizer/parallelize.go`.  Checked by
  `order_sensitive_ops_end_the_parallel_section` in
  `crates/superdb-compiler/tests/optimizer_units.rs`;
  `ztests/compiler/ztests/plans`.  Not yet fixed in Go.

## optimizer: a parallel file scan loses the order of its values (Go bug, fixed in Rust)

- What: Go parallelizes a file scan followed by a sort, top or
  aggregate.  Each path takes whichever vectors come next, so values
  with equal sort keys come out of `sort` in an order that varies from
  run to run, though the book says that `sort` is stable; `top` keeps
  different ties, and `any` returns different values.  Rust
  parallelizes a file scan only if it's unordered, i.e., the order of
  its values can't change the query's results (see "optimizer: an
  unordered scan changes the results of head, tail, uniq, distinct and
  sort").
- Why: sort is documented as stable.
- Where: `parallelize_seq` in
  `crates/superdb-compiler/src/optimizer/parallelize.rs`; Go's
  `compiler/optimizer/parallelize.go`.  Checked by
  `ordered_file_scans_are_not_parallelized` in
  `crates/superdb-compiler/tests/optimizer_units.rs`.  Not fixed in Go.

## resolve: a union of refs keeps unresolved members in its type (Go bug, fixed in Rust)

- What: Go's resolve works a vector at a time and replaces each ref type
  in a union by walking the union's values, but a container's element
  type is built from the members its vector holds, so members with no
  values in the vector survive unresolved, refs included.  In a database
  with users and msgs tables, `values [7::ref(<users>,int64)::(ref(<msgs>,string)|ref(<users>,int64))]
  | values resolve(this)` gives `[{id:7,name:"ann"}]::[ref(<msgs>,string)|{id:int64,name:string}]`
  in Go, with a ref type left in a resolved value's type (and
  `[int64|{id:int64,name:string}]` for an `int64|ref` element).  Rust
  resolves a value at a time, so each resolved value has the types of
  its own elements: `[{id:7,name:"ann"}]`.
- Why: resolve's result shouldn't have ref types it resolved, and its
  types shouldn't depend on which values share a batch.
- Where: `crates/superdb-runtime/src/expr/resolve.rs` (its doc comment
  explains the value-at-a-time choice); Go's `runtime/op/resolve.go`.
  Not fixed in Go (frozen).

## optimizer: volatile calls in a user-defined function are dropped or repeated (Go bug, fixed in Rust)

- What: Go's `function.IsVolatile` lists only built-ins, so the
  optimizer treats a call to a user-defined function as not volatile
  even when its body calls uuid, now, put or another volatile built-in.
  Merging values operators then calls it once per use of its field,
  lifting a filter past it calls it again, and removing an unused field
  skips it: `fn f(): uuid() values 1,2 | values {u:f()} | values
  {a:u,b:u} | values a==b` gives false (true with `uuid()` inline), `fn
  f(): now() values 1,2 | values {u:f()} | where u==u | count()` gives
  0, and in a database `fn p(x): put(users, x) values {id:20,name:"z"} |
  values {r:p(this), k:1} | values k` never puts the row.  Rust treats a
  call to a function whose body calls a volatile built-in, directly or
  through other functions (recursion included), as volatile wherever the
  optimizer checks volatility, so these give true, 2, and a put row.
- Why: dropping a put loses data, and repeating uuid or now changes
  results; inline, the same calls are kept.
- Where: `Volatile` in `crates/superdb-compiler/src/optimizer/deadfields.rs`
  (used by dead-field removal, `lift_filter_ops` and `merge_values_ops`
  in `optimizer/mod.rs`); `crates/super/tests/volatile_udf.rs`.  The join
  filter pushdown already keeps any user-defined call after the join.
  Not fixed in Go (frozen).

## optimizer: a filter on a join input of one operator panics (Go bug)

- What: Go's `liftFilterIntoJoin` moves a filter that refers to one
  side of a join into that side's path by calling itself on the path,
  which indexes the path's second operator, so it panics when the path
  has only one: `from 'a.json' | join (from 'b.json') on left.x=right.y
  | where left.x==left.y`.  A path whose first two operators aren't a
  fork and a join leaves the filter where it is, so Rust does that for a
  path of one operator too, and the join filter pushdown that follows
  (Go's `joinFilterPullup`) then pushes the filter into the join's input,
  as it does for a filter on a longer path.  (Go also panics on a fork of
  other than two paths before a join, which the semantic pass doesn't
  make; Rust leaves the filter.)
- Why: a panic on any input is a bug.
- Where: `lift_filter_into_join` in
  `crates/superdb-compiler/src/optimizer/join.rs`;
  `ztests/compiler/ztests/plans`.

## optimizer: a filter on `this` after a join panics (Go bug)

- What: Go's `firstThisPathComponent` indexes the first element of each
  `this` path in a join's filter, so a bare `this` panics:
  `from 'a.json' | values this | join (from 'b.json' | values this) on
  left.x=right.y | where this==this`.  Rust treats a bare `this` as
  referring to neither side, so the filter stays after the join.
- Why: a panic on any input is a bug.
- Where: `first_this_path_component` in
  `crates/superdb-compiler/src/optimizer/join.rs`;
  `ztests/compiler/ztests/plans`.

## optimizer: projections are sorted

- What: Go builds the projections of a scan's pushdown (and of its
  filters and type assertions) from a map, so their order changes from
  run to run.  Rust's are sorted.
- Why: a DAG should be deterministic.
- Where: `Demand` (BTreeMap) in
  `crates/superdb-compiler/src/optimizer/demand.rs` and
  `projection_tree.rs`.

## optimizer: put and rename over projected scans (Go bug, fixed in Rust)

- What: put wraps a value that isn't a record in an error, and rename
  wraps a record whose field it renames to is already there, but Go's
  demand analysis asks the scan only for the fields the rest of the
  query needs.
  - On BSUP, `put x:=1 | values x` gives
    `error({message:"put: not a record",on:null})` for every record:
    with no field needed the reader gives nulls.  `{"t":0,"q":1}` and
    `[{"y":"s"}]` through `put t:=1 | count() by t` give one error
    group of count 2.
  - On JSON and SUP input (whose Go readers project into arrays), the
    error is `on:[{}]` where it should be `on:[{y:"s"}]`.
  - `put t:=typeof(this) | count() by t` over BSUP with an array
    panics ("data of type-only vector ... bad demand analysis").
  - `rename x:=t | values x` over `{t:1,x:2}` in BSUP gives `1`, not
    the duplicate-field error, as `x` isn't loaded.  So does a rename
    to a nested path (`rename a.y:=a.x`).
  - `put y.y:=1 | values typeof(y)` over `{y:map{"x":2}}` in BSUP puts
    into a new record, not into the map, which isn't loaded.
- Why: Rust's demand has a guard (`Demand::Guarded`), which Go doesn't:
  the scan loads all of a value that isn't a record (for put, and for
  each value a put's path goes through), or all of a record that may
  have a path a rename renames to, and otherwise only what the query
  needs.
  - The guard's paths are rewritten through the puts and renames
    upstream of it: through a put, a path through an LHS goes to its
    RHS only (every RHS reads the input); through a rename, back
    through its assignments last to first.  The field each rename of
    several renames to is checked for where the renames before it
    put it (e.g., `rename y:=a, y:=b` over `{a:1,t:2}`).
  - After a join, a path through one side's alias needs all of the
    other side too, as the error wraps the whole joined record (Go
    has the same hole with `rename right.x:=right.t`).
  - Put and rename give a value for each value, so when nothing reads
    their output (e.g., `rename a:=t | count()`, or through `values` of
    paths, `rename a:=t | values a | count()`) they need no guard.
    This is decided beside the demand, which stays Go's.
  - Where a guard needs no data, the projection's nodes for fields the
    records lack are dropped, so the loader doesn't give them as
    missing fields (which a rename from them, or a later rename to the
    same field, would collide with), also under a guard below (a put's
    into the record) and in each record member of a union.
  - The DAG carries the guards in `Pushdown::guard_projection`, which
    isn't marshaled, so the DAG and `-C` output are Go's.
  - A guarded projection is `Projection::is_all` to code that doesn't
    resolve guards, so such a reader loads the value whole: slower but
    correct.  The BSUP loader resolves guards from its shadows (and a
    union or option that needs all of a member's values loads all of
    its own).  The Parquet reader resolves them for its rows' record
    type.  The JSON vector builder checks each value before building
    it, skipping what no guard looks at (for put's usual guard, only
    the value's first byte; for rename's, first a search of its bytes
    for the quoted names), and builds the whole value if a guard
    fires.  Arrays pass through these checks, so a value in an array
    may be built whole when it didn't need to be.
  - Records that need no field come out as empty records, as cheap as
    the nulls they replace.
  - A named type keeps its name under a guard when its values are
    loaded whole, and superfused values for which no guard fires are
    projected as without a guard (so a type-only consumer sees their
    own types).
- Where: `crates/superdb-compiler/src/optimizer/demand.rs` (`Guarded`,
  `map_has`, and `guard_paths`) and `demand_analysis.rs` (the `PutOp`
  and `RenameOp` cases, `put_guards` and `rename_guards`);
  `crates/superdb-vector/src/projection.rs` (`Guard`,
  `insert_guard` and `resolve_guard`); `crates/superdb-vector/src/loader.rs`
  (`project`, `guard_needs_all` and `prune_absent`);
  `crates/superdb-sio/src/parquetio/reader.rs` (`Reader::open`);
  `crates/superdb-sio/src/jsonio/vector.rs` (`Guards`).
  Tested by `crates/super/tests/put_demand.rs`, which compares each
  query over BSUP, Parquet, SUP and JSON with the query through
  `values this`, on fixed cases and on random puts and renames, and by
  the `guards` test in `jsonio/vector.rs`.  Not fixed in Go.

## optimizer: putting a field loses the type of its record (Go bug, fixed in Rust)

- What: Go's `demand.Delete` drops a field whose demand becomes
  types-only, even where its parent needs keys, where that means the
  field isn't needed.  So `put a.z:=t | values typeof(a)` doesn't load
  `a`, and over `{t:5,a:{x:1}}` in BSUP gives `<{z:int64}>` where it
  should be `<{x:int64,z:int64}>`.
- Why: a types-only field is dropped only where its parent needs types,
  which imply it.
- Where: `delete` in `crates/superdb-compiler/src/optimizer/demand.rs`;
  tested by `put_and_rename_over_mixed_values` in
  `crates/super/tests/put_demand.rs`.  Not fixed in Go.

## optimizer: a put's later LHS drops an earlier RHS's field (Go bug, fixed in Rust)

- What: put evaluates every RHS on its input before it assigns any,
  but Go's `demandForAssignments` deletes each LHS from the demand
  after adding the RHSs before it.  So `put x:=y, y:=z | values x`
  over `{y:1,z:2}` in BSUP doesn't load `y` and gives an error ("no such field y")
  where it should give `1`; so does
  `put b:=typeof(t), t:=1 | values b`.
- Why: put's demand deletes every LHS before it adds any RHS's demand
  (`demand_for_put`).  Rename's assignments do apply one after
  another, so its demand is still Go's.
- Also: Go's put merges an RHS that's a record expression into the
  field (`put y:={z:1}` over `{y:{b:1}}` gives `{y:{b:1,z:1}}`, as
  its ztest `op/put-map.yaml` expects), but its demand analysis
  deletes the field's demand as for any LHS, so over BSUP it gives
  `{y:{z:1}}`.  Here such an LHS needs all of the field (a map's keys
  are data even for `values typeof(a)`).  (put.md reads as a
  replacement; the runtime is Go's.)
- Where: `demand_for_put` in
  `crates/superdb-compiler/src/optimizer/demand_analysis.rs`; tested by
  `put_assignments_read_the_input` and
  `put_of_a_record_merges_into_the_field` in
  `crates/super/tests/put_demand.rs`.
  Not fixed in Go.

## parquetio: a scalar column on a projected path isn't read (Go bug, fixed in Rust)

- What: Go's `columnIndexes` reads the leaf columns under each
  projected path, but not a leaf on one: for the path `x.y` and a
  scalar column `x`, it reads nothing for `x`.  With another column
  projected too, `values {x:x.y, a}` gives `{x:error("no such field
  x"),a:2}` where it should give `{x:error("cannot access field 'y' of
  int64"),a:2}`.  (Alone, nothing is projected and all is read.)
  Likewise a path through a list (`y.t` for a list column `y`, whose
  leaf is `y.list.element`) matches no leaf, so `{x:1,y:[1,2]}` with
  `put k:=x | values y.t` gives "no such field y".
- Why: a leaf on a path is the value there, so it's read; a path that
  matches no leaf reads all of its top-level field.
- Where: `column_mask` in `crates/superdb-sio/src/parquetio/reader.rs`;
  tested by `put_and_rename_over_parquet` and
  `parquet_path_through_a_list` in `crates/super/tests/put_demand.rs`.
  Not fixed in Go.

## BSUP loader: a projected union member that's a union (Go bug, fixed in Rust)

- What: a projection of fields drops the name of a named type, since
  it may change the type; for a named union (e.g., `N2=int64|string`)
  that's a member of a union (a fused `a:N2|missing`), the member is
  then a union, which the loader rejects: `cut a.t` over a fused
  `{a:8::N2,t:1}`, `{x:1}` fails with "union member is a union" (Go
  panics), where through `values this` it gives rows.
- Why: such a member's members become the union's (`flatten_unions`,
  then `merge_same_types`).
- Where: `project_union` in `crates/superdb-vector/src/loader.rs`;
  tested by `projected_named_union_member` in
  `crates/super/tests/put_demand.rs`.  Not fixed in Go.

## demand: a type-only projection of a map has no keys (Go bug, fixed in Rust)

- What: Go projects a map for its type only with no data, so a key lookup
  in it fails: `{b:map{"b":5}}` with `put a:=typeof(this) | values
  typeof(b.b)` gives `<error(string)>` where through `values this` it
  gives `<int64>` (`typeof(this)` makes the scan's projection type-only).
- Why: the demand keeps a path that goes through a value whose type is
  needed (here `b.b`), and the scan loads a map whole where a path goes
  through it.  So `typeof(this)` alone still loads no maps (except those
  with super types in their keys or values, whose types depend on the
  data).  Drop, put and rename are such paths too, since the type of a map
  may depend on its data once a key is gone: e.g., `drop m.b | values
  typeof(m)` over `{m:map{"a":<int64>::(type|int64)}}` and
  `{m:map{"b":2::(type|int64)}}` gives `<map{string:type}>`.
- Where: `TypeNeed` in `crates/superdb-vector/src/projection.rs` and
  `Shadow::Map` in `project_shadow` in `crates/superdb-vector/src/loader.rs`;
  tested by `types_through_a_map` and `types_after_changing_a_map` in
  `crates/super/tests/type_demand.rs`.

## optimizer: typeof, kind and is load only the types they need

- What: `typeof(a)`, `kind(a)` and `supertypeof(a)` need only the shallow
  type of `a`, for which a scan doesn't load the tags of unions and
  options, and `is(a, <T>)` needs only types.  Go has this in
  superdb/super#7852 (commit ba5d7c51d), which `port/SUPER_PIN` doesn't
  include, so the pinned Go's scan for `is` loads all of the data.
  `super compile -C -O` shows a shallow type as `shallowtypeof(a)`.
- The Rust differs from ba5d7c51d:
  - The DAG lists a shallow path in `type_projection` as before.  How
    much of each type is needed is in `type_paths`, which is Rust only
    and isn't marshaled, where Go lists a shallow path only in a
    marshaled field, `shallow_type_projection`.  A DAG without
    `type_paths` loads more than is needed.
  - A type stays shallow where some data in the value is needed too: for
    `typeof(this), a%2`, only the types of the fields other than `a`.
    (`-C` shows it as `typeof(this)`.)
  - `fuse(a)` and `superfuse(a)` need only the shallow type too, since
    they use what `typeof` gives.
- Bugs in ba5d7c51d that aren't in Rust.  In each case the result over
  BSUP is wrong where through `values this` it's right:
  - A union or an option with a super type in it: `typeof` gives the type
    of the defused member, so the tags are needed.  `values typeof(u)`
    over `{u:super(1::(int64|string),<int64>)::(super(int64|string)|null)}`
    panics ("vector.Any is *vector.TypeOnly, not *vector.Union").
  - A union with missing, as fuse makes for a field some records lack: a
    path to it gives the missing values as missing.  Over the output of
    `fuse` for `{a:1} {a:1,d:{c:1}}`, `values typeof(d)` gives
    `<missing|{c:int64}>` for the first record rather than
    `<error(string)>`.
  - `is` over an array, set or map in a super value, whose elements are
    downcast: `values is(s,<[int64]>)` over
    `{s:super([1]::[int64|string],<[int64]>)}` gives false.  Before
    ba5d7c51d only `typeof(under(s))` had this bug.
  - `is` over an `any` value, which is decoded: `values is(x,<int64>)`
    over `{x:1::any}` panics.  So did `typeof(under(x))` before, and
    `kind(x)` where another value of `x` is a type value.
  - `is` through a map: see the entry above.
  - Drop, put and rename defuse the values they pass through, so they
    need the data of any super value in them, including one that an
    operator upstream needs only for its type.  Over `{a:1,b:1::any}`,
    `put a:=1 | values typeof(b)`, `distinct typeof(b) | put a:=2 |
    values a`, `where kind(b)=="primitive" | drop a | count()` and `switch
    case typeof(b)==<int64> ( put a:=2 ) default ( pass ) | values a`
    panic in the pinned Go, as they did in Rust.  (In the `where`, the
    scan passed on the vector it had loaded for the filter.)
- What a type still needs data for:
  - Under, `is`, drop, put and rename downcast a super value, so its data
    is loaded, other than that of primitive values.  An empty array has
    subtype `[none]`, so even the type of an `[int64]` depends on its
    data.  The type of an `any` value is known from its subtype, but
    defusing decodes the value.
  - An array, set or map with a super type in it needs its data even for
    `typeof`, unless it's in a super value.
  - `typeof` defuses an option of super values, so it loads their data.
    (Superfuse puts the super type outside the option.)
- Drop may leave the members of a union the same type, whose vectors are
  then merged, which panicked in Rust where the scan had loaded only
  their types (`drop a.b | values typeof(a)` over
  `{a:{b:1,c:"p"}::({b:int64,c:string}|{c:string})}` and a record of the
  other member).  Merging them now gives a type-only vector.
- A path into an error gives the error, so it needs the error's data.
  Where a rename's guard dropped the paths that no record has, Rust
  loaded only its type and panicked: `rename b.z:=b.c | values
  {x:typeof(c),y:c.d}` over the output of `fuse` for `{b:{c:1},c:{a:1}}
  {b:{c:1},c:error(1)}`.
- Where: `Demand::Types` in
  `crates/superdb-compiler/src/optimizer/demand.rs`, `type_demand` in
  `demand_analysis.rs`, `TypeNeed` in
  `crates/superdb-vector/src/projection.rs`, `project_shadow` in
  `crates/superdb-vector/src/loader.rs`, and `TypedBuilder` in
  `crates/superdb-vector/src/vbuild.rs`.  Tested by
  `crates/super/tests/type_demand.rs`, which compares each query with the
  query through `values this` on fixed and random cases, and by
  `compiler/ztests/pushdown-types.yaml`,
  `bsup/loader/ztests/type-only-shallow.yaml` and
  `bsup/loader/ztests/type-only-defuse.yaml`.  `data_loaded_for_types`
  checks how much data queries load.

## semantic: a filter on the row of a ref is a semi-join

- What: `where p(deref(r))` runs as `where r in [from T | where p(this) |
  values key]`.  Go has this in superdb/super#7832 (commit 102bc6992), which
  wasn't merged and which `port/SUPER_PIN` doesn't include, so the pinned
  Go looks up each ref and only its plans differ.
- Bugs in 102bc6992 that aren't in Rust.  In each case the filter's result
  may not be what `values {v:this,p:p(deref(r))} | where p | values v` gives:
  - A ref type doesn't rule out a null (e.g., one cast from a value whose
    type isn't known), so `deref(x::ref(T,string)) is null` loses the nulls.
    Rust also requires that the predicate not be true for a null.
  - `is_error(resolve(r)) and (deref(r)?.x ?? 1)==1` loses dangling refs.
    Go tries a none for both calls and an error for both, but a dangling
    ref gives a none for `deref` and an error for `resolve`.
  - `typeof(resolve(r))==<error({message:string,on:ref(T,string)})>`, which
    is true for a dangling ref, finds none.  This and other tests that tell
    one error from another may be true for some errors and not for the one
    Go tries.  Rust doesn't rewrite a predicate with `under`, `typeof`,
    `supertypeof`, `is`, `match`, a type assertion, or a row inside a
    container.
  - A key of a named type matches a ref to its underlying type in `deref`,
    and Go's semi-join drops it.
  - Rows that the query loads into the table with `load` are seen by a later
    `deref` and not by the semi-join.  Rust uses `deref` for a table that
    the query loads into, as Go does for one that it puts into.
  - `uuid` and `now` in the predicate are called for the rows of the table
    rather than for the refs.  Rust doesn't rewrite a predicate that calls
    a volatile function, even in the body of a user-defined function.
  - A recursive function in the predicate may never seem to finish, on the
    values Go tries when it compiles the query or on a row that no ref refers
    to.  Rust doesn't rewrite a predicate that calls one, or whose calls come
    to more than 100 with those in the bodies of the functions.
  - The semi-join keeps a ref whose row `deref` doesn't find because the path
    to its key goes through a union, an option, a super type, an `any` or a
    map (e.g., the key `a.b` in `{a:{b:"a"},x:1},{a:5,x:1} | fuse`).  Rust
    rewrites a filter only if all the values on the path are records.
  - The semi-join scans the table at the commit found when the query is
    compiled and `deref` reads it at the head of main when it first runs, so
    with a commit in between, `where deref(r)?.x==1 | values deref(r)` may
    give a row with another `x`.  In Rust, `deref` and `resolve` read a table
    that a semi-join scans at its commit (`Main::ref_commits` in the DAG,
    which isn't marshaled), and a query uses one commit of a branch even if
    the branch moves while the query is compiled.
- Rust doesn't rewrite a filter on refs whose key type `in` has no hash set
  for (e.g., a uuid, a float, an IP address or a record), where Go's searches
  every key for each ref.
- Adjacent `where`s that test the same ref make one semi-join, where Go's
  make one each.
- Go's semi-join always scans the table, which can take several times as long
  as looking up a few refs.  Rust's DAG has both forms (`SemiJoinExpr`, shown
  as `semijoin(p(deref(r)), r in ...)`), and the filter looks up the rows of
  its refs until that would cost more than a scan, going by the size of the
  table's data (see `SCAN_BYTES` in `crates/superdb-db/src/ops/lookup.rs`).
- If the scan fails (e.g., part of the table's data is damaged), Rust's filter
  looks up the refs, so it keeps those whose rows can still be read, as it
  would if it weren't rewritten.
- To look up many keys, a lookup sorts those of each type that zone maps bound
  and searches them for each frame's range, where Go compares each key with
  the bounds of each frame.
- Go's scan of the table evaluates `this["x"]`, which prunes nothing and
  loads every field.  Rust's evaluates `x`.
- Where: `crates/superdb-compiler/src/semantic/semijoin.rs`,
  `SemiJoinExpr` in `sem.rs`, and `crates/superdb-runtime/src/expr/semijoin.rs`.
  Tested by `db/ztests/semi-join.yaml`,
  `db/ztests/semi-join-results.yaml`, `crates/super/tests/semi_join.rs`,
  which compares random filters with ones that aren't rewritten, and
  `crates/superdb-db/tests/ref_commits.rs`.

## compiler and runtime: regexps are parsed by a port of Go's `regexp/syntax`

- What: patterns are parsed as Go 1.27's
  `syntax.Parse(pattern, syntax.Perl)` and `Simplify` do (which factor
  alternations and merge literals), by one parser that the optimizer
  uses to see which are literals or have literal prefixes, the
  semantic pass to accept and reject what Go's `regexp.Compile` does,
  with Go's errors, and the runtime to translate a pattern for the
  regex crates' engine.  `\p{...}` classes and the simple case
  folding come from Go 1.27's own Unicode tables (Unicode 17.0),
  generated by `crates/superdb-regexp/gen/unicode`, not from
  `regex_syntax`, whose Unicode version is older.  This isn't a
  divergence in behavior: it is how the port matches Go.
- Why: the rewrites and the errors must match Go's, and Rust's regex
  crates shape and validate a pattern differently (e.g., they accept
  `a**` and reject `\Qa.b\E`).
- Where: `crates/superdb-regexp/src/syntax.rs` and its `unicode`
  tables; `crates/superdb-regexp/tests/goregexp.rs` compares its trees
  (classes exactly) and errors with Go's, and `tests/gomatch.rs` the
  matches.

## runtime: a SUP read error discards its batch's earlier values (Go bug, fixed in Rust)

- What: when a SUP input fails to parse, Go's file scan returns the
  error and none of the values before it in the same batch of 100
  (`sbuf.puller.Pull` returns `nil, err`):
  `printf '{x:1}\n{x:2}\n{x:' | super -s -dynamic -c pass -` prints only
  `stdio:stdin: EOF`.  The Rust runtime returns `{x:1}` and `{x:2}`,
  then the error.  (Without `-dynamic`, the static compile reads the
  input first and fails with the same error, so no values are read.)
  So does a read error, as a body cut short (`{a:1}\n{a:2` with
  `Content-Length: 100`) or a gzip stream with a bad checksum: Go prints
  only the error, Rust `{a:1}` and then the error.
- Why: as for jsonio above: the values before an error are good, and
  the other readers return them.
- Where: `ValuesReader` in `crates/superdb-runtime/src/exec.rs`; Go's
  `sbuf/batch.go`.  Not yet fixed in Go.

## runtime: merge deadlocks on a diamond DAG (Go bug, fixed in Rust)

- What: when a fork's branches meet again at a merge and the branches
  carry different values, Go hangs:
  `seq 1 200000 | sed 's/.*/{x:&}/' | super -s -c 'fork (where x>=150000) (where x<150000) | merge x' -`
  never returns, nor with the branches swapped.
  The fork's router sends each batch to its branches in turn over
  unbuffered channels.  The merge holds one branch's batch while it
  waits for the other branch's first batch, so that branch's goroutine
  stops pulling, and the router blocks sending it the next batch before
  it reaches the other branch, which is waiting for it.  Rust returns
  the 200,000 values in order.
  Branches that carry the same values can hang too: with
  `{ts:1}`, `{ts:2}`, ... up to `{ts:100000}` as input,
  `fork (pass) (pass) | merge this` stops in Go after about 131,000 of
  the 200,000 values.  Rust returns them all.
- Why: a hang is a bug.  Joins don't hang this way: `pullRace` reads
  both parents concurrently into unbounded buffers until one ends
  (`fork (pass) (pass) | join on left.x=right.x` completes on 200000
  records, buffering them all).
- How: the parents' threads still hand over one batch at a time, as in
  Go, but while the merge waits for one parent it also takes what the
  others send and queues it, so no branch waits on the merge while the
  merge waits on another.  The output is Go's: it doesn't depend on
  scheduling.
- Cost: the merge queues whatever its other parents send while it
  waits for one, whether or not they share a fork.  It doesn't read
  ahead otherwise: when it isn't waiting, its parents wait for it, so a
  slow consumer of the merge doesn't make it buffer.  On a diamond the
  queueing is what avoids the hang (here, the first branch's batches
  until the second's first arrives).  But with independent parents
  where the one it waits for is slow, as in
  `fork (from a | where rare) (from b) | merge x`, it queues the fast
  parent's batches until the slow one sends, up to all of `b` (797 MB
  for 100,000 batches of 1,000 ints), where Go holds one batch per
  parent.  Queueing only for parents that share a fork (rungen knows
  which do) would remove that cost; not done yet.
- Also: in Go, an error from passing done upstream would hang the
  merge, since the parent's goroutine waits to send the error while the
  merge waits to wake it (found by reading `merge.go`; not reproduced
  from the command line).  Rust returns the error from the next pull.
- Where: `crates/superdb-runtime/src/op/merge.rs` (`Merge::next_msg`);
  tests `diamond` and `error_on_done` there and `diamond` in
  `tests/fanout.rs`.  Not yet fixed in Go.
- Issue: [#5285](https://github.com/superdb/super/issues/5285)

## runtime: a combine pulled after done hangs or leaks the old stream (Go bug, fixed in Rust)

- What: a pipeline that's pulled again after done (as a subquery's is,
  once per value) goes wrong when a combine joins the paths of a fork or
  switch before the done:
  `super -s -c 'values [1,2],[3,4] | values [unnest this | fork (pass) (pass) | head 1]'`
  hangs, and with `head 3` the second value is `[]` rather than three of
  3, 4, 3, 4.
  `super -s -c 'values [1,2,5],[3,4,6] | values [unnest this | switch case this>1 ( pass ) case this<=1 ( pass ) | head 1]'`
  hangs on some runs and on others gives `[1]` and `[2]`, a value of
  the first stream in the second.  After done, Go's combine neither
  waits for its parents to stop nor resets its count of parents at the
  end of the stream, and what they sent before done (data or end of
  stream) is still in its channel for the next stream.  The merge
  versions (`... | merge this | head 2`) are right.
- Why: wrong results and hangs.
- How: on done, each of the combine's parents passes done upstream
  (unless its stream has ended), acknowledges, and waits to resume; the
  combine discards what they send until every parent has acknowledged,
  keeping only an error from passing done, which the next pull returns.
  The next pull then starts a new stream on every parent.
- Where: `crates/superdb-runtime/src/op/combine.rs`; tests
  `done_then_next_stream` there, `head_after_fork` in `op/fork.rs` and
  `head_after_switch` in `op/switch.rs`.  (The Rust runtime doesn't run
  subqueries yet, so these repros aren't ztests.)  Not yet fixed in Go.

## runtime: done after EOS or head 0 in a branch hangs a fork or switch (Go bug, fixed in Rust)

- What: with input `{x:1} {x:2} {x:3}`, each of these hangs in Go:
  - `fork (pass) (count() | head 1) | count()` (Rust: 4)
  - `fork (pass) (summarize c:=count() by y | head 1) | count()` (4)
  - `fork (pass) (count() | head 1) | merge this` (`3 {x:1} {x:2} {x:3}`)
  - `switch case x>1 (pass) default (count() | head 1) | count()` (3)
  - `fork (pass) (head 0)`, and with `| count()` or `| merge x` after it.

  In the first four, `head` passes done to an aggregate that has seen
  its parent's EOS, and the aggregate passes it on to its route.  By
  then the router has started the next stream and waits to send to
  another route, whose consumer has finished and doesn't pull, so it
  never takes the done.  In the last, `head 0` returns EOS without
  pulling or passing done, so the router waits for that route forever.
- Why: a hang is a bug.
- How: a route that last returned EOS treats done as a no-op (between
  streams there's nothing to stop, as a combine's parents already
  treat it), and `head 0` passes done upstream before it returns EOS.
  (Aggregates still pass done after their parent's EOS; the route
  ignores it.)
- Where: `crates/superdb-runtime/src/op/{router,head}.rs`; tests
  `done_after_eos` and `head_zero_branch` in `op/fork.rs` and
  `go_hangs` in `tests/fanout.rs`.  Not yet fixed in Go.

## runtime: fork and switch nesting is bounded by threads

- What: Go runs each fork's router, each combine's parent and each
  merge's parent on a goroutine; Rust on a thread (PORT.md, "Runtime
  design").  A process has a bounded number of threads (4,096 on
  macOS).  Each level of `fork (fork (...) (pass)) (pass)` takes two:
  its router, and a parent of the one combine that all the levels'
  exits flatten into.  So on macOS these nest about 2,045 deep (2,040
  run, 2,047 fail).  When each level has a combine of its own, as in
  `fork (fork (...) (pass) | pass) (pass)`, a level takes three (the
  router and the combine's two parents), and the limit is about 1,300.
  Deeper, the query fails with an error like `starting a combine
  thread: Resource temporarily unavailable (os error 35)` or `starting
  a router thread: ...`.  Go runs them up to the parser's limit (about
  5,000 levels in parentheses).
- Why: one thread per goroutine is the design, and no real query nests
  forks that deeply.  Building and dropping a DAG nested to the parser's
  limit is stack-safe, and a query that can't get its threads fails
  cleanly.
- Also: when a router's thread can't start, each of its routes returns
  that error, so the query's error says what failed.
- Where: `crates/superdb-runtime/src/op/{router,combine,merge}.rs`;
  tests `nested_forks_run` and `nested_forks_build` in
  `tests/fanout.rs`, `tests/fanout_threads.rs`, and `spawn_fails` in
  `op/fork.rs`.

## functions: panics on arguments of named types (Go bug)

- What: several functions read their arguments with `vector.IntValue`,
  `StringValue`, `TypeValueValue` or `NetValue`, which panic on a
  vector of a named type, or assert a vector type a named one hides.
  - `super -s -c "type t=type values is(1, <int64>::t)"` panics; Rust
    gives `true`.
  - `super -s -c 'type s=string values named_type("x"::s, <int64>)'`
    panics; Rust gives `<x>`.
  - grok on `{p:"%{INT:i}"::n, s:"1"::n}` with `type n=string` panics;
    Rust gives `{i:"1"}`.
  - cidr_match on a net of a named type (`type nt=net`) panics; Rust
    gives the match.
  - defuse of `{a:[1::(int64|string)]::foo}` with
    `type foo=[int64|string]` panics ("interface conversion:
    vector.Any is *vector.Named, not *vector.Array"); Rust treats a
    named record, array, set or map as a barrier and returns the value.
    A named union is defused as in Go, which drops the name: on
    `{a:1::nu}` with `type nu=int64|string`, both give `{a:1}`.
- Why: a panic is a bug.  Rust reads these through helpers that look
  through named vectors.
- Where: `crates/superdb-runtime/src/expr/function/` (`types.rs`
  `type_at`/`str_at`, `grok.rs`, `math/network.rs`) and
  `expr/defuse.rs`; Go's `runtime/expr/function` and
  `runtime/expr/defuse.go`.  Not yet fixed in Go.

## functions: other panics and stack overflows (Go bug)

- What, each fixed in Rust:
  - `super -s -c 'values regexp("", "abc")'` and
    `values regexp_replace("abc", "", "-")` panic (the cached pattern
    starts as "" with no compiled regexp).  Rust gives `[""]` and
    `"-a-b-c-"`.
  - `super -s -c 'values network_of(10.1.2.3, 8::uint8)'` panics in
    `vector.IntValue`.  Rust gives `10.0.0.0/8`.
  - `super -s -c 'values cast(none, <missing>)'` panics.  Rust gives
    `error({message:"cannot cast to missing",on:none})`.
  - `super -s -c 'values defuse([]::[int64|string])'` overflows the
    stack (read from a file, it panics with index out of range [-1]).
    Rust gives `[]`.
  - Casting to a recursive type recurses forever in `HasError`:
    `echo '[{a:1,next:null},1]' | super -s -c 'type list={a:int64,next:list|null} values cast(this,<option([list])>)' -`.
    Rust gives the list with an error element.
  - upcast recurses forever on a nested named union: with
    `type u=int64|{a:int64}` and input `{x:{a:1}::u}`,
    `values upcast(this, <{x:{a:int64,b?:int64}}>)`.  Rust returns the
    "upcast: value not a subtype of ..." error.
  - unflatten panics when array elements are options and an index is
    missing: `values unflatten([{path:[1],value:some(1)}])`.  Rust
    gives `[none::int64,some(1)]`.
  - grok patterns that refer to each other expand exponentially (48
    definitions each `%{Pi-1}%{Pi-1}` exhaust memory).  Rust memoizes
    the expansion and caps it at 4 MB with grok's "expression too
    large" error.
  - sum_type panics where `MustLookupTypeUnion` fails; Rust returns a
    wrapped error.
  - keys and values on an empty map view assert a `*vector.Map` that
    `PushViewOrConst` returned as Empty (found by reading; no query
    repro).
- Why: a panic or a hang is a bug.
- Where: `crates/superdb-runtime/src/expr/function/` and
  `expr/cast/`, `expr/defuse.rs`; Go's `runtime/expr/function`,
  `runtime/expr/cast`, `runtime/expr/defuse.go`.  Not yet fixed in Go.

## functions: wrong results (Go bug)

- What, each fixed in Rust:
  - Casts to ip, net and type ignore a view's index, giving the whole
    underlying vector:
    `printf '{k:1,a:1.1.1.1}\n{k:2,a:2.2.2.2}\n{k:3,a:3.3.3.3}\n' | super -s -c 'where k!=1 | values a::ip' -`
    prints three values.  Rust prints the two selected.
  - strftime merges adjacent conversions and text into one Go layout:
    `values strftime('_%e', 2024-03-05T00:00:00Z)` gives `" 65"`
    (the year-day); Rust gives `"_ 5"`.  Also `'%Y_%e'` and `'_%v'`.
  - `values abs(-128::int8)` gives `128::int8`, which is out of range
    (its BSUP doesn't read back).  Rust returns the value unchanged, as
    Go does for int64's minimum.
  - parse_sup reuses one reader, keeping text buffered from earlier
    strings: inputs `"1 2"`, `"3"`, `""` give `1`, an "unexpected EOF"
    error on `"3"`, and `23`.  Rust gives `1`, `3`, `null`.
    Issue: [#6234](https://github.com/superdb/super/issues/6234)
  - defuse and superdefuse drop every map entry when the keys have one
    type and the values several (`SubsetOfList` leaves the offsets
    zero): on `map{"a":1::(int64|string),"b":"x"::(int64|string)}`,
    `values defuse(this)` gives `map{}`.  Rust keeps the entries.
  - downcast gives one result per element instead of per list when
    every element fails: on rows `[1::(int64|string),2::(int64|string)]`
    (twice) and `[]::[int64|string]`, `values downcast(this, <[string]>)`
    gives four errors for three rows.  Rust gives one error per list
    and `[]` for the empty one.
  - downcast puts an error inside an option: on `{x?:"a"::(int64|string)}`,
    `values downcast(this, <{x?:int64}>)` prints a garbage integer.
    Rust returns the error.  With a union in the option the same bug
    panics: `printf '{a?:"z"}\n' | super -s -c 'values downcast(this,<{a?:int64|bytes}>)' -`
    gives "panic: invalid union tag" (in the SUP formatter, from
    `TypeUnion.Untag`).  Rust returns
    `error({message:"downcast: invalid subtype int64|bytes",on:"z"})`,
    as Go does for `{a:"z"}`.
  - search skips a view's index on error and option vectors, which
    would give a result of the wrong length (found by reading).
  - grep with a pattern that is a literal containing a surrogate
    escape searches for U+FFFD: the regexp matcher's literal fast path
    (`expr.ParseLiteral`) skips literals holding U+FFFD but not ones
    holding a surrogate, which `string(re.Rune)` turns into U+FFFD,
    and then does a plain substring search, so `values grep("\\x{D800}", "a\ufffdb")` gives `true`,
    though `grep("\\x{D800}|z", "a\ufffdb")` gives `false`.  A
    surrogate matches nothing in valid UTF-8, and Rust gives `false`
    for both.
- Where: `crates/superdb-runtime/src/expr/cast/`,
  `expr/function/math/strftime.rs`, `expr/function/math.rs`,
  `expr/function/string.rs`, `expr/defuse.rs`, `expr/downcast.rs`,
  `expr/search.rs`.  Not yet fixed in Go.

## defuse: union members of one type stay apart (Go bug)

- What: when members of a union defuse to the same type, Go keeps them
  as separate pieces, so the type it builds from them is a union with
  duplicate members, and the values of the second piece are replaced by
  the first's.
  `echo '[{a:1}::({a:int64}|string),{a:5::(int64|string)}]' | super -s -c 'values defuse(this)' -`
  gives `[{a:1},{a:1}]::[{a:int64}|{a:int64}]`; Rust gives
  `[{a:1},{a:5}]`.  The same happens for arrays
  (`[[1]::([int64]|string),[5::(int64|[int64])]]`), sets and maps (Go
  drops the map's entries).  Casting or downcasting such a value to
  `typeof(defuse(this))` then panics in Go ("NewUnion: multiple vectors
  with the same type").
- Why: values are lost, and a union type with duplicate members breaks
  every vector built on it.  Rust merges the pieces of one type (as Go's
  `MergeSameTypesInDynamic` does elsewhere), and the other places that
  build a union from computed member types deduplicate them, so no union
  with duplicate members is built from parsed or computed types.
- Where: `crates/superdb-runtime/src/expr/defuse.rs` (the union case of
  `defuse`, `type_of_range`); Go's
  `runtime/expr/defuse.go`.  Not yet fixed in Go.

## defuse and superdefuse: types of empty containers (Go bug)

- What: Go gives an empty container whose type has a union (an empty
  array of `[{a:int64|string}]`) the element type of other rows' lists
  in the same vector, or panics.  `values typeof(defuse(this))` on
  `[{a:1::(int64|string)}]` then `[]::[{a:int64|string}]` gives
  `<[{a:int64}]>` for the empty row; with `[{a:"x"::(int64|string)}]`
  first, `<[{a:string}]>`; with both, `<[none]>`; and the result
  changes again under a `where` that drops rows.  On
  `[]::[{a:int64|string}]` alone, `echo '[]::[{a:int64|string}]' |
  super -s -c 'values typeof(defuse(this))' -` panics ("index out of
  range [-1]"), as do sets, maps and records holding such containers.
  Rust gives none for the element (or key and value) types of every
  empty container whose type had a union, whatever the other rows,
  filters or batches: `<[none]>`, `<set[none]>`, `<map{none:none}>`,
  `<{x:[none]}>`.  An empty list among non-empty ones in one value
  becomes a list of none as in the literal `[[],[1]]`
  (`<[[int64]|[none]]>`), as Go also gives when it splits the lists.
  Superdefuse is the same in Go: `values typeof(superdefuse(this))`
  on `[]::[super(bool|float64|int64)]` alone gives `<[none]>`, but
  after `[super(1::(bool|float64|int64),<int64>)]` gives `<[int64]>`,
  and `map{}::map{string:super(bool|int64)}` gives `<map{string:none}>`
  alone but `<map{string:int64}>` after
  `map{"a":super(1::(bool|int64),<int64>)}`.  Rust gives every empty
  container the type superdefuse gives it alone (`<[none]>`,
  `<map{string:none}>`): its super types become none and its other
  types are kept.  In one value, `[[super(1::(bool|int64),<int64>)],
  []::[super(bool|int64)]]` gives `<[[int64]|[none]]>` (Go
  `<[[int64]]>`).  Non-empty containers come out as in Go.
- Why: a function's result for a value mustn't depend on its
  neighbors, and it mustn't panic.  A union with no values defuses to
  none, as an empty union does elsewhere in defuse.
- Where: `crates/superdb-runtime/src/expr/defuse.rs` (`defuse1`,
  `split_list_by_types` and `split_map` with `split_empty`,
  `has_union`) and `expr/superdefuse.rs` (`apart_empties`); Go's
  `runtime/expr/defuse.go` and `superdefuse.go`.  Not yet fixed in
  Go.

## superdefuse: union subtypes among other values (Go bug)

- What: when superdefuse downcasts super values to union subtypes in
  lists, maps or records alongside other values, Go panics:
  `[super(1::(int64|string|bool),<int64|string>)]` then
  `[super(2::(int64|string|bool),<int64>)]` with `values
  superdefuse(this)` (read from a file) panics with "index out of
  range [-1]" in `SubsetOfList`, and with both in one array it panics
  in `MustLookupTypeUnion` (`panic: [0x... 0x...]`).  Rust gives
  `[1]::[int64|string]` and `[2]`, and `[1,2]::[int64|string]` for
  the one array (the element
  type is the union of the subtypes' members).  Map values downcast
  from different unions to one type, as in `map{"k":super(map{2.::
  (bool|float64):false}::(map{bool|float64:bool}|map{float64:bool}),
  <map{float64:bool}>),"j":super(map{1.:true}::(...),<map{float64:
  bool}>)}`, are kept apart (Rust gives `"k":map{2.:false}`); Go drops
  the entries (see "defuse and superdefuse drop every map entry" in
  "functions: wrong results").
- Why: superdefuse legitimately produces elements whose type is a
  union subtype (`int64|string`) next to elements of other types, so
  one piece of the elements' Dynamic has a union type.  Go's
  `SplitListByTypes` doesn't flatten such pieces.  For the one array,
  `typeOfRange` (via `SlotTypesInList`) asks for a union of the
  element types, one of which is the union, `LookupTypeUnion` refuses
  a union member (`badUnion` in `context.go`), and
  `MustLookupTypeUnion` panics.  For the two rows, the first row's
  slot type is the union itself, and `SubsetOfList` looks for a piece
  of each of its member types, finds none of type `string` (the piece
  has type `int64|string`) and indexes with -1.  No nested union is
  ever built, in Go or Rust (Rust's `Context::lookup_type_union` has
  the same check).  Rust flattens union pieces into their members and
  merges pieces of one type before it splits lists and maps, so each
  type is one piece.
- Where: `crates/superdb-runtime/src/expr/defuse.rs`
  (`flatten_pieces`, `type_of_range`), shared by superdefuse; Go's
  `runtime/expr/defuse.go` (`SubsetOfList`, `typeOfRange`).  Not yet
  fixed in Go.

## cast: a type name may not be empty (Go bug)

- What: `echo 1 | super -s -c 'values cast(this, "")' -` makes a named
  type with an empty name and prints `type ""=int64` and `1`, which
  doesn't read back.  So do
  `named_type("", <int64>)` and `sum_type` of a map with an empty key.
  Rust returns an error: `error("empty type name")` from cast (as Go's
  `CastToNamed` reports other bad names) and
  `error({message:"named_type: empty type name",on:<int64>})` from
  named_type, and likewise from sum_type.
- Why: a type that can't be written and read back is a bug.
- Where: `crates/superdb-runtime/src/expr/literalcast.rs`
  (`lookup_type_named`), used by cast, named_type and sum_type; Go's
  `runtime/expr/cast.go` and `runtime/expr/function/typecons.go`.  Not
  yet fixed in Go.

## downcast: downcasts to map types panic (Go bug)

- What: Go's `toMap` tests `keys == nil` where it means `vals == nil`,
  so a downcast to a map type whose values fail while its keys succeed
  (or the reverse) panics or crashes.  Each of these
  `values downcast(this, <...>)` panics in Go:
  - `map{"a":"x"::(int64|string)}` to `<map{string:int64}>`
  - rows `map{}::map{int64|string:int64|string}` and
    `map{"x"::(int64|string):1::(int64|string)}` to `<map{int64:int64}>`
  - `map{"z":{a:1}}` to `<map{string:{a:int64|string}|[none]}>`
  Rust returns the downcast errors (and `map{}::map{int64:int64}` for
  the empty map).
- Why: a panic is a bug.
- Where: `crates/superdb-runtime/src/expr/downcast.rs`; Go's
  `runtime/expr/downcast.go`.  Not yet fixed in Go.

## cast: out-of-range numbers are errors (Go bug)

- What: Go converts out-of-range floats to integers, durations and
  timestamps with the platform's conversion (saturating on arm64,
  wrapping on amd64), and reads out-of-range duration and time strings
  the same way.  `values 9223372036854775808.::int64` gives
  9223372036854775807, `"NaN"::float64::int64` gives 0, `"300y"::duration`
  wraps negative, and `"1e30"::time` gives 2262-04-11T23:47:16.854775807Z.
  Rust makes each a cast error.  One consequence:
  `"9223372036854775807"::duration`, which Go reads as the float 2^63
  and saturates, is an error in Rust.  On arm64, NaN (and the strings
  "NaN" and "nan") casts to 0, 0s and 1970-01-01T00:00:00Z.
- Why: a platform-dependent result is a bug, and a value the input
  doesn't hold is wrong.
- Where: `crates/superdb-runtime/src/expr/cast/number.rs`,
  `cast/string.rs`; Go's `runtime/expr/cast`.  Not yet fixed in Go.

## cast: a string cast to net keeps its unmasked address (Go bug)

- What: Go's cast of a string to net (`netip.ParsePrefix`) keeps the
  address unmasked in the vector, and comparisons use Go's
  `netip.Prefix.Compare`, which breaks ties on the unmasked address.  The
  value prints masked, so `{s:"10.1.2.3/8"}` with `values s::net,
  s::net == 10.0.0.0/8, s::net > 10.0.0.0/8` gives `10.0.0.0/8`, false
  and true.  (`compare()` decodes the masked body and gives 0.)  Rust
  masks the address in the cast, as Go's encoding does, so the
  comparisons give true and false.
- Why: a value that equals 10.0.0.0/8 when written out must compare
  equal to it.
- Where: `parse_prefix` in `crates/superdb-runtime/src/expr/cast/strconv.rs`;
  Go's `runtime/expr/cast/ip.go`.  Pinned by `string_to_net_masks` in
  `crates/superdb-runtime/tests/compare.rs`.  The hidden bits also
  show in a cast back to string (`"10.1.2.3/8"::net::string` is
  `"10.1.2.3/8"` in Go, `"10.0.0.0/8"` in Rust) and survive a trip
  through BSUP; `go_bugs_fixed` in
  `crates/superdb-runtime/tests/cast.rs` checks the cast.  Not yet
  fixed in Go.

## cast: best fit in a union (Go bug)

- What: the book (super-sql/expressions/cast.md, "Union Types") says a
  cast to a union type picks the member that is the best fit, and that
  a string, number, bool or timestamp may be cast to a union.  Go picks
  a member only when the value's type is a member (or a member of a
  member that is a union), when the union is one type and null or
  missing, or, for a record, array, set or map, by structure
  (`BestUnionMatch`).  Every other value is an error.  Rust keeps all
  of those rules and only then, value by value, casts the value to
  each member and picks the member if exactly one cast succeeds, that
  is, gives a value whose type's underlying type is the member's.  If
  several succeed, it picks one of the value's own kind (below).  An
  error-typed member is never picked this way (a failed cast is an
  error too); it's picked only when the value's type is that member,
  as in Go.  A value that fits no member, or several but none of its
  own kind, is still Go's error.  So is a string cast to a union with
  a timestamp member when Rust's dateparse doesn't have the string's
  layout yet (see "functions: not yet ported"), since whether the
  string is a time isn't known: `"word1"::(timestamp|ip)` is the
  error, as in Go, and so is `"192.168.1.1"::(timestamp|ip)`, which
  would be the ip once dateparse is complete (Go's dateparse refuses
  it), while `"10.1.2.3"` and `"1.2.3.4"`, which Go takes as 1753
  times, fit both.  (A cast of such a string to a timestamp alone is
  refused as unsupported; inside a union it doesn't fail the query.)
  - `values "5"::(int64|ip)` gives
    `error({message:"cannot cast to int64|ip",on:"5"})` in Go and
    `5::(int64|ip)` in Rust.
  - `values "192.168.1.1"::(int64|ip)` gives the error in Go and
    `192.168.1.1::(int64|ip)` in Rust.
  - `values 200::(int8|uint8), 5::(ip|string), 1::(bool|ip),
    "1s"::(duration|ip), "5.5"::(int64|float64), [1]::(string|ip)`
    are all errors in Go; Rust gives `200::uint8::(uint8|int8)`,
    `"5"::(string|ip)`, `true::(bool|ip)`, `1s::(duration|ip)`,
    `5.5::(int64|float64)` and `"[1]"::(string|ip)`.
  - When several members fit, a member that holds the value with its own
    type (in an option or a union that is a member, since a member that
    is the type itself is found before this) comes first, by name if
    the type has one, so `1::(option(int8)|option(int64))` is `some(1)`.
    Otherwise an integer goes in the first integer member it's in range
    of, or else in a float member; a float goes in a float member, or
    else in the first integer member that is equal to it.  Of several
    float members, it's the first that holds the number exactly, or else
    the first.  "First" is in type order (unsigned integers, then
    signed, each by size), not as written.  A float
    member in which a finite number becomes infinite isn't of its kind.
    Durations and times are kinds of their own, not numbers.  A union
    or an option, as the value or as the member, goes by the value
    inside, but an option goes only in a member that keeps it an option:
    its cast to string is its text.  A none of a type, such as
    `none::int64`, goes in the first option, but one without a type is
    cast as in Go.  So `1::(int32|string)` is `1::int32`,
    `1::(int8|uint8)` is `1::uint8`, `1.5::(float32|bool)` is
    `1.5::float32`, `2.0::(int64|string)` is `2`, and
    `5::(duration|float64)` is `5.`, all errors in Go.
  - A member that's a union can fit a value that was an error in it
    before, so a value that fit just one other member can now go in the
    union, or be an error.  With `type small=int8|string`,
    `1::(small|duration)` is `1::int8::small`, not `1ns`;
    `300::(option(int32|string)|float16)` is `some(300::int32)`, not
    `300.`; and `{a:1,b:[2]}::(map{string:int32|string}|string)` is an
    error, not a string.
  - Unchanged, as several members fit but none of the value's own kind:
    `1.5::(int64|string)`, `true::(int64|string)`,
    `"5"::(int64|float64)`, `1s::(int64|string)` and
    `1e300::(float32|string)` are errors in both.
  - A sole fit is any cast that succeeds, lossy ones included:
    `1.5::(int64|ip)` gives `1`, `1e300::(float32|ip)` gives `+Inf`
    and `"5.5"::(duration|ip|net)` gives `5ns`.
  - Records, arrays, sets and maps go through Go's structural match
    first, so `{a:"1.2.3.4"}::({a:int64}|{a:ip})` still picks
    `{a:int64}` and gives a nested error.
  - With the strict option, as when a value is inserted into a table,
    a record, array, set or map fits only a member of one of those
    types, never a primitive member such as string.  Otherwise a value
    the table's type rejects would get in as its SUP text: the book's
    create-super-table.md inserts `{a:1,b:2}` into a super table of
    type `{a:int64}|string` and shows the error "value {a:1,b:2}
    cannot be cast to table type string|{a:int64}", as Go gives.
    (`union_best_fit_strict` in `cast/tests.rs`.)
- Why: Steve's rulings: a cast to a union picks the best fit, per the
  book, and, when several members fit, members of the value's own kind
  first, type order only within that kind, and else an error.  The cast
  is per value, so a column of strings cast to `int64|ip` gives a union
  of both.
- Where: `ComplexCaster::to_union_fit` in
  `crates/superdb-runtime/src/expr/cast/complex.rs`, which casts to the
  members in a probing context (`Context::probe`, which
  `cast_string_to_number` in `cast/number.rs` checks); Go's `toUnion` in
  `runtime/expr/cast/complex.go`.  `union_best_fit`,
  `union_best_fit_mixed_batches`, `union_best_fit_options`,
  `union_best_fit_own_type` and `union_best_fit_random` in `cast/tests.rs`;
  `runtime/ztests/expr/cast/union-best-fit.yaml`; in
  `crates/superdb-runtime/tests/cast.rs`, `union_best_fit` checks Rust
  against Go's casts to each member, `go_bugs_fixed` checks the repros,
  and `expected_difference` (`union_fits_match`) lets Rust have a value
  where Go has this error.  Go's infer test `runtime/ztests/op/infer.yaml`
  (the strings cast to `int64|ip`, marked "errors below are a bug in
  cast") encodes Go's refusal, as `shape-cast-from-union.yaml` did
  before it was changed here.  Not yet fixed in Go.

## cast: 12 AM with fractional seconds is noon (Go bug)

- What: Go casts `"5/8/2009 12:30:07.5 AM"` to
  `2009-05-08T12:30:07.5Z`, though without the fraction it gives
  `2009-05-08T00:30:07Z`.  Rust gives 00:30 for both.  With a lowercase
  `am`, both read hour 12 as noon, with or without a fraction.
- Where: `crates/superdb-runtime/src/expr/cast/dateparse.rs`; Go's
  `github.com/araddon/dateparse`.  Checked by `go_bugs_fixed` in
  `crates/superdb-runtime/tests/cast.rs`.  Not yet fixed in Go.

## math: results match Go on arm64

- What: Go's math results depend on the platform (amd64 uses assembly
  for exp and log; arm64 fuses multiply-adds), so the last bit of some
  results differs between them.  Rust ports Go's math routines and
  matches Go on arm64 bit for bit, on every platform; about 1% of
  arguments may differ in the last bit from Go on amd64.
- Why: one result on every platform.  Rust's libm differs from both.
- Where: `crates/superdb-runtime/src/expr/function/math/gomath.rs`.

## functions: regexp "expression too large" comes sooner

- What: Rust checks Go's own limits with Go's parser (runes in the
  parse tree, the estimated program size once nodes times repeat
  counts gets big, and the tree's height), so they agree with Go 1.27
  exactly.  But Rust's regexp engine (regex-automata's meta regex)
  compiles to an NFA over bytes with a 256 MB limit, so some patterns
  Go accepts are too large in Rust.  The largest N that each accepts
  for the pattern repeated N times:
    pattern    Go 1.27    Rust
    \pL        24528      6194
    (?i)\pL    24492      6190
    .          3355443    268435
    \w         3355443    2796200
    a|         16777216   16777216
    a          11184810   8388601
    é          11184810   4194300
    𝄞          11184810   2097150
    a{1000}    3355       3355
    ab*        1118480    1118480
    ()         1677720    1677720
- Why: a Unicode class is one instruction to Go and hundreds of NFA
  states (about ten for `.`) to the byte-based NFA; raising the limit
  to accept all Go does would cost many GB to compile.
- Where: `crates/superdb-regexp/src/lib.rs` (`NFA_SIZE_LIMIT`).

## functions: not yet ported

- What: parse_uri (Go wraps `net/url.Parse`), date strings in layouts
  `dateparse` accepts beyond those `cast/dateparse.rs` lists, and
  compare on values of super types are refused as not yet supported.
- Where: `crates/superdb-runtime/src/expr/function/string.rs`,
  `expr/cast/dateparse.rs`, `expr/function/math/compare.rs`.

## SUP: deeply nested errors and maps fail to read (Go bug)

- What: Go's SUP reader fails with "short buffer" on `error(...)` (and
  `map{1:...}`) values nested about 4700 or more deep, under the depth
  limit; 4600 deep reads.
  `python3 -c "n=4700; print('error('*n+'1'+')'*n)" > e.sup; super -i sup -s -c 'values kind(this)' e.sup`
  fails; Rust reads it and prints `"error"`.
- Why: values within the depth limit must read.
- Where: Go's `sup` reader; Rust's `crates/superdb/src/sup`.  Found by
  the function port's deep-value tests
  (`crates/superdb-runtime/tests/deep_functions.rs`).  Not yet fixed in
  Go.

## aggregate: groups of different key types in first-seen order

- What: Go's aggregate keeps a table per tuple of key types in a Go
  map and returns the tables in map order, which varies from run to
  run: `echo '{k:1} {k:"a"} {k:2.5}' | super -s -c 'count() by k' -`
  prints its three groups in any order.  The Rust aggregate returns the
  tables in the order their key types first appear (groups within a
  table were already in first-seen order in Go).
- Why: deterministic output.  Any order is one Go could give.
- Where: `crates/superdb-runtime/src/op/aggregate.rs`; Go's
  `runtime/op/aggregate/aggregate.go`.  Go's distinct modifier keeps its
  per-type tables in a slice, so it was already deterministic.

## aggregate: sum, min and max of signed and unsigned values (Go bug)

- What: once a group has values of different numeric types, Go's slow
  path (`slowMath`) promotes its state as each value arrives and skips a
  value it can't promote (a uint64 above the int64 range with a signed
  state, or the reverse), so the first type seen wins and the result
  depends on the order of the input and on how parallel paths split it:
  `echo '{x:-1} {x:18446744073709551615}' | super -s -c 'max(x)' -` gives
  -1, and `min(x)` with the input reversed gives
  18446744073709551615::uint64.
  In the port:
  - min and max compare values by their numeric values (exactly between
    integers) and return the extreme converted to the promoted type,
    except that a uint64 too large for int64 stays a uint64: those give
    18446744073709551615::uint64 and -1, in any order and however the
    input is split.
  - a sum of integers adds signed and unsigned ones apart with wrapping
    arithmetic and, when they promote to a signed type, adds the two in
    two's complement: `{x:1} {x:18446744073709551615}` sums to 0 in any
    order and however the input is split.  Go's binary + would give an
    error for an unsigned value too large for int64 (and panics; see
    below), but an error for a group can't be independent of plan shape
    without carrying the unsigned sum in partial results, and wrapping is
    what + does on overflow of one type.
  - a sum with floats adds its values in order of arrival, as Go's does
    (e.g., `{x:120.89} {x:341} {x:918}` sums to 1379.8899999999999 in
    both), converting the integer sum so far (as above) to a float when
    the first float arrives.  It depends on the order of the values and
    on how parallel paths split them, as float rounding already makes
    any float sum do, and also because integers wrap before they're
    converted: `{x:-1} {x:18446744073709551615} {x:0.}` sums to -2.
    in one aggregate (the integers wrap to -2 before the float arrives;
    Go gives -1., skipping the uint64), but with one partial per chunk,
    `{x:-1}` then `{x:18446744073709551615} {x:0.}` sums to
    1.8446744073709552e+19 (the second partial converts the uint64 to a
    float on its own, and the first partial's -1 is added to that).
    Making that independent of the split
    would mean carrying unbounded integer sums in partial results, for
    inputs whose float sums depend on the split anyway.
- Overflow of a sum of one type wraps, in Go and in the port, as the
  binary + operator does: `9223372036854775807 + 1` is
  -9223372036854775808, and so is the sum of those two values.
- Where: `crates/superdb-runtime/src/expr/agg/slow.rs`; Go's
  `runtime/expr/agg/slow.go`.  Not yet fixed in Go.  (Go's vector +
  panics on these values:
  `echo '{a:-1,b:18446744073709551615}' | super -s -c 'values a+b' -`
  fails with "vector kind mismatch after coerce".)
- Issues: [#878](https://github.com/superdb/super/issues/878), whose
  own examples were fixed in Go by
  [#3826](https://github.com/superdb/super/pull/3826) and
  [#6633](https://github.com/superdb/super/pull/6633); and
  [#1506](https://github.com/superdb/super/issues/1506) (partly: the
  comment about results that depend on the order of the input)

## aggregate: quantile and float sums on arm64 (Go machine dependence)

- What: Go's compiler fuses a multiply and an add into one instruction
  (FMA) on arm64 but not on amd64, so float results that round once there
  and twice here differ in the last place.  quantile and median compute
  `vals[lo] + (pos-float64(lo))*(vals[hi]-vals[lo])`:
  `echo '{x:0} {x:1} {x:11} {x:12}' | super -s -c 'quantile(x,0.34)' -`
  gives 1.2000000000000006 on arm64 and 1.2000000000000002 on amd64.
  sum and avg have the same form where a vector is a constant
  (`sum + v*len`) or a dict (`sum += v*count`).  The port rounds twice on
  every machine, as Go on amd64 does.
- Where: `crates/superdb-runtime/src/expr/agg/quantile.rs` and
  `sum_vec` in `expr/agg/mod.rs`; Go's `runtime/expr/agg/quantile.go`
  and `sum.go`.

## aggregate: NaNs inside containers make different groups (Go bug)

- What: Go's group keys (vhash) treat every NaN as one value at the top
  level, in record fields and under named types, but compare values in
  arrays, sets, maps, unions and options by their encodings, so NaNs with
  different bits make different groups there:
  `super -s -c 'values {k:[NaN]}, {k:[0./0.]}, {k:[NaN]} | count() by k'`
  gives two `[NaN]` groups.  The port normalizes NaNs at every depth
  (and renormalizes sets and maps after), giving one group of 3.
- Where: `ScodeKey` and `normalize` in
  `crates/superdb-runtime/src/vhash/scode.rs`; Go's `vector/vhash`
  (`scode.go`).  Not yet fixed in Go.

## aggregate: nets that differ in host bits make different groups (Go bug)

- What: a net vector can hold an address with host bits set (Go's string
  cast keeps them; see "cast: a string cast to net keeps its unmasked
  address"), and they survive a trip through BSUP.  Go's group keys
  (vhash's `comparableKey`) compare `netip.Prefix` values whole, so nets
  that print the same make different groups:
  `super -s -c "values '10.1.2.3/16', '10.1.0.0/16', '10.1.2.3/16' | values this::net | count() by n:=this"`
  gives `{n:10.1.0.0/16,count:2}` and `{n:10.1.0.0/16,count:1}`, and
  `distinct` passes both.  The port keys a net by its masked address, as
  it's encoded, giving one group of 3, also for a BSUP file Go wrote
  with unmasked addresses.
- Where: `FixedKey::net` in `crates/superdb-runtime/src/vhash/fixed.rs`,
  pinned by `nets_masked` in `vhash/tests.rs`; Go's
  `vector/vhash/comparable.go`.  Not yet fixed in Go.

## aggregate: union of more than 1 GiB of values (Go bug)

- What: when a group's union holds more than 1 GiB of values, Go
  silently discards values, chosen by Go's random map order, to stay
  under the limit (Go issue #1813), giving a wrong set that varies from
  run to run.  The port's result for the group is the error
  `union: set of values larger than 1 GiB`.  The set's size depends only
  on its distinct values, so whether a group exceeds the limit doesn't
  depend on their order or on how partial results split them (a partial
  that exceeds it is the error, which makes the combined result one).
- Where: `crates/superdb-runtime/src/expr/agg/union.rs`; Go's
  `runtime/sam/expr/agg/union.go`.  Not yet fixed in Go.
- Issue: [#4102](https://github.com/superdb/super/issues/4102), whose
  `collect` case was fixed in Go by
  [#7035](https://github.com/superdb/super/pull/7035) and
  [#7072](https://github.com/superdb/super/pull/7072).

## aggregate: any with a filter takes a dropped value's none (Go bug)

- What: a filter clause makes a none of each value it drops, but Go's
  any skips nones only when a whole vector is none (its `IsNone` is
  true only of an option's none), so when a batch mixes kept and
  dropped values, it can take a dropped value's none as the group's
  value:
  `echo '{x:1,y:1} {x:2,y:0}' | GOMAXPROCS=1 super -s -c 'aggregate a:=any(x) filter (y!=1)' -`
  gives `{a:none}` (typeof gives `<{a:none}>`), not the value the filter
  kept, 2.  (On parallel paths, each value can land in a partial of
  its own, and the combining any skips the partial that is all none,
  giving null.)  When the filter evaluates to an error for some values, Go
  ignores the values it keeps:
  `echo '{k:2,x:"a"} {k:2,x:1}' | super -s -c 'aggregate r:=any(x) filter (x != 2) by k' -`
  gives `{k:2,r:null}` (collect gives `[1]`).  A dropped value is wrong
  in any order.  The port leaves the values a filter drops out of any's
  values (`AggFunc::skips_filtered`, with
  `Aggregator::eval_with_drops`), giving `{a:2}` and `{k:2,r:1}`.  A
  plain none in the input is a value to any, as in Go:
  `{x:none} {x:2}` gives `{a:none}` in both on one path (and an
  option's none is skipped in both).
- Where: `crates/superdb-runtime/src/expr/aggregator.rs`, `kept` in
  `op/aggregate.rs` and `expr/agg/any.rs`; Go's
  `runtime/expr/aggregator.go` and `runtime/expr/agg/any.go`.  Not yet
  fixed in Go.

## aggregate: dcount counts values of different types as one (Go bug, fixed in Rust)

- What: dcount hashes each value as its type ID followed by its body,
  with the ID written by `super.AppendInt` (zigzag, then as few
  little-endian bytes as it takes, with no length), so an ID and a body
  can run together into another ID and body.  ID 0 (uint8) is written
  as no bytes and int64's ID 8 as 0x10, so 16::uint8 (body 0x10) and 0
  (empty body) hash alike:
  `echo '16::uint8 0' | super -s -c 'aggregate d:=dcount(this)' -`
  gives `{d:1}` (count(distinct this) gives 2).  Likewise
  `58::uint8 ""` (string's ID 29 is written as 0x3a), and complex types
  whose IDs take more bytes collide with other types' values, so which
  values collide depends on the type IDs of the context.  The port
  writes the ID as a uvarint, which marks where it ends, giving `{d:2}`.
  No other aggregate or operator keys on such bytes: count(distinct),
  the distinct operator, union, collect_map, group-by and join keys use
  per-type tables or self-delimiting keys, in Go and in the port.
  Since the hashed bytes differ, so do estimates: the book's
  aggregates/dcount.md example `seq 10000 | super -s -c 'dcount(this)' -`
  gives 10004 in Go and 9912 in Rust.
- Where: `crates/superdb-runtime/src/expr/agg/dcount.rs`; Go's
  `runtime/expr/agg/dcount.go`.  Not yet fixed in Go.

## aggregate: sum's partial result loses strings (Go bug)

- What: a sum over strings and numbers is the error "mixture of string
  and numeric values", but Go's partial result for a group whose values
  are all strings is null, so when parallel paths split a group's
  strings from its numbers, the combined sum ignores the strings and
  gives the sum of the numbers.  The result then depends on how the
  input is split: `{k:1,x:1} {k:1,x:"a"}` sums to the error in one
  aggregate but to 1 when "a" is in a partial of its own.  The port's
  partial result for such a group is a string, so the combined sum is
  the error however the input is split.
- Where: `result_as_partial` in
  `crates/superdb-runtime/src/expr/agg/sum.rs`; Go's
  `runtime/expr/agg/sum.go` (`ResultAsPartial` calls `Result`, which
  nulls string states).  Found by running partial aggregates on chunks
  of the input; a small input on Go's command line goes to one path, so
  it doesn't show there.  Not yet fixed in Go.

## aggregate: collect out of order within a batch (Go bug, fixed in Rust)

- What: Go's aggregate applies its consume function to the group keys
  and the arguments of all of its aggregate functions together
  (`vector.Apply` with `ApplyRipUnions|ApplyRipSupers`), which rips
  every vector that mixes types (a Dynamic, a union or a super value)
  and calls consume once per combination of types, so each function
  sees the values of a batch grouped by type.  The input order of most
  aggregate functions is undefined, so that's fine for them (any, fuse,
  and sums and averages of floats give results that depend on it, as
  they do on how parallel paths split the input).  But the
  order-sensitive functions, collect and array_agg (whose result lists
  its values in input order) and collect_map (where a later value of a
  key replaces an earlier one), then give results that depend on where
  the batch boundaries fall and on the other functions of the aggregate.
  collect alone keeps input order, since it asks for its argument
  unripped, but its values are reordered when:
  - another function's argument mixes types:
    `echo '{x:1} {x:"a"} {x:2}' | super -s -c 'aggregate c:=collect(x), s:=sum(x)' -`
    gives `c:[1,2,"a"]`, where `collect(x)` alone gives `[1,"a",2]`;
  - the group's keys come in more than one type that rip to one table:
    `echo '{k:1,x:1} {k:1::(int64|string),x:2} {k:1,x:3}' | super -s -c 'collect(x) by k' -`
    gives `[1,3,2]`;
  - the input is a Dynamic of record types, so even a key of one type
    is a Dynamic with a tag per record type:
    `echo '{j:"a",x:1} {j:1,x:"s"} {j:"a",x:"t"} {j:"a",x:2}' | super -s -c 'collect(x) by j' -`
    gives `{j:"a",collect:[1,2,"t"]}`;
  - the distinct modifier consumes a Dynamic tag by tag:
    `echo '{x:"b"} {y:1,x:"a"} {x:"c"} {x:"b"}' | super -s -c 'collect(distinct x)' -`
    gives `["b","c","a"]`;
  - collect_map rips its own argument:
    `echo '{m:map{"a":1}} {m:map{"a":"x"}} {m:map{"a":2}}' | super -s -c 'collect_map(m)' -`
    gives `map{"a":"x"}`, not the last value, 2.
  Values of different batches are never reordered, so the results change
  as values move across batch boundaries (100 values in a batch read from
  SUP): putting values in front of the input that a `where` drops changes
  them.  The ztests runtime/ztests/op/aggregate/per-group-types.yaml (its
  first test) and runtime/ztests/op/aggregate/grouped-partials.yaml
  expect Go's order, `collect:["y",[1,2]]` for the input
  `{k:8,v:[1,2]} {k:8,v:"y"}` (which also has a sum), and
  grouped-partials.yaml expects `collect_map:map{8:[1,2]}`.
- The port consumes the other functions as Go does, by one apply over
  the keys and their arguments.  Only the order-sensitive functions
  (`AggFunc::order_sensitive`) are left out of it: for them it rips only
  the keys, to find each value's table and group, and gives each
  function the values of a table's slots in input order, ripping its
  argument into runs of consecutive slots of one type
  (`State::consume_in_order` in
  `crates/superdb-runtime/src/op/aggregate.rs`); the distinct modifier
  of an order-sensitive function consumes a Dynamic in runs of one tag
  in order (`crates/superdb-runtime/src/expr/agg/distinct.rs`).  The
  results of the examples above are `[1,"a",2]`, `[1,2,3]`,
  `[1,"t",2]`, `["b","a","c"]` and `map{"a":2}`, however the batches
  fall.  (collect(distinct x) still lists the distinct values of each
  type together, the types in order of first appearance, as Go's tables
  do.)  Partial aggregates over parallel paths can still combine their
  results in any order, as in Go.
- Where: `crates/superdb-runtime/src/op/aggregate.rs` and
  `expr/agg/distinct.rs`; Go's `runtime/op/aggregate/aggregate.go`,
  `scalar.go`, `runtime/expr/agg/distinct.go` and `collectmap.go`.
  Found by the random differential test
  `crates/superdb-runtime/tests/aggregate_random.rs`.  Not yet fixed in
  Go.

## aggregate: fuse with a filter fuses in none (Go bug, fixed in Rust)

- What: a filter clause makes a none of each value it drops, which the
  aggregate functions skip, but Go's fuse fuses the none type in:
  `echo '{x:1} {x:2}' | super -s -c 'aggregate f:=fuse(x) filter (x==1)' -`
  gives `{f:<int64|none>}`, and a group whose values are all dropped
  gives `<none>` rather than null.  The port leaves the values a filter
  drops out of fuse's values (`AggFunc::skips_filtered`), giving
  `{f:<int64>}` and null.  A plain none in the input is fused in, as in
  Go: `{x:1} {x:none}` gives `<int64|none>` and `none` gives `<none>`
  in both.
- Where: `crates/superdb-runtime/src/expr/aggregator.rs` and `kept` in
  `op/aggregate.rs`; Go's `runtime/expr/aggregator.go` and
  `runtime/expr/agg/fuse.go`.  Not yet fixed in Go.

## sort: a guessed sort key orders as top's does (Go inconsistency)

- What: with no sort keys, `sort` and `top` guess a key from the first
  value (e.g., its first integer field).  Go's `sort` evaluates the
  guessed key with the sam runtime's `DottedExpr`, which gives
  `error("missing")` both for a record without the field and for a
  value that isn't a record.  Go's `top` evaluates it with the vector
  runtime's dot, which gives a value that isn't a record an error of its
  own (`cannot access field ...`), and the two orders differ:
  `printf '{x:1}\n{y:0}\n{x:0}\n3\n' | super -s -c 'sort' -` gives
  `{x:0} {x:1} {y:0} 3` and `... -c 'top 10' -` gives
  `{x:0} {x:1} 3 {y:0}`.  Rust's `sort` gives top's order.
- Why: `sort` and `top` should agree, so that `sort | head` and `top`
  give the same values, and the vector runtime is Go's direction (its
  sort is a wrapper of the sam sort).
- Where: `new_comparator` in `crates/superdb-runtime/src/op/sort.rs`;
  `NewComparator` in Go's `runtime/sam/op/sort/sort.go`;
  `tests/sort.rs` (`guessed_key`).

## sort, top and merge: super values in sort keys order as their defused values (Go bug)

- What: Rust defuses each sort key as it evaluates it, as the `defuse`
  function would, so a key compares by the values under its super
  values at every level: `1::any` sorts as `1`, `[1::any]` as `[1]`,
  and `[super(-5::(int64|string),<int64>)]` as `[-5]`.  This holds for
  sort (in memory and spilled), top and merge, with keys given or
  guessed.  Go orders super values two other ways:
  - Go's `sort` compares values of `super(all)` (e.g., `::any`) with
    the sam comparator, which compares their bodies byte by byte, so
    they come out in an order that isn't the ADM order and that differs
    from `top`'s, which compares the values under them:
    `echo '1::any "a"::any 0::any {x:1}::any null::any 2' | super -s -c
    'sort this' -` gives `2 0 null {x:1} 1 "a"`, and `... -c 'top 10
    this' -` gives `0 1 2 "a" {x:1} null`.  Rust gives top's order for
    both.
  - Go's `sort` and `top` both compare a super value nested in an array,
    set, map, record or union as is: by its container's type, which
    differs from that of the same container of plain values, and then by
    its body.  `echo '[2::any] [1::any] ["a"::any] [1.5] [0] [3::any,1::any]'
    | super -s -c 'sort this' -` (or `top 10 this`) gives
    `[0] [1.5] [1] [2] [3,1] ["a"]`; Rust gives `[0] [1] [2] [3,1] [1.5]
    ["a"]`, the order of the defused values (`values defuse(this) | sort
    this` in Go).  Likewise `{x:2::any} {x:1::any} {x:1.5} {x:0}` sorts as
    `{x:0} {x:1.5} {x:1} {x:2}` in Go and `{x:0} {x:1} {x:2} {x:1.5}` in
    Rust, and `[super(-5::(int64|string),<int64>)]
    [super(3::(int64|string),<int64>)] [2] [-7]` as `[-7] [2] [-5] [3]`
    in Go and `[-7] [-5] [2] [3]` in Rust.
  As `defuse` does, Rust doesn't defuse a super value under a named
  type, which is a barrier to defusing.
- Why: `sort` and `top` should agree, byte order of super bodies isn't
  an order of values, and a value shouldn't sort differently for being
  wrapped in a super type, which is an artifact of how it was fused.
- Where: `Comparator::eval` (which defuses each key with `SuperDefuse`)
  and `SortCol::new` (which rips top-level super values) in
  `crates/superdb-runtime/src/expr/sortcmp.rs`; Go's
  `runtime/sam/expr/sort.go` and `runtime/expr/sortcmp.go`;
  `tests/sort.rs` (`super_all_values`, `super_values_sort_and_top`,
  `super_values_guessed_key`, `super_values_merge`).

## sort: JSON keys fused into super values order by encoding (Go bug)

- What: Go's JSON reader fuses each batch into super values, and its
  sort and top compare the fused encodings of a key of mixed records or
  arrays, so the order depends on the input format and on what else is
  in the batch.  `printf '{"a":[1]}\n{"a":[true]}\n{"a":[]}\n' |
  super -s -c 'sort a' -` gives `[] [1] [true]` in Go; the same data as
  SUP gives `[1] [true] []` in Go, and Rust gives that for both.
  Records too: `{"s":0,"a":{"y":1}} {"s":1,"a":{"x":2}}
  {"s":2,"a":{"x":1,"y":0}} {"s":3,"a":{"x":0}}` sorted by `a` gives
  s=2,0,3,1 in Go from JSON and s=3,1,0,2 in Go from SUP and in Rust.
  `top` behaves the same.
- Why: the order of values shouldn't depend on the format they were
  read from or how they were batched.
- Where: Rust's JSON reader (`crates/superdb-sio/src/jsonio`) builds
  plain values, not super values; Go's `sio/jsonio` and
  `runtime/sam/expr/sort.go`.

## top: a limit near the int64 maximum compacts after every vector (Go bug)

- What: Go's `Top` compacts the rows it keeps when they pin more than
  `4*limit` rows, and `4*limit` overflows for a limit above 2^61, after
  which it copies every row it keeps after every vector it receives
  (`top 9223372036854775807 x` is quadratic in its input).  Rust
  saturates the product, so a huge limit never compacts.
- Why: performance; the output is the same.
- Where: `Top::consume` in `crates/superdb-runtime/src/op/top.rs`.

## sort: done passes upstream, vectors held as they come, runs without names

- What: Go's sort runs on a goroutine and, told done, reads the rest of
  its input and discards it; Rust's runs on the puller's thread and
  passes done to its parent, which stops it sooner with the same
  output.  Go copies each value into memory; Rust holds the vectors it
  receives, sorts a permutation of their rows (comparing a 64-bit
  prefix of the first key held with each row, when the keys allow,
  before the keys themselves), and returns picks of them a chunk at a
  time (at most 8192 values and about `MEM_MAX_BYTES`/8 bytes, between
  4 and 16 MiB) where Go returns them all at once.  Rust computes each
  sort key once per value, but Go computes a key after the first again
  each time it compares two values whose earlier keys are equal.  That's
  slow for wide records: with 50,000 records of 121 fields where `f1` is
  always the same, `sort f1,key` takes 22s of CPU time in Go and 0.01s
  in Rust.  Go writes the runs it spills as BSUP row frames in a
  temporary directory that its `Cleanup` removes, so a killed `super`
  leaves it behind; Rust's runs
  are temporary files whose names it removes as it creates them, so the
  system frees them however the process ends.  Rust writes a run as
  BSUP column frames, each a chunk the merge reads back as a vector, or
  as row frames if its values have more columns (the leaves of their
  types) than a frame has values, which column frames encode slowly
  (e.g., wide records of many types), or if the values can't be columns
  (nested nearly `MAX_DEPTH` deep, their vectors nest deeper than a
  column frame may), and merges picks of the chunks.  A sort spills
  when the memory it holds reaches `MEM_MAX_BYTES` (Go's
  `MemMaxBytes`, which `super` sets from `-sortmem`).  Go counts only
  the bodies of the values; Rust counts the memory of the vectors it
  holds (`Any::heap_size`), its sort keys and its index of rows, which
  for short string keys can take more memory than the values, so it may
  spill sooner than Go.  Like Go's, a merge keeps a file open per run.
  Go's memory grows with the input even when the sort spills: it passed
  24 GB sorting 34 GB of NDJSON on an 18-core Mac with `-sortmem 5MiB`,
  which limits each of its 18 parallel sorts.  Rust peaks at 2.2 GB on
  that input with the default limit of 1 GiB.
- Why: no per-value copying, with no thread per sort, and memory
  bounded by the limit, including the memory of the operators after the
  sort, which take its values a chunk at a time.  Frames of a few values
  cost much more per value for values of many columns, hence chunks of
  megabytes.
- Where: `crates/superdb-runtime/src/op/sort.rs`, `op/spill.rs`,
  `SortKeys::mem_size` and `Prefixer` in `expr/sortcmp.rs`.  Tests:
  `crates/super/tests/sort_vectors.rs`.
- Issues: [#4660](https://github.com/superdb/super/issues/4660), and
  [#7081](https://github.com/superdb/super/issues/7081), whose main
  slowdown was fixed in Go by
  [#7784](https://github.com/superdb/super/pull/7784).

## sort: spilled sorts order values of different types differently (Go bug)

- What: Go's `MergeSort` reads its runs back into a new type context
  (`super.NewContext()` in `runtime/sam/op/spill/merge.go`), and
  `super.CompareTypes` orders some types of different kinds by their
  IDs, so a sort that spills can order keys of different types (e.g., a
  record, a map and an int) differently from the same sort in memory.
  With `-sortmem 1B`, `sort a desc` puts `{seq:95,a:0::uint8,...}`
  after values that it precedes in memory.  Rust's runs are read back
  into the query's context, so a spilled sort gives the order of a sort
  in memory.
- Why: Go bug; the order of a sort shouldn't depend on its memory.
- Where: `crates/superdb-runtime/src/op/spill.rs`; the
  `fuzz_sort_top_uniq_spilled` test in
  `crates/superdb-runtime/tests/sort.rs` checks spilled sorts against
  Go's sorts in memory.

## optimizer: `sort | tail` becomes a `top` that returns other values (Go bug)

- What: Go's `replaceSortAndHeadOrTailWithTop` turns `sort k | tail n`
  into `top n` with each key's order reversed, but it keeps each key's
  nulls where they were and `top` returns its values in the reversed
  order and takes the first of equal values, not the last.  So
  `values 1,2,null,3 | sort this desc | tail 2` gives `1 2` (the tail
  of `3 2 1 null` is `1 null`), and
  `values {a:1,s:1},{a:1,s:2},{a:2,s:3} | sort a | tail 2` gives
  `{a:2,s:3} {a:1,s:1}` (should be `{a:1,s:2} {a:2,s:3}`).  No `top`
  gives a stable sort's tail in order, so the fix is to not replace
  `sort | tail`.
- Why: the query returns the wrong values.
- Where: Go's `compiler/optimizer/optimizer.go`.  NOT YET FIXED in Rust:
  `replace_sort_and_head_or_tail_with_top` in
  `crates/superdb-compiler/src/optimizer/mod.rs` copies the rewrite.
  The runtime's tests run DAGs that Go compiles, so `tests/sort.rs`
  avoids `sort | tail`.

## optimizer: `sort | skip | head` becomes a `top` and `skip`

- What: Rust rewrites `sort | skip m | head n` (e.g., `ORDER BY ...
  LIMIT n OFFSET m`) as `top m+n | skip m` when n > 0 and m+n is at
  most 10000.  Go leaves it a full sort.
- Why: `top` keeps only m+n values.  It keeps values with equal keys in
  input order, as `sort` does, so the results are the same.  For a larger
  m+n, `top` can be slower than the sort.
- Where: `replace_sort_and_head_or_tail_with_top` in
  `crates/superdb-compiler/src/optimizer/mod.rs`; tested by
  `compiler/ztests/sort-skip-head-to-top.yaml`.  Go has this in
  superdb/super#7848, which wasn't merged.

## joins: full joins drop unmatched rows (Go bug, fixed in Rust)

- What: Go's full joins don't emit all the unmatched rows.  The hash
  join emits the left side's but not the right side's, and the nested
  loop join emits neither:
  `printf '{k:1}\n{k:2}\n' > l.sup; printf '{k:2}\n{k:3}\n' > r.sup`, then
  `super -s -c 'select l.k as lk, r.k as rk from l.sup l full join r.sup r on l.k=r.k'`
  prints `{lk:2,rk:2}` and `{lk:1,rk:null}` but not `{lk:null,rk:3}`,
  and with `on l.k>r.k` prints nothing rather than all four rows with
  a null.  Go's `HashJoin` tracks hits and drains unmatched rows only
  on the left side, and `nestedLoopJoin` tracks them only for left,
  right and anti joins.  The Rust runtime emits both sides' unmatched
  rows, whichever side it builds its table from.
- Why: a full outer join keeps the rows of both sides.
- Where: `HashJoin` in `crates/superdb-runtime/src/op/hashjoin.rs` and
  `NestedLoopJoin` in `op/nestedloopjoin.rs`; the cases in
  `crates/superdb-runtime/tests/join.rs` (`DIVERGENT`).  Go's
  `runtime/op/hashjoin.go` and `nestedloopjoin.go`.  Not yet fixed in
  Go.
- Issue: [#6310](https://github.com/superdb/super/issues/6310)

## joins: hangs on a fork into a join (shared with Go, not yet fixed)

- What: a join over the branches of one fork can hang, in Go and in
  Rust, in two ways.  With `-dynamic`, L.sup holding `{a:0} {a:1}
  {a:2} {a:3}`, B.sup holding `{a:0}` to `{a:2999}`, and Bad.sup
  holding `{a:1}` and then `{a:` (a syntax error):
  - A head in a branch and a head after the join:
    `from L.sup | fork (head 1) (pass) | left join on left.a=right.a | head 1`,
    `from L.sup | fork (head 3) (pass) | join on left.a=right.a | head 2`, and
    `from L.sup | fork (head 1) (pass) | left join on left.a<right.a | head 1`.
    The branch's head reaches its limit, passes done to its route and
    returns EOS.  Then the head after the join passes done to the join,
    which passes it to both parents, so the branch's head passes a
    second done to its route.  The route blocks on it, because the
    router is waiting to send to the other branch, which the join no
    longer pulls.
  - An error on one side:
    `from B.sup | fork (join (from Bad.sup) on left.a=right.a) (pass) | join on left.left.a=right.a | count()`
    should fail with `Bad.sup: EOF`.  The race between the outer
    join's parents stops at the error, but the other side stays
    blocked on its route, because the router is waiting to send to the
    branch that failed, which no one pulls any more.
  Hangs measured on an M-series Mac (Go killed after 5s, 10s for the
  error case; Rust after 5s, on the in-process runtime):

  | query                       | Go      | Rust   |
  |-----------------------------|---------|--------|
  | `head 1`, left hash join    | 2 of 20 | 0 of 20 (4 of 10 in review) |
  | `head 3`, hash join, head 2 | 0 of 20 | 0 of 20 (3 of 5 in review) |
  | `head 1`, nested loop join  | 1 of 20, and one run hung for 54 minutes | 8 of 20 |
  | error on one side           | 6 of 10 (the rest print `Bad.sup: EOF`) | 10 of 10 |

- Why: a hang is a bug, but both come from how done works between a
  fork's router and its routes (a route that has taken done blocks on
  another, and nothing stops a router waiting on a route whose
  consumer has gone).  Patching the joins would cover only these
  cases, so the fix waits for a redesign of the router's done handling
  after parity (PORT.md, "After parity").
- Where: `crates/superdb-runtime/src/op/router.rs`,
  `op/hashjoin.rs` (`HashJoin::pull` and `pull_race`) and
  `op/nestedloopjoin.rs`; Go's `runtime/op/router.go`, `hashjoin.go`
  and `nestedloopjoin.go`.  Not yet fixed in Go or Rust.

## zeekio: the writer's type error shows a Go struct (Go bug, fixed in Rust)

- What: for a type Zeek can't represent, Go's error formats the type
  with `%s`: `echo '{a:1::(int64|string)}' | super -i sup -f zeek -`
  says `type &{%!s(int=48) [%!s(*super.TypeOfInt64=&{}) ...]}: type
  cannot be represented in zeek format`, and `{a:null}` says `type
  &{}: ...`.  Rust names the type in SUP: `type int64|string: ...`,
  `type null: ...`.
- Where: `crates/superdb-sio/src/zeekio/writer.rs` (`incompatible`);
  Go's `sio/zeekio/writer.go` (`ErrIncompatibleZeekType`).  Not yet
  fixed in Go.

## zeekio: the writer escapes a code point, not its UTF-8 bytes (Go bug, fixed in Rust)

- What: Go's Zeek writer escapes an unprintable non-ASCII character as
  `\x` and the low bytes of its code point, which reads back as other
  characters: `{a:"x​y"}` is written `x\x20\x0by` and reads back
  as `"x \u000by"`.  Rust escapes each UTF-8 byte (`x\xe2\x80\x8by`),
  as Zeek does, so the string round-trips.
- Where: `crates/superdb-sio/src/zeekio/writer.rs` (`format_string`);
  Go's `sio/zeekio/format.go`.  Not yet fixed in Go.

## zeekio: the reader decodes `\x` with one bad hex digit (Go bug, fixed in Rust)

- What: Go's `parseZeekEscape` accepts `\xhh` when either `h` is a hex
  digit (it tests with `||`), so `a\xg4b` reads as `"a\\xf4b"` (the
  `g` decodes as 15, giving byte 0xf4, which is then hex-escaped as
  invalid UTF-8).  Rust decodes `\x` only before two hex digits and otherwise
  keeps the backslash, as Go does for other unknown escapes:
  `"a\\xg4b"`.
- Where: `crates/superdb-sio/src/zeekio/escape.rs`; Go's
  `sio/zeekio/escape.go`.  Not yet fixed in Go.

## zeekio: the reader escapes a U+FFFD in a string that isn't UTF-8 (Go bug, fixed in Rust)

- What: when an unescaped Zeek string isn't valid UTF-8, Go escapes
  its invalid bytes as `\xhh`, but `utf8.DecodeRune` returns
  `RuneError` for a valid U+FFFD too, so Go escapes U+FFFD's three
  bytes as well: the string `\xef\xbf\xbd` then `b\xa0` (a real
  U+FFFD, `b`, an escaped 0xa0) reads as `"\\xef\\xbf\\xbdb\\xa0"`.
  Rust keeps the U+FFFD: `"�b\\xa0"`.
- Where: `crates/superdb-sio/src/zeekio/escape.rs` (`escape_zeek_hex`);
  Go's `sio/zeekio/escape.go` (`EscapeZeekHex`).  Not yet fixed in Go.

## csvio: a quoted field in a final line without a newline (Go bug, fixed in Rust)

- What: Go's CSV preprocessor rewrites a field like `"x,y" z` (text
  after a quoted part) as one quoted field, except at the end of input
  without a final newline: `printf 'a,b\n1,"x,y" z' | super -i csv -`
  fails with `record on line 2: wrong number of fields`, while the
  same input with a newline reads `{a:1.,b:"x,y z"}`.  Rust reads both.
- Where: `crates/superdb-sio/src/csvio/preprocess.rs`; Go's
  `sio/csvio/preprocess.go`, which drops the pending field at EOF.
  Not yet fixed in Go.

## csvio: a `\r` before a delimiter ends the line (Go bug, fixed in Rust)

- What: after a quoted field, Go's preprocessor moves a `\r` into the
  line ending even when a delimiter, not a newline, follows it, so
  `printf 'a\n"x"\r,y\n' | super -i csv -` reads two records,
  `{a:"x"}` and `{a:"y"}`.  Rust moves the `\r` only at the end of a
  line and fails as encoding/csv does for the field count: `record on
  line 2: wrong number of fields`.  Go does the same with a `\r` just
  inside the closing quote: `"x""\r",42` ends the line after `"x"`,
  where Rust reads the field `x"\r`.
- Where: `crates/superdb-sio/src/csvio/preprocess.rs`; Go's
  `sio/csvio/preprocess.go`.  Not yet fixed in Go.

## anyio: CSV and TSV detection fails on a first line over 4 KiB (Go bug, fixed in Rust)

- What: Go's `isCSVStream` reads the first line with `ReadSlice('\n')`
  on a 4096-byte bufio.Reader, so a CSV whose header is longer isn't
  detected (`csv: line 1: bufio: buffer full` in the detection error):
  a 1000-column header such as `c0,c1,...,c999` fails in Go.  Rust
  looks at the whole first line, up to 16 MiB (the size of the record
  that replays a stream), and fails with Go's `bufio: buffer full`
  beyond that, so an endless input without a newline, such as
  /dev/zero, fails quickly whether it seeks or not.
- Where: `crates/superdb-sio/src/anyio/reader.rs` (`is_csv_stream`);
  Go's `sio/anyio/reader.go`.  The format harness checks it
  (`detects_wide_csv`).  Not yet fixed in Go.

## lineio: invalid UTF-8 becomes U+FFFD when read

- What: Go's line reader keeps a line's bytes as they are, so
  `printf 'a\xffb\n' | super -i line -f line -` writes the 0xff back.
  Rust replaces each invalid byte with U+FFFD, as the JSON reader does
  ("jsonio: invalid UTF-8 in strings becomes U+FFFD when read").
- Why: `superdb::Value::String` must be valid UTF-8.
- Where: `crates/superdb-sio/src/lineio.rs`.

## parse_uri: non-UTF-8 bytes become U+FFFD

- What: a percent escape in a URI can decode to bytes that aren't
  UTF-8 (e.g., `parse_uri("http://h/%ff").path`).  Go keeps them in its
  string, and its SUP formatter writes each as the escape `\ufffd`.
  Rust replaces each such byte with U+FFFD (one per byte, as Go
  decodes them), which SUP writes as the character: the same string
  when read back, but different bytes in BSUP.  In query keys, two keys
  that differ only in such bytes stay apart in Go and merge in Rust,
  and they can sort differently.
- Why: `superdb::Value::String` must be valid UTF-8.
- Where: `crates/superdb-runtime/src/expr/function/string.rs`
  (`ParseUri`, `go_lossy`).  `crates/superdb-runtime/tests/parse_uri.rs`
  compares with Go over random and malformed URIs, reading `\ufffd` and
  U+FFFD as the same and keeping such escapes out of query keys.

## csvio, tsv and zeekio: values formatted with Go's SUP formatter bugs

- What: the CSV, TSV and Zeek writers format values with SUP's
  formatter, so they have its divergences: Go writes a float -0 as
  `0` ("SUP formats -0.0 as `0.`"), and the CSV and TSV writers write
  an empty array, set or map field as `[]`, `set[]` or `|{}|` without
  its type ("SUP: an empty container at the top level loses its
  type").  Rust writes `-0` and `[]::[int64]`.
- Where: `crates/superdb-sio/src/csvio/mod.rs`,
  `crates/superdb-sio/src/zeekio/writer.rs`.  The format harness
  computes Go's output from Rust's for these.

## anyio: gzip input (Go bugs, fixed in Rust)

- What: after a gzip member, Go's reader expects another member or the
  end of the input, so bytes after one fail: `(gzip -c a.sup; echo)
  | super -s -` fails with `unexpected EOF`, and ten or more other
  bytes with `gzip: invalid header`.  (Go's JSON reader drops the
  `unexpected EOF` of a tail under ten bytes, but not the header
  error.)  Rust, as gzip(1) does, ends the input at bytes after a
  member that don't begin another.  Go also reads a stream of only a
  gzip header, or one cut off before a member's trailer, as if it were
  complete;
  Rust fails with `unexpected EOF`.  Rust's error for corrupt deflate
  data is `flate: corrupt input`, without the offset Go's has.
  The same reader decodes an HTTP body with `Content-Encoding: gzip`
  (`gzip_decoder`), with Go's errors (`gzip: invalid header`, `gzip:
  invalid checksum`, `unexpected EOF`), so bytes after a member end such
  a body too, where Go's transport fails (`unexpected EOF`).
- Where: `crates/superdb-sio/src/anyio/gzip.rs`; Go's
  `sio/anyio/gzip.go` and `compress/gzip`.  Not yet fixed in Go.

## csvio and tsv: an endless line of NUL bytes is read forever (Go bug, fixed in Rust)

- What: Go's CSV and TSV readers have no limit on the length of a
  line, so `super -i csv /dev/zero` (or `-i tsv`) reads forever,
  growing a field in memory.  Rust fails on any line whose first
  16 MiB are all NUL bytes, as soon as it has read them, with `line N:
  line of NUL bytes too long` (Go has no message for it), so /dev/zero
  fails in a tenth of a second.  Such a line fails even if other bytes
  follow the NULs, where Go reads it: e.g., 17,000,000 NULs followed
  by `x,b`, a newline, and `1,2` is read by Go as one record and fails
  in Rust.  Any other line reads up to 4 GiB, the most a string
  vector's 32-bit offsets hold, as in Go (whose offsets are 32-bit
  too), and fails beyond with `line N: line too long`.  A quoted field
  that spans lines counts by line.
- Where: `crates/superdb-sio/src/csvio/preprocess.rs`
  (`MAX_NUL_LINE_SIZE`, `MAX_LINE_SIZE`, `Preprocess::read_byte`); Go's
  `sio/csvio/preprocess.go`.  Pinned by `line_limits` and
  `endless_nul_line_fails` there.  Not yet fixed in Go.

## csvio, tsv and zeekio: a duplicate flattened column panics (Go bug, fixed in Rust)

- What: flattening `{"a.b":1,a:{b:2}}` gives two columns named `a.b`,
  and `super -i sup -f csv -` (or tsv, or zeek) panics in Go with
  `duplicate field: "a.b"`.  Rust fails with that error.
- Where: `crates/superdb-sio/src/flatten.rs` (`check_unique`),
  `crates/superdb-sio/src/csvio/mod.rs`; Go's
  `runtime/sam/expr/flattener.go`.  Not yet fixed in Go.

## csvio: invalid UTF-8 in a header becomes U+FFFD

- What: Go keeps the bytes of a CSV header as the field name, so
  `printf 'a\xffb\n1\n' | super -i csv -f csv -` writes the 0xff
  back.  Rust replaces each invalid byte with U+FFFD, as for strings
  ("lineio: invalid UTF-8 becomes U+FFFD when read").
- Why: a field name must be valid UTF-8.
- Where: `crates/superdb-sio/src/csvio/mod.rs`.

## jsonio: JSON detection reads on after a syntax error (Go bug, fixed in Rust)

- What: on input that isn't JSON, Go's value reader fills and then
  grows its buffer, to 512 MiB, before it reports the syntax error, so
  detecting the format of a large CSV file reads much of it into
  memory, and on standard input it fills the 8 MiB detection buffer.
  Rust reports a syntax error the scanner can't blame on the end of
  the buffer at once.  The error can differ: for input over 512 MiB Go
  says `value exceeded max buffer size`, and in detection over standard
  input `buffer exceeded max size trying to infer input format`, where
  Rust says `invalid JSON value`.
- Where: `crates/superdb-sio/src/jsonio/valreader.rs`; Go's
  `sio/jsonio/valreader.go`.  Not yet fixed in Go.

## anyio: detection replays more of a stream than Go's

- What: to detect the format of a stream (a pipe), Go replays its
  start from a buffer with a `MaxBufferSize` of 10 MiB that, grown by
  `slices.Grow`, holds up to about 10.4 MB.  Rust's holds 16 MiB, so
  it detects every stream Go does and some Go doesn't (e.g., a first
  JSON value of 12 MB).
- Where: `crates/superdb-sio/src/anyio/input.rs` (`Track`); Go's
  `sio/anyio/recorder.go`.

## sup: the lexer's lookahead at the end of input depends on reads (Go bug, fixed in Rust)

- What: Go's SUP lexer `peek(n)` returns nothing at the end of the
  input only if the read that came up short brought in no bytes, so
  whether the last value reads can depend on how the input arrives: a
  pipe that delivers `{a:`, `1` and `}` separately fails with
  `unexpected EOF` after `{a:1}`, which reads whole.  Rust returns
  nothing whenever fewer than `n` bytes are left.
- Where: `crates/superdb/src/sup/lexer.rs` (`peek`); Go's
  `sup/lexer.go`.  The format harness checks every format read a byte
  at a time (`reads_dont_depend_on_read_sizes`).  Not yet fixed in Go.
- Issue: [#2057](https://github.com/superdb/super/issues/2057), which
  asked for more tests of the lexer

## rename: computed field names crash Go (Go bug, fixed in Rust)

- What: a rename whose path has a computed field name (`this[expr]`)
  crashes Go's vector runtime with "panic: bad uvarint: 0":
  `echo '{t:"foo",src:"bar"}' | super -s -c 'rename this[t]:=src' -`.
  Go's `Renamer` evaluates the paths on a value of the record's type
  with no bytes (`super.NewValue(vec.Type(), nil)`), so a `this[t]`
  reads nothing.  The Rust runtime computes each value's paths and
  renames the values with the same paths together, which gives the
  outputs of Go's own `runtime/sam/op/ztests/rename-dynamic-field.yaml`
  (skipped in Go: "dynamic fields are unimplemented in vam").  A name
  that's an error gives `rename: <message>`, one that isn't a string is
  cast to one, and a missing field gives the vector runtime's
  `no such field` error.  Where a name can't be computed because the
  path before it doesn't lead to a record (or a map with string keys),
  as for `rename x[x.k]:=x.a` on `{x:1}` or `{y:1}`, the value is
  unchanged, as it is when a static path is absent.  So in a union,
  values that aren't records (or maps) are unchanged, keeping the
  union's type and its name, and a renamed value is renamed in every
  member of its union that has the field, as by a static rename, at
  the top level as nested: `rename this[k]:=a` on
  `{a:1,k:"b"}::({a:int64}|{a:int64,k:string})` gives
  `{b:1,k:"b"}::({b:int64}|{b:int64,k:string})`.  Values with
  different renames get different union types, so a value's type never
  depends on its neighbors'.  An error wraps the value with its union
  type.  On a map with string keys, Rust renames the key,
  as it does for a static path: `rename this[n]:=a` on
  `map{"n":"c","a":"v"}` gives `map{"c":"v","n":"c"}`, where Go (which
  doesn't crash here) leaves the map unchanged.  Likewise a computed
  name that's missing is an error on a map as on a record:
  `rename this[k]:=a` on `map{"a":"v"}` gives
  `error("rename: no such field k")` (wrapped around the map), where Go
  leaves the map unchanged.
- Where: `crates/superdb-runtime/src/expr/renamer.rs` and
  `expr/lval.rs`; the cases in `crates/superdb-runtime/tests/recordops.rs`
  (`DIVERGENT`).  Go's `runtime/expr/renamer.go`.  Not yet fixed in Go.

## rename: renaming nothing drops a record's type name (Go bug, fixed in Rust)

- What: a rename that renames nothing in a record of a named type
  gives the record with its underlying type, so
  `echo 'type foo={a:int64} {a:1}::foo' | super -s -c 'rename c:=x' -`
  gives `{a:1}` rather than `{a:1}::foo`.  Go's `dstType` gives the
  record type it was handed (`TypeRecordOf` of the value's type) when
  the field is absent.  Rust gives the value as it is when the renamed
  type equals the type it started from.  (A record a rename changes
  loses its name in both, since its type changes.)
- Where: `Renamer::rename_record` and `rename_path` in
  `crates/superdb-runtime/src/expr/renamer.rs`.  Go's
  `runtime/sam/expr/renamer.go`.  Not yet fixed in Go.

## rename: fields of nested named records aren't renamed (Go bug, fixed in Rust)

- What: rename leaves a field of a nested record of a named type as it
  is: `echo 'type foo={a:int64,b:int64} {x:{a:1,b:2}::foo}' | super -s -c 'rename x.c:=x.a' -`
  gives the input unchanged, though `drop x.a` and `put x.c:=1` change
  that record (giving `{x:{b:2}}` and `{x:{a:1,b:2,c:1}}`).  Go's
  `dstType` descends only into a field of type `*super.TypeRecord`.
  Rust renames in the record under the name, so this gives
  `{x:{c:1,b:2}}`.
- Where: `needs_vector_rename` and `Renamer::rename_path` in
  `crates/superdb-runtime/src/expr/renamer.rs`.  Go's
  `runtime/sam/expr/renamer.go`.  Not yet fixed in Go.

## put, drop and rename: records in unions (Go bug, fixed in Rust)

- What: Go's put, drop and rename treat a record in a union as a value
  that isn't a record, though field access and record spreads see
  through unions.  With `r={a:1,b:2}::({a:int64,b:int64}|int64)`:
  - `put c:=1` on `r` gives `error({message:"put: not a record",...})`,
    while `put x.c:=1` on `{x:r}` puts `c` into the record.
  - `drop a` on `r`, and `drop x.a` on `{x:r}`, leave it as it is.
  - `rename c:=a` on `r`, and `rename x.c:=x.a` on `{x:r}`, leave it
    as it is.
  Rust puts into, drops from and renames in each record member of a
  union.  drop and rename give a union of the changed members and the
  others (`drop a` on `r` gives `{b:2}::(int64|{b:int64})`, and on
  `1::({a:int64,b:int64}|int64)` gives `1::(int64|{b:int64})`); a
  record member whose fields are all dropped becomes `{}`.  put wraps
  an error around each value of a member that isn't a record, keeping
  the value's union type, as Go does.
- Maps with string keys in unions are the same: Go's put, drop and
  rename treat them as values that aren't maps, and Rust changes them
  as it does maps outside unions.  `put c:=1` on
  `map{"a":1}::(map{string:int64}|int64)` gives `map{"a":1,"c":1}` in
  Rust and `error({message:"put: not a record",...})` in Go.
- Where: `crates/superdb-runtime/src/expr/putter.rs`, `expr/dropper.rs`
  (`drop_union`) and `expr/renamer.rs` (`rename_union`), with
  `as_union` in `expr/mapspread.rs` and `merge_into_one` in
  `expr/listexpr.rs`; the cases in
  `crates/superdb-runtime/tests/recordops.rs` (`DIVERGENT`).  Go's
  `runtime/expr/putter.go`, `dropper.go` and `renamer.go`.  Not yet
  fixed in Go.
- Issue: [#7695](https://github.com/superdb/super/issues/7695)

## rename: renaming nothing in a map keeps its type (Rust behavior we keep)

- What: a rename that changes nothing inside a map with string keys
  narrows the map's value type in Go but not in Rust:
  `echo 'map{"a":{},"x":1::(int64|string)}' | super -s -c 'rename x.c:=x.a' -`
  gives `map{"a":{},"x":1}` in Go and
  `map{"a":{},"x":1}::map{string:int64|string|{}}` in Rust.  Go's
  `renameMap` rebuilds the map's values even when nothing in them is
  renamed, and the rebuilt union has only the types present.  Rust
  gives the value unchanged when nothing is renamed, the same
  principle as the fix for "rename: renaming nothing drops a record's
  type name" above.  (drop still narrows the type in this case, in
  both Go and Rust, and is left as it is.)
- Where: `Renamer::rename_map` and `rename_path` in
  `crates/superdb-runtime/src/expr/renamer.rs`; the case in
  `crates/superdb-runtime/tests/recordops.rs` (`DIVERGENT`).  Go's
  `runtime/expr/renamer.go`.

  and `nestedloopjoin.go`.  Not yet fixed in Go or Rust.  The same
  done handling hangs subquery bodies: see "subquery: done after a fork
  or switch merges hangs (shared with Go, not yet fixed)".

## subquery: a body that passes done before it pulls its value hangs (Go bug, fixed in Rust)

- What: with input `{a:[1]} {a:[2]} {a:[3]}`, each of these hangs in
  Go:
  - `values (head 0)` (Rust: no output)
  - `values {x:(unnest a | head 0)}` (Rust: `{}` three times)
  - `values (unnest a | head 0 | count())` (Rust: `0` three times)
  - `unnest a into (head 0)` (Rust: no output)

  Go's `Subquery.Eval` sends each value to its body on a channel with
  a buffer of one.  `head 0` passes done without pulling, so the value
  stays in the channel, and sending the next value blocks forever.
  With one input value, nothing more is sent, so Go doesn't hang.  The
  outputs are those of the same queries with `where false` for
  `head 0`, which Go runs.
- Why: a hang is a bug.
- How: before it sends a value, the Rust subquery takes out any value
  its body didn't pull for the last one.  (A body whose fork branch has
  `head 0`, e.g., `values (unnest a | fork (head 0) (pass) | count())`,
  also hangs in Go, for the reasons in "runtime: done after EOS or head
  0 in a branch hangs a fork or switch"; each value is a new stream for
  the body, and the router's fix covers these.  It doesn't cover done
  that arrives after the branches merge: see "subquery: done after a
  fork or switch merges hangs (shared with Go, not yet fixed)".)
- Where: `Subquery::eval` in `crates/superdb-runtime/src/op/subquery.rs`;
  tests `done_before_pull` and `head_zero_in_branch_go_hangs` in
  `crates/superdb-runtime/tests/unnest.rs`.  Go's
  `runtime/op/subquery.go`.  Not yet fixed in Go.

## subquery: empty vectors from the body are skipped

- What: Go takes the first vector its subquery's body returns as the
  value, even if it's empty, which would make the subquery's result
  shorter than its input and misalign every later value.  The Rust
  subquery skips empty vectors.  No Go operator was found to return an
  empty vector here, so there's no repro.
- Why: an empty vector holds no values, so it can't be one.
- Where: `subquery_body_pull` in
  `crates/superdb-runtime/src/op/subquery.rs`; Go's
  `subqueryBodyPull` in `runtime/op/subquery.go`.

## unnest: an error for a non-array value goes in a record only among fused arrays (Go bug, fixed in Rust)

- What: `unnest a with id` outputs an error, as it is, for a record
  whose `a` isn't an array, but Go puts the error in the record when
  `a` is a fused (super) value whose batch also has arrays:
  `printf '{"id":6,"a":"notarray"}\n{"id":7,"a":[{"x":1},{"y":"s"}]}\n' | super -i json -s -c 'unnest a with id' -`
  gives `{a:error({message:"unnest: encountered non-array value",on:"notarray"}),id:6}`,
  but with the first line alone, or the same values in SUP, it gives
  `error({message:"unnest: encountered non-array value",on:"notarray"})`.
  So the output for one value depends on its neighbors.  Go's
  `flattenRecord` gets the unnested values of the field with their
  offsets, and once `flattenDynamic` has merged the errors for
  non-array values with the elements of arrays, it can't tell them
  apart, so it puts both in records.  An error that is an element of an
  array (`[error("e")]`) rightly goes in a record.
- Why: a value's output shouldn't depend on the other values in its
  batch.  The Rust runtime outputs the error as it is, as Go does
  without fusion.
- How: `flatten` also returns the positions of errors for non-array
  values among the elements, and `flatten_record` outputs those as
  they are and puts only elements in records.  (Rust's record
  expression splits records of different types, so JSON input doesn't
  reach this path; SUP super values do.)
- Where: `crates/superdb-runtime/src/op/unnest.rs` (`Flat::errs`,
  `flatten_dynamic`, `flatten_record`); tests `json_inputs` (whose Go
  references take the error out of the record) and
  `nonarray_error_in_fused_record` in
  `crates/superdb-runtime/tests/unnest.rs`.  Go's
  `runtime/op/unnest.go`.  Not yet fixed in Go.

## subquery: evaluating many values at once gives the per-value results

- What: Go's `vector-subquery` branch evaluates a correlated subquery whose
  body has only filter, values, put, drop, rename, unnest, pass and keyless
  aggregates on a whole vector at once (`op.VectorSubquery`).  Its results
  can differ from those of evaluating the body once per value: the last
  digits of float sums, the types that `map` returns, the value `any`
  picks, and the values of volatile functions, whose calls change order.
  It also holds everything the body makes of a vector at once, however
  many times larger than the vector that is.
- How: Rust's `VectorSubquery` is meant to give the results of the
  per-value path, types and digits included, and its tests have found no
  others:
  - A body that calls a function whose calls can't be moved, such as `now`,
    `put` or `uuid`, one that may declare a named type, or `map` is still
    run once per value (`Batching` in `rungen/subquery.rs`).
  - Where the values of a vector may make a difference, it evaluates one
    value at a time from then on, with the same steps (`OneRow` in
    `op/aggregate.rs`).  That includes sums of floats from most function
    calls, which might be in constants, whose sums multiply; aggregations
    of values of mixed types; bodies that output values of mixed types
    without aggregating them; and `put`, `drop` or `rename` on maps whose
    values would get a type from the other maps.  Such queries gain
    nothing.
  - It evaluates a vector in runs.  Before each step, a run whose values
    would take more than 256 KiB if copied (less in recursive calls) is
    split between input values, and later runs are sized by how much larger
    the steps made the ones before.  A run of several values can still take
    a few times that when a step makes values larger than those before
    suggested.  One value's evaluation isn't split, so it takes what it did.
- Where: `crates/superdb-runtime/src/op/vsubquery.rs`.  Checked by
  `crates/superdb-runtime/tests/subquery.rs`, which compares it with the
  per-value path on hand-written and random queries.

## min and max of strings in nested constants (Go bug, fixed in Rust)

- What: Go panics ("vector.Any is *vector.Const, not *vector.String") on
  the min or max of strings in a constant of a constant, such as the errors
  of a constant column: with a BSUP file whose vectors hold `{c:[1.5,1.5]}`
  and values without a field `n` of c's elements,
  `unnest c | values under(n) | min(this)`.  Rust returned null; it now
  returns the string.
- Where: `flatten_strings` in
  `crates/superdb-runtime/src/expr/agg/minmax.rs`; Go's `stringMinMax` in
  `runtime/expr/agg/minmax.go`.  Checked by `min_max_of_nested_constants`
  in `expr/agg/tests.rs`.  Not yet fixed in Go.

## subquery: done after a fork or switch merges hangs (shared with Go, not yet fixed)

- What: a subquery body that passes done after its fork or switch
  branches merge can hang, in Go always and in Rust sometimes.  On 30
  rows of `{a:[i,i+1]}` (i = 0 to 29):

  | query                                              | Go     | Rust (this branch) | Rust (review) |
  |----------------------------------------------------|--------|--------------------|---------------|
  | `values (fork (pass) (pass) \| head 1)`            | 5 of 5 | 16 of 40           | 15 of 40      |
  | `values (unnest a \| fork (pass) (pass) \| head 1)` | 5 of 5 | 11 of 40           | 11 of 40      |
  | `unnest a into (fork (pass) (pass) \| head 1)`      | 5 of 5 | 10 of 40           | about 1 in 35 |

  and on `{a:[1,2,3]} {a:[4,5]} {a:[]} {a:[6]}`,
  `values (unnest a | switch this case 1 (count()) case 2 (count()) default (count()) | head 1 | count())`
  hangs Rust 8 of 200 runs (Go: every run).  (Go killed after 3s, Rust
  after 3s, on the in-process runtime, M-series Mac.)  Each value is a
  new stream for the body.  In Rust, a route that has returned EOS for
  stream i treats done as a no-op (its `at_eos` shortcut in
  `Route::pull`), but the combine has already resumed it for stream
  i+1, so `head`'s done for stream i+1 hits the stale shortcut and
  never reaches the router, which then waits on a route no one pulls.
- Why: a hang is a bug, but this is the router's done handling, the
  design bug shared with Go behind "joins: hangs on a fork into a join
  (shared with Go, not yet fixed)", so it's fixed with that, after
  parity (PORT.md, "After parity"), not patched here.  A reviewer's
  suggested design: tag done with a stream number, so the router
  applies a done for its current stream and drops a stale one.
- Where: `Route::pull` in `crates/superdb-runtime/src/op/router.rs` and
  `op/combine.rs`; Go's `runtime/op/router.go` and `combine.go`.  No
  test runs these queries (they would hang CI), and
  `crates/superdb-runtime/tests/unnest.rs` keeps every fork or switch in
  a subquery body free of done after the merge.  Not yet fixed in Go or
  Rust.

## slice: fused bounds over fused JSON take other rows' elements (Go bug, fixed in Rust)

- What: on JSON input fused with `fuse`, where the bounds `i` and `j`
  are fused (union) values too, Go's `x[i:j]` sometimes returns
  elements from other rows' `x`.  Rust's result for each row is what
  Go gives when that row is run alone.  Found by a differential run of
  random slice queries; there's no small repro yet.
- Where: `crates/superdb-runtime/src/expr/slice.rs`; Go's
  `runtime/expr/slice.go`.
  Not yet fixed in Go.

## slice: a start past the end panics (Go bug, fixed in Rust)

- What: Go panics on a slice of an array, set or bytes value whose
  start is past its end but no greater than the slice's end:

      super -s -c 'values [1,2,3][5:10]'
      super -s -c 'values 0x010203[5:10]'
      super -s -c 'values {a:[]::[int64]} | values a[1:2]'

  `FixSliceBounds` clamps the end to the length but leaves the start,
  so for arrays and sets the new offset is negative (an out-of-range
  index) and for bytes `slice[start:end]` is out of bounds.  Strings
  don't panic, since `UTF8PrefixLen` clamps the start, and give "".
  Rust clamps the start to the end, so each of these is empty
  (`[]::[int64]`, `0x`), as for strings.
- Where: `crates/superdb-runtime/src/expr/slice.rs`
  (`fix_slice_bounds`); Go's `runtime/sam/expr/slice.go`
  (`FixSliceBounds`) and `runtime/expr/slice.go`.  The differential
  test `crates/superdb-runtime/tests/compare.rs` (`go_bugs_fixed`)
  checks Rust's results and that Go still fails.

## array and set expressions: spreading a value of a named type panics (Go bug, fixed in Rust)

- What: Go panics on a spread of an array or set of a named type in an
  array or set expression:

      echo 'type myarr=[int64] {a:[1,2]::myarr}' | super -s -c 'values [...a,0]' -

  `unwrapSpread` checks the kind, which is that of the underlying
  type, but then expects the vector itself to be an array or set,
  not a named one.  Rust spreads the underlying array or set, giving
  `[1,2,0]`.
- Where: `crates/superdb-runtime/src/expr/listexpr.rs`
  (`unwrap_spread`); Go's `runtime/expr/arrayexpr.go`.  Checked by
  `go_bugs_fixed` in `crates/superdb-runtime/tests/compare.rs`.

## array and set expressions: spreading an empty list of a union type panics (Go bug, fixed in Rust)

- What: Go panics on a spread of empty arrays or sets whose element type
  is a union next to an element of another type:

      echo '{a:[1,"s"]} {a:[]}' | super -s -c 'fuse | values [...a,0.1]' -

  The elements are an empty vector (or, for `...a[:0]`, a view) of type
  `int64|string`, not a union vector, so `FlattenUnions` leaves it and
  `NewUnionFromDynamic` asks for a union with a union member.  Rust
  flattens it to an empty vector of each member type, giving `[0.1]::[int64|float64|string]` for the empty
  array, the type both give without the `fuse`.
- Where: `crates/superdb-vector/src/union.rs` (`flatten_unions`); Go's
  `vector/union.go`.  Checked by the ztest
  `list-spread-empty-union.yaml`.

## index and dot: a lookup in a map with error keys panics (Go bug, fixed in Rust)

- What: Go panics on an index or field access of a map whose keys are
  errors, unless the index is itself an error:

      super -s -c 'values map{error(1):2}[1]'
      super -s -c 'values map{error(1):2}["x"]'
      super -s -c 'values map{error(1):2}.a'

  `lookupMap` compares the index with the keys with a lenient `==`,
  which returns a wrapped error for an error key, and `FlattenBool`
  panics on it.  Rust's `flatten_bool` takes an error for false, so an
  error key matches no index: the result is none for the index forms
  (as for any absent key) and an error ("no such field") only for a
  map with string keys.  `map{error(1):2}[error(1)]` is `error(1)` in
  both, since an error index is returned as is.
- Where: `crates/superdb-runtime/src/expr/index.rs` (`lookup_map`);
  Go's `runtime/expr/index.go` (`lookupMap`).  Checked by
  `go_bugs_fixed` in `crates/superdb-runtime/tests/compare.rs`.

## optimizer: a regexp match of a surrogate escape becomes a match of U+FFFD (Go bug, fixed in Rust)

- What: Go's optimizer rewrites a regexp match whose pattern is a
  literal as a string match (`StringMatchExpr`), and a literal with a
  surrogate escape becomes U+FFFD (`string(re.Rune)`), so
  `echo '"�"' | super -s -c 'values this ~ "\\x{D800}"' -` gives
  `true` (the DAG has `contains(this, "�")`).  A surrogate matches
  nothing in valid UTF-8, so the regexp itself never matches.  Rust's
  optimizer leaves such a pattern a regexp match, which gives `false`.
  This is the compiler's side of the grep bug in "functions: wrong
  results (Go bug)".
- Where: `crates/superdb-compiler/src/optimizer/stringmatch.rs`
  (`string_match_of`); Go's `compiler/optimizer/stringmatch.go`.  The
  runtime's differential test (`crates/superdb-runtime/tests/search.rs`)
  runs Go's DAGs, so it lists this as an expected difference.  Not yet
  fixed in Go.

## search: keywords miss case variants of another length (Go bug, fixed in Rust)

- What: Go's keyword search (`StringContainsFold`) compares the term
  with each run of the term's length in bytes, so it misses case
  variants whose UTF-8 encodings have another length:
  `echo '"xſy"' | super -s -c 'search s' -` gives nothing, and
  `search k` misses the Kelvin sign (U+212A), and `search ß` misses
  ẞ.  The regexp search `search /(?i)s/` matches all of them (Go's
  `foldFallbackMatcher` exists for exactly this).  Rust's keyword search
  matches the strings that the regexp `(?i)` followed by the quoted term
  matches, so `search s` keeps `"xſy"`.  This also applies to the text
  of a term that isn't a string (e.g., the `s` of `search 1s`).
- Why: Steve's call: a keyword search should ignore case as the
  regexp search does.
- Where: `crates/superdb-runtime/src/expr/search.rs`
  (`ContainsFoldMatcher`); Go's `runtime/expr/matcher.go` and
  `StringContainsFold` in `runtime/sam/expr/filter.go`.
  `crates/superdb-runtime/tests/search.rs` runs Go's regexp search for
  such terms (`go_term`) and pins Rust's results (`kelvin_sign`).  Not
  yet fixed in Go.
- Issue: [#1207](https://github.com/superdb/super/issues/1207)

## grep: a pattern of a named string type panics (Go bug, fixed in Rust)

- What: `printf 'type mystr=string\n{a:"x"::mystr}\n' | super -s -c 'values grep(a, "x")' -`
  panics in Go: its check of the pattern's type (`Type().ID()`)
  accepts a named string, but the code after it reads the vector as a
  plain string.  Rust treats a pattern of a named string type as its
  string, so this gives `true`.
- Where: `crates/superdb-runtime/src/expr/function/regexp.rs`
  (`Grep::call`); Go's `runtime/expr/function/grep.go`.  Pinned by
  `go_bugs_fixed` in `crates/superdb-runtime/tests/search.rs`.  Not yet
  fixed in Go.

## compiler: globs with non-ASCII characters match nothing (Go bug, fixed in Rust)

- What: Go's `reglob.Reglob` appends each byte of a glob as
  `string(c)` with `c` a byte, which makes a rune of each byte, so a
  non-ASCII character becomes the characters of its UTF-8 bytes:
  `search *ſ*` compiles to `^.*Å¿.*$`, and
  `echo '{s:"ſ"}' | super -s -c 'search *ſ*' -` gives nothing.  Rust's
  `reglob` copies the bytes, giving `^.*ſ.*$`, which matches.
- Where: `crates/superdb-compiler/src/semantic/functions.rs`
  (`reglob`), used for `search` globs and for table globs with a
  database attached (`from logs*`, `semantic/op.rs`); Go's
  `pkg/reglob/reglob.go`.  Pinned by `go_bugs_fixed`
  in `crates/superdb-runtime/tests/search.rs`, which compiles the query
  with the Rust compiler.  Not yet fixed in Go.

## upcast: a view of named values to an option type recurses forever (Go bug, fixed in Rust)

- What: Go's upcast to an option type pushes a view of values of a
  named type down with `PushViewOrConst`, which returns the view
  unchanged, and calls itself on it again until the stack overflows.
  Such a view appears when a batch casts values of a named type to
  several types, e.g.

      printf 'type mystr=string\n{a:"a"::mystr,b:<enum(x)>}\n{a:"a"::mystr,b:<option(int64)>}\n' |
        super -s -c 'values upcast(a,b)' -

  crashes ("goroutine stack exceeds 1000000000-byte limit"), though
  each row alone gives an error.  The Rust port had the same loop (the
  view under the name is pushed, but the name wrapped around it isn't),
  and overflowed its stack too.  Rust now pushes the view under the
  name, keeps the name, and gives each row's result alone:
  `error({message:"upcast: value not a subtype of enum(x)",on:"a"::mystr})`
  and the same for `option(int64)`.
- Why: a crash is a bug, and a result must not depend on the batch.
- Where: `crates/superdb-runtime/src/expr/function/fuse.rs`
  (`Upcast::to_option`); Go's `runtime/expr/function/upcast.go`
  (`toOption`).  Checked by `go_bugs_fixed` in
  `crates/superdb-runtime/tests/cast.rs`.  Not yet fixed in Go.

## downcast: a result per element panics in a batch (Go bug, fixed in Rust)

- What: a consequence of the downcast bug in "functions: wrong
  results" (a result per element instead of per list when every
  element fails): with other results in the same record, the extra
  results make Go's record expression panic.

      printf '{a:[1.5::(float64|string),[1,"a"]],b:<[[int64]]>}\n{a:[[1],[2]],b:<[string]>}\n' |
        super -s -c 'values {d:downcast(a,b),t:typeof(downcast(a,b))}' -

  panics ("slice bounds out of range [:3] with capacity 2").  Rust gives
  a result per row.
- Where: `crates/superdb-runtime/src/expr/downcast.rs`; Go's
  `runtime/expr/downcast.go`.  Checked by `go_bugs_fixed` in
  `crates/superdb-runtime/tests/cast.rs`.  Not yet fixed in Go.

## cast: an empty container cast to a string keeps its type

- What: Go casts a value to a string by formatting it as SUP at the top
  level, where it leaves out the type of an empty container (see "SUP:
  an empty container at the top level loses its type"), so
  `[]::[int64]` casts to `"[]"` and `map{}::map{string:int64}` to
  `"map{}"`.  Rust's formatter keeps the type, so they cast to
  `"[]::[int64]"` and `"map{}::map{string:int64}"`, which cast back to
  the same values.  The same goes for casts to bytes and errors, and
  for the ztests `runtime/ztests/expr/cast/map.yaml` and
  `cast/record-to-map.yaml/1`, which print such empty containers at
  the top level, so they're on the skip list.
- Where: `crates/superdb/src/sup/formatter.rs`, used by
  `crates/superdb-runtime/src/expr/cast/string.rs`.  The cast
  differential test (`crates/superdb-runtime/tests/cast.rs`) lists the
  case as an expected difference.

## upcast: a union in an array to an array of a super type panics (Go bug, fixed in Rust)

- What: Go's upcast of an array holding union values to an array of
  `super(all)` panics:

      echo '["a"::(int64|string)]' | super -s -c 'values upcast(this,<[super(all)]>)' -

  gives "panic: interface conversion: vector.Any is *vector.Empty, not
  *vector.Super" in `vbuild.MergeSameTypesInDynamic` (called from
  `Upcast.deunionAndUpcast`), which merges the empty vector of the
  union's unused tag with the super vector of the used one.  Rust gives
  `["a"]`.
- Why: a crash is a bug.
- Where: `crates/superdb-runtime/src/expr/function/fuse.rs` (`Upcast`);
  Go's `runtime/expr/function/upcast.go` (`deunionAndUpcast`) and
  `vector/vbuild/merge.go`.  Checked by `go_bugs_fixed` in
  `crates/superdb-runtime/tests/cast.rs`.  Not yet fixed in Go.

## arith: a narrow integer result out of its type's range (Go bug, fixed in Rust)

- What: Go computes `+ - * / %` on integers in 64 bits and labels the
  result with the operands' type, so a result out of the range of a
  narrow type stays out of range:

      echo '{a:127::int8,b:1::int8,u:255::uint8}' | super -s -c 'values a+b, u+u, a*2' -

  gives `128::int8`, `510::uint8` and `254` (an int64 since 2 is one)
  in Go.  Rust wraps the result to the width of its type, as Go (and
  Rust) wrap int64 and uint64 results, giving `-128::int8` and
  `254::uint8`.  `-128::int8 / -1::int8` is `-128::int8`, as
  `i64::MIN / -1` is `i64::MIN`.
- Where: `crates/superdb-runtime/src/expr/arith.rs` (`eval_ints`,
  `eval_uints`); Go's `runtime/expr/arithfuncs.go`.  The differential
  test `crates/superdb-runtime/tests/arith.rs` wraps Go's out-of-range
  results before comparing (`as_rust_fixes`), and `go_bugs_fixed`
  checks the case.

## arith: float16 and float32 results aren't rounded to their type (Go bug, fixed in Rust)

- What: Go computes float results in 64 bits and labels them float16 or
  float32 without rounding them, as a cast would, so the value differs
  from the same value read back or cast:

      echo '{c:0.1::float32,d:0.2::float32,e:0.3::float32}' | super -s -c 'values c+d == e, (c+d)-e' -

  gives `false` and `-7.450581e-09::float32` in Go, though `c+d` prints
  as `0.3::float32`.  Rust rounds the result to its type (Go's
  `adjustFloatPrecision`, which casts use), giving `true` and
  `0.::float32`.  A single operation's output is the same in both,
  since the writer rounds.
- Where: `crates/superdb-runtime/src/expr/arith.rs` (`eval_floats`);
  Go's `runtime/expr/arithfuncs.go`.  Checked by `go_bugs_fixed` in
  `crates/superdb-runtime/tests/arith.rs`.

## arith: a division by zero changes the type of the vector's other quotients (Go bug, fixed in Rust)

- What: when a slot of a vector divides an integer, duration or time by
  zero, Go recovers from the panic and recomputes the whole vector as
  int64s (or uint64s), so the type of each other quotient depends on
  its neighbors:

      printf '{a:7::int8,b:2::int8}\n{a:7::int8,b:0::int8}\n{a:1m,b:2s}\n{a:1m,b:0s}\n' | super -s -c 'values a/b' -

  gives `3` and `30` in Go, but `3::int8` and `30ns` without the zero
  divisors.  Rust keeps the operands' type: `3::int8` and `30ns`, with
  `error("divide by zero")` at the zero divisors in both.
- Where: `crates/superdb-runtime/src/expr/arith.rs` (`eval_coerced`);
  Go's `evalDivideByZero` in `runtime/expr/arith.go`.  Checked by
  `go_bugs_fixed` in `crates/superdb-runtime/tests/arith.rs`; its
  other queries divide only by nonzero columns or by zero literals.

## arith and unary minus: an operand that can't be cast to the promoted type panics (Go bug, fixed in Rust)

- What: Go promotes the operands of an arithmetic operator to one
  type and casts them to it, and unary minus casts an unsigned operand
  to the signed type of its width.  A value the cast can't convert
  (an unsigned value above the signed type's maximum) leaves an error
  in its slot, and Go panics ("vector kind mismatch after coerce", or
  "can't call Type() on a vector.Dynamic" for unary minus):

      echo '{a:255::uint8,b:1::int8}' | super -s -c 'values a+b' -
      echo '{a:18446744073709551615,b:-1}' | super -s -c 'values a+b' -
      echo '{a:200::uint8}' | super -s -c 'values -a' -

  Rust gives the cast's error at that slot, e.g.
  `error({message:"cannot cast to int8",on:255::uint8})`, and
  computes the others.
- Where: `crates/superdb-runtime/src/expr/arith.rs` (`eval2`),
  `crates/superdb-runtime/src/expr/unaryminus.rs` (`eval1`); Go's
  `runtime/expr/arith.go` and `unaryminus.go`.  Checked by
  `go_bugs_fixed` in `crates/superdb-runtime/tests/arith.rs`; its
  random inputs leave such values out, and `big_unsigned` pairs them
  with the values Go handles.

## super: -version without a tag to describe or without git

- What: `super -version` prints `git describe --tags --dirty --always`
  of the source, as Go's Makefile stamps it, except that when the
  repository has no tag (super-rs has none yet) it prints the crate's
  version followed by `-g` and git's output (`v0.1.0-gd62ea0a-dirty`)
  where Go's Makefile would print the bare commit (`d62ea0a-dirty`),
  and built outside git it prints the crate's version (`v0.1.0`) where
  Go's Makefile prints "unknown".  A non-empty `SUPER_VERSION` at build
  time overrides it.
- Why: a bare commit or "unknown" doesn't read as a version (and fails
  cmd/super/ztests/version.yaml, which expects `v` and a number).  Once
  super-rs is tagged, the output in git is git's.
- Where: `crates/super/build.rs`.  The differential test lists the
  version as an expected difference, since the two builds' versions
  differ.
- Issue: [#4921](https://github.com/superdb/super/issues/4921)

## super: the profiling flags do nothing

- What: the hidden flags `-cpuprofile`, `-memprofile`, and `-trace` are
  accepted and ignored.  Go writes a pprof CPU profile, a heap profile,
  and an execution trace to the files they name.
- Why: Go's profile formats come from its runtime and have no Rust
  equivalent.  Rust profiling uses external tools (perf, Instruments,
  samply).  Accepting the flags keeps scripts that pass them working.
- Where: `crates/super/src/cli/mod.rs` (`Flags`).

## super: -aggmem is checked but not enforced

- What: `-aggmem` parses and validates as in Go ("aggmem value must be
  greater than zero"), but the Rust runtime ignores the limit:
  aggregates hold their state in memory with no limit and never spill.
  `-sortmem` sets the sort's limit, as in Go.
- Why: the Rust aggregate doesn't spill to disk yet.  When it does, the
  limit should be passed to it.
- Where: `crates/super/src/cli/runtimeflags.rs`.

## super: queries run with a path per physical core

- What: `super` optimizes a query with the number of physical cores as
  its parallelism, as for the BSUP reader's threads (see "BSUP reader:
  frames decoded on several threads for every query, in order").  Go
  uses the number of logical CPUs (`runtime.GOMAXPROCS`).  Queries
  against a database (the default parallelism of `Compiler::new_query`)
  and delete-where use the number of logical CPUs, as in Go.
- Why: two threads on a core take more CPU time for little gain.
- Where: `crates/super/src/query.rs` (`parallelism`).

## BSUP reader: frames decoded on several threads for every query, in order

- What: Rust reads a BSUP file with up to `concurrent_readers` threads,
  which decode frames at once and return their vectors in frame order.
  Go decodes frames concurrently only on the paths of a scatter, which
  its optimizer adds where order doesn't matter, and each path gets
  whichever frame is next, so its frames arrive in any order; other
  queries (`pass`, `sort`, `head`) read one frame at a time.
  - Order: results are those of reading the frames one at a time.
    Names of named types are bound when the query pulls the frame that
    binds them (a frame that would bind a new name earlier is decoded
    again then), so in frame order, and in pull order across inputs
    that share a type context; and the first error in frame order
    wins.  Go's
    parallel paths bind names in whatever order they decode frames, so
    a file that defines a name differently in two frames (`type "id"
    redefined`, or a column frame losing the name) fails or not from run
    to run.
  - Threads: `super` and the files of `super db` queries default to the
    number of physical cores (Linux: of the process's CPU affinity;
    macOS: `hw.physicalcpu`), not Go's `GOMAXPROCS` (logical CPUs).
    Decoding gains no wall time from a core's second hyper-thread and
    takes more CPU time: on 8 cores with 16 hyper-threads, 16 readers
    took 50% more CPU than 8 for the same wall time.  Threads start only
    when the query waits for a frame and every thread is busy, so a
    query that consumes slowly starts few; a seekable file of one frame
    is decoded on the query's thread, and starts none.  A pipe or other
    stream is read by a thread of its own, which a query that stops
    early (`head 1` of a slow producer, or `tail -f`) doesn't wait for,
    as Go's reader doesn't.
  - Memory: the frames read ahead are bounded by number (one more than
    the threads started, as each of Go's readers holds one decoded
    frame) and by bytes (`DEFAULT_BUDGET`, 256 MiB, of frames being
    decoded and vectors not yet taken).  Go bounds them only by number.
  - Table scans read each data object on one thread, as Go's table
    scanner does (`tablescanner.go` passes 1): a query's parallelism
    comes from scanning partitions on parallel paths.
- Why: the paths of a scatter share one scan, and other queries have no
  scatter, so without this the reader would decode on one thread, at
  about 3x Go's wall time on row frames.
- Where: `crates/superdb-runtime/src/bsupio.rs` (`Concurrent`,
  `decode_in_order`), `superdb::with_declare_check`,
  `superdb_sio::anyio::default_concurrent_readers`; Go's
  `sio/bsupio/reader.go`.  Checked by `concurrent_same_as_serial`,
  `frames_in_flight_are_bounded_by_bytes`,
  `stopping_doesnt_wait_for_a_stalled_stream`,
  `readers_sharing_a_context_bind_names_in_pull_order` and the other
  tests in `bsupio::tests`.

## fork: a failing branch can panic Go's Mux (Go bug)

- What: when one branch of a `fork` fails as another finishes (e.g.
  `from '/dev/fd/3' | fork (pass) (from '/dev/fd/4')` with no format for
  the pipe), Go sometimes panics with `sync: WaitGroup is reused before
  previous Wait has returned` in `runtime.(*Context).Cancel`, called
  from `op.(*Mux).Pull` (1 run in 40).  Rust returns the error.
- Why: Go's Mux cancels the query's context, whose WaitGroup another
  goroutine is still waiting on.
- Where: Go's `runtime/context.go` and `runtime/op/mux.go`.  Found
  while checking the BSUP reader (see above); Rust returned the error in
  40 runs of 40.

## super: debug output isn't colored

- What: when standard output is a terminal, Go colors the SUP of
  `debug` operators, which goes to standard error, even if standard
  error is a file or pipe.  Rust colors only the main output.
- Why: Go's debug writer reads the global `color.Enabled`, which is set
  from standard output, so escapes can land in a file.
- Where: Go's `cmd/super/root/command.go` and `cmd/super/db/command.go`;
  `crates/super/src/query.rs` (`copy_mux`) and
  `crates/super/src/db/mod.rs` (`copy_query`).
- Issue: [#5237](https://github.com/superdb/super/issues/5237)

## BSUP of constant vectors differs in bytes

- What: BSUP output (the default) of values that the runtime makes
  from literals, like `super -c 'values 1'`, `values "a"`, `values 1,2`
  and `values 1,"a"`, has bytes that differ from Go's, though both
  hold the same values (`super -s` reads them the same way).  The same
  values read from a file, `echo 1 | super -`, give identical bytes, as
  do record values (`values {a:1}`), at any `-framecap`, in row and
  column frames.
- Why: vector shape at the seam between the runtime and the output,
  not a writer bug.  Go's runtime hands its BSUP writer constant (and
  for mixed types, dynamic) vectors, which Go's column writer encodes
  as such.  Rust's `super` turns each vector it pulls into values and
  writes them, so the writer sees one batch of values.  Matching Go's
  bytes needs a vector path from the runtime to the BSUP writer.
- Where: `crates/super/src/query.rs` (`copy_mux`) and the BSUP writer
  in `crates/superdb/src/bsup`.  The differential test compares BSUP
  output of literals as decoded values.

## super: a closed output pipe ends super quietly

- What: when super's standard output is a pipe whose reader exits
  (`super -i line big.txt | head -1`), Rust's super is killed by
  SIGPIPE (exit 141 in a shell) with no message.  Go's catches SIGPIPE,
  reports the failed write ("write /dev/stdout: broken pipe", or for
  BSUP "system error: could not write BSUP data section: write
  /dev/stdout: broken pipe"), and exits 1.
- Why: dying by SIGPIPE is the conventional Unix behavior for a filter
  whose reader has gone away, and it keeps pipelines like `| head`
  free of spurious errors.  `super db serve` ignores SIGPIPE, as Go's
  does, so a write to a connection its client reset fails with EPIPE
  rather than kill the service.
- Where: `crates/super/src/main.rs` (`main`), `crates/super/src/dbserve.rs`
  (`serve`).

## super: -h with an unknown command name panics (Go bug, fixed in Rust)

- What: `super -h nosuch` panics in Go with a nil pointer dereference
  (exit 2).  Rust prints `super`'s help and exits 0, as `super -h`
  does.
- Why: Go's charm looks up the command the arguments name for its help
  and uses the nil result.  Rust's lookup stops at the last command it
  finds.
- Where: `crates/super/src/charm.rs`; Go's `pkg/charm`.  Not yet fixed
  in Go.

## sfmt: compile -C panics on infer, shapes and assert (Go bug, fixed in Rust)

- What: `super compile -C infer`, `compile -C shapes` (or `shapes x`)
  and `compile -C 'assert a>1'` panic in Go's AST formatter
  ("panic: (*ast.InferOp) ...", exit 2).  Rust formats them as typed:
  `infer`, `shapes x`, `assert a>1`.
- Why: Go's `canon.op` has no case for these operators and panics in
  its default case.
- Where: `crates/superdb-compiler/src/semantic/sfmt.rs` (`op`); Go's
  `compiler/sfmt/ast.go`.  Not yet fixed in Go.

## sfmt: LIKE, NOT LIKE, IN, and NOT IN print with spaces (Go bug, fixed in Rust)

- What: Go's AST formatter spaces only lowercase `and`, `or` and `in`, so
  `super compile -C "values x LIKE 'a%', x IN [1], x not in [1]"` prints
  `values xLIKE"a%", xIN[1], xnot in[1]`.  Rust prints
  `values x like "a%", x in [1], x not in [1]`, and prints `x LIKE 'a%'`
  as an operator, which is a filter, with `where`, not `values`.  The
  names of columns derived from these expressions change too: `select x
  LIKE 'a%'` names its column `x like "a%"`, not `xLIKE"a%"`.
- Why: Go's output doesn't parse.
- Where: `binary`, `is_bool` and `binary_level` in
  `crates/superdb-compiler/src/semantic/sfmt.rs`; Go's
  `compiler/sfmt/ast.go`.  Tested by `compiler/sfmt/ztests/like-in.yaml`.
  Go has a fix in superdb/super#7842, which wasn't merged.

## sfmt: operands print in the parentheses they need (Go bug, fixed in Rust)

- What: Go's AST and DAG formatters drop parentheses that an expression
  needs, so `super compile -C "values 10-(3-2)"` prints `values 10-3-2`,
  which is 5, not 9.  `(a==b)==c`, `(a+b)[0]`, `(a ? b : c)+d`, and
  `(a+b)::string` lose theirs too, and `a-(-b)` prints as `a--b`, where
  `--` begins a comment.  Rust prints the parentheses, and `a- -b`.  It
  also prints `!(a IS NULL)` for Go's `!a IS NULL`, and `a||b==c` for
  Go's `(a||b)==c`.  The names of columns derived from these expressions
  change too.
- Why: the formatted query means something else or doesn't parse.
- Where: `Level` and `operand_levels` in
  `crates/superdb-compiler/src/semantic/sfmt.rs`, also used by
  `src/sfmt/dag.rs`; Go's `needsParens` in `compiler/sfmt`.  Tested by
  `compiler/sfmt/ztests/precedence.yaml` and `precedence-dag.yaml`.  Not
  fixed in Go.

## super: standard input named twice is read once

- What: `super -s - -` (or `super -s - stdio:stdin`) reads standard
  input for the first name and gets end of input for the second, so
  each value appears once.  With standard input a pipe (`echo '{a:1}' |
  super -s - stdio:stdin`), Go and Rust agree.  With it redirected from
  a regular file (`super -s - stdio:stdin < one.sup`, one.sup holding
  `{a:1}`), Go prints `{a:1}` and then fails with `stdio:stdin: unknown
  header magic: "{a:1"` (exit 1), where Rust prints `{a:1}` and exits
  0.  (A file named twice is read twice.)
- Why: standard input can't be reread.  Go's second reader sees the
  file's bytes again but has taken the input for BSUP; Rust reads end
  of input whatever standard input is.
- Where: `crates/superdb-runtime/src/exec.rs` (`open_reader`).

## bsup: an out-of-range size of 2^63 or more prints as negative (Go bug, fixed in Rust)

- What: a BSUP size field of 2^63 or more is reported as a negative
  number.  Setting the super footer's zone-map size (the u64 at offset
  22 of the footer) to 2^63 in a BSUP file and running `super -s
  bad.bsup` gives in Go:

      bad.bsup: out-of-range value: footer zone maps: found -9223372036854775808, max 104857600

  Rust reports the size read, "found 9223372036854775808".
- Why: Go's `checkSize` takes the unsigned size converted to `int`,
  which wraps.  The check itself still fails, as it should; only the
  number printed is wrong.
- Where: `crates/super/src/typer.rs` (`check_size`, for files) and
  `crates/superdb/src/bsup/reader.rs` (`check_size`, for streams); Go's
  `bsup/header.go` (`checkSize`).  Checked by `crafted_bsup_footer_sizes`
  and `crafted_bsup_footer_sizes_on_stdin` in
  `crates/super/tests/cli.rs`.  Not yet fixed in Go.

## BSUP reader: stricter than Go on corrupt files, in its own words

- What: Rust rejects corrupt BSUP files that Go reads, and words its
  errors its own way.  To reproduce, write `printf '{a:1,s:"x"}\n{a:2,s:
  "y"}\n{a:3,s:"zz"}\n' | super -framecap 1 -o m.bsup -` (413 bytes) and
  overwrite each byte of m.bsup in turn with 0x00 and with 0xff,
  skipping overwrites that change nothing (614 files).  Read as files
  (`super -s f.bsup`), 131 differ; read from standard input (`super -s
  - < f.bsup`), 156:
  - 32 files (52 on standard input) that Go reads, printing the values
    and exiting 0, Rust fails.  For example, zeroing byte 157 (the
    first byte of the super footer's fused type) gives Rust's
    "malformed BSUP: extra bytes after type value" after the values,
    0xff at byte 14 (the column frame header's fused type ID) gives
    "malformed BSUP: bad type ID 255", 0xff at byte 99 (a string's
    byte) gives "malformed BSUP: string is not valid UTF-8" where Go
    prints `"\ufffd"`, and 0xff at byte 160 (a field name in the fused
    type) gives the typer's "super footer fused type: bad type value
    encoding".
  - On 31 (32), Go panics (29, e.g. "index out of range [1] with length
    1" with byte 75 zeroed) or hangs (2, bytes 79 and 107 zeroed),
    where Rust fails with an error.
  - The other 68 (72) fail in both with different words, e.g. Go's
    `unknown header magic: "\u0000UPC"` for Rust's `malformed BSUP:
    unknown frame magic "\0UPC"` (and for `-i bsup /dev/zero`, which
    Rust reads as a stream because a device has no size, Rust's
    "malformed BSUP: bad frame size"), and Go's "malformed BSUP locators:
    BSUP loader: extra bytes in locator section" for Rust's "malformed
    BSUP: bad type ID 48".

  Rust also rejects a value whose body is the wrong size for its type.
  Go reads a `float64` of 2 bytes as some other number, and panics on
  one of 3 bytes or on an empty `net`.
- Why: Rust's readers check each section they decode (sizes, type IDs,
  UTF-8, trailing bytes) and report `malformed BSUP: ...`.  Go skips
  some checks, which is behind its panics and hangs.  Matching Go would
  mean copying those bugs.
- Where: `crates/superdb/src/bsup/` (the readers) and
  `crates/super/src/typer.rs` (`bsup_fused_type`, which decodes the
  super footers' fused types of a file, rejecting a name that isn't
  UTF-8); Go's `bsup` package.
- Issues: [#4857](https://github.com/superdb/super/issues/4857) and
  [#4859](https://github.com/superdb/super/issues/4859)

## BSUP reader: a type name bound two ways in one stream

- What: BSUP input that binds a type name to two different types in one
  query's stream fails in Rust with `type "foo" redefined`, while Go
  reads it and drops the second name.  With `super -c "values
  cast({a:1},'foo')" -o f1.bsup` and `super -c "values cast('x','foo')"
  -o f2.bsup`, Go prints

      type foo={a:int64}
      {a:1}::foo
      "x"

  and exits 0 for both `cat f1.bsup f2.bsup | super -s -` and `cat
  f1.bsup | super -s - f2.bsup`.  Rust prints the first two lines and
  then fails with `stdio:stdin: type "foo" redefined` for the first and
  `f2.bsup: type "foo" redefined` for the second.  Typing the files
  (`super -s f1.bsup f2.bsup`) fails in both: in Rust with `f2.bsup: type
  "foo" redefined` and in Go with "f2.bsup: super footer fused type: bad
  type value encoding", which doesn't say what's wrong.
- Why: Go's output loses the second value's type name without saying
  so.  Rust's context refuses to rebind a name, as Go's does when it
  decodes the fused type.
- Where: `crates/superdb/src/context.rs` (`Error::Redefined`); Go's
  `bsup` reader and `super.Context`.

## super: SIGINT and SIGTERM end super quietly

- What: when SIGINT or SIGTERM cancels a running query (e.g., Ctrl-C on
  `super -s -` reading a terminal), Go's super prints "context
  canceled" and exits 1.  Rust's super cancels the query the same way
  and exits 1, but prints nothing.  Both catch the signals even when
  started with SIGINT ignored, and both leave an `-o` file as written so
  far.
- Why: a decision for the port (Steve): an interrupt the user asked for
  isn't an error worth reporting.
- Where: `crates/super/src/main.rs` (the error print) and
  `crates/super/src/signals.rs`.  Checked by `sigint_cancels_the_query`
  in `crates/super/tests/cli.rs`.
- Issue: [#1684](https://github.com/superdb/super/issues/1684) (partly:
  the "context canceled" message)

## storage: writes are all or nothing (crash-unsafe journal HEAD, Go bug fixed in Rust)

- What: Go's file engine writes `Put` straight into the target file,
  truncating it first, so a write that fails or is interrupted leaves a
  partial file in place of the old one.  The journal rewrites its `HEAD`
  and `TAIL` files this way on every commit, so a crash (or a kill)
  between the truncate and the write leaves an empty `HEAD`, and the
  lake can't be read again: after about 3 s of retries Go fails with
  "<lake>/tables: no such journal".  Repro, simulating the crash's result:

      super db init -q $T/lake
      super db -attach $T/lake create -q t1
      : > $T/lake/tables/HEAD
      super db -attach $T/lake ls

  The Rust engine's `put` returns a `Writer` that publishes the object
  only on `close`: the file engine writes `.tmp-<name><random>` in the
  same directory and renames it over the target (as Go's `pkg/fs`
  `Replacer` does for config files), and dropping the writer unclosed
  removes the temporary file and leaves the old object.  Readers see the
  old content or the new, never a mix.

  Where a rename can't stand in for Go's write, the file engine writes
  in place as Go does: a target that exists and isn't a regular file (a
  symbolic link, which is written through rather than replaced, or a
  device such as /dev/null, or a FIFO), a file with several hard links,
  whose shared content Go writes, and a writable file in a
  directory where the temporary file can't be made (a read-only
  directory, where Go's write succeeds).  A read-only target fails as
  Go's does ("open <path>: permission denied") rather than being
  replaced.  A replaced file keeps the old one's permission bits, owner
  and group, as Go's truncate keeps them (so a 0640 or 0664 file stays
  so).  The new file is truncated and written as Go's is, so the kernel
  clears setuid and setgid on it just as on Go's file, by its own
  system's rules (macOS on any write; Linux on truncate, and on a write
  when group-execute is set).
  Where the new file can't be given the old one's owner or group
  (another user's file, which only root could give it) or the rename is
  refused with EPERM or EACCES (another user's file in a sticky
  directory), the write is in place, as Go's.  A replacement doesn't
  keep extended attributes or ACLs.
  On Windows the rename uses POSIX semantics (FileRenameInfoEx with
  REPLACE_IF_EXISTS and POSIX_SEMANTICS).  Unlike on Unix, a reader
  opening the file meanwhile can still find it missing: rarely, but for
  up to about 100 ms on CI's runners, with or without POSIX semantics.
  So reads of a journal's `HEAD` and `TAIL` there wait up to a second for
  a missing file to come back (`Engine::get_replaced`).
  Where the file system lacks POSIX semantics
  (FAT, some shares; wine), it renames as `std::fs::rename` does, and the
  engine's opens of an existing file and its rename try again for about
  60 ms while refused with ERROR_ACCESS_DENIED or ERROR_SHARING_VIOLATION
  (`storage::replace::retry_refused`).  Go's opens, which share delete
  access as Rust's do, don't meet a rename, as Go writes in place.
- Why: P4's writers must finish or roll back cleanly on SIGINT and
  SIGTERM (P4-PLAN.md, section 6), and an all-or-nothing writer is how a
  write rolls back.  It is also what S3 does (an object appears when its
  upload completes), so engines agree.  Go reads the Rust engine's files
  as its own (`crates/superdb-db/tests/go_storage.rs`).
  `put_if_not_exists` (a journal entry, the lake's magic file, the tail
  lock) writes a temporary file in the same directory and renames it
  into place with a rename that fails if the target exists
  (`renameat2(RENAME_NOREPLACE)` on Linux, `renamex_np(RENAME_EXCL)` on
  macOS; where the file system lacks it, a hard link), EEXIST meaning
  taken, where Go creates the target with `O_EXCL` and then writes it.  In Go, a reader sees the entry empty or
  partial until the write finishes, and a crash mid-write leaves it so;
  Rust journal readers took such an entry as committed and wrote after
  it, losing commits (74 of 1500 runs of `concurrent_commits_all_land`).
  Neither fsyncs, as Go doesn't.  On a file system with neither (exFAT,
  FAT, some network file systems: EINVAL, ENOTSUP, EPERM, EXDEV or
  ENOSYS) it falls back to Go's `O_EXCL` write, with Go's window; the
  journal's probe skips an entry that's empty or doesn't parse (a
  linked or renamed one had made `db init` fail on exFAT with
  "operation not supported").  Tests `put_if_not_exists_appears_whole`,
  `put_if_not_exists_fallbacks` (and `journal::tests::partial_entry`
  for Go's partial entries).
- Where: `crates/superdb-db/src/storage/{mod,file,replace}.rs`; Go's
  `pkg/storage/file.go` and `db/journal/queue.go` (`writeID`).
- Issue: [#4277](https://github.com/superdb/super/issues/4277)

## storage: smaller differences in the engines

- What:
  - The engines take no `context.Context`; a caller cancels between
    calls and abandons a write by dropping its writer.
  - The file engine doesn't cache the directories it has made (Go's
    `existsMu` map), so a directory removed meanwhile is made again.
  - The standard I/O engine's writer flushes on close; Go returns
    `os.Stdout` itself, whose `Close` closes descriptor 1.
  - Go's read-only HTTP engine and `InternalEngine` aren't ported (the
    db doesn't use them); the router gives the HTTP schemes an engine
    that fails as "not yet supported".  (S3: see "storage: the S3
    engine".)
  - The mock engine is an in-memory engine that records calls and fails
    chosen ones, not a gomock expectation mock (Go's only use of its mock
    is a skipped test).
- Where: `crates/superdb-db/src/storage/`.

## db: branches listed in a varying order (Go bug)

- What: Go lists a table's branches (`super db ls t1`) and decorates a
  commit with its branches (`super db log`, e.g., `(HEAD -> main, dev,
  x, y)`) in Go map order, which changes from run to run on the same
  lake:

      super db init -q $T/lake
      super db -attach $T/lake create -q t1
      echo '{a:1}' | super db -attach $T/lake load -q -use t1 -
      for b in dev x y; do super db -attach $T/lake branch -q -use t1 $b; done
      super db -attach $T/lake log -use t1 | head -1

  Six runs printed four different orders.
- Why: the order comes from iterating a Go map in the journal store.
  The Rust journal store keeps its table in a `BTreeMap`, so `all` and
  `keys` list entries by key (tables and branches by name).  The CLI
  (P4-7) will list in that order; ztests that depend on Go's order will
  need it.
- Where: Go's `db/journal/store.go` (`All`), `cmd/super/db/ls` and
  `db/log` formatting; `crates/superdb-db/src/journal/store.rs`.
  `crates/superdb-db/tests/go_storage.rs` sorts Go's output before
  comparing.

## UDFs: recursion through a subquery has no depth limit (Go bug, fixed in Rust)

- What: Go limits a user-defined function to 10,000 open calls
  (`MaxStackDepth`) and returns `error("stack overflow in function
  \"f\"")` past that, but not when the recursion goes through a
  subquery, e.g.

      super -s -c 'fn b(k): (values b(k+1)) values b(1)'

  runs for about two minutes and crashes ("fatal error: stack
  overflow").  Go counts open calls in the one UDF evaluator that a
  call site's recursive calls share, but a subquery re-entered by a
  recursive call compiles a fresh copy of its body, with a fresh UDF
  evaluator whose count starts at zero.  Rust compiles each recursive
  call's body when it's first called and gives each copy its depth
  (counting through subqueries), so the query returns Go's error.
  Recursions that end within the limit give Go's results.
- Why: a crash is a bug.
- Where: `crates/superdb-runtime/src/rungen/udf.rs`
  (`Builder::compile_udf`) and `crates/superdb-runtime/src/expr/udf.rs`;
  Go's `compileVamUDFCall` and `compileVamSubquery` in
  `compiler/rungen/vexpr.go` and `runtime/expr/udf.go`.  Checked by
  `through_subquery` in `crates/superdb-runtime/tests/udf_depth.rs`.
  Not yet fixed in Go.
- Issue: [#7263](https://github.com/superdb/super/issues/7263)

## subquery: an error constant from a subquery panics (Go bug, fixed in Rust)

- What: a subquery whose value is an error that the runtime holds as a
  constant (e.g., a field of a type value) panics in Go, e.g.

      super -s -c 'values <int64> | values (values this.x)'

  panics with "interface conversion: vector.Any is *vector.Const, not
  *vector.Error", where `values <int64> | values this.x` gives
  `error({message:"no such field 'x'",on:<int64>})`.  Go's
  `Subquery.Eval` collects the body's results with a `DynamicBuilder`,
  whose error builder takes every error vector to be a
  `*vector.Error`.  Rust gives the error, as without the subquery.
- Why: a panic is a bug.
- Where: `crates/superdb-runtime/src/op/subquery.rs`; Go's
  `vector/vbuild/error.go` (`errorBuilder.Write`).  Checked by
  `go_bugs_fixed` in `crates/superdb-runtime/tests/udf.rs`.  Not yet
  fixed in Go.

## UDFs: an overflow lowers the depth limit for later calls (Go bug, fixed in Rust)

- What: Go's `UDF.Call` counts the calls open in a function's evaluator
  and returns the stack overflow error when the count passes 10,000,
  but it returns before its `defer` that takes the count back down.
  Each overflow leaves the count one higher, so later calls on the same
  evaluator (the next part of a batch of mixed types, or the next
  batch) overflow sooner, e.g.

      super -s -c 'fn f(k): k <= 0 ? 0 : f(k-1) values {k:10000}, {k:9999,s:1} | values is_error(f(k))'

  gives `true` and `true`, though `f(9999)` alone gives `0`.  The
  result depends on the values before it.  Rust gives each copy of a
  function's body its depth when it's compiled, so the limit doesn't
  change: `true` and `false`.
- Why: a value's result must not depend on its neighbors.
- Where: `crates/superdb-runtime/src/expr/udf.rs` (`Udf::call`); Go's
  `runtime/expr/udf.go` (`UDF.Call`).  Checked by `go_bugs_fixed` in
  `crates/superdb-runtime/tests/udf.rs`.  Not yet fixed in Go.

## UDFs: a recursive call changes the arguments of the call it re-enters (Go bug, fixed in Rust)

- What: a recursive function's result can depend on the other values
  in its batch, e.g.

      echo "8 9 10" | super -s -c 'fn f(n): n<=0 ? 0 : g(f(n-1)%3)+1 fn g(n): n<=0 ? 1 : f(n-1)+g(n-1) values f(this)' -

  gives `4 2 2`, though `f(10)` alone (and by hand) is `4`.  Go's
  `Call.Eval` keeps its argument vectors in one slice per call (its
  `args` field) and passes that slice to `vector.Apply`.  When an
  argument is a Dynamic (as a conditional's result is when its
  branches give separate vectors), `Apply` rips the arguments with
  `rip`, an iterator that reads the slice anew for each of the
  Dynamic's vectors.  A recursive call evaluated for the first vector
  re-enters the same `Call` and overwrites the slice, so the later
  vectors are cut from another call's arguments.  (Passing a copy of
  the slice to `Apply` gives `4 2 4`.)  Rust's `Call` builds its
  arguments for each evaluation, and each level of a recursion runs its
  own copy of the function's body, so it gives `4 2 4`.
- Why: a value's result must not depend on its neighbors.
- Where: `crates/superdb-runtime/src/expr/call.rs` and
  `crates/superdb-runtime/src/expr/udf.rs`; Go's `runtime/expr/eval.go`
  (`Call.Eval`) and `vector/apply.go` (`rip`).  Checked by
  `go_bugs_fixed` in `crates/superdb-runtime/tests/udf.rs`.  Not yet
  fixed in Go.

## uniq: done returns the pending run, and `uniq | head` in a subquery loses later rows, or hangs (Go bug, fixed in Rust)

- What: Go's `Uniq` holds the last run of a stream until the stream
  ends.  When it's pulled with done, it passes done upstream and then
  returns that pending run instead of EOS, and sets a flag that makes
  its next pull return EOS without pulling.  A subquery whose body is
  `uniq | head` (head passes done once it has its values) then gets
  the wrong result for the next row, and hangs on the row after that:

      super -s -c 'values [1,1,2],[3,4] | values [(unnest this | uniq | head 1)]'
      super -s -c 'values [1,1,2],[3,4],[5,6] | values [(unnest this | uniq | head 1)]'

  The first gives `[1]` and `[]` in Go, and the second hangs.  Rust's
  uniq answers done as the other operators do: it discards the pending
  run, passes done upstream and returns EOS, giving `[1]` and `[3]`,
  and `[1]`, `[3]` and `[5]`.
- Where: `crates/superdb-runtime/src/op/uniq.rs`; Go's
  `runtime/op/uniq.go`.  Checked by `go_bugs` in
  `crates/superdb-runtime/tests/streamops.rs`.

## debug: a filter that's false for a whole vector panics (Go bug, fixed in Rust)

- What: when `debug <expr> filter (<cond>)` gets a vector in which
  `<cond>` is true for no value, Go evaluates `<expr>` on a nil vector,
  which panics for any expression but `this`.  Whether it panics thus
  depends on how the input is split into vectors:

      super -s -c 'values 1,2 | debug {x:this} filter (this>5)'

  Rust sends no debug values for such a vector and passes the input
  through, giving `1` and `2`.
- Where: `crates/superdb-runtime/src/op/debug.rs`; Go's
  `runtime/op/debug.go`.  Checked by `go_bugs` in
  `crates/superdb-runtime/tests/streamops.rs`.

## fuse and superfuse: a map of super values (Go bug, fixed in Rust)

- What: Go's fuse and superfuse operators superdefuse their input, and
  Go's superdefuse drops the entries of a map whose values are of super
  types and gives it a union type with duplicate members (see
  "Defusing a map loses its entries").  So

      echo 'map{"k0":super(1::(int64|string),<int64>),"k1":4}' | super -s -c superfuse -

  panics ("NewUnion: multiple vectors with the same type int64"), and
  `fuse` gives `map{}`.  Rust gives `map{"k0":1,"k1":4}` for both.
- Where: `crates/superdb-runtime/src/op/fuse.rs`, which uses the Rust
  `SuperDefuse`; Go's `runtime/op/fuse.go` and
  `runtime/expr/superdefuse.go`.  Checked by `divergent` in
  `crates/superdb-runtime/tests/fuse.rs`.  Not yet fixed in Go.

## fuse and superfuse: types fused in the order of their first values

- What: Go fuses the types of each defused vector in the order of its
  Dynamic's pieces; Rust fuses them in the order of the values that
  first have them, so the sequence doesn't depend on how the input is
  split into vectors.  Go's fuser is designed so that its result depends
  only on the set of types fused, so the output is the same; this only
  keeps the Rust fuser's input independent of batch boundaries.
- Where: `crates/superdb-runtime/src/op/fuse.rs` (`value_types`).

## infer: output order is random and depends on batches (Go bug, fixed in Rust)

- What: Go's infer writes the values it held back for several types
  (until a type's queue reaches the limit, or the input ends) in the
  order of a Go map's iteration, which is random: run several times,

      printf '{a:"1"}\n{b:"2"}\n{c:"3"}\n{d:"4"}\n{e:"5"}\n' | super -s -c infer -

  writes `{a:1} ... {e:5}` sometimes and `{e:5} {a:1} ...` or
  `{c:3} {d:4} {e:5} {a:1} {b:2}` other times.  With a limit, Go also
  drains a full queue only after the rest of its batch, so where a
  type's values come out among the others depends on the batch
  boundaries.  Rust writes values whose type's target is known at once,
  a type's queue as soon as it reaches the limit, and the queues left
  at the end of the input in the order of their types' first values, so
  the order depends only on the input.  The values written are the same.
- Where: `crates/superdb-runtime/src/op/infer.rs` (`Converter`); Go's
  `runtime/op/infer.go` (`drain`).  Checked by `batch_boundaries` and
  `order` in `op/infer.rs`.  Not yet fixed in Go.

## infer: an option's none adds an empty string (Go bug, fixed in Rust)

- What: Go's inferer loads an option's none as an empty string (it
  compares the type `TypeOption.Decode` returns with `missing`, but a
  none decodes to a nil type), so a string field with a none is never
  inferred:

      printf '{x?:"1"}\n{x?:none::string}\n{x?:"2"}\n' | super -s -c infer -

  leaves the strings as they are.  Rust skips the none and gives
  `{x?:1}`, `{x?:none::int64}` and `{x?:2}`.
- Where: `crates/superdb-runtime/src/op/infer.rs` (`Inferer::load`);
  Go's `runtime/op/inferer.go`.  Checked by `option_none_has_no_string`
  in `op/infer.rs` and `divergent` in
  `crates/superdb-runtime/tests/fuse.rs`.  Not yet fixed in Go.

## infer: a cast can change more than strings (Go bug, fixed in Rust)

- What: infer casts values to a type that differs from theirs only in
  its strings, but the cast finds a value of an inner union by its type,
  so a value in an array of several types can go in a member meant for
  another:

      echo '[["x"],[2.5,"5"],[true]]' | super -s -c infer -

  gives `[["x"],["2.5","5"],[true]]` in Go, where 2.5 is now a string.
  Rust gives infer's error ("inference cast failed"), with the original
  value, if a value inside that isn't a string would change: a different
  value, a different type of its own (1 to `1.`), or text.  A record's
  fields must be the same but may be in another order.  A value may
  be in another union, an array's element type may be another that holds
  the same elements (`[1]` as `[int64|float64]`), and an empty array or
  a none may have any type of its kind.
- Where: `crates/superdb-runtime/src/op/infer.rs`
  (`only_strings_changed`); Go's `convert` in `runtime/op/infer.go`.
  Checked by `only_strings_change` in `op/infer.rs` and
  `runtime/ztests/op/infer-unchanged.yaml`.  Not yet fixed in Go.

## infer: times in layouts the port of dateparse leaves out

- What: infer tries strings as times with `dateparse.ParseAny`, whose
  Rust port covers the common layouts (see
  `crates/superdb-runtime/src/expr/cast/dateparse.rs`, which now also
  has `Jan 2, 2006`, `Jan 2 2006` and `January 2, 2006`, and times
  with AM and PM after them and after `1/2/2006`).  When none of
  a field's strings certainly fails to parse but one is in a layout not
  ported (e.g., an IPv4 address among networks, which `ParseAny` reads
  as a date of dotted numbers, or not), the query fails as not yet
  supported rather than guessing.
- Where: `crates/superdb-runtime/src/op/infer.rs` (`is_time`).

## client: removing a remote branch (Go bug, fixed in Rust)

- What: Go's `api/client` `RemoveBranch` returns the error
  `TBD remote.RemoveBranch`, so `super db -attach URL branch -d b`
  fails although the service has a `DELETE /table/{t}/branch/{b}`
  route.  The Rust client sends the DELETE.
- Where: `crates/superdb-client/src/client.rs` (`remove_branch`); Go's
  `db/remote.go`.  Checked by `database_calls` in
  `crates/super/tests/serve_clients.rs`.  Not yet fixed in Go.

## client: remote query stats count the response stream (Go bug, fixed in Rust)

- What: Go's query scanner adds the bytes, values and frames of the
  response stream it reads to the `QueryStats` the service sends, so
  `-stats` against a service double counts (e.g., `values_scanned 7`
  for a query over 2 values).  Rust reports only the service's stats.
- Where: `crates/superdb-client/src/queryio.rs` (`Scanner`); Go's
  `api/queryio/client.go`.  Checked by
  `database_calls`.  Not yet fixed in Go.

## client: event stream parsing (Go bug, fixed in Rust)

- What: Go's `EventsClient.Recv` reads the SSE data line with
  `Fscanf("%s")`, but the service writes each event as SUP spanning a
  type declaration line and a value line, so every event fails to
  parse.  Rust reads every data line up to the blank line ending the
  event and parses them as SUP.
- Where: `crates/superdb-client/src/client.rs` (`EventsClient::recv`);
  Go's `api/client/events.go`.  Checked by `events` in `client.rs` and
  `events` in
  `crates/super/tests/serve_clients.rs`.  Not yet fixed in Go.

## client: service version (Go bug, fixed in Rust)

- What: Go's `Connection.Version` decodes the response as BSUP, but
  the service always answers `/version` with JSON, so it fails.  Rust
  decodes by the response's content type.
- Where: `crates/superdb-client/src/client.rs` (`version`); Go's
  `api/client/connection.go`.  Checked by
  `database_calls`.  Not yet fixed in Go.

## client: table names with quotes (Go bug, fixed in Rust)

- What: the pinned Go looks up a table by name with a query that puts the
  name in single quotes without escaping it, so a name with `'` or `\`
  fails, and `super db ls` rejects a name with `'`.  Rust passes the name
  as a query argument, as superdb/super#7826 does.
- Where: `crates/superdb-client/src/client.rs` (`table_id`),
  `crates/superdb-db/src/api.rs` (`lookup_table_by_name`),
  `crates/super/src/db/cmds.rs` (`Ls`); Go's `api/client/connection.go`.
  Checked by `database_calls` and
  `ztests/service/ztests/folders.yaml`.

## client: table names with + in vacate and vacuum (Go bug, fixed in Rust)

- What: Go's client leaves a `+` in a URL path as it is
  (`url.PathEscape`), but the service unescapes the path as a query, in
  which `+` is a space.  So `super db vacate` or `vacuum` of the table
  `a+b`, the calls that send a table's name in the path, works on the
  table `a b` instead, if there is one.  A branch name with `+` has the
  same problem.  Rust's client escapes the `+`.
- Where: `crates/superdb-client/src/client.rs` (`path_escape`); Go's
  `api/client/connection.go` (`urlPath`) and `service/request.go`
  (`StringFromPath`).  Checked by `url_paths` and
  `ztests/service/ztests/folders-urls.yaml`.  Not yet fixed in Go.

## client: token refresh and bad URLs (Go bug, fixed in Rust)

- What: on a 401 "invalid token" with no credentials store, Go's
  `refreshAuthToken` dereferences a nil store and panics; Rust fails
  with `auth credentials not set for database: URL`.  Go's
  `normalizeURI` panics (`MustParseURI`) on a URL it cannot parse;
  Rust returns the error.
- Where: `crates/superdb-client/src/client.rs` (`refresh_auth_token`),
  `crates/superdb-client/src/auth0.rs` (`Store`); Go's
  `api/client/connection.go` and `api/client/auth0/store.go`.
  Checked by `invalid_token_without_store`.  Not yet fixed in Go.

## client: "invalid token" from the auth method (Go bug, fixed in Rust)

- What: on a 401 "invalid token", Go's `Do` refreshes the token by
  asking for the auth method through `Do` again, so a service that
  answers `/auth/method` with "invalid token" too sends the client into
  recursion until the stack overflows.  Rust asks for the auth method
  without the refresh and fails with `status code 401: invalid token`.
- Where: `crates/superdb-client/src/client.rs` (`send_inner`,
  `refresh_auth_token`); Go's `api/client/connection.go`.  Checked by
  `invalid_token_everywhere` in `client.rs`.  Not yet fixed in Go.

## client: load input errors (Go bug, fixed in Rust)

- What: when the input to a remote load fails to parse, Go sends what
  it read so far and reports the service's answer, usually
  `status code 400: no records in request`, hiding the parse error.
  Rust reports the input's error.
- Where: `crates/superdb-client/src/client.rs` (`LoadBody`, `load`);
  Go's `api/client/connection.go`.  Checked by
  `database_calls`.  Not yet fixed in Go.

## dbio: values that are not database types (Go bug, fixed in Rust)

- What: Go's `db` output format switches on the unmarshaled value's
  type, comparing `data.Partition` with a pointer case, so partitions
  print `database format: unknown type: *data.Partition`.  Values that
  unmarshal to anything else not in the switch (primitives, arrays,
  nulls) print `database format: unknown type: int64` and the like.
  Rust formats partitions and writes other values as SUP.
- Where: `crates/superdb-client/src/dbio.rs`; Go's `sio/dbio/writer.go`.
  Checked by `formats_like_go` in `dbio.rs`.  Not yet fixed in Go.

## queryio: JSON output of super values

- What: the service's JSON and NDJSON query output defuses values
  first, as the Rust `json` writer expects.
- Where: `crates/superdb-client/src/queryio.rs` (`Writer`).

## db merge: both branches delete an object, and Go corrupts the branch (Go bug, fixed in Rust)

- What: when a branch and the branch merged into it both delete the
  same data object (e.g., both deleted or compacted it), Go's merge
  succeeds and commits a second delete of the object, after which the
  target branch's snapshot can't be built: every read of it fails.  In
  a lake with two objects on `main` and a branch `child` of it:

      super db delete -use t1@main <id>
      super db delete -use t1@child <id>
      super db merge -use t1@child main
      super db -s -c "from t1@main:objects"

  Go prints `"child": merged into branch "main"` and then fails with
  `<id>: delete of a non-existent data object: write conflict`, and
  `main` stays broken.  Rust's `diff` (which merge runs on the
  patches `patch_of_path` gives) fails with `delete conflict: <id>`, so
  the merge fails with Go's wrapping, `error merging "child" into
  "main": delete conflict: <id>`, and leaves `main` as it was
  (`merge_delete_conflict` in crates/super/tests/go_write.rs).
- Why: Go's `commits.Diff` checks that the parent patch's view has each
  object the child deletes, but a patch's view (`Patch.Lookup`) still
  has the objects the patch deletes from its base, so the check never
  fails for an object of the common base.  Rust's `diff` also checks
  the parent patch's deletions.  Patch views otherwise keep Go's
  meaning, which `diff`'s adds rely on (an object the parent deleted
  and the child kept isn't added back).  Go's other error in `Diff`,
  "parent branch deletes object that child branch adds", formats the
  ID with `%d` (a list of bytes); Rust prints the UUID.  It can't
  happen in either.
- Where: `crates/superdb-db/src/commits/patch.rs` (`diff`) and
  `crates/superdb-db/src/branch.rs` (`merge_into`); Go's
  `db/commits/patch.go` and `db/branch.go` (`mergeInto`).

## db commits: snapshots and commit objects list data objects in ID order

- What: a snapshot lists its data objects (`Select`, `SelectAll`, the
  `.snap.bsup` and `.base.bsup` files) and a patch's commit object
  lists its adds in order of their IDs, which for UUIDv7s is the order
  they were made.  Go keeps them in a map, so its order is random from
  run to run.  `:objects` sorts by span either way, and ties (objects
  with the same bounds) come out in ID order in Rust and in a random
  order in Go.
- Why: deterministic files and output.
- Where: `crates/superdb-db/src/commits/snapshot.rs`; Go's
  `db/commits/snapshot.go` and `patch.go`.

## db data: object sort order compares bounds by value only

- What: the lister's order of data objects (Go's `sortObjects`) sorts by
  first bound and then last bound.  Go's less function also compares
  the bounds' encodings (`bytes.Equal` on their bodies, ignoring their
  types): first bounds that aren't less but encode differently (e.g.,
  `1` and `1.`, or `-0.` and `0.`) are unordered without looking at the
  last bounds, and bounds of different types with equal encodings count
  as equal: every empty body (`0`, `""`, `0x`), and integers of
  different types (`1` and `2::uint64` both encode as 2).  So Go's
  order depends on encodings,
  and Rust compares bounds only by value.  E.g., with `super db create
  -orderby k t`, loading `{k:0} {k:"zz"}` and then `{k:""}`, Go lists
  the object `{min:"",max:""}` before `{min:0,max:"zz"}` (the first
  bounds encode alike, so Go falls back to the last bounds, `""` before
  `"zz"`), and Rust lists the object with min `0` first (numbers before
  strings).
- Why: Go's function isn't a consistent order, which Rust's sort may
  reject with a panic.
- Where: `crates/superdb-db/src/data.rs` (`sort_objects`); Go's
  `runtime/op/lister.go`.

## db: a scan of overlapping objects opens them as needed

- What: to read a table in the order of its sort key, objects whose key
  ranges overlap are merged.  Go opens all the objects of a partition at
  once, so a table with many of them fails with "too many open files"
  (e.g., 150 objects that each overlap the next, with `ulimit -n 80`).
  Rust opens an object only when its values may come next and closes it
  at its end.  The partitions (`from t:partitions`) are the same.
- Why: a partition can hold thousands of objects, more than a process
  may have open files or threads.
- Where: `crates/superdb-db/src/ops/merge.rs`; test
  `scan_of_many_overlapping_objects` in `crates/superdb-db/src/ops/tests.rs`;
  Go's `runtime/op/tablescanner.go` (`newObjectsScanner`).
- Issue: [#2538](https://github.com/superdb/super/issues/2538)

## db data: dead code left out

- What: Go's `data.FileKind` and `data.FileMatch` and `Object.Remove`
  aren't ported.  `FileMatch`'s regexp expects 27-character KSUIDs and
  returns a kind that's never `data` or `meta`; `Remove` deletes by the
  prefix `data/<id>`, which names no file, so it deletes nothing on
  files.  Nothing in Go calls any of them.  Go's `Snapshot` also tracks
  a set of vectors that nothing reads; Rust's has none.
- Where: `crates/superdb-db/src/data.rs` and `commits/snapshot.rs`; Go's
  `db/data/object.go` and `db/commits/snapshot.go`.

## db revert: the earliest commit after a vacate can't be reverted (Go bug, fixed in Rust)

- What: after a vacate, the earliest commit left has no commit object
  for its parent, only the parent's base snapshot.  Go's
  `PatchOfCommit` patches an empty snapshot there, as for a branch's
  first commit, so any delete in the commit fails.  Load two objects,
  delete one (commit D), then

      super db vacate -f -use t1@D
      super db revert -use t1 D

  Go fails with `commit not found: <id>`.  Rust's `patch_of_commit`
  patches the snapshot at the parent (its base), so the revert of D
  adds the object back.
- Where: `crates/superdb-db/src/commits/store.rs` (`patch_of_commit`);
  Go's `db/commits/store.go`.  Tested in
  `crates/super/tests/go_write.rs` (`branch_merge_revert`).

## db patches: an object deleted and added back (Go bug, fixed in Rust)

- What: a revert of a delete adds back an object with the ID it had.
  A patch that plays both the delete and the re-add (Go's `Patch`)
  fails with `commit object already exists`, because the object is
  still in the patch's base.  So once main has a delete and its revert,
  every merge into main over those commits fails.  With a branch
  `child` of `main`:

      super db delete -use t2 <id>
      super db revert -use t2 <commit of the delete>
      super db load -use t2@child more.sup
      super db merge -use t2@child main

  Go fails with `commit object already exists`.  Rust's patch treats
  the re-add as undoing the delete.  A patch's second delete of an
  object it deleted already fails in Rust with `commit object not
  found`; Go records it twice, and the commit made from the patch then
  fails with `delete of a non-existent data object`.
- Where: `crates/superdb-db/src/commits/patch.rs` (`add_data_object`,
  `delete_object`); Go's `db/commits/patch.go`.

## db delete: an object named twice is deleted twice (Go bug, fixed in Rust)

- What: `super db delete -use t1 X X` commits two deletes of X, after
  which every read of the branch fails with `X: delete of a
  non-existent data object: write conflict`.  Rust's `new_deletes`
  (Go's `NewDeletesObject`) deletes each ID once, and `Branch::delete`
  drops repeated IDs first, so the delete command deletes X once and
  its message lists X once.
- Where: `crates/superdb-db/src/commits/object.rs` (`new_deletes`);
  Go's `db/commits/object.go`; `crates/superdb-db/src/branch.rs`
  (`delete`).

## db: an empty superdb.bsup panics (Go bug, fixed in Rust)

- What: Go's `readMagic` dereferences the first value of the lake's
  magic file without checking for one, so an empty `superdb.bsup` (a
  crash during `db init`, say) panics with a nil pointer dereference:

      super db init -q $T/lake
      : > $T/lake/superdb.bsup
      super db -attach $T/lake ls

  Rust fails with "corrupt database version file: no value".  Go's other
  magic file errors are worded as Go's.
- Where: `crates/superdb-db/src/magic.rs` (`read_magic`); Go's
  `db/root.go` (`readMagic`).

## journal store: smaller differences

- What:
  - A snapshot (`snap.bsup`) that fails to read part way is ignored and
    the table is rebuilt from the base and the entries; Go keeps the
    entries it read before the error.  A snapshot whose following
    entries are gone (a reader wrote it while a move of the tail removed
    them) is ignored too, where Go fails to load.
  - A snapshot as of entry N is applied from entry N+1.  Go applies entry
    N again (harmless: every action is idempotent), so Go needs entry N
    to exist and Rust doesn't.
  - Snapshots and bases are written whole (temporary file and rename);
    Go writes them in place (superdb/super#4277), so a Go reader can
    load a table from half a snapshot.
  - An update of a missing key, or an entry of an unknown type, is an
    error; Go panics.  `walk_entries` (Go's `WalkEntries`) returns an
    entry's read error; Go's swallows it, or panics.
  - `Store::lookup` loads again after the store's own change; Go's
    `Lookup` can miss it for up to a second (Go never calls `Lookup`).
  - Errors writing a snapshot aren't logged (Go logs them with zap).
  - Reading a `tables.Config` or `branches.Config` requires every
    field; Go's unmarshaler gives a missing field its zero value.  Go
    always writes every field, so only a hand-made or foreign entry
    differs.
  - Each entry is read as a BSUP stream of its own, not as one stream
    of the concatenated files (the reader of the concatenation, Go's
    `journal.Reader`, is ported too).
- Why: the first four are Go bugs or crash-safety gaps; the rest follow
  from the Rust store having no logger and a fixed order.
- Where: `crates/superdb-db/src/journal/store.rs`; Go's
  `db/journal/store.go`.

## journal store: a commit from a shared store can land below the tail (Go bug, fixed in Rust)

- What: Go's `Store.commit` loads the table, then reads the position to
  commit after from the store's state.  Another goroutine's successful
  commit on the same `Store` resets that state to 0 in between, so this
  one calls `CommitAt(0)`, a put-if-not-exists of `1.bsup`.  Usually that
  loses (the entry exists) and retries, but after a move of the tail
  (vacate) has deleted `1.bsup` it succeeds: the entry lands below the
  tail, `HEAD` drops to 1, and later commits are lost or the journal
  livelocks.  It takes one process committing from several goroutines to
  one store after a vacate, as the service does.  The Rust test
  `journal::tests::shared_store_commits_after_its_table` (one store, 3
  inserts, a move of the tail, 8 threads inserting) recreated `1.bsup`
  and lost entries, or hung, with Go's logic.
- Fix: `load` returns the table and the position it loaded, and the
  commit uses that pair; nothing resets the position (a commit marks the
  table stale for `lookup` instead), so the store only commits after
  position 0 when `HEAD` read 0.
- Where: `crates/superdb-db/src/journal/store.rs` (`load`, `commit`);
  Go's `db/journal/store.go` (`commit`, `MoveTail`).

## journal store: a load during a move of the tail can miss entries (Go bug, fixed in Rust)

- What: Go's `load` reads `TAIL` ("tail base"), then the base file and
  the entries from the tail.  A concurrent `MoveTail` (in any process)
  writes a new base, moves `TAIL`, then deletes the old base and
  entries.  If the old base is gone when the reader gets to it, Go's
  `loadBase` takes the missing file for an empty table and the load
  succeeds without the base's entries; if entries are gone, the load
  fails.  The Rust test `journal::tests::load_during_move_tail` (a writer
  inserting and moving the tail, readers loading fresh stores) saw loads
  fail, and the reviewer saw short tables ("0 < 29"), with Go's logic.
- Fix: a missing base file is an error unless there is no base, and a
  load that read `TAIL` before its base and entries reads it again after;
  if it moved, the load starts over (up to 100 times), so readers see the
  table as of before or after the move, whole.
- Where: `crates/superdb-db/src/journal/store.rs` (`load`, `try_load`,
  `load_base`); Go's `db/journal/store.go` (`load`, `loadBase`).


## BSUP loader: projecting into an option keeps the old type (Go bug, fixed in Rust)

- What: when a projection changes the type inside an option (`x.a` of
  `x?:{a:int64,b:int64}`), Go's loader (`Option.project` in
  `bsup/loader/option.go`) builds the option vector with the option
  type as written in the file rather than the option of the projected
  type, so the vector's type says `{a,b}` while its values are `{a}`.
  - `printf '{x?:{a:1,b:2}}\n{x?:none::{a:int64,b:int64}}\n' |
    super -i sup -f bsup -o opt.bsup -`, then
    `super dev vector project -f sup opt.bsup x.a` panics with "bad
    uvarint: 0" in the SUP formatter, and with `-f bsup` the output
    can't be read back ("record field "b" has length 0 but the record
    has length 1").
  - Queries don't show it today because nothing downstream of a scan
    reads the option's type for these values, but any operator that
    does (sort, aggregation keys, output) would see the wrong type.
- Why: the option's type must be that of its projected values.  Rust
  looks up the option of the loaded vector's type and returns
  `{x?:{a:1}}`, `{x?:none::{a:int64}}`.
- Where: `crates/superdb-vector/src/loader.rs` (the `Shadow::Option`
  case of the loader); tested by the `divergent` test in
  `crates/superdb-vector/tests/loader_diff.rs`.  Not fixed in Go.

## BSUP loader: projecting into an error (Go bug, fixed in Rust)

- What: a field access on an error evaluates to the whole error, but
  Go's loader (`Error.project` in `bsup/loader/named.go`) passes the
  scan's projection into the error's values, so it loads only part of
  the error, or none of it.
  - Wrong value: `echo '{a:error({c:1,d:2})}' > err.sup`,
    `super -f bsup -o err.bsup err.sup`, then
    `super -dynamic -s -c 'values a.c' err.bsup` gives `error({c:1})`;
    over SUP it's `error({c:1,d:2})`.  A root `error({c:1,d:2})` comes
    out of a projection onto `i8` as `error({i8:missing})`.
  - Panic: `{c:error({a:1,b:2})}` as BSUP with
    `values c.a.(string)` (or `{a:error({a:[1],b:2})}` with
    `values a.(int64)`) panics with "data of type-only vector of type
    int64 accessed: bad demand analysis", because the type-only part
    of the projection leaves the error's values unloaded.
- Why: a projection into an error must load all of it, except when the
  projection asks only for types.  Rust gives the value decoder's and
  the SUP path's answers.
- Where: `crates/superdb-vector/src/loader.rs` (the `Shadow::Error` case
  of `project_shadow`); tested by `divergent_error` and the oracle in
  `crates/superdb-vector/tests/loader_diff.rs` and by
  `bsup_errors_match_sup` in `crates/super/tests/bsup_pushdown.rs`.
  `loader_diff` accepts Go's different answer only for values with an
  error and only when Rust's matches the oracle.  Not fixed in Go.

## BSUP loader: an option in a named union panics Go (Go bug, not in Rust)

- What: a projection through an option in the records of a union (here
  a named union of named records, as in GitHub event data) panics in
  Go with "interface conversion: vector.Any is *vector.Record, not
  *vector.Int".  Go's loader keeps the option's unprojected type (see
  "projecting into an option keeps the old type" above), and merging
  the union's members (`vbuild.MergeSameTypesInDynamic`) then builds
  the projected record with the old type's field builders.
  - Repro: write as BSUP
    `type A={k:int64,r?:{id:int64,o:{l:string}}}`,
    `type B={k:string,r?:{id:int64,o:{l:string}}}`, `type Event=A|B`,
    `{k:1,r?:{id:7,o:{l:"x"}}}::"A"::Event`,
    `{k:"s",r?:{id:8,o:{l:"y"}}}::"B"::Event`, then
    `super -dynamic -s -c 'values r?.o' ev.bsup`.  Found with
    `values payload?.pull_request?.head?.repo?.owner` on 100k GitHub
    events.
- Why: Rust gives options their projected type, so the members merge;
  its answer matches the SUP path.
- Where: `crates/superdb-vector/src/loader.rs`; tested by
  `bsup_option_in_named_union_matches_sup` in
  `crates/super/tests/bsup_pushdown.rs`.  Not fixed in Go.

## db: a table scan in unnest's `into` panics Go (Go bug, not in Rust)

- What: `values {a:[1,2]} | unnest a into (from t)` against a database
  panics Go with "internal error: table scan cannot have a parent
  operator": rungen returns that error for the table scan, but
  `compileVamSubquery` runs the subquery's compile in a function that
  panics on an error.  Rust rejects the query, since the `from` has input
  that it doesn't use (see "semantic: a `from` that doesn't use its input is
  an error").  Any other error from that compile panics in Go too, e.g., from
  a URL that refuses the connection:
  `unnest [1] into (from "http://127.0.0.1:18099/x" (format json))`.
- Where: checked by `ztests/db/ztests/from-unused-input.yaml`.  Go's
  `compiler/rungen/vexpr.go` (`compileVamSubquery`).
- Issue: [#7396](https://github.com/superdb/super/issues/7396)

## dev vector copy: only the first frame is copied (Go bug, fixed in Rust)

- What: `super dev vector copy` means to copy a BSUP file of column
  frames through the frame loader, but Go's (`cmd/super/dev/vector/
  copy/command.go`) reads only the file's first frame, so a file of
  25000 values in frames of 10000 copies 10000 values.  Rust copies
  every frame.  As in Go, a file whose first frame isn't a column
  frame (or that has no frames) fails with "input not in BSUP column
  form"; so does a later row frame.
- Where: `crates/super/src/dev.rs` (`copy_vectors`).

## db: `from :branches` fails while a table is dropped (Go bug, fixed in Rust)

- What: Go's `Root.BatchifyBranches` lists the tables, then opens each
  one and reads its branches.  It means to skip a table dropped in
  between ("We could have race here because a table got deleted"), but
  it checks for `tables.ErrNotFound`, which neither opening a dropped
  table's stores nor reading a cached table's branches returns (they
  fail with "<lake>/<table-id>/branches: no such journal" or a missing
  file).  So the query fails.  Repro: make 200 tables, then drop them
  one by one while running `super db -c 'from :branches | count()'` 60
  times; 29 of the 60 queries failed with "no such journal".
- Fix: when a table can't be opened or its branches can't be read, the
  Rust `Root` reads the tables journal again and skips the table if it's
  gone (and drops it from the table cache); otherwise the error stands.
- Where: `crates/superdb-db/src/root.rs` (`batchify_branches_of`),
  test `root::tests::branches_of_removed_table`; Go's `db/root.go`
  (`BatchifyBranches`).

## db init: a bad magic file makes init wipe the tables journal (Go bug, fixed in Rust)

- What: Go's `db.Create` takes any failure of `loadConfig` for "no
  lake", including a corrupt or empty `superdb.bsup` or an unsupported
  version.  It then creates the tables journal, which rewrites
  `tables/HEAD` to 0, and only then does writing the magic file fail
  ("file exists").  Every table is lost, even after the magic file is
  restored.  Repro: `super db init $L`, `super db create t`, overwrite
  `$L/superdb.bsup` with `{magic:"SUPERDB",version:7}`; `super db init
  $L` exits 1 with "file exists" and `tables/HEAD` is 0; restore the
  magic file and `super db ls` is empty.
- Fix: the Rust `Root::create` reads the magic file first: a good one
  is "database already exists", a bad one is its own error (as `open`
  gives), and only a missing one goes on to create the lake.
- Where: `crates/superdb-db/src/root.rs` (`create`), test
  `root::tests::create_over_bad_magic`; Go's `db/root.go` (`Create`).

## compiler: tables a glob or regexp matches are in name order

- What: with a database attached, `from logs*` and `from /^logs/` scan
  the tables they match in a fork, one path per table.  Go lists the
  tables from its journal store's Go map, so the fork's paths (and
  `describe`'s sources) come in an order that varies from run to run,
  which changes the DAG, the order of output from the paths, and the
  service's `/query/describe` results.  Rust lists them by name.
- Why: deterministic DAGs.  Any order is one Go could give.
- Where: `crates/superdb-compiler/src/semantic/op.rs` (`match_tables`)
  over `superdb_db::Root::list_tables`; Go's
  `compiler/semantic/op.go` (`matchTables`) and `db/journal/store.go`
  (`Store.All`).  Checked by `from logs*` in
  `ztests/compiler/ztests/plans/db-from.yaml`.

## describe: an aggregation key that isn't a field (Go bug, fixed in Rust)

- What: `super db compile -describe 'from t | count() by n:=len(s)'`
  (and the service's `/query/describe`) panics in Go
  ("interface conversion: dag.Expr is *dag.CallExpr, not
  *dag.ThisExpr"): `describeOpAggs` asserts that each key's expression
  is a field.  Rust reports the field the key is put in (`["n"]`); a
  key that's a field is still reported as that field (`by k:=v1` gives
  `["v1"]`, as in Go).
- Why: a valid query must not crash the describe endpoint.
- Where: `crates/superdb-compiler/src/describe.rs` (`describe_op_aggs`);
  Go's `compiler/describe/analyze.go`.  Tested by
  `describe::tests::table_sources_and_sort_keys`.

## describe: a query that ends in a switch (Go bug, fixed in Rust)

- What: `super db compile -describe 'from t | switch ts case 1 (pass)
  case 2 (pass)'` (and `/query/describe`) panics in Go ("index out of
  range [0] with length 0", analyze.go:84).  Each case of a switch ends
  in an output, but `collectOutputs` walks only forks and scatters
  (`optimizer.Walk`), so it finds fewer outputs than `SortKeys` gives
  sort keys.  Rust describes a switch as a fork of its cases: one
  channel per output, with its sort and aggregation keys, and an error
  instead of a panic if outputs and keys ever disagree.  Five corpus
  queries end in a switch (runtime/ztests/op/switch-chained.yaml,
  switch-error.yaml, switch-expr-equal.yaml, switch-null.yaml,
  book/src/super-sql/operators/output.md).
- Why: a valid query must not crash the describe endpoint.
- Where: `crates/superdb-compiler/src/describe.rs`
  (`switches_to_forks`); Go's `compiler/describe/analyze.go`.  Tested
  by `describe::tests::switch_outputs`.

## describe: repeated output names clear the wrong channel (Go bug, fixed in Rust)

- What: when two outputs share a name, describe merges them into one
  channel with no sort or aggregation keys.  Go remembers each name's
  index among the outputs and uses it as an index among the channels,
  which are fewer once a repeat is skipped, so it clears another
  channel or panics.  `fork (values 1 | output a) (values 2 | output a)
  (values 3 | output b) (values 4 | output b)` panics; with
  `... (values {x:3} | count() by x | output b) (values {y:4} | count()
  by y | output c) (values {z:5} | count() by z | output b)` Go gives
  b the keys `[["x"]]` and c none.  Rust clears b and keeps c's
  `[["y"]]`.
- Why: describe must report each channel's keys.
- Where: `crates/superdb-compiler/src/describe.rs` (`analyze_dag`); Go's
  `compiler/describe/analyze.go`.  Tested by
  `describe::tests::repeated_outputs`.

## db delete-where: fails whenever another writer moves the tip during the delete (Go bug, fixed in Rust)

- What: a delete-where whose commit loses the race for the branch tip to
  another writer (so the commit loop tries again) fails with `invalid
  delete where query: must be a single filter operation`.  With three
  loaders running into the same branch, it failed 4 times in 4:

      for k in $(seq 30); do echo "{x:1,k:$k}" | super db load -q -use t -; done
      for j in 1 2 3; do (for k in $(seq 40); do echo "{x:2}" | super db load -q -use t -; done) & done
      sleep 0.3
      super db delete -q -use t -where 'x==1'

- Why: Go's `Branch.DeleteWhere` passes its parsed AST to
  `NewDeleteQuery` on each try, and `NewDeleteQuery` prepends a Delete
  op to the AST in place (`ConvertToDeleteWhere`), so the second try sees
  three ops and rejects the query.  Rust's `Compiler::new_delete_query`
  borrows the AST, so the compiler converts a copy and each try compiles
  the same query.
- Where: `crates/superdb-db/src/compiler.rs`, `branch.rs`
  (`delete_where`); Go's `db/branch.go` and `compiler/compiler.go`.

## db commit messages: "..." after each object past the tenth (Go bug, fixed in Rust)

- What: the messages of deletes, delete-wheres and compactions list the
  first eleven data objects, then `  ...`, but Go goes on listing the
  rest, each followed by `  ...`.  After loading 13 one-value objects:

      super db delete -q -use t $(super db -f line -c 'from t:objects | values id')
      super db -f line -c 'from t:log | message.is_ok() | head 1 | values message'

  Go lists all 13 objects with `...` after the 11th, 12th and 13th.
  Rust stops after the first `...`, as Go's load messages do.
- Why: Go's `printObjects` doesn't `break` after writing `...`, as the
  loop in `loadMessage` does.
- Where: `crates/superdb-db/src/branch.rs` (`print_objects`); Go's
  `db/branch.go`.

## db stats: the span of a time key whose max is null (Go bug, fixed in Rust)

- What: a table's or branch's stats have the span of time its data
  objects cover when they're keyed by time.  When an object's max key
  is null (or isn't a time), Go reports a garbage span; Rust reports
  no span, as it does for tables not keyed by time.  After

      super db create -q -orderby ts t
      echo '{ts:2024-01-01T00:00:00Z} {ts:null}' | super db load -q -use t -

  Go's stats for t have span
  `{ts:1970-01-01T00:00:00Z,dur:1704067200000000001}`; Rust's have
  `span:null`.
- Why: Go's `GetTableStats` and `GetBranchStats` check only that the
  key span's `First()` is a time, then decode its `Last()` with
  `DecodeTime` whatever its type: a null decodes as time 0, which is
  then swapped in as the start.
- Where: `crates/superdb-db/src/exec/stats.rs` (`table_stats`); Go's
  `runtime/exec/stats.go`.  Pinned by `table_stats` in
  `crates/super/tests/go_exec.rs`.

## db writes: objects of a failed or retried write stay in storage (Go bug, fixed in Rust)

- What: a load, delete-where or compaction writes its data objects
  before it commits them.  When it then fails (a value that can't be
  cast to the table's type, a failing pre-commit hook, a cancellation,
  a failed commit), Go leaves the objects it wrote in the table's
  `data` directory, and each retry of a delete-where's commit writes a
  new set of objects and leaves the last try's.  No commit refers to
  them, so vacuum never finds them.  With input long enough to span
  several vectors:

      super db create -q -type '{x:int64}' -objectcap 1 t
      seq 1 200000 | sed 's/.*/{x:&}/' > big.sup
      echo '{x:"a"}' >> big.sup
      super db load -use t big.sup
      find $LAKE -path '*/data/*' -type f | wc -l

  The load fails on the last value and 2000 objects remain.  Rust
  deletes the objects of a write that fails, and those of each try of a
  delete-where before the next (best effort: an error deleting them is
  ignored).
- Where: `crates/superdb-db/src/branch.rs` (`load_with_pre_commit`,
  `delete_where`, `compact`), `table.rs` (`remove_uncommitted`); Go's
  `db/branch.go`.

## db vacuum: deletes objects another branch still holds (Go bug, fixed in Rust)

- What: vacuum deletes the objects that commits before a branch's tip
  added and that the tip's snapshot doesn't hold, even if another
  branch's tip holds them, so that branch loses its data:

      super db create -q vc
      echo '{x:1}' | super db load -q -use vc -
      super db branch -use vc -q child
      super db delete -use vc -q <the object's id>
      super db vacuum -use vc -f
      super db -c 'from vc@child'

  Go fails with `file does not exist`.  Rust keeps every object in the
  snapshot of any branch's tip of the table.
- Where: `crates/superdb-db/src/table.rs` (`vacuum`); Go's
  `db/table.go`.

## db SQL tables: a nullable column of a named union type loses its name (Go bug, fixed in Rust)

- What: a SQL table's nullable column has a union type with null, which
  Go's cast strips from the loaded values.  For a column whose type is
  a named union, Go's denull rips through the name too, so the values
  get the union's member types:

      super db -c 'type u = int64|string; create table t (x u, z u not null)'
      echo '{x:1,z:2}' | super db load -q -use t -
      super db -c 'from t | values typeof(this)'

  Go gives `<{x:int64,z:u}>`, though it keeps `u` for the NOT NULL
  column z.  Rust gives `<{x:u,z:u}>`: the column's type is u.
- Where: `crates/superdb-db/src/cast.rs` (`denull`); Go's
  `db/cast.go`.

## BSUP column frames: the order of a frame's vectors varies from run to run (Go bug, fixed in Rust)

- What: when the vectors pushed into one column frame include the same
  type more than once (e.g. a type that ends one batch and starts the
  next, with another type between), Go's `MergeSameTypesInDynamic`
  merges them by iterating a Go map, so the order of the frame's
  vectors, and so its tags and locators, changes from run to run:

      super -f bsup -framecap 100000 -o a.bsup <a file of mixed types>

  written twice can give different bytes, though both read back as the
  same values.  Rust keeps the vectors in the order their types first
  appear, which is Go's order whenever it doesn't merge, so Rust's
  output is deterministic and is Go's bytes for every input where Go's
  is.
- Where: `crates/superdb-vector/src/vbuild.rs`
  (`merge_same_types_in_dynamic`); Go's `vector/vbuild/merge.go`.

## -framecap past 2^32 - 1 wraps (Go bug, fixed in Rust)

- What: Go compares the number of values in a BSUP frame with the frame
  cap truncated to 32 bits (`uint32(c.framecap)` in `ColumnWriter.Push`,
  `uint32(opt.FrameCap)` for row frames), so `-framecap 4294967296`
  acts as 0 and `-framecap 4294967297` as 1: both end a frame after
  every batch pushed to the writer, as small caps do (frames end only
  between pushes):

      seq 1 30000 | super -i line -f bsup -framecap 4294967297 -o out.bsup -

  Go writes 300 frames (one per batch of 100 lines); so does Rust with
  `-framecap 1`.  Rust compares the cap as 64 bits, so a cap that large
  puts every value in one frame.
- Where: `crates/superdb-vector/src/bsup/writer.rs`; Go's
  `bsup/writer.go`.

## vbuild and BSUP: -0 becomes 0 (Go bug, fixed in Rust)

- What: Go's vector builders (`vector/vbuild`) and its BSUP column
  encoder key float constants and dict entries with a Go `map[float64]`,
  where 0 and -0 are the same key, so a -0 that shares a constant or a
  dict with 0 (or a 0 with -0) is built or written as the first of
  them.  `collect`, everything that merges vectors, and `-f bsup` lose
  the sign this way; `-f bsup -rows` keeps it.  (Go's SUP formats -0 as
  `0.`, so `1./x` shows the sign.)  In one column:

      printf '{x:0.}\n{x:-0.}\n' | super -f bsup - | super -s -c "values 1./x" -
      # Go: +Inf +Inf; Rust: +Inf -Inf

  Across constant columns of two files:

      echo '{x:0.} {x:0.}' | super -f bsup -o z1.bsup -
      echo '{x:-0.} {x:-0.}' | super -f bsup -o z2.bsup -
      cat z1.bsup z2.bsup > z.bsup
      super -s -c "values 1./x" z.bsup                                # +Inf +Inf -Inf -Inf
      super -s -c "collect(x) | unnest this | values 1./this" z.bsup  # Go: +Inf +Inf +Inf +Inf

  With a NaN in the same set, Go's `set[NaN,-0.,0.]` round-trips through
  `-f bsup` as `set[0.,NaN]`, losing an element too.  Rust gives the
  values unchanged in all of these.
- Why: Rust keys floats with one `FloatKey`, shared by vbuild and the
  column encoder: equal when neither is a NaN and their bits match.
  Every NaN is still a key of its own, as in Go, so the BSUP bytes are
  Go's for every input that doesn't hold both 0 and -0 (g.bsup's are).
  (`superdb::bsup`'s value writer, `colwriter.rs`, already keyed its
  float dicts by bits.)
- Where: `crates/superdb-vector/src/vbuild.rs` (`FloatKey`) and
  `crates/superdb-vector/src/bsup/encoder.rs`; Go's
  `vector/vbuild/generic.go` and the dict encoding of `csup`.  The SUP
  harness reads Go's values from `-f bsup -rows`.  Not yet fixed in Go.

## super db attach: errors from opening a browser aren't shown

- What: a login to a service opens a browser, if it can, for the user to
  confirm it.  Go shows what the command that opens the browser prints,
  so in an ssh session on Linux, errors such as "xdg-open: no method
  available for opening ..." appear between the verification code and
  "Login successful".  Rust shows none of it.  Without an `xdg-open`, Go
  also tries `x-www-browser` and `www-browser`, and Rust doesn't.
- Why: the login shows a URL and a code that work in a browser on any
  machine, so failing to open one isn't a problem.
- Where: `crates/super/src/db/cmds.rs` (`open_browser`); Go's
  `cmd/super/db/attach/command.go`, which uses `github.com/pkg/browser`.
- Issue: [#3355](https://github.com/superdb/super/issues/3355)

## super db load: no progress display

- What: on a terminal, Go's `super db load` shows a line of bytes read
  and values loaded while it loads.  Rust's shows nothing (it never did
  when stderr isn't a terminal, which is the case the tests see).
  To count the bytes, Go wraps each input, terminal or not, in a reader
  that can't seek, so loading a Parquet file with `-i parquet` fails
  ("Parquet format requires seekable input"), as does loading a big one
  without it.  Rust loads both.
- Why: not ported; the display is cosmetic.
- Where: `crates/super/src/db/load.rs`; Go's `cmd/super/db/load` and
  `cli/inputflags`' display.
- Issue: [#4199](https://github.com/superdb/super/issues/4199)

## super db load: inputs that fail to open are skipped, a signal ends a load at once

- What: as in Go, an input that can't be opened prints `path: error`
  and the load goes on with the others.  A SIGINT or SIGTERM ends a
  load at once, even one blocked on reading a pipe or detecting an
  input's format, and nothing is committed.  Go also cancels, but it
  prints `path: context canceled`, where Rust is quiet (see "super:
  SIGINT and SIGTERM end super quietly").
- Where: `crates/super/src/db/load.rs` (`Cancelable`).  Checked by
  `load_interrupted` and `load_from_blocked_pipe` in
  `crates/super/tests/db_signals.rs`.

## super db manage: -log.filemode rotate appends

- What: Go's `-log.filemode rotate` writes the log through lumberjack,
  which rotates and compresses it at 5 MB.  Rust's appends to the file
  and never rotates it.
- Why: not ported; the service (P4-8) owns the logger and may port
  rotation.
- Where: `crates/super/src/db/logger.rs`; Go's `service/logger/file.go`.

## client: the address in a connection error

- What: when the service can't be reached, Rust gives Go's error, e.g.
  `Post "http://localhost:1/query?ctrl=T": dial tcp 127.0.0.1:1: connect: connection refused`.
  For a host name, the address is the first that the system resolver
  returns, where Go names the first after its own resolver's RFC 6724
  sort, so for a name with several addresses they can differ.  As in
  Go, an IPv4-mapped IPv6 address is named as IPv4, a password in the
  URL is shown as `***` (with the user name percent-decoded), an empty
  port isn't shown (`http://localhost:` reads `http://localhost/...`),
  a port over 65535 gives `dial tcp: address 65536: invalid port`, and
  a host that is neither an IP address nor a domain name by Go's
  `isDomainName` (net/dnsclient.go) gives `dial tcp: lookup HOST: no
  such host` without being dialed.  That includes any name of only
  digits and dots (`0`, `127.1`, `127.0.0.1.`, `1.2.3.4.5`), which the
  system resolver might read as an IPv4 address, and malformed names
  (`1..2`, `-1`, `a_b.-x`).  Differences that remain:
  - A host that inet_aton(3) reads as hexadecimal (`0x7f.1`) is
    refused with `dial tcp: lookup 0x7f.1: no such host` and never
    dialed; Go looks it up in DNS and says `lookup 0x7f.1 on
    127.0.0.53:53: no such host`, naming its DNS server.
  - A name DNS doesn't know gives the system resolver's text
    (`failed to lookup address information: Name or service not
    known`) in place of Go's `dial tcp: lookup NAME on SERVER: no such
    host`.
  - An empty host (`http://:1`) gives the system resolver's lookup
    error; Go dials the local system (`dial tcp :1: connect:
    connection refused`).
  - Other errors than these and a refused or unreachable connect have
    the cause's text without Go's `dial tcp ...` or `read tcp ...`
    prefix.
- Why: the HTTP client's error text and the system resolver; the
  request and the cause are the same.
- Where: `crates/superdb-client/src/client.rs` (`request_error`,
  `dial_error`, `dial_addr`, `redacted`; tests `dial_errors` and
  `redacts_passwords`) and `crates/superdb-runtime/src/dial.rs`
  (`dial_error`, `is_domain_name`, `is_inet_aton`), which HTTP inputs
  share.

## super db manage: YAML errors

- What: Rust's errors for a bad `-config` file have Go's
  goccy/go-yaml messages and `[line:col]` positions (`cannot unmarshal
  uint64 into Go struct field Config.Interval of type time.Duration`,
  `sequence was used where mapping is expected`, `unknown field`,
  `mapping key ... already defined at ...`), with these differences:
  - Go follows the message with an excerpt of the file around the
    error; Rust doesn't.
  - Syntax errors come from a different parser, so their text differs
    (e.g., for `a: [` Go says `[1:4] sequence end token ']' not found`
    and Rust `[2:1] while parsing a node, did not find expected node
    content`).
  - With several unknown keys at the top level, Go names the second
    (for `a1: 1` then `a2: 2`, `[2:1] unknown field "a2"`); Rust names
    the first.
  - Columns count a tab as one, where Go's can be off by one after
    a tab.
- Why: goccy/go-yaml's excerpts and parser messages aren't worth
  porting for a config file of two fields.
- Where: `crates/super/src/db/manage.rs` (`parse_config`).  Checked
  (first line only) by `twin_lakes` in `crates/super/tests/db_cross.rs`.

## service: no /metrics or /debug/pprof

- What: Go's service serves Prometheus metrics at `/metrics` and Go's
  profiler at `/debug/pprof/...`.  The Rust service serves neither, so
  those paths are 404s.
- Why: they expose Go runtime internals (decision 6 in
  port/P4-PLAN.md drops pprof; the metrics are Go's process and
  request counters, which nothing in the port reads).
- Where: `crates/superdb-service/src/router.rs` (`aux`); Go's
  `service/core.go`.
- Issue: [#5551](https://github.com/superdb/super/issues/5551), which
  asked for the metrics in plain `super`, too

## service: -log.filemode=rotate appends

- What: Go's `rotate` file mode rotates the log file with lumberjack
  (by size, keeping old files).  Rust's opens the file to append and
  never rotates it.
- Why: log rotation is better left to the system (logrotate, the
  service manager); `append` and `truncate` behave as Go's.
- Where: `crates/superdb-service/src/logger.rs` (`FileMode`); Go's
  `service/logger/file.go`.

## service: GET / ignores Range and conditional headers

- What: Go serves `/` (the root content) with `http.ServeContent`,
  which answers `Range`, `If-Range` and `If-Modified-Since` requests
  with 206 and 304 responses.  Rust always answers 200 with the whole
  content (and Go's `Accept-Ranges: bytes` header and sniffed
  Content-Type).
- Why: the root content is a small page for browsers; nothing fetches
  ranges of it.
- Where: `crates/superdb-service/src/router.rs` (`aux`).

## service: JSON and timestamp parse error messages

- What: a request with bad JSON (e.g., the `SuperDB-Commit` header of
  a load) fails with serde_json's message after Go's prefix, such as
  `key must be a string at line 1 column 2`, where Go gives
  encoding/json's `invalid character 'b' looking for beginning of
  object key string`.  A bad `ts` for `/vacate` fails with SUP's
  timestamp parse error (`invalid ISO time: bad`) where Go gives Go's
  `time.Parse` error.  The status and kind are Go's.
- Why: the messages come from the parsers; copying Go's would mean
  porting encoding/json's and time.Parse's errors.
- Where: `crates/superdb-service/src/request.rs` (`commit_message`),
  `handlers.rs` (`vacate`).  Allowed by `responses_like_go` in
  `crates/super/tests/serve.rs`.

## service: a load keeps the values before a read error

- What: when a load's body fails to parse partway, the values before
  the error are loaded and the error becomes a warning in the commit
  response, as in Go, but Go also drops the values of the batch the
  error was in (see "runtime: a SUP read error discards its batch's
  earlier values").  Rust loads every value before the error.
- Where: `crates/superdb-service/src/body.rs` (`WarningsReader`); Go's
  `service/handlers.go` (`handleBranchLoad`) and `sbuf.WarningsReader`.


## service: Go's JSON results end at a commit from `from t:log`

- What: a `/query` of `from t:log` with JSON or NDJSON output (Accept
  `application/json` or `application/x-ndjson`) gets only the branch
  tips from Go.  Go's JSON writer panics on the first commit row
  ("unsupported id=40", for its `meta` field's super type), and the
  service's panic handler ends the response there.  SUP and BSUP
  output have every row in both.  Rust writes the commit rows to JSON
  too.  This is a Go bug.
- Where: `crates/superdb-service/src/query.rs`; Go's
  `sio/jsonio/writer.go`.

## anyio: format detection of an input that fails to read

- What: as in Go, a read error during format detection fails each
  format's detection in turn, each with the error in its own words
  ("format detection error" and a line per format), and an input that
  fails to read fails again on every later read.  (ureq's bodies and
  flate2's decoders return the end of the input after an error, so a
  failed download replayed after detection read as an empty, successful
  input: Rust's `Track` returns the first error again, as Go's readers
  do.)  These differences remain:
  - Go's JSON and zeek detectors word some read errors as bad syntax
    (`json: line 1: invalid JSON value`, `zeek: line 1: bad
    types/fields definition in zeek header`) or as another error (`zeek:
    line 1: unexpected EOF` for a gzip checksum error); Rust's give the
    read error.
  - Go bug, fixed in Rust: with the format detected, Go succeeds with no
    output for an input that fails before it yields a byte, as an HTTP
    body with `Content-Length: 100` and none sent, or with
    `Content-Encoding: gzip` and five bytes of a gzip header (with `-i
    sup`, Go fails with `unexpected EOF`).  Rust fails with format
    detection error and each format's `unexpected EOF`.
  - Rust's gzip decoder may yield more of a truncated or corrupt
    stream's bytes before its error than Go's, so the BSUP detector,
    which reads only a header, may say `unknown header magic` where Go's
    says `short file`.
- Why: an input's error is the error of each format that reads it; Go's
  detectors that swallow it, and its empty success, are bugs.  How many
  bytes a decoder yields before its error is its own.
- Where: `crates/superdb-sio/src/anyio/reader.rs` (`detect_named`,
  `read_bsup_header`), `anyio/input.rs` (`Sticky`, `Track`); Go's
  `sio/anyio/reader.go`, `track.go` and `recorder.go`.
  `bad_bodies_match_go` in `crates/super/tests/robot_http.rs` checks
  bodies that fail to read against Go.  Not yet fixed in Go.

## service: a slow event subscriber is dropped

- What: Go's `publishEvent` starts a goroutine for each event that
  sends it to every subscriber, so a subscriber that doesn't read
  holds up every later event's goroutine, and they accumulate without
  limit.  Rust queues up to 1024 events for each subscriber and drops
  a subscriber that falls further behind, which ends its `/events`
  stream and logs "Dropping a slow event subscriber".
- Where: `crates/superdb-service/src/events.rs` (`publish_event`); Go's
  `service/core.go`.

## service: a malformed request's 400 has a Date and Content-Length

- What: for a request Go's net/http can't parse, such as a path with a
  bad percent-escape (`/table/t%2/branch/main`), both answer 400 with
  "400 Bad Request", `Content-Type: text/plain; charset=utf-8` and
  `Connection: close`.  Go writes only those headers.  Rust's server
  (hyper) also adds `Date` and `Content-Length`.
- Where: `crates/superdb-service/src/server.rs` (`bad_request`).

## service: a lingering close reads and ends when the client closes

- What: when a connection closes after a request whose body wasn't all
  read, both servers shut down the write side and wait up to 500 ms
  before the full close, so that a RST doesn't discard the end of the
  response.  Go's `closeWriteAndWait` sleeps the whole 500 ms.  Rust
  reads and discards the client's input meanwhile, and closes as soon
  as the client does.
- Where: `crates/superdb-service/src/server.rs` (`Linger`); Go's
  `net/http/server.go` (`closeWriteAndWait`, `rstAvoidanceDelay`).

## service: Go resets a closing connection whose body arrives late

- What: Go's server answers some requests before it reads their bodies,
  for example a load with a bad `SuperDB-Commit` header, a bad
  `csv.delim` or an unknown table or branch.  If the request says
  `Connection: close`, net/http's `body.Close` skips draining the body
  ("closing the connection next"), and the connection closes without
  `closeWriteAndWait`.  A body that arrives after that close draws a
  RST.  On a busy machine the RST can reach the client before the
  response does, and the client's read fails with ECONNRESET.  Rust's
  server waits for the body (up to 256 KiB) before it answers, so it
  sends no RST.  Clients that send a small request in one write, as
  curl and Go's client do, don't see the difference.
- Where: `crates/superdb-service/src/server.rs` (`Unread`); Go's
  `net/http/transfer.go` (`body.Close`) and `server.go`.

## db on S3: concurrent commits lose each other (Go bug #2686, fixed in Rust)

- What: Go's S3 engine doesn't support `PutIfNotExists`, so its journal
  falls back to a plain put of entry N+1, and two writers that commit at
  once both write the same entry: the second overwrites the first, and
  both report success.  Commits to one branch (and table and branch
  changes) are lost silently.  Go issues #2686 and #2546.  With rustfs
  (Go's `testdata/s3.sh` environment) and an S3 lake with table `t`:

      for i in $(seq 1 8); do echo "{x:$i}" > $i.sup; done
      for i in $(seq 1 8); do super db -attach s3://bucket/lake load -q -use t $i.sup & done; wait
      super db -attach s3://bucket/lake -c "from t:log | where nameof(this)=='Commit' | count()"

  All eight loads succeed, but Go's lake has one or two commits and as
  many values; Rust's has eight of each.
- Why: P4-PLAN.md decision 4.  The Rust S3 engine writes journal entries
  with S3's conditional write (`If-None-Match: *`, object_store's
  `PutMode::Create`), so the loser of a race gets "exists" and retries
  at the next entry, as on files.  S3 has supported conditional writes
  since August 2024, as do rustfs and MinIO; a server that ignores the
  header would bring the race back.
- Where: `crates/superdb-db/src/storage/s3.rs` (`put_if_not_exists`);
  test `s3_tests::concurrent_commits_to_one_branch_all_land` (fails with
  a plain put); Go's `pkg/storage/s3.go`, `db/journal/queue.go`.
- Issues: [#2686](https://github.com/superdb/super/issues/2686) and
  [#2546](https://github.com/superdb/super/issues/2546)

## S3 reads: a request per read (Go bug, fixed in Rust)

- What: Go's `s3io.Reader.ReadAt` makes a ranged GET for every call,
  and the BSUP seekable reader reads an object in many small pieces
  (each frame header, typedef section, locator and vector), so a full
  read of a BSUP object on S3 is tens of thousands of GETs of a few
  bytes to a few KB each.  With rustfs on 127.0.0.1 and the 91 MB
  `e100k.bsup` (100,000 values) in a bucket:

      super -s -c 'values this | count()' s3://bucket/e100k.bsup

  takes 411 s in Go (1.0 s from the local file); its first 6.7 MB took
  about 9,800 GETs.  Rust's takes 0.77 s (0.66 s locally, both the best
  of three on a loaded machine) with 36 GETs and 91,038,840 bytes, each
  byte fetched once; the same file four times over (364 MB) takes 2.1 s
  (1.7 s locally) with 91 GETs.  Reads that need little fetch little:
  a zone-map range query on the 364 MB file fetches 12.9 MB in 1,271
  GETs (Go: 3.4 MB in 2,486 GETs, 1.18 s; Rust 1.14 s), and one column
  of a 388 MB Parquet file of 2,400 row groups 54 MB in 2,346 GETs, a
  GET a column chunk (Go: 34.8 MB in 2,347 GETs, 4.6 s; Rust 1.2 s).
  Where Rust uses more than Go: bytes fetched by sparse reads (8 KiB
  blocks round up reads of a few bytes to a few KB; the numbers above,
  and a projection of one field of a 24-object table, 513 MB in 43,872
  GETs, 6-21 s, against Go's 88 MB in 85,132 GETs, 28 s) and memory
  (that projection peaks at 664 MB, Go's at 477 MB: blocks cached,
  128 MiB shared by the open objects, but at least 2 MiB each, so more
  than 64 open objects cache 2 MiB times their number).  Matching Go's bytes
  would mean a GET per read, the bug above; Rust's time and request
  count are below Go's in every case measured.
- Why: Rust's S3 reader (`S3Reader`) reads through a cache of 8 KiB
  blocks filled by ranged GETs.  A read that misses fetches the blocks it
  needs, and reads ahead only if at least 64 KiB just before it is
  cached (as the kernel's page cache tells sequential reads), in windows
  that double up to 16 MiB as readers reach a marked block in each; a
  read that skips ahead (a footer, a column chunk, the vectors a filter
  or projection picks) fetches only its own blocks.  The cache is shared
  by the open objects: each gets 128 MiB divided by the number open,
  but at least 2 MiB and at most 64 MiB, so past 64 open objects the
  total grows by 2 MiB an object.  A block a
  reader waits for isn't dropped before it takes it, and read-ahead no
  reader came for ages out.  S3 inputs, lake scans and Parquet's row
  groups read it at offsets from their threads at once
  (`Reader::shared`), without a lock, and the Parquet reader reads a row
  group's column chunks whole before decoding it.  Before this fix the
  Rust reader streamed from the read position with an open-ended GET that
  every seek abandoned (8,136 GETs and 9.5 GB in 180 s for the 91 MB
  file, unfinished), and a first version of the cache (256 KiB blocks
  that filled any gap within 16 MiB) livelocked on objects over 64 MiB
  and fetched whole files for projections.
- Where: `crates/superdb-db/src/storage/s3.rs` (`Blocks`),
  `crates/superdb-sio/src/parquetio/reader.rs` (`Prefetched`); tests
  `s3_tests::sequential_reads_make_few_requests`,
  `s3_tests::large_objects_read_by_many_cursors_and_sparsely`,
  `s3_tests::reads_that_skip_fetch_only_their_blocks` and
  `super/tests/s3.rs::reads_fetch_what_they_need`; Go's
  `pkg/s3io/reader.go`.
- Issue: [#2687](https://github.com/superdb/super/issues/2687) (partly:
  a table's metadata files are read without a HEAD request first, but
  its data objects still take one each)

## storage: the S3 engine

- What:
  - A writer dropped without being closed (an error, a cancellation)
    aborts its multipart upload and publishes nothing.  Go's
    `s3io.Writer` publishes whatever it was given when closed and never
    aborts an upload it doesn't finish, so S3 keeps its parts (and bills
    for them) until a lifecycle rule removes them.
  - Configuration comes from the variables Go's SDK reads and no others
    (`AWS_ACCESS_KEY_ID` or `AWS_ACCESS_KEY`, `AWS_SECRET_ACCESS_KEY` or
    `AWS_SECRET_KEY`, `AWS_SESSION_TOKEN`, `AWS_REGION` or
    `AWS_DEFAULT_REGION`, s3io's `AWS_ENDPOINT_URL_S3`, the container and
    web identity variables), the access key of `AWS_PROFILE` (or
    `default`) in `~/.aws/credentials` and its region in
    `~/.aws/config`, and then the instance's credentials, which
    object_store gets.  Go's SDK also reads SSO, `credential_process`
    and assumed-role settings from those files and honors
    `AWS_EC2_METADATA_DISABLED`; Rust doesn't.  Without a region Go fails
    ("MissingRegion"); Rust uses us-east-1.  Without credentials both
    fail with Go's "NoCredentialProviders: no valid providers in
    chain..." (the test `settings_and_errors`), but where no instance
    metadata service answers, object_store retries it for some seconds
    first.
  - Errors other than a missing object ("file does not exist", as Go),
    a missing bucket on a write ("NoSuchBucket: The specified bucket
    does not exist", as Go), an empty key (Go's SDK's "InvalidParameter:
    1 validation error(s) found..."), and missing credentials are
    object_store's, not the AWS SDK's.  E.g., for a request S3 refuses
    with a 403, Go often prints just "Forbidden: Forbidden", and Rust
    "The operation lacked the necessary privileges to complete for path
    ...", with the object's URL and, if S3 sends one, its reason.
  - object_store can't address every key, and Go passes any key
    through: a key with an empty, `.` or `..` segment (`s3://b/x//y`,
    `s3://b/x/./y`), a trailing `/` (`s3://b/dir/` as an object), or a
    control character is refused with "S3 key not supported: ...".
    (Before, such keys were rewritten, `x//y` to `x/y` and `x/./y` to
    `x/%2E/y`.)  As prefixes (listing, deleting a table), a trailing `/`
    is ignored.
  - A streaming read whose connection fails resumes from where it got
    to, as Go's does after a connection reset (object_store's own retry
    of a broken response gives up after 10 tries or 3 minutes from the
    request's start, so long reads need this), but only from the version
    of the object it started on (`If-Match` its ETag): an object
    replaced meanwhile fails the read with "object changed while it was
    read", where Go's resumes on the new object's bytes.  The version is
    the one the reader's first response names (not `get`'s HEAD request,
    since small objects such as a journal's `HEAD` are rewritten all the
    time); ranged reads (`read_at`) after that ask for it too.  Test
    `s3_tests::reads_resume_after_broken_connections`.
  - SIGINT or SIGTERM while `super -o s3://...` (or `-split`) writes
    abandons the upload: the object at the key, if any, is left as it
    was, as Go's upload fails with the canceled context.  (Rust ends
    quietly where Go prints "context canceled"; see "super: SIGINT and
    SIGTERM end super quietly".)
    A local file is truncated and keeps what was written, as Go's.  Test
    `output_interrupted`.  An S3 URI with no
    bucket (`s3:///x`, `s3:/b/x`, `s3:b`) is "missing bucket name"; Go
    reports the SDK's error, "MissingRegion: could not find region
    configuration" without a region and a validation error ("minimum
    field size of 1, HeadObjectInput.Bucket") with one (the
    differential test's `o-s3-*`, `split-s3` and `in-s3-rooted` cases).
  - `list` returns names sorted, as the engine trait asks; Go returns
    objects in key order and then the common prefixes.
  - TLS trusts Go 1.27's roots, read as the HTTP inputs read them
    (`crates/superdb-runtime/src/http/tls.rs`): `SSL_CERT_FILE` and
    `SSL_CERT_DIR` if either is set, else the system's bundle at Go's
    paths, else (macOS and Windows) the system's store through the
    platform's verifier, as Go.  The engine's HTTP client is ureq
    (storage/s3_http.rs), as `superdb-client` uses, not object_store's
    reqwest.  (chrono's iana-time-zone, which links CoreFoundation for a
    local time zone nothing in `super` asks for, is replaced by a
    stand-in, port/patches/iana-time-zone, a `[patch]`, that reads the
    `/etc/localtime` link.)  ureq is built without gzip (every crate:
    features unify), so S3 objects stored with `Content-Encoding: gzip`
    read as stored, as Go's, and the client and service ask for no
    compression.  (HTTP inputs ask for gzip and decode it themselves, as
    Go's transport does: `crates/superdb-runtime/src/http.rs`.)
  - The proxy for a request is Go's (`http.ProxyFromEnvironment`):
    `HTTP_PROXY` for http and `HTTPS_PROXY` for https (uppercase, then
    lowercase), never for localhost or a loopback address, and not for
    a host or address in `NO_PROXY` (domains with subdomains, `.domain`,
    `*.domain`, IPs, CIDRs, `:port`, `*`); `ALL_PROXY` isn't read.
    Differences: plain http goes through the proxy as a CONNECT tunnel,
    where Go sends an absolute-form request (ureq 3.6 has no other way;
    a proxy that refuses CONNECT to a port other than 443 refuses
    those requests); in a CGI program (`REQUEST_METHOD` set) http
    requests go direct, where Go fails them; host names aren't
    IDNA-encoded before matching.  object_store's `proxy_url`, if set,
    is used for both schemes with `proxy_excludes` as `NO_PROXY`; its
    `proxy_ca_certificate`, HTTP/2 and pool settings are ignored.  A
    name lookup that fails for now (EAI_AGAIN) is retried, as reqwest
    did; a name that doesn't exist isn't.  Tests
    `storage::s3_http::tests::roots_from_env_and_system`,
    `storage::s3_proxy::tests::proxies_as_go`,
    `storage::s3_http::tests::lookup_errors`, `super` tests/s3.rs
    `proxies` (Go and Rust), `s3_tests::gzip_encoded_objects_read_as_stored`.
- Where: `crates/superdb-db/src/storage/s3.rs`,
  `crates/superdb-db/src/storage/s3_http.rs`; Go's
  `pkg/storage/s3.go` and `pkg/s3io`.
- Issues: [#2373](https://github.com/superdb/super/issues/2373), about the
  error for a request S3 refuses;
  [#904](https://github.com/superdb/super/issues/904) (partly: a missing
  region is no longer an error); and
  [#2204](https://github.com/superdb/super/issues/2204) (partly: more
  errors name the object, but not "NoSuchBucket")

## db: a branch commit is tried 100 times, where Go tries 10

- What: a load, delete, compact, revert or merge whose branch another
  writer moved first is tried again from the new tip, up to 100 times
  (Go's `maxCommitRetries` is 10); past that it fails with Go's error,
  "exceeded max update attempts (100) to branch tip: commit failed".
  Each try checks for a cancel, so Ctrl-C stops a retrying load, and so
  does the journal store's own retry loop for the branch's entry (Go
  checks neither).  The journal store keeps Go's 10 tries ("config
  journal unavailable after 10 attempts"): a try that finds an entry it
  can't commit after, such as one a dead writer left empty, costs about
  five requests, and 100 would take about 8 to 15 s on S3 to fail
  (0.8 s against a local rustfs, 0.14 s on files).
- Why: optimistic concurrency can starve a writer; under contention Go
  fails loads that would land on a later try.  100 is a stopgap, not a
  fix: a writer that keeps losing still waits and then fails.  A
  longer-term fix is still to come.
- Where: `crates/superdb-db/src/branch.rs` (`MAX_COMMIT_RETRIES`,
  `commit_loop`), `journal/store.rs` (`update_canceling`),
  `commits/object.rs` (the commit's `retries` saturates at 255); tests
  `write_tests::{many_writers_on_one_branch,
  starved_commit_hits_the_limit, cancel_stops_a_retrying_load,
  cancel_stops_journal_retries}`; Go's `db/branch.go`.

## db: a commit can land below the tail and be lost (Go bug fixed in Rust)

- What: a writer commits at the position after the entry its state is
  as of.  If, meanwhile, other writers commit past that position and a
  move of the tail (`vacate`, Go's `TruncateHistory`) folds it into the
  base and deletes it, the position is free again: the writer's
  put-if-not-exists succeeds, and its entry sits below the tail, where
  no reader looks.  Go's `CommitAt` reports success and the change is
  lost.  Stress (`store_inserts_while_tail_moves`: 6 stores inserting
  40 each while another moves the tail to the head in a loop, two runs
  at once): lost inserts in 5 of 100 runs on Go's design (origin/main,
  macOS), 51 (macOS) and 87 (Linux) of 100 with 788ac87's probe cache,
  none after.
- Why: Rust's moves keep the entries within `LAG` (64) of the new tail
  and delete only those further below; `TAIL` is written before any
  delete, never goes back (a move reads the journal's bounds again once
  it holds the tail lock and writes `TAIL` only if unchanged since: Go's
  `MoveTail` reads them only before taking the lock, so a move from
  stale bounds can take it back), and every delete of an entry goes through one function
  (`Queue::delete_entries`) that reads `TAIL` and deletes only below
  `TAIL - LAG`.  So a writer whose put-if-not-exists at `p` succeeded,
  and that reads `TAIL` at most `p + LAG` after it, knows no entry was
  ever at `p` before its own: a move that passed `p` read its entry (a
  move fails on a missing entry, Rust's and Go's) and folded it in, so
  the change committed, whether the table still shows it or not.  A
  stale put finds the position taken (the entry is kept) and retries.
  `TAIL` more than `LAG` past `p` takes `LAG` + 1 other commits during
  the put (a move never takes the tail past the head); then the entry
  either landed where a move had deleted the entries (lost, as above)
  or committed and was folded in.  The journal can't tell which, and
  can't record which without a format Go reads (entries and the base
  are a BSUP stream of Go's types), so the store tells by its table: if
  each key set holds this commit's entry (which is unique), it
  committed.  A delete can't be shown (another writer's delete or
  rename of the key leaves it gone too), and a failed reload shows
  nothing: the commit fails as uncertain, "commit outcome unknown: the
  journal's history was moved while it was written, so the change may
  or may not have been made; check the table before trying again", and
  isn't retried, since a retry could undo another writer's change or
  apply this one twice.  The same goes for an entry that was taken (by
  another writer, or by this one's put whose response was lost) and is
  gone, or holds another entry, with the tail more than `LAG` past it
  (this one's may have landed, been folded in and deleted, and a stale
  writer's put there since); within `LAG`, another entry there is the
  first ever written there, so this one didn't land and it retries.  Such an entry is
  deleted: it's more than `LAG` below the tail, where nothing reads.
  Rust reads `TAIL` before the put too: a position the tail has passed
  is taken for good, and the writer tries again without writing.  A
  snapshot older than the base isn't used: a stale write can leave a
  file below the tail that isn't the journal's.
  A branch move that's uncertain is checked by the branch's history
  (`Branch::landed`): in it, it committed; otherwise the load fails as
  uncertain and keeps its objects.  Storage is removed after a journal
  outcome only when it's definite: a table's after its drop committed
  and the journal definitely hasn't its ID (a rename keeps it), a new
  table's after its add definitely failed and the journal definitely
  hasn't it, a commit's objects when the branch's history definitely
  hasn't the commit (a history that can't be read makes the commit
  uncertain).
  On S3 no Go move can run (Go's `vacate` fails there: its tail lock
  is a `PutIfNotExists`, which Go's S3 engine doesn't support), so the
  rule holds in any S3 lake.  In a file lake, a Go `vacate` while Rust
  writes breaks it: Go deletes the entries at once, so a stale Rust put
  can land where Go deleted them and, with `TAIL` within `LAG`, be
  reported committed and lost.  That's what every Go commit does under
  a Go move, so a mixed file lake is no worse than Go alone.  Go moves
  also leave the entries Rust kept within `LAG` of the old tail in
  place for good (they delete from their own tail up): garbage, never
  read, at most `LAG` files per Go move after a Rust one.
  Two reads more per commit (`TAIL` before and after the put).  Stress
  (`store_inserts_while_tail_moves`, 800 runs two at a time, Linux):
  see the hand-over note for the counts.
- Where: `crates/superdb-db/src/journal/queue.rs` (`commit_after`,
  `put_entry`), `crates/superdb-db/src/journal/store.rs`
  (`commit_canceling`, `applied`, `move_tail`, `try_load`),
  `crates/superdb-db/src/root.rs` (`create_table`, `remove_table`),
  `crates/superdb-db/src/branch.rs` (`commit_loop`); tests
  `journal::tests::{committed_while_tail_within_lag,
  entries_deleted_only_lag_below_tail, moves_never_take_the_tail_back,
  snapshot_below_base_unused, folded_reload_failure_is_uncertain,
  commit_below_tail_within_lag, taken_position_moved_within_lag,
  lost_response_then_position_reused,
  lost_response_then_position_reused_update,
  commit_below_tail, taken_position_moved_away,
  position_below_tail_isnt_written, insert_folded_after_landing,
  delete_folded_after_landing, retried_put_below_tail_applies_once,
  folded_delete_then_insert_keeps_the_insert,
  folded_insert_then_delete_keeps_the_delete,
  store_inserts_while_tail_moves}`, `write_tests::{
  drop_that_never_happened_keeps_renamed_table,
  folded_create_with_failed_reads_keeps_storage,
  unknown_history_keeps_load_objects}`; Go's `db/journal/queue.go`.

## db: a journal's TAIL is written only if unchanged since the move read it

- What: Go's move of a journal's tail (`vacate`, `TruncateHistory`)
  writes `TAIL` with a plain overwrite.  Go reads the journal's bounds
  before it takes the tail lock (`MoveTail`, store.go), so a move whose
  bounds went stale while another moved the tail runs from them.  It
  writes its own new base before `TAIL`, from its old base and entries:
  if the other deleted that old base, it fails at `loadBase`.  It gets
  through only when its old base is Nil (the journal's first move) and
  the entries it reads are still there, and then sets `TAIL` back to an
  older tail, on the consistent base it just wrote: changes the other
  move folded in stay, but entries it deleted come back into the
  history only if still present.  On S3 Go can't move a tail at all
  (its lock is a `PutIfNotExists`, which Go's S3 engine doesn't
  support), and its file writes aren't retried, so a late write is a
  Rust exposure: the S3 client retries a plain put that timed out, and
  if the first request is only delayed, the retry lands, later moves
  take the tail further and delete the base the first names, and then
  the first lands: `TAIL` is back on a deleted base, and every load
  fails (`"main": branch not found`; Go panics on such a lake).  It
  takes one slow request, no crash.
- Why: Rust reads `TAIL` with its version under the tail lock, reads
  the bounds again after it, and writes `TAIL` with a conditional
  replace on that version (`Engine::replace_if`).  A late or stale
  write finds the version changed and fails; a move whose write fails
  that way deletes nothing.  On S3 that's a `PUT` with `If-Match` on
  the ETag: object_store doesn't retry it on a timeout, but does on a
  5xx, a 409 or a connection lost before the response, and a retry of a
  request that landed gets 412.  So any write that finds `TAIL` changed
  reads it back: holding this move's value (the mover holds the lock,
  and `TAIL` only goes forward), the move landed; a failed read back is
  uncertain, and nothing is deleted.  A write whose outcome is unknown
  is tried again on the same version (only one can land).  Since `TAIL`
  changes only by such writes, two Rust movers at once (a lock released
  by a late delete of `TAIL.lock`, or one removed by hand) are safe: one
  write wins, the other deletes nothing.  The lock is still released
  with an unconditional delete (object_store 0.14 has no conditional
  delete); it now only spares wasted work.
  Support: AWS S3 has `If-Match` on `PutObject` (since 2024), rustfs
  honors it (`s3_tests::replace_if_on_etag`), as do MinIO and R2.  The
  file engine is atomic between local processes too: it takes an
  exclusive `flock` on `TAIL` (opened for writing: on Linux NFS, flock
  is an fcntl lock, which needs that), checks that the locked file is
  still the one at the path, compares, and renames a new file over it
  (a crash leaves the old or the new content).  On Windows, whose locks
  are mandatory (a lock on the whole file fails other handles' reads),
  the lock is on one byte far past the end, as SQLite's are, and the
  file is compared by volume serial number and file index.  Go's file writes of `TAIL` don't
  take the `flock`, but a Go move holds the tail lock, which a Rust move
  respects.
  A mover that loses the race can leave its new base file behind (its
  put came before the failed `TAIL` write); each move deletes the base
  files below the new base (`delete_old_bases`, after deleting the old
  base by name, which doesn't depend on the listing), which nothing
  reads again, so such a file goes with the next move past it.  Go
  deletes only the old base.  The file engine's listing skips an entry
  removed between reading the directory and its `lstat` (Go's `List`
  fails on it).
- Where: `crates/superdb-db/src/storage/{mod,s3,file,mock}.rs`
  (`get_versioned`, `replace_if`), `crates/superdb-db/src/journal/
  queue.rs` (`read_tail_versioned`, `move_tail`), `journal/store.rs`
  (`move_tail`); tests `journal::tests::{
  delayed_tail_write_cant_move_tail_back, move_fails_if_tail_changed,
  move_whose_tail_write_landed_succeeds,
  move_with_unreadable_tail_after_412_is_uncertain,
  file_movers_without_the_lock_keep_tail, move_deletes_orphaned_bases,
  move_deletes_old_base_without_a_listing,
  file_moves_with_directory_churn}`,
  `s3_tests::replace_if_on_etag`; Go's `db/journal/store.go`
  (`MoveTail`), `queue.go` (`MoveTail`), `pkg/storage/s3.go`
  (`PutIfNotExists`).

## db: a create that fails partway leaves the table's storage

- What: Go's `CreateTable` makes the table's branches journal and main
  branch before adding it to the tables journal, and leaves what it
  made if a step fails (a `branches/HEAD` with no table, for good).
- Why: nothing refers to the new table's ID until its tables entry
  lands, so Rust removes its storage on any failure before then.
- Where: `crates/superdb-db/src/root.rs` (`create_table`); test
  `write_tests::failed_create_leaves_no_storage`.

## db: a journal entry whose write outcome was lost, or whose HEAD wasn't written

- What: a journal writes entry N with a put-if-not-exists and then
  `HEAD`.  Two failures between those leave Go's journal wedged, its
  table unchangeable until someone edits `HEAD` by hand:
  - The writer stops (a crash, `kill -9`) after the entry and before
    `HEAD`, on any engine.  `HEAD` says N-1, so every later writer tries
    entry N, finds it taken, reloads, reads N-1 from `HEAD` again, and
    gives up after 10 tries ("config journal unavailable after 10
    attempts"); readers never see entry N.  Go's `ReadHead` has an
    `XXX` comment asking for the fix made here.
  - On S3 (Rust only: Go's S3 journal uses plain puts, see #2686 above):
    object_store retries a put whose connection dropped before the
    response, and the retry of the conditional write gets 412 because
    the first try landed.  The writer took that for losing the race, so
    its commit was reported failed, `HEAD` was never written, and the
    journal wedged as above, with the commit invisible.  The same hit
    `db init` (the lake's magic file: "file exists", exit 1, with the
    lake made) and the tail lock (`TAIL.lock` left held forever).
- Why: Rust reads the entry back when its put reports "exists": if it
  holds exactly what this writer wrote, the write was this writer's,
  and the commit proceeds.  Nearly every entry is unique (an added or
  updated config has a new timestamp, table ID or commit ID).  The ones
  that can repeat byte for byte are a delete of a key, a rename to the
  same name and a branch reset to the same commit: two writers racing
  to make one of those make the same change from the same table, so
  both succeed, where Go's loser retries and fails ("no such key").
  - A read back that fails, or finds the entry gone while the tail
    hasn't passed it, leaves the outcome unknown: the error says
    "write outcome unknown", and nothing is undone.  (Gone with the
    tail more than `LAG` past it, a move deleted it, whoever's it was:
    the outcome is checked by the table, as below.)  A load, delete or
    compact then checks whether its commit is in its branch's history
    since its parent (another writer may already have committed past
    it; the walk reads only the commits made since): if so, it
    succeeded; else it fails and keeps its data and commit objects
    (Go's `commit` removes them on any error).  The same check runs
    before a retry removes the commit object, for the rare entry that
    was its own after all (a lost response, then a move of the tail).
    A table create that fails looks for its table in the tables
    journal: found, it was created; else, if uncertain, it fails and
    keeps the table's storage.  Only a put that may have landed
    (on S3, a lost connection, a timeout or a 5xx after object_store's
    retries) is uncertain; a refusal (403, a bad request, on files any
    error) fails as it does in Go.
  - The tail lock file holds a nonce (Go's is empty; Go only checks
    that it exists).  If its read back fails, the lock is read once
    more: holding the nonce, it's this mover's, which goes on and
    releases it.  Only if that fails too can the lock stay held, as
    Go's does when a mover dies holding it.
  - Readers probe past `HEAD` for entries N+1, N+2, ... in memory and
    commit after them; they never write `HEAD`.  A committer whose
    position is past `HEAD` first moves `HEAD` up to it, then writes
    its entry, then moves `HEAD` to its entry; once its entry is
    written, a commit no longer fails on writing `HEAD`.  The probe
    reads each entry whole: an entry that is empty or doesn't parse (a
    Go writer on files writes an entry in place, and a reader can see it
    half written) isn't there yet, so the probe stops before it and a
    writer retries until it's whole or gives up after 10 tries, as in
    Go (`: > branches/3.bsup` then `db load` fails; with 2813a1d it
    committed at 4).  Every read reads `HEAD` and `TAIL`; the probe
    past `HEAD` is done again only when either changes or a commit
    here fails (keying it on `HEAD` alone let a late write of an old
    `HEAD` hide entries and the floor).  A small read on S3 is one
    GET (Rust's reads stat first, as Go's do), so a command makes
    fewer requests than before the probe (`db load` 30 against 36,
    `count()` after it 74 against 83).
  - What Go writers see: a stale `HEAD` stays stale until a Rust
    process commits to that journal (readers no longer repair it).
    Until then Go writers behave as Go does with a stale `HEAD`: on
    files they fail after 10 tries, and on S3, where Go's conditional
    put is a plain put (#2686 above), a Go writer overwrites the entry
    after `HEAD` and loses the change in it (seen with a proxy that
    fails the write of `HEAD`: Rust load, Go load exit 0, count 1).
  - Concurrent `db init`s of one lake all succeed (Go's, on files, all
    but one fail with "file exists").
  - The probe starts no lower than the entry before the tail (from
    `TAIL`): `HEAD` can also go back, when a slow write of an old
    position lands after newer ones, and below the tail the entries
    are gone.  In Go, a `HEAD` that went back below the tail makes the
    next writer write an entry the move deleted, below the tail, and
    the table loses the entries in between (the test
    `load_during_move_tail` caught it while Rust's readers wrote
    `HEAD`).  Test `head_behind_tail`.
- Where: `crates/superdb-db/src/storage/mod.rs` (`put_once`),
  `storage/s3.rs` (`put_if_not_exists`, `get_all`), `journal/queue.rs`
  (`commit_at`, `read_head`, `lock_tail`), `journal/store.rs`,
  `branch.rs` (`commit_loop`), `root.rs` (`create_table`), `magic.rs`;
  tests `journal::tests::{lost_responses, stale_head,
  head_behind_tail, same_change_from_another_writer,
  lost_tail_lock_response, uncertain_commit, partial_entry,
  head_writes_and_reads, definite_put_error, read_back_finds_nothing,
  uncertain_tail_lock, taken_position_moved_away,
  head_back_after_tail_moved, head_write_fails_after_commit}`,
  `write_tests::{lost_put_responses, uncertain_branch_move,
  uncertain_branch_move_keeps_data, uncertain_branch_move_past,
  uncertain_table_create, lost_response_then_tail_move,
  uncertain_branch_move_reads_new_commits_only}`,
  `s3_tests::{lost_journal_responses, stale_journal_head,
  journal_head_behind_tail, put_if_not_exists_errors}`; Go's
  `db/journal/queue.go`, `db/root.go`, `db/branch.go`.
- Issue: [#5281](https://github.com/superdb/super/issues/5281).  Go's
  `TestJournalConcurrent`, in which 50 writers commit at once, hung
  about once in 400 runs: a `HEAD` that had gone back left every later
  writer trying to write an entry that was already there.

## Arrow day-time intervals: Go writes and reads the milliseconds wrong (Go bug, fixed in Rust)

- What: Go types `arrow_day_time_interval.milliseconds` as uint32, but
  its Arrow writer decodes the field with `DecodeInt` (a zig-zag varint
  where the value is a uint32), so the Arrow array holds the wrong
  number (half of it for small values), and its Arrow reader encodes
  the field back with `EncodeInt`.  Go's round trip of a top-level
  value comes out right; Go's file read by any other Arrow reader is
  wrong, a file another writer made reads wrong in Go, and inside lists
  Go's own round trip is wrong (`{days:-3,milliseconds:1}` in an array
  reads back as `milliseconds:0`).
- Why: Rust writes and reads the milliseconds as the Arrow int32 they
  are, holding the bits of the uint32 field, so Rust's files are right
  for every Arrow reader.  Rust reading Go's file gives what's in it.
- Where: `crates/superdb-sio/src/arrowio/fromvec.rs` and `tovec.rs`;
  Go's `sio/arrowio/writer.go` (`buildArrowValue`) and `reader.go`
  (`buildScode`).  The cross test `crates/superdb-sio/tests/arrowparquet.rs`
  checks that only the milliseconds differ.

## Arrow reader: every fixed-size list gets the first lists' values (Go bug, fixed in Rust)

- What: Go's Arrow reader builds each fixed-size list from the child
  array's first values, as many as the batch has lists, instead of from
  the list's own offset, so every row of a batch but the first reads
  wrong.  (Go's Parquet reader gets this right.)  For example, Go
  reads `[1,2]`, `[3,4]` and `[5,6]` of `arrow_fixed_size_list_2` from
  an Arrow stream (its own or Rust's) as `[1,2,3]` three times: the
  first values of the child, as many as there are lists.
- Why: Rust reads each list's own values.
- Where: `crates/superdb-sio/src/arrowio/tovec.rs` (`FixedSizeList`);
  Go's `sio/arrowio/reader.go`.

## Parquet writer: Arrow decimals panic in Go (Go bug, fixed in Rust)

- What: `arrow_decimal128` and `arrow_decimal256` values are written
  as Arrow decimals of precision 0, which pqarrow rejects with a panic.
  Rust fails with `parquetio: unsupported type: parquet: precision must
  be greater than or equal to 1 for decimal logical type`, the error
  pqarrow's schema check would have returned.
- Where: `crates/superdb-sio/src/parquetio/writer.rs` (`check_field`).

## Arrow reader: a nullable union field panics in Go (Go bug, fixed in Rust)

- What: Go's `Nullable` flattens a union with null, and Go's reader then
  calls `NullableUnionTagsAndType` on the result, which panics.  Rust
  gives the field the flattened union type and reads its values.
- Where: `crates/superdb-sio/src/arrowio/tovec.rs` (`field`).

## Arrow writer: an option member of a nullable union (Go bug, fixed in Rust)

- What: Go's `nullableUnion` skips option members, so a union of one
  type, nulls and options (`int64|option(int64)`, `bool|option(string)|
  missing`, as `fuse` makes from `{x:1}` and `{x?:2}`) is written as a
  nullable field of the one type.  Go then writes each option value
  with that type's builder: `some(2)` in an int64 column is 131200,
  `none` is -128 or `true`, and an option of a string, float or record
  panics the writer (`unexpected type for StringBuilder:
  option(int64)`, an index out of range, a nil dereference), for Arrow
  and Parquet alike.
  - Rust writes an option of the one type (or of a type with the same
    Arrow type, as `option([int64])` beside `set[int64]`) as its values:
    `some(2)` is 2 and `none` is null.  The schema is Go's.
  - A union with an option of another Arrow type (`bool|option(string)`)
    is no nullable union in Rust: it's written as a dense union, as
    other unions are (`x:bool|string` read back), so Parquet fails with
    Go's error for unions (`parquetio: unsupported type: not
    implemented: support for DENSE_UNION`) where Go panics or writes
    garbage.
  - In a dense union with an option member (`missing|option(int64)`,
    from `fuse` of `{x?:2}`, `{x?:none::int64}` and `{}`), Go writes an
    option's none as a zero in the option's child, which every reader
    reads as 0 (`""` for strings).  An option of a union
    (`missing|option(int64|string)`, from `{x?:1}`, `{x?:"s"}`,
    `{x?:none::int64}` and `{}`) is a child that's itself a union, and
    Go's none is a zero of its first member, read as 0 by Rust (Go's
    reader panics on the file: see "a union child that's a union").
    Rust writes either none as a value of the outer union's Null child,
    read as null.  An option of a union outside a union
    (`{b?:1::(int64|string)}`, `{b?:none::(int64|string)}`, alone or in
    a list) is a union with a Null child added if it has none, and its
    none is a value there, read as null (`int64|string|null`); Go writes
    a zero of the union's first child (0, `""`, 1970-01-01), and Go's
    reader panics on Rust's file ("a nullable or nested union").  So
    does a nullable union whose one other member is a union (or an
    option of it), as `fuse` makes of a named union field that's
    sometimes absent (`type u=int64|string`, `{x:"a"::u}`, `{}`), or
    `u|null`, `u|missing` or `u|option(u)`: its null, missing or none is
    a value of an added Null child, where Go writes the first child's
    zero (`{x:0}`, `false` or `0x`).  A union with an option member and no Null child
    (none of null, missing or none among its members, as
    `bool|option(string)` or `timestamp|option(timestamp|null)`) gets
    one: its schema has a Null child Go's doesn't, so it reads back with
    `null` among its types, and an option's none or `some(null)` is a
    null there.  (Go writes zeros, and readers read a null in another
    child as the zero beneath it: `some(null)` of a timestamp was
    1970-01-01.)
- Where: `crates/superdb-sio/src/arrowio/fromvec.rs` (`nullable_union`,
  `build_field`); Go's `sio/arrowio/writer.go` (`nullableUnion`,
  `buildArrowValue`).  `crates/super/tests/arrow_fused.rs` counts these
  cases and checks that Rust's files read the same in Go and Rust.

## Arrow reader: a union child that's a union panics in Go (Go bug, fixed in Rust)

- What: Go and Rust write an option of a union inside a union
  (`missing|option(int64|string)`, from `fuse` of `{a?:1}`, `{a?:"s"}`
  and `{}`) as a dense union with a child that's a dense union.  Go's
  reader panics on it (`MustLookupTypeUnion` of a union in a union),
  on its own files as on Rust's.  Rust reads the child's members as
  members of the outer union (`a:1::(int64|string|null)`).
- Where: `crates/superdb-sio/src/arrowio/types.rs` (`data_type`),
  `tovec.rs` (`union`, `ChildSlots`); Go's `sio/arrowio/reader.go`
  (`newUnionType`).

## Arrow reader: two unions of one super type, children in different orders (Go bug)

- What: Go's Arrow reader keeps the mapping from a dense union's
  children to its super type's members in a map keyed by the super type
  (`unionTagMappings`), so when two union fields map to the same super
  type with their children in different orders, every field of that
  type is read with the last mapping made.  Go's writer orders children
  by the super type's members, so it never writes such a file; Rust's
  writer does when a union has an option of another type: from
  `{a:1,b:"s"}` and `{a:"t",b?:2}`, `fuse` gives `a:int64|string`
  (children int64, utf8) and `b:string|option(int64)` (children utf8,
  int64, both read as `int64|string`).  Go reads `a` as `"\u0002"` and
  `58`; Rust reads `1` and `"t"`.  Rust's reader keeps each union's own
  mapping.
- Where: Go's `sio/arrowio/reader.go` (`newUnionType`,
  `buildScodeUnion`); Rust's `crates/superdb-sio/src/arrowio/tovec.rs`
  (`union`).  `crates/super/tests/arrow_fused.rs` recognizes it from
  the file's schema (`permuted_unions`).

## Parquet reader: an empty fixed-size binary array panics in Go (Go bug, fixed in Rust)

- What: Go's Parquet reader builds a fixed-size binary vector from
  `Value(0)` of the array, which panics when the array is empty, as it
  is under a column of empty lists in a row group (Go can't read back
  its own file of `{ts:[]::[arrow_fixed_size_binary_3]}`).  Rust reads
  an empty vector.
- Where: `crates/superdb-sio/src/arrowio/tovec.rs`; Go's
  `sio/parquetio/reader.go` (`FIXED_SIZE_BINARY`).

## Arrow IPC output isn't byte-identical to Go's

- What: Rust's Arrow IPC streams hold the same schema, record batches
  (1,024 records each, as in Go) and buffers as Go's, but arrow-rs lays
  out the flatbuffer metadata of each message differently from arrow-go
  (the order of tables, vtables and vectors), so the bytes differ from
  the first message on.  Go and Rust each read the other's streams to
  the same values.
- Why: matching would mean a flatbuffer encoder that replays
  arrow-go's builder calls, for no difference any reader sees.
- Where: `crates/superdb-sio/src/arrowio/writer.rs` (arrow-rs's
  `StreamWriter`).

## Parquet output isn't byte-identical to Go's

- What: Rust writes Parquet as pqarrow does with its default properties
  (no compression, dictionaries and statistics on, no stored Arrow
  schema, a row group per 1,024 records, root "schema", lists of
  "element", maps of "key_value", seconds as milliseconds, Date64 as
  Date32, and arrow-go's choice of plain encoding when a dictionary
  wouldn't save space), and Go and Rust each read the other's files to
  the same values.  What differs:
  - `created_by` is "parquet-rs version 60.2.0", not "parquet-go
    version 18.8.0".
  - Parquet's INT64 columns have no `Int(64, signed)` logical type
    annotation (arrow-rs writes none; it's the default meaning).
  - Page headers, statistics and the page index differ in their
    details (arrow-rs writes a column and offset index), so files are
    a little larger (0.3% on 5M rows of `{k,s,v}`).
  - arrow-go decides on plain encoding after each 1,024 levels of a
    column chunk; Rust decides on each 1,024 values of its leaf array,
    which is the same for columns not under lists.
- Where: `crates/superdb-sio/src/parquetio/writer.rs`.

## Parquet reader: no meta filter

- What: Go skips row groups whose column statistics rule out the scan's
  filter (`sio/parquetio/metadata.go`).  Rust reads every row group and
  filters their values.  Results are the same.
- Why: not ported yet; follow-up.
- Where: `crates/superdb-sio/src/parquetio/reader.rs`.

## Parquet reader: row groups are decoded in parallel, delivered in order

- What: Go's `ConcurrentPull` hands row groups to the scan's workers,
  which may emit them in any order.  Rust decodes row groups on up to
  8 threads (fewer with fewer cores) and delivers their vectors in file
  order to the scan, a batch (of Go's 16,184 rows) at a time as each is
  decoded.
  Threads read ahead only while the row groups being decoded fit 16 MB
  (uncompressed, of the columns read) and their decoded batches waiting
  to be delivered fit 4 MB, so a file of large row groups is decoded on
  fewer threads; the row group being delivered is always read.
- Why: the same parallelism without depending on the scan's workers;
  output order is deterministic; memory and an early stop (`head 1`)
  don't grow with the row-group size.
- Where: `crates/superdb-sio/src/parquetio/reader.rs` (`Pipeline`),
  `crates/superdb-runtime/src/exec.rs` (`parquet_readers`).

## Parquet reader: INTERVAL columns inside other types

- What: pqarrow reads a column of Parquet's (deprecated) INTERVAL type
  as 12-byte fixed-size binary (bytes).  arrow-rs reads it as an Arrow
  interval, losing bytes, and can't be told otherwise, so Rust reads a
  top-level INTERVAL column itself (with parquet's column reader) as
  Go's bytes.  One inside a struct, list or map is still rejected
  (`unimplemented Parquet type "day_time_interval"`).
- Why: top-level columns are what files have (DuckDB writes them);
  splicing a nested one into arrow-rs's nested arrays isn't worth it.
- Where: `crates/superdb-sio/src/parquetio/reader.rs`
  (`interval_columns`, `read_interval`).

## Parquet reader: a stored Arrow schema

- What: Rust takes a Parquet file's types from its Parquet schema only,
  never from an Arrow schema a writer stored in the file (ARROW:schema,
  which arrow-rs and pyarrow write).  pqarrow applies parts of a stored
  schema by default (`applyOriginalStorageMetadata`), and Go then fails
  on files Rust reads:
  - a large binary: `unimplemented Parquet type "large_binary"`
    (Rust: bytes);
  - a large list: `unimplemented Parquet type "large_list"` (Rust: an
    array);
  - a dictionary: `unimplemented Parquet type "dictionary"` (Rust: its
    values);
  - a duration: `no support for reading columns of type: duration`
    (Rust: int64);
  - a fixed-size list of size 0: `arrow/ipc: unknown error while
    reading: arrow: invalid size` (Rust: empty arrays);
  - an `arrow.uuid` extension on storage other than 16-byte binary
    (int32, say): `invalid storage type for UUIDType: int32` (Rust: the
    storage type's values).
  Types the stored schema would change without failing in Go
  (Timestamp(s), Time32(s), Date64, uuid on 16 bytes, string_view,
  binary_view, decimal32/64) read as in Go.
- Why: reading these is better than failing, and taking only the
  Parquet schema keeps every other type as Go's.
- Where: `crates/superdb-sio/src/parquetio/reader.rs` (`Reader::open`).

## Arrow reader: a uuid extension on the wrong storage

- What: for an Arrow IPC field marked `arrow.uuid` whose storage isn't
  16-byte fixed-size binary (int32, say), Go fails reading the schema
  (`arrow/ipc: could not decode schema from message schema: ...:
  invalid storage type for UUIDType: int32`); Rust reads the storage
  type's values.  A size-0 fixed-size list in an Arrow stream fails in
  Rust as in Go.
- Why: arrow-rs ignores an extension that doesn't fit its storage, and
  the values are readable.
- Where: `crates/superdb-sio/src/arrowio/types.rs`.

## Parquet and Arrow readers: corrupt input

- What: where arrow-rs or parquet panic on corrupt input, Rust catches
  the panic and fails with its message (prefixed `parquet: ` or
  `arrow/ipc: `), so Rust's errors for corrupt files can differ from
  Go's (for example `column start and length should not be negative`
  where Go has `dictionary page must be before data page`).  Rows read
  before the corruption are output first, as in Go.
- Where: `crates/superdb-sio/src/lib.rs` (`catch_panic`), its callers in
  `parquetio/reader.rs` and `arrowio/reader.rs`;
  `crates/superdb-sio/tests/fuzz_arrow_parquet.rs`.

## Arrow IPC: the error for metadata that isn't a flatbuffer message

- What: for a stream whose first message's metadata isn't a valid
  flatbuffer, Go's error ends in the text of the panic arrow-go
  recovered from (`invalid message metadata: runtime error: slice
  bounds out of range [...]`); Rust's ends in arrow-rs's description of
  what's wrong.  The rest of the error, and the errors for streams cut
  short, are Go's.
- Where: `crates/superdb-sio/src/arrowio/reader.rs` (`schema_error`,
  `schema_frame`).

## mcp: SIGINT or SIGTERM stops an idle stdio server (Go bug)

- What: Go's `super db mcp` cancels its context on SIGINT, SIGTERM or
  SIGPIPE, but its read loop checks the context only after it reads a
  line, so a signal that arrives while the client is idle (standard
  input open, nothing sent) does nothing until the next line or EOF.
  Rust's stops immediately: pending tool calls are canceled and
  finished, and the command exits 1 without a message, as on a signal
  elsewhere.  A write to a closed standard output (EPIPE) cancels the
  server the same way (Go's SIGPIPE), rather than killing the process.
- Why: an agent or a user stopping the server shouldn't have to close
  its input too.
- Where: `crates/superdb-service/src/mcp/stdio.rs` (`serve`, which
  reads standard input on a thread of its own and selects on the lines
  and the context); `crates/super/src/db/cmds.rs` (`Mcp::run`); test
  `sigint_stops_idle_stdio_server` in `crates/super/tests/mcp.rs`.  Go's
  `service/mcp/stdio.go` (`Serve`).

## mcp: the read-only check names the first write in the query (Go bug)

- What: for a query with more than one kind of write (e.g.,
  `CREATE TABLE a; values 1 | load b`), Go's read-only rejection names
  one of them, picked by Go's random map iteration order, so the
  message varies from run to run.  Rust walks the AST depth first in
  field order and names the first write it finds.
- Why: the result should be deterministic.
- Where: `crates/superdb-service/src/mcp/readonly.rs` (`find_write`);
  Go's `findWrite` in `service/mcp/readonly.go`.

## mcp: format "table" keeps vertical tabs and form feeds in values (Go bug)

- What: Go's `renderTable` escapes newlines, carriage returns and tabs
  in values before handing them to `text/tabwriter`, but not `\v` or
  `\f`, which tabwriter treats as a cell terminator and a line break.
  So `values {a:'x\vy',b:1}` renders as `x  y  1` (a value split into
  two columns) and a `\f` breaks a row in two.  Rust's table renderer
  keeps them as characters of the value (JSON-escaped in the result
  like any control character).
- Why: the table should show the values as they are.
- Where: `crates/superdb-service/src/mcp/tools.rs` (`render_table`);
  Go's `renderTable` in `service/mcp/tools.go`.

## mcp: include files that aren't UTF-8

- What: Go includes a file's bytes as they are; Rust replaces invalid
  UTF-8 in an include file with U+FFFD before compiling it, since its
  source text is UTF-8.  A query that depends on such bytes (e.g., in
  a string literal) sees U+FFFD in Rust.
- Why: the Rust compiler takes `&str` source.
- Where: `crates/superdb-service/src/mcp/include.rs` (`read_in_root`).

## mcp: a truncated load's "after N values" counts the values before the error

- What: the load tool's error for data that ends mid-value ("load:
  unexpected end of data after N values ...") counts the values read
  before the error.  For `{a:1}\n{a:2}\n{a:`, Rust says "after 2 values"
  and Go "after 0 values".  Go counts the values of the batches its
  reader returned, and its readers drop the batch (up to 100 values or
  512 KiB) that the error is in, so Go's N is the values of the batches
  before it.  Nothing is committed in either.
- Why: it follows from "runtime: a SUP read error discards its batch's
  earlier values" (and the same for jsonio): Rust's readers return the
  values before an error, so the counting puller can't tell which of
  them Go would have dropped without re-creating Go's batch boundaries,
  which would only make the count less accurate.
- Where: `crates/superdb-service/src/mcp/tools.rs` (`CountingPuller`);
  Go's `countingPuller` in `service/mcp/tools.go`; test
  `truncated_load_counts_values_read` in `crates/super/tests/mcp.rs`.

## super db -stats against a service counts the response's frames (Go bug)

- What: Go's client reads a query's response from the service, which is
  BSUP, with the BSUP vector reader and passes it the progress that the
  service's `QueryStats` are added to (`api/queryio/client.go`,
  `NewScanner`).  So `super db -stats` against a service also counts the
  frames, values and bytes of the response itself.  For
  `from test | count()` on babble.sup, the local query reports 1 frame
  and 1000 values, and the same query through a service reports 5
  frames and 1004 values in Go.  Rust's client counts only the
  service's `QueryStats`, so the two agree.
- Why: the stats describe what the query scanned.  Reading the response
  isn't part of the query.
- Where: `crates/superdb-client/src/queryio.rs`; Go's
  `api/queryio/client.go`.  The ztest service/ztests/query-stats.yaml
  expects Go's numbers, so Rust doesn't pass it.  Not yet fixed in Go.

## optimizer: zone-map pruning skips frames holding a matching bool (Go bug, fixed in Rust)

- What: a BSUP column frame's zone map bounds only the values of the
  types its writer gives bounds to: numbers, strings, bytes, UUIDs,
  IPs and nets.  Bools, nulls and type values (except a column of one
  value) get none, in Go's writer and Rust's.  Go's pruner
  (`compiler/optimizer/pruner.go`) builds a meta filter on any literal,
  so a frame whose column holds bools and ints, bounded by the ints, is
  skipped for `x == true`.  The comparison of `true` with those bounds
  orders across types, and the bool matching `true` isn't in them.  So
  `printf '{x:true}\n{x:5}\n' | super -f bsup -o t.bsup -`, then
  `super -dynamic -s -c "from 't.bsup' | where x == true"` gives
  nothing in Go.  With `head 9 |` before the `where` it gives
  `{x:true}`.  The same happens with `x in [true]`, `x <= true`, and
  `x == <int64>`.
- Why: pruning must never change a query's results.  Rust's pruner
  builds a meta filter only on literals of the types zone maps bound
  (`bounded_literal`).  A comparison of different types is an error,
  except among numbers, so only values of those types can match such a
  literal.  This also covers files that Go writes.
- Where: `crates/superdb-compiler/src/optimizer/pruner.rs`
  (`metadata_pruner_pred`, `bounded_literal`); Go's
  `compiler/optimizer/pruner.go` (`newMetadataPruner`).  Tests:
  `unbounded_literals_dont_prune` in pruner.rs, and
  `crates/super/tests/bsup_pruning.rs`.  The DAG corpus pins the meta
  filter of `where a.b.c >= 1.5 and x == null`, which Rust builds of
  the first comparison only.  Not yet fixed in Go.

## bsup: zone-map pruning skips frames holding a matching value of super(all) (Go bug, fixed in Rust)

- What: a value of `super(all)` (e.g., `7::any`) has no zone-map
  bounds, in Go's writers and Rust's.  The other values at its path do
  have bounds, so a frame holding both is bounded by the other values
  only.  Go's reader prunes on those bounds, so `super -f bsup -o a.bsup
  -c "values {x:7::any}, {x:1}"`, then `from 'a.bsup' | where x == 7`,
  gives nothing in Go.  With `head 9 |` before the `where` it gives
  `{x:7}`.  The same happens with `x > 5`, `x == 'zz'`, `like` and
  `in`, whoever wrote the file.  It's the bool bug above again, from
  the same cause: the pruner trusts a path's bounds without knowing
  whether they bound every value there.  Since the literal here is an
  int, the pruner's check of the literal can't catch it.
- Why: pruning must never change a query's results.  Rust's reader
  uses only the bounds of the paths whose bounds cover every value
  that might match.  It checks each super frame's fused type, which
  its footer holds, so the check costs no read of a frame.  A path that
  may hold a value of `super(all)`, or of a primitive type it doesn't
  know to be bounded, has its bounds left out of the meta filter's
  zone-map records.  A missing bound never rules a frame out.  The
  lake's key lookup ignores such a path's bounds too.  The fused type
  is per super frame, so a super frame with such a value at a path
  isn't pruned on that path in any of its frames.  The column frames'
  own types would be finer, but they'd cost a read of each frame's
  header.
- Where: `crates/superdb/src/bsup/zonemap.rs` (`bounds_cover`),
  `crates/superdb-runtime/src/bsupio.rs` (`covered_projection`),
  `crates/superdb-db/src/ops/lookup.rs` (`read_frame_stats`); Go's
  `sio/bsupio/reader.go` (`evalMetaFilter`).  Tests: `bounds_cover_paths`
  in zonemap.rs, and `pruning_cases` and `pruning_matches_full_scan` in
  `crates/super/tests/bsup_pruning.rs`.  Not yet fixed in Go.

## optimizer: an unordered scan changes the results of head, tail, uniq, distinct and sort (Go bug, fixed in Rust)

- What: a scan whose values the query needs in no particular order is
  "unordered".  When the root vector of a BSUP column frame is dynamic
  (it holds values of several types), Go's reader returns that frame's
  values one type at a time.  Go's optimizer decides which scans are
  unordered by walking the query backward from its end.  Below a sort,
  top, distinct or aggregate, it marks the scan unordered, even with
  head, tail or uniq in between, whose results depend on the order of
  their input.  A sort also marks its input unordered, so ties lose
  their input order, though sort is stable.
  - Repros, from Go-written files:
    - `printf '{x:1,s:"a"}\n{x:"b",s:"c"}\n' | super -f bsup -o m.bsup -`,
      then `from m.bsup | head 1 | sort s` gives `{x:"b",s:"c"}`.
    - `uniq | count()` over `{x:1,s:"a"} {x:"b",s:"c"} {x:1,s:"a"}`
      gives 2.
    - `sort k` over `{k:1,x:1} {k:1,x:"a"} {k:1,x:2}` gives the `"a"`
      record first.
  - From SUP, each gives what the values in order give.
- Why: a scan's order mustn't change a query's results.  Rust marks a
  scan unordered only when every operator below it is known not to
  depend on the order of its input:
  - Operators that map each value to its own outputs, plus combine,
    joins and sort (which is stable), depend on their input's order
    only if their output's order matters.
  - Fork, switch and scatter pass their output's needs down each path.
  - Aggregations of count, sum, avg, min, max, dcount, and, or, union,
    quantile and median don't depend on order at all.
  - Every other operator needs its input in order: head, tail, skip,
    uniq, distinct, top, count, infer, fuse, debug, merge, other
    aggregate functions (collect, array_agg, collect_map, any, fuse),
    and any operator not listed.
  - The rule, as a table, is in the comment of `set_pushdown_unordered`.

  Rust never marks a scan unordered that Go doesn't, so the DAG corpus
  test accepts the differences in `pushdown.unordered` where Rust has
  `false` and Go `true`.  (The unordered reading itself is Go's, and
  skips the tags of a dynamic root: `where s=='a' | count()` over m.bsup
  loads 34 bytes of data, not 50.)
- Where: `crates/superdb-compiler/src/optimizer/mod.rs`
  (`set_pushdown_unordered`), `crates/superdb-runtime/src/bsupio.rs`
  (`load_unordered`); Go's `compiler/optimizer/optimizer.go`
  (`setPushdownUnordered`).  Tests: `crates/super/tests/bsup_ordering.rs`
  (`bsup_order_matches_sup` and `unordered_scans_skip_the_tags`).  Not
  yet fixed in Go.

## bsup: zone-map pruning skips frames whose container equals an `in` literal (Go bug, fixed in Rust)

- What: `x in [1,2]` is true when `x` is `1` or `2`, and also when it's
  `[1,2]`.  Likewise `x in {a:1}` is true when `x` is `{a:1}`.  The
  pruner prunes on the elements only, and a record, array, set or map
  has no bounds of its own.  So a frame whose other values at the path
  bound it away from the elements is skipped.
  - Repros: `printf '{x:5}\n{x:[1,2]}\n' | super -f bsup -o c.bsup -`,
    then `from c.bsup | where x in [1,2]` gives nothing in Go, where
    `head 9 |` before the `where` gives `{x:[1,2]}`.
  - The same happens with `{x:{a:1}}` and `where x in {a:1}`.
  - The lake's key lookup (`get`, `deref`) has the same cause. In a table
    keyed by `x` whose frame holds `{a:1}`, `[1]` and primitive keys,
    `get(t, {a:1})` and `get(t, [1])` find nothing in Go. The frame's
    zone map bounds only its primitive keys, so the lookup skips it.
- Why: pruning must never change a query's results.  Rust's reader
  finds, in the scan's data filter, the paths an `in` compares with a
  container literal.  It doesn't count such a path as covered by its
  bounds (see the `super(all)` entry above) if the path may hold a
  record, array, set or map.  Other comparisons of the path are
  unaffected, since a container never compares true with a primitive
  literal.  The cost is no pruning on paths that mix containers with
  primitive values, and only for those `in`s.  The lake's key lookup
  always applies the rule, since a key may be a container.
- Where: `crates/superdb/src/bsup/zonemap.rs` (`bounds_cover`),
  `crates/superdb-runtime/src/rungen/mod.rs` (`in_container_paths`), and
  the lookup's `read_frame_stats` too.  Tests: `bounds_cover_paths`,
  `writes_match_go` in `crates/super/tests/go_ops.rs`, and
  `pruning_cases` and
  `pruning_matches_full_scan` in `crates/super/tests/bsup_pruning.rs`.
  Not yet fixed in Go.

## lake: `get`, `deref` and `put` miss rows by the types of their keys (Go bug, fixed in Rust)

- What: a lookup skips the frames and objects whose key range doesn't
  include the key, but not every range includes all of its keys, so a row
  that's in the table isn't found, and `put` adds a second row with its key.
  - A frame's zone map has no bounds for bools, nulls, or type values of
    more than one type.  It bounds an enum by the index of its symbol and an
    option by the value inside it, which don't compare with the key as the
    key's own values do.  If the frame's other keys have bounds, those are
    the frame's: in a table keyed by `k` that holds `{k:true}` and `{k:5}`,
    `get(t, true)` finds nothing.
  - An object's range is in the order the writer sorts keys in, which
    compares records by their encodings, but the lookup compared them field
    by field: with `{k:{a:-1}}` and `{k:{a:1}}`, `get(t, {a:-1})` finds
    nothing, as -1 is encoded as a greater byte than 1.  Rust's writer also
    defuses keys, so with `{k:{p:"b",q:"s"::any}}` and `{k:{p:"p",q:1::any}}`,
    it orders them by the types of `q`.
- Why: Rust's lookup skips a frame only for keys of the types whose bounds
  cover every value (numbers, strings, bytes, UUIDs, addresses and networks),
  and only the keys that are in the object's range, by the comparator that the
  writer sorts them with.
- Not fixed: a key of a named type of a super type (with `type foo=any`,
  `1::foo`) sorts by its super type and encoding, so its row is sure to be found
  only by a key of that type.
- Where: `Lookup` and `KeyFinder` in `crates/superdb-db/src/ops/lookup.rs`;
  Go's `runtime/op/lookup.go`.  Tests: `lookup_finds_keys_of_every_type` and
  `lookup_finds_nested_keys` in `crates/superdb-db/src/ops/tests.rs` and
  `ztests/db/ztests/lookup-key-types.yaml`.  Not yet fixed in Go.

## bsup: a pushed-down filter reads the super frames of a file backward (Go bug, fixed in Rust)

- What: a BSUP file of several super frames (e.g., BSUP files
  concatenated) read with a meta filter goes through Go's
  `Seekable.FilterFrames`, which finds the super frames by their
  footers from the end of the file.  It returns the frames they select
  in that order, last super frame first.  So for three single-value
  files concatenated, `where x > 0` gives 3, 2, 1 in Go, and
  `where x > 0 | head 1` gives `{x:3}`.  Without the filter, the frames
  are read in file order.
- Why: a filter must not reorder a file's values.  Rust reads the
  footers backward, then filters the zone maps and returns the frames
  from the first super frame to the last.
- Where: `crates/superdb/src/bsup/frame.rs` (`Seekable::filter_frames`);
  Go's `bsup/seekable.go`.  Tests: `filtered_super_frames_in_file_order`
  in `crates/superdb-vector/tests/loader.rs`, and
  `crates/super/tests/bsup_pruning.rs`.  Not yet fixed in Go.

## Vector merge: a Dynamic of one vector (Go bug, fixed in Rust)

Go's `vbuild.MergeSameTypesInDynamic` returns a Dynamic of one vector
as it is, and `upcast`'s `deunionAndUpcast` hands the result to a
builder of the target type.  When a set or array's elements are a
union with one vector (as after reading a fused Arrow union with a set
member), fuse panics in the union builder:

    printf '{a:null::([int64]|int64|null)}\n{b?:false,a:set["é",error({m:1})]}\n' |
      super -f arrows -c fuse - | super -i arrows -s -c fuse -

Go: `panic: interface conversion: vector.Any is *vector.Dynamic, not
*vector.Union`.  Rust's `merge_same_types_in_dynamic` returns the one
vector, and the output matches fusing the same values read from SUP.

## Arrow writer: a map key that can be null (Go panics or writes it)

Arrow map keys can't be null.  For a key type that can hold one (null,
an option, or a union with such a member), Go's writer panics or writes
a file arrow-rs can't read:

    echo '{a:map{1:1,null:2}}' | super -f arrows -        # Go: slice bounds out of range [3:1]
    echo '{a:map{null:2}}' | super -f arrows -            # Go: map array keys array should have no nulls
    echo '{a:map{2:1,null:2,"a":3}}' | super -f arrows -  # Go writes a union key with a Null child

Go reads its file of the last back, but arrow-rs's reader rejects it
(`unmasked nulls for non-nullable StructArray field key`; a map's key
field can't be made nullable to read it), so Rust can't read Go's file.
Rust's Arrow writer fails on all of them with `arrowio: unsupported
type: map key <type> (an Arrow map key can't be null)`.  For Parquet
both give Go's errors (`not implemented: support for DENSE_UNION`, or
`nulltype arrow field must be nullable` for a key of type null).

- Where: `crates/superdb-sio/src/arrowio/fromvec.rs` (`build_field`,
  `can_be_null`), `crates/superdb-sio/src/parquetio/writer.rs`
  (`check_field`).

## Arrow reader: union children of one type (Go bug, fixed in Rust)

An Arrow union whose children all have one super type (or that has one
child), as Go and Rust write for `num|int64` (with `type num=int64`) or
`net|error(string)` (both Utf8), is read by Go as a union of one type,
which prints as `([int64]|[int64])` or `"10.0.0.0/8"::(string)`.
super can't read that back (`duplicate type in union`), and fuse of it
fails (`cannot upcast to {b:string}`):

    echo '{b:10.0.0.0/8::(net|error(string))}' | super -f arrows - |
      super -s -i arrows -c fuse -

Rust reads such a union as its one type (`{d:[1]}`, `{b:"10.0.0.0/8"}`),
merging duplicate members.

- Where: `crates/superdb-sio/src/arrowio/types.rs` (`data_type`) and
  `tovec.rs` (the `Union` case of `build`); Go's
  `sio/arrowio/reader.go`.

## SQL: a CTE with a volatile call runs once per reference (shared with Go, to revisit)

- What: a CTE is translated into its query wherever it's referenced, so
  a volatile call in it (uuid, now, put, ...) runs once per reference:
  `with t as (select uuid() as u from (values 1,2) x) select a.u = b.u
  as eq from t a join t b on true` gives four `{eq:false}` rows in Go and
  Rust, where Postgres, which runs a CTE with volatile calls once (as if
  materialized), gives true where a row meets itself.
- Why not fixed: Rust matches Go here, and running such a CTE once
  means materializing it (as `let ... = materialized` does) whenever it
  has a volatile call, a semantic-pass change to make with care.  To
  revisit after the freeze.
- Where: `from_cte` in `crates/superdb-compiler/src/semantic/op.rs` and
  `sql_with` in `semantic/sql.rs`; Go's `compiler/semantic/op.go` and
  `sql.go`.

## demand: a drop that empties a projected record (Go bug, not fixed)

- What: `{x:{b:2,y:{a:1}}}` with `drop x.y.a | values x.y` gives "no
  such field x" where through `values this` it gives "no such field y":
  the projection loads only `x.y`, so the drop empties `x` (and drops
  it), where the whole `x` keeps `b`.  Go gives the same.
- Why not fixed: the drop's demand would need the fields beside each
  dropped path (all of `x`) to know whether its record empties, which
  costs every `drop` over wide records for the error's wording.

## HTTP inputs: the reason phrase of an error status

- What: Go's error for an HTTP input whose response has an error status
  has the reason phrase the server sent (`404 File not found` from
  Python's `http.server`); Rust's has the standard one for the code
  (`404 Not Found`), or the code alone for a code without one.
- Why: ureq doesn't keep the reason phrase.  The status code is the
  same.
- Where: `crates/superdb-runtime/src/http.rs` (`response`); Go's
  `resp.Status` in `pkg/storage/http.go` and `runtime/exec/environment.go`
  (`OpenHTTP`).  Repro: `python3 -m http.server` and
  `super http://127.0.0.1:8000/nosuch`.

## HTTP inputs: the request's User-Agent and connection errors

- What: Rust's requests for HTTP inputs and `from` with HTTP options
  send ureq's `User-Agent` (`ureq/3.x`) where Go sends
  `Go-http-client/1.1`.  A request that gets no response fails with the
  cause in ureq's words, or Go's errno text for a system error:
  `Get "http://127.0.0.1:1/x": connection refused` where Go says
  `Get "http://127.0.0.1:1/x": dial tcp 127.0.0.1:1: connect: connection refused`
  (as in "client: the address in a connection error").  As in Go, a port
  over 65535 or a host that is neither an IP address nor a domain name
  (`http://0:1/x`, `http://127.1:1/x`) fails with Go's `dial tcp:
  address 65536: invalid port` or `dial tcp: lookup 0: no such host`
  and isn't dialed (`crates/superdb-runtime/src/dial.rs`, test
  `refuses_hosts_go_refuses` in http.rs); a hexadecimal host
  (`0x7f.1`) is refused too, where Go asks DNS, as for the service
  client ("client: the address in a connection error").
- Why: the HTTP client.  Every other header Go sends is matched (no
  `Accept`, `Accept-Encoding: gzip`, `Content-Length: 0` on a POST, PUT
  or PATCH without a body, basic auth from a URL's user information,
  `Referer` after a redirect), and redirects follow Go's rules (method,
  body, sensitive and body headers, 10 requests at most); see the module
  comment.  `crates/super/tests/robot_http.rs` checks them against Go.
- Where: `crates/superdb-runtime/src/http.rs`.

## HTTP options: header names in any case

- What: Go sends the headers of `from ... (headers {...})` with their
  field names as given, so a name that isn't in Go's canonical form
  (`authorization`, `host`, `content-length`) escapes Go's checks of the
  canonical one: Go sends `authorization` beside the basic auth of a
  URL's user information, and sends `host` and `content-length` fields
  as headers (a second Host header, a wrong length).  Rust compares
  names without regard to case, so `host`, `content-length`,
  `transfer-encoding` and `trailer` are dropped as Go drops `Host` and
  the rest, and an `authorization` field stops basic auth.
- Why: Go's behavior sends malformed requests; Rust's is what the
  canonical names do in Go.  On the wire, Rust's header names are
  lowercase (`x-a: 1` where Go sends `X-A: 1`), as the http crate keeps
  them; HTTP header names are case-insensitive.
- Where: `crates/superdb-runtime/src/http.rs` (`is_excluded`,
  `header_value`); Go's `http.Header.Write` and `reqWriteExcludeHeader`.

## HTTP inputs: proxies

- What: the proxy is chosen as Go chooses it (`HTTP_PROXY`,
  `HTTPS_PROXY`, `NO_PROXY`, never for loopback hosts; see
  `http/proxy.rs`), but Rust reaches an http URL through an HTTP proxy
  with a CONNECT tunnel, where Go sends the request to the proxy in
  absolute form (`GET http://host/path HTTP/1.1`).  The errors of a proxy
  that can't be reached read as ureq's (`connection refused` where Go
  says `proxyconnect tcp: dial tcp ...`).
- Why: ureq 3.6 always tunnels: its `ConnectProxyConnector` sends
  CONNECT for every proxied request, and although ureq-proto can write a
  request in absolute form, ureq never asks it to, so no connector or
  configuration of ureq's can send Go's request.  ureq is the client the
  repo uses (P4-PLAN.md decision 2).  A proxy that tunnels sees the same
  request; one that refuses CONNECT to port 80 fails it.
- Where: `crates/superdb-runtime/src/http.rs` (`Client::agent`) and
  `crates/superdb-runtime/src/http/proxy.rs`.  `proxies_match_go` in
  `crates/super/tests/robot_http.rs` checks the choice against Go.

## HTTP inputs: query bytes a request target can't hold

- What: Go sends the bytes of a URL's query as they are, even those not
  allowed in a URL (a space, `"`, `<`, `>`, `\`, `^`, `` ` ``, `{`, `|`,
  `}`): `from 'http://h/x?q=a b'` sends `GET /x?q=a b HTTP/1.1`.  Rust
  percent-encodes exactly the bytes the http crate rejects in a request
  target (`GET /x?q=a%20b HTTP/1.1`) and sends the rest as Go does (the
  path escaped as Go escapes it, non-ASCII query bytes raw).
- Why: ureq takes requests as the http crate's `Request`, whose URI
  can't hold those bytes, so they can't be sent raw.  A server that
  decodes the query reads the same values; Go's raw space makes a
  malformed request line that many servers reject.
- Where: `crates/superdb-runtime/src/http.rs` (`encode_rejected`).
  `request_bytes_match_go` in `crates/super/tests/robot_http.rs` checks
  the bytes against Go's.

## HTTP inputs: hosts Go dials and Rust doesn't

- What: a host with non-ASCII characters (`http://exämple.com/`) fails
  in Rust with `invalid authority`, where Go dials its punycode form
  (`xn--exmple-cua.com`).  An IPv6 literal with a zone
  (`http://[fe80::1%25eth0]:80/`) fails in Rust with a lookup error,
  where Go dials the address on that interface.
- Why: the http crate's URI takes neither.  Matching the first needs
  IDNA mapping (the idna crate, with ICU normalization tables, isn't in
  the build); the second needs a resolver and connector of our own for a
  rare form.
- Where: `crates/superdb-runtime/src/http.rs` (`send`).

## HTTPS: a server certificate that is itself a root

- What: Go accepts a server whose certificate is itself one of the
  trusted roots.  Rust accepts one only if it's self-signed and not a CA
  (no `CA:TRUE` basic constraint): a self-signed `CA:TRUE` server
  certificate in `SSL_CERT_FILE` fails with `CaUsedAsEndEntity`, and a
  server certificate in the roots without the CA that signed it fails
  with `UnknownIssuer`.  (A CA in the roots and a server certificate it
  signed is trusted by both.)  The roots are otherwise Go's:
  `SSL_CERT_FILE` and `SSL_CERT_DIR` as Go reads them on any system, else
  the system's bundle at Go's paths on Linux and the BSDs, else the
  platform's verifier on macOS and Windows (as Go verifies there).
- Why: rustls's verifier (webpki) builds a path from the certificate's
  issuer to a root, has no exact-match rule, and rejects a CA as a
  server's certificate; ureq takes no verifier of our own.
- Where: `crates/superdb-runtime/src/http/tls.rs`.  `tls_roots_match_go`
  in `crates/super/tests/robot_http.rs` checks the roots against Go.

## vam: field access and `under` fail on dict-encoded type values (Go bug, fixed in Rust)

- What: a BSUP file dict-encodes a column of few distinct values,
  type values included.  Go's `DotExpr` and `under` have no case for a
  `vector.Dict`, so on such a column `values k` gives
  `error("cannot access field 'k' of type")` where the same data as SUP
  gives `error({message:"no such field 'k'",on:<int64>})`, and
  `under(<[string]>)` gives `<[string]>` where SUP gives `<string>`.
  E.g., `printf '{k:1}\n<{a:int64}>\n<int64>\n<int64>\n'` written as BSUP.
- Why: an encoding must not change a query's results.  Rust evaluates
  both on the dict's distinct values and picks the results.
- Where: `crates/superdb-runtime/src/expr/dot.rs` (`DotExpr::eval1`),
  `expr/function/types.rs` (`Under::call1`); Go's
  `runtime/expr/dot.go` and `runtime/expr/function/under.go`.  Tests:
  `dict_encoded_type_values` in `crates/super/tests/sort_vectors.rs`.
  Not yet fixed in Go.

## WebAssembly: no HTTP or S3 inputs, no scripts, no lake

- What: the engine for browsers (`crates/superdb-wasm`) can't read
  `http://`, `https://` or `s3://` inputs, run a query that reads a
  script, or use a database (lake).  A query that tries fails with an
  error that names what isn't supported.  Go's wasm builds (the book's
  `super-example/main.go` and SuperLens's `wasm/main.go`) compile Go's
  HTTP client, which in a browser goes through `fetch`.
- Why: the Rust HTTP client (ureq with rustls, whose crypto is C) and
  S3 don't build for `wasm32-unknown-unknown` without a C toolchain, and
  `fetch` is asynchronous while the engine reads synchronously.  No book
  example and no SuperLens feature reads a URL; both read text or files
  given to them.
- Where: the runtime's `http` feature (on by default, off in the wasm
  build), `crates/superdb-runtime/src/exec.rs` (`open_http`),
  `crates/superdb-wasm`.

## WebAssembly: one thread, and sort doesn't spill

- What: in the wasm build (the runtime's `single-thread` feature), every
  operator runs on the caller's thread: fork and switch branches,
  combine, merge, hash join, the scan mux, and the BSUP, JSON and Parquet
  readers.  Combine takes values from its parents round-robin, so the
  order of a query's output from parallel branches can differ from a
  native run's (Go's wasm build, which interleaves goroutines, has no
  fixed order either).  Sort keeps everything in memory instead of
  spilling to a temporary file, since a browser has no file system.
- Why: threads in the browser need SharedArrayBuffer, which needs the
  page served with COOP/COEP headers, which neither the book nor
  SuperLens sends.  Every book example gives the same output as native
  super (`make test-wasm`).
- Where: `crates/superdb-runtime/src/op/{router_st,combine_st}.rs`,
  `op/{mux,merge,hashjoin,sort}.rs`, `jsonio.rs`, `bsupio.rs`, `exec.rs`.

## WebAssembly: zstd decompression only, in pure Rust

- What: the wasm build reads zstd-compressed Arrow IPC and Parquet with
  ruzstd (a pure-Rust decoder) in place of zstd's C library, and can't
  write zstd (nothing super writes uses it).
- Why: zstd's C doesn't build for `wasm32-unknown-unknown` without clang.
- Where: `port/patches/zstd-ruzstd`, patched in by
  `crates/superdb-wasm/Cargo.toml` only.

## WebAssembly: a panic restarts the module

- What: a panic in the wasm build aborts (`panic = "abort"` is the only
  choice on `wasm32-unknown-unknown`), a WebAssembly trap, and the
  panic's message goes to `globalThis.__superdb_panic__` (SuperLens shows
  it) or the console.  The module's JavaScript (`js/restart.js`, which
  `build.sh` puts in `superdb_wasm.js`) then discards the instance, makes
  a new one from the compiled module (about 2 ms), gives it the inputs
  `setInputs` last gave, and rejects the call with an `Error` ("the query
  engine crashed (...); it has restarted, so other queries can run", or
  "out of memory (needed N MB more, with M MB in use); ...", which the
  module's allocator tells from other traps); runs under way on the old
  instance fail with "the query engine restarted while this query ran;
  run it again", and their inputs' reads fail, so they stop.  The
  browser's stack overflow (a `RangeError`, or in Firefox an
  `InternalError`) does the same, with "query or data nested too deeply
  for the browser; ...", as does any error a JavaScript function the
  module calls throws through it (e.g., SUP output longer than V8's
  longest string), with "the query engine failed (...); ...".  If the new
  instance can't be made, the next call tries again.  Natively the query fails with the
  panic's message, and Go's wasm mains (the book's
  `super-example/main.go`, SuperLens's `wasm/main.go`) `recover()` in
  `run` and return "panic: ..." as the query's error.
- Why: unwinding isn't available on this target without nightly Rust,
  so a panic can't be caught per run, and what the aborted call held
  (memory, locks, borrowed cells) is never released, so the instance
  can't be used again; a new instance has memory of its own, so nothing
  leaks.  Inputs read with promises are read again by the new instance.
- Where: `crates/superdb-wasm/js/restart.js`, `crates/superdb-wasm/build.sh`,
  `crates/superdb-wasm/src/lib.rs` (the panic hook, `run`),
  `crates/superdb-wasm/src/alloc.rs`; the tests in
  `crates/superdb-wasm/tests/api.mjs`.

## WebAssembly: lower limits on nesting and recursion

- What: in the wasm build, values may nest 1,000 levels deep
  (`superdb::MAX_DEPTH`, natively 10,000), JSON 1,000 (sonic's
  `MAX_RECURSE`, natively 4,096) and Parquet schemas 1,000 (the Parquet
  reader's `MAX_SCHEMA_DEPTH`, which is `superdb::MAX_DEPTH` natively
  too); the types of values and the types readers accept (e.g., a BSUP
  frame's fused type) 1,504 (`MAX_TYPE_DEPTH` and `MAX_FUSED_TYPE_DEPTH`,
  natively 40,004 and 160,020); a query's parentheses, brackets and other
  recursive rules 250 (the parser's `MAX_NEST`, "query nested too deeply
  (over 250 levels)") and its AST, counting left-deep chains such as `a or
  b or c`, 1,000 (the parser's `MAX_DEPTH`, natively 10,000 for both); a
  query may have 1,000 operators in a row (`MAX_SEQ`, "too many operators
  in a row (over 1000)"; natively and in Go there's no limit) and 1,000 in
  all, counting each expansion of an operator call and the operators of
  functions and constants (the analyzer's `MAX_OPS`, "query has too many
  operators (over 1000)", and superdb-wasm's `MAX_OPS` after optimizing);
  and a
  user-defined function may recurse 500 calls deep (`MAX_STACK_DEPTH`,
  natively 10,000), past which it returns the same `error("stack overflow
  in function ...")` value as natively.  Deeper input fails with the same
  errors as natively past its limits.  Values built at runtime are bounded
  by these: a UDF builds at most 500 levels, and an operator that copies a
  value nested deeper than 1,000 levels fails with "value nested too
  deeply".
- Why: in a browser the recursion runs on the JavaScript engine's stack
  (about 1 MB in V8), which can't grow as native threads' stacks do (with
  stacker) or Go's do.  Overflowing it throws a `RangeError` through the
  module that skips its destructors, leaking a few MB each time until
  the module runs out of memory.  The limits are about half of the
  depths that overflow it in Node (a third for operators in a row, which
  overflow near 3,000): values ~1,850-2,600, fusing types ~2,500,
  converting Parquet schemas ~2,500, query nesting ~600, chains ~2,500,
  UDF calls ~1,070.  They don't bound every recursion (e.g., a UDF's
  recursion times the nesting of its expression): past them, a stack
  overflow restarts the module (see "WebAssembly: a panic restarts the
  module").  The fuser fails on a type deeper than 1,504 ("type too
  deeply nested to fuse") before fusing it.  BSUP's writers give a frame
  whose fused type is too deep (or too deep to fuse) the fused type
  `any`, and a super footer none (and no zone maps); vectors whose own
  type is too deep can't be written as BSUP ("could not encode BSUP
  vectors: type nested more than 1504 deep"): e.g., JSON given as `run`'s
  `input` string, 600 records where the kth is `{"a":...}` nested k deep,
  which is read as one vector whose type has a union at each level
  (`values this` with `outputFormat: "bsup"`; the same JSON as a file in
  `inputs` writes, and 999 deep overflows the stack, which restarts the
  module).  A super footer's fused type too deep to read gives no zone
  map pruning.  Column frames' vectors may nest 2,000
  deep (`MAX_LOCATOR_DEPTH`, natively `MAX_DEPTH`), since such a union
  nests vectors at each level.  SuperLens reads a BSUP file whose super
  footer's fused type is too deep without a static type.
- Where: `crates/superdb/src/lib.rs`, `crates/superdb/src/typedefs.rs`,
  `crates/superdb-sio/src/sonic/mod.rs`,
  `crates/superdb-sio/src/parquetio/reader.rs`,
  `crates/superdb-compiler/src/parser/peg.rs` and `grammar.rs`,
  `crates/superdb-compiler/src/semantic/op.rs` (`MAX_OPS`),
  `crates/superdb-runtime/src/expr/udf.rs`, `crates/superdb/src/bsup/writer.rs`
  and `frame.rs`, `crates/superdb/src/fuser.rs`,
  `crates/superdb-vector/src/bsup/writer.rs`,
  `crates/superdb-wasm/src/lib.rs` and `typer.rs`; the tests in
  `crates/superdb-wasm/tests/api.mjs`.

## db: table folders

- What: table names have rules and may put tables in folders, as in the Go
  of superdb/super#7826, which the pinned Go doesn't have.  Rust differs
  from that Go in these ways:
  - `super db drop -r` deletes a table only if it's in the folder when its
    deletion commits.  Go lists the folder again after the confirmation
    and then deletes by ID, so it deletes a table moved out of the folder
    between the two, and fails if another client drops one of the tables
    first.  To do this through a service, `DELETE /table/{table}` takes the
    query parameter `name`: the table is deleted only if that's its name.
    A service without the parameter ignores it, so Rust also lists the
    folder again after the confirmation; with such a service it's as Go.
  - `a//` isn't taken for the folder `a` (Go bug: `drop -r a//` deletes
    the tables in `a`, and `ls a//` lists nothing).
  - Nothing is done for tables whose names were made before the rules: such
    a name is checked before the table is looked up, and `drop z/` only
    looks for a folder.  They can still be used, and be dropped or renamed
    by ID.
- Results that differ from the pinned Go's, as in superdb/super#7826: a name
  that breaks the rules is an error (so is an empty name sent to the service,
  which Go accepts), `HEAD` fails with `invalid table name "HEAD": name is
  reserved`, and `super db drop nope` through a service fails with `nope:
  table not found`, without quotes.
- Where: `crates/superdb-db/src/tables/names.rs`, `tables.rs`, `root.rs`
  (`remove_table_named`) and `api.rs` (`lookup_table_or_folder`),
  `crates/super/src/db/cmds.rs` (`Drop`, `Ls`),
  `crates/superdb-service/src/handlers.rs` (`table_delete`).  Checked by
  their tests, `crates/super/tests/db_folders.rs` and
  `ztests/*/ztests/folders*.yaml`.
- Issue: [#4584](https://github.com/superdb/super/issues/4584), about the
  empty name, fixed by [#7889](https://github.com/superdb/super/pull/7889)

## db: a rename can replace another table (Go bug, fixed in Rust)

- What: Go's `tables.Store.Rename` looks up the table's name by its ID and
  then replaces the journal's entry of that name.  If the table is renamed
  and another takes its old name in between, the rename replaces the other
  table's entry, losing that table, and leaves the renamed table with two
  names.  Rust checks that the entry has the table's ID as it commits, and
  fails with "table not found" if it doesn't.
- Where: `crates/superdb-db/src/tables.rs` (`Store::rename`); Go's
  `db/tables/store.go`.  Checked by
  `rename_keeps_table_that_took_the_old_name` in
  `crates/superdb-db/src/root/tests.rs`.  Not yet fixed in Go.

## db: a create that loses a race doesn't say the table exists (Go bug, fixed in Rust)

- What: when two clients create a table at once, the pinned Go's loser may
  fail with "key already exists", which the service reports as a 500 and
  `CREATE TABLE IF NOT EXISTS` as a failure.  Rust fails with "table
  already exists", as superdb/super#7826 does.
- Where: `crates/superdb-db/src/tables.rs` (`Store::add`); Go's
  `db/tables/store.go`.  Checked by `store` in `tables.rs`.

## join: a subquery in the body of an operator runs once per input value (Go bug, fixed in Rust)

- What: a join with a subquery becomes a fork of the join's input and the
  subquery.  In the body of an `op`, a path of a `fork` or `switch`, or the
  body of an `unnest`, Go gives the subquery's path the body's input, so a
  `from` or `values` in it runs once per value and the join's output is
  repeated.  In Rust, the path begins with a null scan, which produces one
  null per run of the body, so the subquery runs once, as it does outside of
  a body.  A `from` in a body that isn't a join's subquery still runs once
  per value.
- Where: `crates/superdb-compiler/src/semantic/op.rs` (`join_op`),
  `crates/superdb-runtime/src/op/null_scan.rs`; Go's
  `compiler/semantic/op.go`.  Checked by
  `ztests/compiler/ztests/body-join-subquery.yaml`.  Not yet fixed in Go.

## functions and operators on an empty array's elements (Go bug, fixed in Rust)

- What: `map` of an empty array applies its function to a
  `*vector.Empty`, which Go's functions, operators and casts don't expect:
  `values map([]::[int64], lambda v: -v)` and
  `values map([]::[string], lambda v: v::int64)` panic, and `v + v` in
  place of `-v` gives an array of errors.  In Rust, `apply` and
  `push_view_or_const` replace the vector with one in the usual form of
  its type, with no values, so the result is an empty array of the
  function's type.  An empty vector of a union or super type is left as is.
- Where: `crates/superdb-vector/src/empty.rs` (`fill_empty`); Go's
  `vector/apply.go` and `vector/view.go`.  Checked by
  `ztests/runtime/ztests/expr/map-empty.yaml`.  Not yet fixed in Go.

## compiler: SQL knows the columns of local JSON, CSV, and TSV files

- What: Go types a JSON, CSV, or TSV file only with `-static`, so SQL that
  needs a table's columns (`SELECT *`, a name in a join, a table-qualified
  name, column aliases) is an error over such a file.  Rust types a local
  one that a SQL `FROM` or `JOIN` names: it fuses the values of a JSON file
  with up to 100 MB of data, if their types aren't too complex to fuse
  quickly, and gives each column in the header of a CSV or
  TSV file type `any`.  So a type error in SQL over a small JSON file is a
  compile-time error in Rust and an error value or null in Go.  A pipe
  `from` and file arguments are as in Go.  Where the columns still aren't
  known, Rust's error says why and what to do.  Go's says that `*` "cannot
  be used for dynamic inputs" or that a name "requires table-qualified
  reference", though a qualified name fails too.
- Why: these are the first queries that people try on their own files.
- Where: `crates/superdb-compiler/src/filetype.rs`,
  `crates/superdb-compiler/src/semantic/untyped.rs`, and
  `crates/super/src/typer.rs`; `json-file-types.yaml`,
  `csv-file-types.yaml`, `pipe-file-types.yaml`, `big-json-err.yaml`,
  `unknown-type-err.yaml`, `unknown-type-commands.yaml`,
  `unknown-type-fixes.yaml`, `complex-json.yaml`, and
  `mixed-json-hint.yaml` in `ztests/compiler/ztests/sql`.

## compiler: SQL knows the columns of the files that a glob matches

- What: a glob of local files is untyped in Go, whatever the files' formats
  and even with `-static`.  In Rust, one that a SQL `FROM` or `JOIN` names has
  the fused type of its files, each typed as SQL types it by name, unless one
  isn't typed; the JSON files share the limits on one, and files with no values
  are skipped, including an empty CSV file, which is otherwise an error.  A
  glob that matches one
  file is the same as the file's name.  Go scans each file in a path of a fork,
  which a join then takes for its inputs ("join requires two upstream parallel
  query paths").  In SQL, Rust divides the files among at most 16 paths, or
  thousands of files would take as many threads, and combines the paths.  A
  glob in a pipe `from` is as in Go.
- Why: https://github.com/superdb/super/issues/7509
- Where: `sql_file_glob` in `crates/superdb-compiler/src/semantic/op.rs` and
  `Budget` in `crates/superdb-compiler/src/filetype.rs`;
  `glob-file-types.yaml`, `glob-many-files.yaml`, and
  `glob-unknown-type-err.yaml` in `ztests/compiler/ztests/sql`.

## distinct: values in unions (Go bug)

- What: Go's `distinct` operator, and so SQL's `SELECT DISTINCT` and `UNION`,
  takes `null::(string|null)` and `null` as different, and likewise
  `1::(int64|string)` and `1`, so a `UNION` of columns of different union types
  can return two nulls.  Rust compares the value in a union, as `GROUP BY`,
  `count(DISTINCT)`, and hash joins do in both.
- Where: `rip_unions` in `crates/superdb-runtime/src/op/aggregate.rs`, called
  from `op/distinct.rs` and `expr/hashkey.rs`; Go's `runtime/op/distinct.go`.
  Checked by `ztests/compiler/ztests/sql/distinct-union-null.yaml`.  Not yet
  fixed in Go.

## checker: indexing null and empty arrays (Go bug)

- What: Go's checker rejects an index or slice of a value whose type is
  `null` ("indexed entity is not indexable"), a slice of a value that may be
  null, and any use of an element of an array that's always empty, though the
  same expressions run without a type error.  Rust takes the element, or the
  slice of a null, as `any`.  A file's column can be always null or always
  empty just because of what's in the file today.
- Where: `ck_index_of` and `ck_sliceable` in
  `crates/superdb-compiler/src/semantic/checker.rs`; Go's
  `compiler/semantic/checker.go`.  Checked by
  `ztests/compiler/ztests/sql/json-empty-container.yaml`.  Not yet fixed in
  Go.

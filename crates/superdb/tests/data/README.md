# Test data

The BSUP files here were written by SuperDB's `super` command so the tests
check that this crate reads what SuperDB writes and writes what SuperDB
reads.  `types.sup` writes a super value as `super(...)`
(superdb/super#7743), and the crate reads BSUP 0.32 (superdb/super#7749),
so they need a `super` built from `main` at or after #7749.  To regenerate
them with `super` on your path (or `SUPER=/path/to/super`), run `gen.sh`.
It works from any directory, e.g., from the crate directory:

```sh
sh tests/data/gen.sh
```

It exits nonzero if `super` can't make all of them, and `VERSION` records
which `super` made them.

`types.sup` covers each type of value, and `mixed.sup` (from the seeded
generator) has enough values of varied types to exercise the encodings of
column frames: bit-packed and variable-byte integer segments, dictionary and
constant vectors, LZ4-compressed segments, unions, options, and frames whose
values have more than one type.

`zones.cols.bsup` has the records of the generator alone (no values of
other types), so the zone maps in its super footer have the bounds of each
field of the records, which `tests/interop.rs` compares with the zone maps
that the crate writes for the same values.

`bools.cols.bsup` has a column of bools long enough that SuperDB
compresses its bits.

`refs.*` have values and type values of ref types, and empty arrays of a
ref type and of a named type, whose element vectors SuperDB writes as
empty consts.

`rec.*` have values and type values of the recursive named type
`type list={next:list|null}`, which a reader decodes into copies that must
compare equal without recursing forever.

`fused.*` are JSON read by SuperDB (`fused.json`), whose arrays of records
with differing fields SuperDB fuses into values of super types, and which
defuse to arrays of unions of the records' types (`fused.expected.sup`).

`typevals.*` have type values in plain, dict, and const vectors (a const
one has bounds in the zone maps) and values of a super type, whose
subtypes SuperDB enters in a column frame's table of type values as it
encodes its vectors.

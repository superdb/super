# hash

compute a content hash of a value

## Synopsis

```
hash(val: any) -> bytes
```

## Description

The `hash` function returns a 16-byte hash of `val` that identifies it by
its content: equal values of the same type have the same hash in any query,
process, or file.  It is the
[BLAKE3](https://github.com/BLAKE3-team/BLAKE3) hash, truncated to 16 bytes,
of a canonical serialization of the value's type followed by the value.
The type is serialized by its structure, including the names of record
fields and named types, so the hash doesn't depend on how or where the value
was read.

Since BLAKE3 is a cryptographic hash, a hash is practical neither to forge
nor to collide, so a hash can stand for a value, e.g., as the
[primary key](../tables/intro.md) of a table holding values that are
referenced elsewhere by their hashes.  A hash of hashes, e.g., of an array
of the hashes of a list's elements, likewise identifies the whole list.

A value's type is part of its hash, so values of different types hash
differently even when they print the same, e.g., `1` and `1::int32`, and so
do records with the same fields in a different order, e.g., `{a:1,b:2}` and
`{b:2,a:1}`.  Data that's hashed for comparison should thus have consistent
types and field order.  A value that's in a union hashes as the value itself,
but unions inside a value (e.g., the union types of the fields of a record
produced by [fuse](../../operators/fuse.md)) are part of its type.

An error is returned as is.

## Examples

---

```mdtest-spq
# spq
values hash(this), len(hash(this))
# input
"hi"
# expected output
0xddfda1f487b6f9502ecfe8817e397fda
16
```

---

_The type of a value is part of its hash_

```mdtest-spq
# spq
values hash(1) == hash(1::int32), hash({a:1,b:2}) == hash({b:2,a:1})
# input

# expected output
false
false
```

---

_Hash a list from the hashes of its elements_

```mdtest-spq
# spq
values hash([unnest this | values hash(this)])
# input
["hello","world"]
# expected output
0x6be7de1750650eb6f389168c23e21f13
```

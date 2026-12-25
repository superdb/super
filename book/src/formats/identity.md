# Type Identity

The _identity_ of a [named type](model.md#3-named-type) is a 16-byte hash of its
scope, name, and definition.  It tells apart the
[versions](model.md#32-versions) of a type in a scope other than the global
scope.  This document specifies how an identity is computed so that any
implementation computes the same one.

In the following, `|` stands for concatenation and
* a `uvarint` is an unsigned LEB128 integer in its shortest form,
* a _string_ is encoded as the `uvarint` number of its bytes and then its
  bytes in UTF-8, and
* `derive_key(<context>, <bytes>)` is the hash function
  [BLAKE3](https://github.com/BLAKE3-team/BLAKE3-specs) in its key derivation
  mode with an output of 32 bytes.

## 1. Encoding a Definition

`Enc(<type>)` is the encoding of a type within a definition:

| Type | Encoding |
|------|----------|
| primitive | its 1-byte [type ID](bsup.md#5-primitive-types) |
| record | `48`, `uvarint` number of fields, then the name of each field as a string and `Enc` of its type |
| array | `49`, `Enc` of the element type |
| set | `50`, `Enc` of the element type |
| map | `51`, `Enc` of the key type, `Enc` of the value type |
| union | `52`, `uvarint` number of types, then `Enc` of each type, sorted as strings of bytes |
| enum | `53`, `uvarint` number of symbols, then each symbol as a string |
| error | `54`, `Enc` of the value type |
| super | `57`, `Enc` of the fused type |
| option | `58`, `Enc` of the value type |
| decimal | `59`, `uvarint` precision, `uvarint` scale |
| ref | `60`, 16-byte table ID, `Enc` of the key type |
| named type outside the type's own [cycle](#3-recursive-types) | `63`, scope as a string, name as a string, 16-byte identity |
| named type in the type's own cycle | `64`, `uvarint` [index](#3-recursive-types) |

The type `any`, and a union with `any` as one of its types, are first
replaced by `super(all)`.

An optional field, `a?:T`, has the type `option(T)`, unless `T` is already an
option type, itself or by way of named types and refs.  Then the field has the
type `T`, which isn't wrapped again.  So `{a?:int64}` and
`{a?:option(int64)}` are both encoded as `{a:option(int64)}`, and with
`type T=option(int64)`, `{a?:T}` is encoded as `{a:T}`.  This doesn't depend
on whether `T` is declared before or after the type that has the field.

A named type within a definition may be in the global scope, whose scope is
the empty string.  Its identity is computed in the same way.

## 2. Types That Aren't Recursive

The identity of a type that doesn't contain itself is the first 16 bytes of
```
derive_key("superdb.ai 2026-12 named type identity v1", <canonical>)
```
where `<canonical>` is
```
0x00 | <scope> | <name> | Enc(<definition>)
```
Since the identity of each named type in the definition is part of it, a
change to a type changes the identity of every type that contains it.  Labels
aren't part of it.

For example, the type
```
scope billing="acme.com/billing"
type billing.User={id:int64,email:string}
```
has this value of `<canonical>`, where numbers are in hexadecimal,
```
00 10 "acme.com/billing" 04 "User" 30 02 02 "id" 08 05 "email" 1d
```
and the identity `92ea7ba8fb019f723fe199d836cb5222`.

## 3. Recursive Types

Two named types are the same type if they have the same scope and name and
their definitions are the same, where named types within the definitions are
compared in the same way and are taken to be the same until a difference is
found.

Two different named types are in the same _cycle_ if each contains the other,
directly or through other types.  A named type that contains itself is also
a cycle.  If a type in a cycle is the same as a type outside the cycle that
the cycle contains, then so is every type of the cycle, and the cycle is
replaced by the one that it contains.

The types of a cycle are numbered as follows:

1. Rank the types by scope and then name, as strings of bytes.  Ranks
   begin at 0 without gaps, and equal pairs have equal ranks.
2. Rank the types again by their rank and then by `Enc` of their definition, in
   which a type of the cycle is encoded with its current rank as its index.
3. Repeat step 2 until the number of different ranks doesn't grow.  Types that
   have the same rank are the same type.

The final rank of a type is its _index_.  Its identity is computed as in
[Section 2](#2-types-that-arent-recursive) but with `<canonical>` as
```
0x01 | <scope> | <name> | derive_key("superdb.ai 2026-12 named type cycle v1", <cycle>) | <index>
```
where `<index>` is a `uvarint` and `<cycle>` is the `uvarint` number of types in
the cycle followed by, for each type in order of index,
```
<scope> | <name> | Enc(<definition>)
```

For example, the type
```
scope x="acme.com/x"
type x.List={val:string,next?:x.List}
```
has this value of `<cycle>`,
```
01 0a "acme.com/x" 04 "List" 30 02 03 "val" 1d 04 "next" 3a 40 00
```
and the identity `23af88c2aaa0cf89b7ec6730f3e075a2`.

## 4. Limits

A type is rejected if
* the encoding of its definition or `<cycle>` is larger than 16 MiB, or
* the number of different ranks in its cycle exceeds the number of different
  pairs of scope and name in it by more than 256.

# superfuse

compute a complete fused type of input values

## Synopsis

```
superfuse(any) -> type
```

## Description

The _superfuse_ aggregate function applies [type fusion](../../type-fusion.md)
to its input and returns the fused type.  A superfused type differs
from a [fused type](fuse.md) as it includes
[super types](../types/super.md) in the nested type hierarchy
wherever type changes were made to combine types in the type fusion process.

Underneath its super types, the superfused type is the same type that
[fuse](fuse.md) computes.  The super types mark the places where input
values of different types were combined.  When a value is
[upcast](../functions/types/upcast.md) to the superfused type, each such
place holds a super value, which pairs the value encoded in the fused type
with its _subtype_, the type it had originally.  This makes the fusion
invertible: [superdefuse](../functions/types/superdefuse.md) recovers
every input value exactly, where a plain fused type cannot.

A part of the type that is the same in every input value has no super type.
See
[Fused Types and Super Types](../../type-fusion.md#fused-types-and-super-types)
for more detail.

## Examples

Superfuse two records, where only the type of `b` varies:
```mdtest-spq
# spq
superfuse(this)
# input
{a:1,b:2}
{a:2,b:"foo"}
# expected output
<{a:int64,b:super(int64|string)}>
```

Superfuse records with different fields:
```mdtest-spq
# spq
superfuse(this)
# input
{a:1}
{b:"x"}
# expected output
<{a:super(int64|missing),b:super(string|missing)}>
```

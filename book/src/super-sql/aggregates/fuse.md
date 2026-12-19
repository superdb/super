# fuse

compute a fused type of input values

## Synopsis

```
fuse(any) -> type
```

## Description

The _fuse_ aggregate function applies [type fusion](../../type-fusion.md)
to its input and returns the fused type, a single type to which every
input value can be [upcast](../functions/types/upcast.md).  In the fused
type, a record field that is absent from some of the input values has a
type that is a union with `missing`, and a part of the input whose type
varies has a union of the types that appear there.

The result is a plain fused type made only of ordinary types.  Unlike
[superfuse](superfuse.md), fuse does not employ
[super types](../types/super.md), so a value upcast to the fused type has
no record of its original type and it is not possible in general
to recover the original input from a fused input.  See
[Fused Types and Super Types](../../type-fusion.md#fused-types-and-super-types)
for the difference.

It is useful with grouped aggregation for data exploration and discovery
when searching for shaping rules to cluster a large number of varied input
types to a smaller number of fused types each from a set of interrelated types.

## Examples

Fuse two records:
```mdtest-spq
# spq
fuse(this)
# input
{a:1,b:2}
{a:2,b:"foo"}
# expected output
<{a:int64,b:int64|string}>
```

Fuse records with different fields:
```mdtest-spq
# spq
fuse(this)
# input
{a:1}
{b:"x"}
# expected output
<{a:int64|missing,b:string|missing}>
```

Fuse records with a grouping key:
```mdtest-spq {data-layout="stacked"}
# spq
fuse(this) by b | sort
# input
{a:1,b:"bar"}
{a:2.1,b:"foo"}
{a:3,b:"bar"}
# expected output
{b:"bar",fuse:<{a:int64,b:string}>}
{b:"foo",fuse:<{a:float64,b:string}>}
```

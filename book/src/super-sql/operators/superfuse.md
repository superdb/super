# superfuse

[✅](../intro.md#data-order)&ensp; upcast all input values into a fused type with super types

## Synopsis

```
superfuse
```

## Description

The `superfuse` operator computes a [fused type](../aggregates/superfuse.md)
over all of its input then upcasts all values in the input to the fused type.

This is logically equivalent to:
```
from input | values upcast(this, (from input | aggregate superfuse(this)))
```

Like [fuse](fuse.md), `superfuse` gives every output value the same
type.  The difference is that the superfused type has a
[super type](../types/super.md) at each place where the types of the
input values differ, and each output value has a _super value_ there,
which pairs the value encoded in the fused type with its _subtype_,
the type it had in the input.

Since the subtypes are kept, `superfuse` can be inverted exactly:
[superdefuse](../functions/types/superdefuse.md) converts each super value
back to its subtype and yields the original input.  See
[Fused Types and Super Types](../../type-fusion.md#fused-types-and-super-types)
for a comparison with `fuse`.

A super value behaves like the value it represents, e.g.,
[typeof](../functions/types/typeof.md) returns its subtype while
[supertypeof](../functions/types/supertypeof.md) returns its super type,
and super values in query results are displayed as their original values
by default.  The output of `superfuse` thus looks the same as its
input unless the `-superfused` option of [super](../../command/super.md)
is given, as it is in the examples below.

Because all values of the input must be read to compute the fused type,
`superfuse` may spill its input to disk when memory limits are exceeded.

>[!NOTE]
> Spilling is not yet implemented for the vectorized runtime.

## Examples

---

_By default, superfused values are displayed as the original values_
```mdtest-spq
# spq
superfuse
# input
{a:1}
{b:2}
# expected output
{a:1}
{b:2}
```

---

_Fuse two records_
```mdtest-spq -superfused
# spq
superfuse
# input
{a:1}
{b:2}
# expected output
{a:super(1::(int64|missing),<int64>),b:super(missing::(int64|missing),<missing>)}
{a:super(missing::(int64|missing),<missing>),b:super(2::(int64|missing),<int64>)}
```

---

_Fuse records with type variation_
```mdtest-spq -superfused
# spq
superfuse
# input
{a:1}
{a:"foo"}
# expected output
{a:super(1::(int64|string),<int64>)}
{a:super("foo"::(int64|string),<string>)}
```

---

_Fuse records with complex type variation_
```mdtest-spq -superfused {data-layout="stacked"}
# spq
superfuse
# input
{a:[1,2]}
{a:["foo","bar"],b:10.0.0.1}
# expected output
{a:super([super(1::(int64|string),<int64>),super(2::(int64|string),<int64>)],<[int64]>),b:super(missing::(ip|missing),<missing>)}
{a:super([super("foo"::(int64|string),<string>),super("bar"::(int64|string),<string>)],<[string]>),b:super(10.0.0.1::(ip|missing),<ip>)}
```

# atan

inverse tangent

## Synopsis

```
atan(val: number) -> float64
```

## Description

The `atan` function returns the inverse tangent (arctangent) of its argument
`val`, which must be a [number](../../types/numbers.md).  The return value is
a float64 angle in radians from -π/2 to π/2, or an error.

To find the angle of a point (`x`, `y`) in any quadrant, use
[atan2](atan2.md) instead of `atan(y/x)`.

## Examples

---

_The inverse tangent of various numbers_

```mdtest-spq
# spq
values {in:this, atan:atan(this)}
# input
0
1
-1
100
# expected output
{in:0,atan:0.}
{in:1,atan:0.7853981633974483}
{in:-1,atan:-0.7853981633974483}
{in:100,atan:1.5607966601082313}
```

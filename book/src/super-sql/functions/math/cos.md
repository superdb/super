# cos

cosine

## Synopsis

```
cos(val: number) -> float64
```

## Description

The `cos` function returns the cosine of its argument `val`, an angle in
radians, which must be a [number](../../types/numbers.md).  The return value
is a float64 or an error.  An infinite `val` results in an error.

## Examples

---

_The cosine of angles in degrees, converted to radians with `pi()`_

```mdtest-spq
# spq
values {deg:this, cos:cos(this*pi()/180)}
# input
0
60
90
180
# expected output
{deg:0,cos:1.}
{deg:60,cos:0.5000000000000001}
{deg:90,cos:6.123233995736757e-17}
{deg:180,cos:-1.}
```

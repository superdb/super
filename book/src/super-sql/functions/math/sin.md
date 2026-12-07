# sin

sine

## Synopsis

```
sin(val: number) -> float64
```

## Description

The `sin` function returns the sine of its argument `val`, an angle in
radians, which must be a [number](../../types/numbers.md).  The return value
is a float64 or an error.  An infinite `val` results in an error.

## Examples

---

_The sine of angles in degrees, converted to radians with `pi()`_

```mdtest-spq
# spq
values {deg:this, sin:sin(this*pi()/180)}
# input
0
30
90
270
# expected output
{deg:0,sin:0.}
{deg:30,sin:0.49999999999999994}
{deg:90,sin:1.}
{deg:270,sin:-1.}
```

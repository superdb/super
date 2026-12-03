# tan

tangent

## Synopsis

```
tan(val: number) -> float64
```

## Description

The `tan` function returns the tangent of its argument `val`, an angle in
radians, which must be a [number](../../types/numbers.md).  The return value
is a float64 or an error.  An infinite `val` results in an error.

## Examples

---

_The tangent of angles in degrees, converted to radians with `pi()`_

```mdtest-spq
# spq
values {deg:this, tan:tan(this*pi()/180)}
# input
0
30
60
-60
# expected output
{deg:0,tan:0.}
{deg:30,tan:0.5773502691896257}
{deg:60,tan:1.7320508075688767}
{deg:-60,tan:-1.7320508075688767}
```

# atan2

angle of a point from the x-axis

## Synopsis

```
atan2(y: number, x: number) -> float64
```

## Description

The `atan2` function returns the angle in radians, from -π to π, between the
positive x-axis and the point (`x`, `y`).  Note that `y` comes first.  Both
arguments must be [numbers](../../types/numbers.md).  The return value is a
float64 or an error.

Unlike [atan](atan.md) of `y/x`, `atan2` uses the signs of both arguments to
find the point's quadrant, and it works when `x` is zero.

## Examples

---

_The angles in degrees of points in each quadrant, compared with `atan(y/x)`_

```mdtest-spq
# spq
values {...this, atan2:atan2(y,x)*180/pi(), atan:atan(y/x)*180/pi()}
# input
{x:1,y:1}
{x:-1,y:1}
{x:-1,y:-1}
{x:1,y:-1}
# expected output
{x:1,y:1,atan2:45.,atan:45.}
{x:-1,y:1,atan2:135.,atan:-45.}
{x:-1,y:-1,atan2:-135.,atan:45.}
{x:1,y:-1,atan2:-45.,atan:-45.}
```

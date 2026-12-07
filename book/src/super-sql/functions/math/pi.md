# pi

the constant π

## Synopsis

```
pi() -> float64
```

## Description

The `pi` function returns the constant π, the ratio of a circle's circumference
to its diameter, as a float64.

Functions like [sin](sin.md) take angles in radians, so `pi()` is handy for
converting degrees to radians, e.g., `deg*pi()/180`.

## Examples

---

_The value of π_

```mdtest-spq
# spq
values pi()
# input

# expected output
3.141592653589793
```

---

_Angles in degrees converted to radians_

```mdtest-spq
# spq
values {deg:this, rad:this*pi()/180}
# input
0
90
180
360
# expected output
{deg:0,rad:0.}
{deg:90,rad:1.5707963267948966}
{deg:180,rad:3.141592653589793}
{deg:360,rad:6.283185307179586}
```

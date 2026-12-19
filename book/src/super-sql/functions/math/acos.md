# acos

inverse cosine

## Synopsis

```
acos(val: number) -> float64
```

## Description

The `acos` function returns the inverse cosine (arccosine) of its argument
`val`, which must be a [number](../../types/numbers.md) from -1 to 1.  The
return value is a float64 angle in radians from 0 to π, or an error.

## Examples

---

_The inverse cosine of various numbers_

```mdtest-spq {data-layout="stacked"}
# spq
values {in:this, acos:acos(this)}
# input
1
0.5
0
-1
1.5
# expected output
{in:1,acos:0.}
{in:0.5,acos:1.0471975511965976}
{in:0,acos:1.5707963267948966}
{in:-1,acos:3.141592653589793}
{in:1.5,acos:error({message:"acos: illegal argument",on:1.5})}
```

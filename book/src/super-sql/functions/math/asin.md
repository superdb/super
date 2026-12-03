# asin

inverse sine

## Synopsis

```
asin(val: number) -> float64
```

## Description

The `asin` function returns the inverse sine (arcsine) of its argument `val`,
which must be a [number](../../types/numbers.md) from -1 to 1.  The return
value is a float64 angle in radians from -π/2 to π/2, or an error.

## Examples

---

_The inverse sine of various numbers_

```mdtest-spq {data-layout="stacked"}
# spq
values {in:this, asin:asin(this)}
# input
0
0.5
1
-1
2
# expected output
{in:0,asin:0.}
{in:0.5,asin:0.5235987755982989}
{in:1,asin:1.5707963267948966}
{in:-1,asin:-1.5707963267948966}
{in:2,asin:error({message:"asin: illegal argument",on:2})}
```

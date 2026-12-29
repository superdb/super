# exp

exponential function

## Synopsis

```
exp(val: number) -> float64
```

## Description

The `exp` function returns _e_ raised to the power of its argument `val`,
which must be a [number](../../types/numbers.md).  The return value is a
float64 or an error, and a result too large for a float64 is `+Inf`.

`exp` is the inverse of [log](log.md).  To raise another base to a power, use
[pow](pow.md).

## Examples

---

_The exponential of various numbers_

```mdtest-spq
# spq
values {in:this, exp:exp(this)}
# input
0
1
-1
1000
# expected output
{in:0,exp:1.}
{in:1,exp:2.7182818284590455}
{in:-1,exp:0.36787944117144233}
{in:1000,exp:+Inf}
```

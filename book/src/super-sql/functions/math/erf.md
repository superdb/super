# erf

error function

## Synopsis

```
erf(val: number) -> float64
```

## Description

The `erf` function returns the error function of its argument `val`,
which must be a [number](../../types/numbers.md):

    erf(x) = 2/sqrt(pi) * integral from 0 to x of exp(-t*t) dt

The return value is a float64 between -1 and 1, or an error.  `erf(+Inf)` is
1, `erf(-Inf)` is -1 and `erf(NaN)` is `NaN`.

The cumulative distribution function of the standard normal distribution is
`0.5 * (1 + erf(x / sqrt(2)))`.  For a tail probability, where `1 - erf(x)`
loses its precision, use [erfc](erfc.md).

## Examples

---

_The error function of various numbers_

```mdtest-spq
# spq
values {in:this, erf:erf(this)}
# input
0
1
-1
0.5
6
# expected output
{in:0,erf:0.}
{in:1,erf:0.8427007929497149}
{in:-1,erf:-0.8427007929497149}
{in:0.5,erf:0.5204998778130465}
{in:6,erf:1.}
```

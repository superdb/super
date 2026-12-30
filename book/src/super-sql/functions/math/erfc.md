# erfc

complementary error function

## Synopsis

```
erfc(val: number) -> float64
```

## Description

The `erfc` function returns the complementary error function of its argument
`val`, which must be a [number](../../types/numbers.md).  It is
`1 - erf(val)` (see [erf](erf.md)), computed without the loss of precision of
that subtraction for large `val`.  The return value is a float64 between 0
and 2, or an error.  `erfc(+Inf)` is 0, `erfc(-Inf)` is 2 and `erfc(NaN)` is
`NaN`.

The two-sided p-value of a standard normal score `z` is
`erfc(abs(z) / sqrt(2))`.

## Examples

---

_The complementary error function where `1 - erf(x)` is 0_

```mdtest-spq
# spq
values {in:this, erfc:erfc(this), one_minus_erf:1 - erf(this)}
# input
1
6
10
# expected output
{in:1,erfc:0.15729920705028513,one_minus_erf:0.1572992070502851}
{in:6,erfc:2.151973671249891e-17,one_minus_erf:0.}
{in:10,erfc:2.088487583762545e-45,one_minus_erf:0.}
```

---

_Two-sided p-values of normal scores_

```mdtest-spq
# spq
values {z:this, p:erfc(abs(this) / sqrt(2))}
# input
1.96
-2.58
# expected output
{z:1.96,p:0.04999579029644087}
{z:-2.58,p:0.009880031515541296}
```

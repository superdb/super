# log

natural logarithm

## Synopsis

```
log(val: number) -> float64
```

## Description

The `log` function returns the natural logarithm of its argument `val`, which
takes a [numeric](../../types/numbers.md) type.  The return value is a float64 or an error.
Zero and negative values result in an error.

## Examples

---

_The logarithm of various numbers_

```mdtest-spq {data-layout="stacked"}
# spq
values log(this)
# input
4
4.0
2.718
-1
# expected output
1.3862943611198906
1.3862943611198906
0.999896315728952
error({message:"log: illegal argument",on:-1})
```

---

_The base-10 logarithm, computed by dividing by `log(10)`, isn't always exact_

```mdtest-spq
# spq
values {in:this, log10:log(this)/log(10)}
# input
10
20
1000
# expected output
{in:10,log10:1.}
{in:20,log10:1.301029995663981}
{in:1000,log10:2.9999999999999996}
```

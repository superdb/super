# random

pseudo-random number from a seed

## Synopsis

```
random(seed: number) -> float64
```

## Description

The `random` function returns a pseudo-random float64 in the interval
[0, 1) that depends on its argument `seed` alone, which must be a
[number](../../types/numbers.md).  The same seed always gives the same value,
on every run and however the query's input is split or spread over threads,
so results that use `random` are reproducible.

`random(n)` is output number `n+1` of the SplitMix64 generator seeded with 0,
reduced to its top 53 bits, so `random(0)`, `random(1)`, `random(2)`, ...
form a sequence of uniform, independent values.  To draw several values per
row, number them: `random(seed*1000 + i)` gives each seed its own run of the
sequence for `i` from 0 to 999.

An integer seed is taken as its 64 bits, so a negative seed is the same as
the unsigned integer with the same bits.  A float seed with an integer value
is that integer, so `random(2.)` is `random(2)`, and another float seed is
taken as its IEEE 754 bits.  `NaN` and infinite seeds are errors.

Different seeds can give the same value.  A float seed that isn't an integer
is the integer with the same bits, so `random(0.5)` is
`random(4602678819172646912)`.  A float16 or float32 seed is converted to
float64 first, so `random(0.1::float32)` isn't `random(0.1)`, since 0.1 has
no exact float32.

`random(-1)` is exactly 0: the seed -1 wraps around to output number 0,
the generator's initial state, whose output is 0.  Like any other value,
0 can also come from other seeds, with a probability of 2^-53 each.

`random` is not suitable for cryptography.

## Examples

---

_The same seeds give the same values_

```mdtest-spq
# spq
values random(this)
# input
0
1
1.
# expected output
0.8833108082136426
0.43152799704850997
0.43152799704850997
```

---

_A reproducible shuffle_

```mdtest-spq
# spq
count {v:this, i}
| sort random(42*1000 + i)
| values v
# input
"a"
"b"
"c"
"d"
"e"
# expected output
"b"
"e"
"c"
"d"
"a"
```

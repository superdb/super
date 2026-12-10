# quantile

quantile (percentile) value

## Synopsis

```
quantile(number, q) -> float64
```

## Description

The _quantile_ aggregate function computes the exact `q`-quantile of its
input, where `q` is a constant from 0 to 1, e.g., 0.95 for the 95th
percentile.  When the quantile falls between two values, the result is
interpolated linearly between them.  A `q` of 0 gives the minimum, 0.5 the
[median](median.md), and 1 the maximum.

When the output field isn't named and `q` is a literal, the field is named
for the percentile, e.g., `p95` for 0.95 and `p99_9` for 0.999.

## Examples

The 25th and 75th percentiles of a simple sequence:
```mdtest-spq
# spq
aggregate p25:=quantile(this, 0.25), p75:=quantile(this, 0.75)
# input
1
2
3
4
5
# expected output
{p25:2.,p75:4.}
```

A quantile between two values is interpolated:
```mdtest-spq
# spq
quantile(this, 0.25)
# input
1
2
3
4
# expected output
1.75
```

The 75th percentile of values bucketed by key:
```mdtest-spq
# spq
quantile(a, 0.75) by k | sort
# input
{a:1,k:1}
{a:2,k:1}
{a:9,k:1}
{a:3,k:2}
# expected output
{k:1,p75:5.5}
{k:2,p75:3.}
```

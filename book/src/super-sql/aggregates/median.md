# median

median value

## Synopsis

```
median(number) -> float64
```

## Description

The _median_ aggregate function computes the median of its input,
averaging the two middle values when there is an even number of them.
It is the same as [quantile](quantile.md) with a quantile of 0.5.

## Examples

Median of a simple sequence:
```mdtest-spq
# spq
median(this)
# input
1
4
2
3
# expected output
2.5
```

Unrecognized types are ignored:
```mdtest-spq
# spq
median(this)
# input
1
2
3
"foo"
# expected output
2.
```

Median of values bucketed by key:
```mdtest-spq
# spq
median(a) by k | sort
# input
{a:1,k:1}
{a:2,k:1}
{a:9,k:1}
{a:3,k:2}
{a:4,k:2}
# expected output
{k:1,median:2.}
{k:2,median:3.5}
```
